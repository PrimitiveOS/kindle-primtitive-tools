//! Touch and page-button readers (evdev), adapted from Primitive Browser 0.2.12
//! (`crates/kb-kindle/src/main.rs`). Each runs on its own thread and sends gestures in screen
//! coordinates, already turned for the launcher's rotation. Viewport-aware callers can
//! opt into native coordinates and generation-tagged events.

pub mod pan;
pub mod viewport;

use std::{
    fs::{self, File},
    io::Read,
    os::unix::io::AsRawFd,
    sync::atomic::{AtomicI32, AtomicU32, Ordering},
    time::{Duration, Instant},
};

pub use kl_core::{Input, MultiTouch, MultiTouchDirection};
use pan::{MultiTouchHold, MultiTouchHoldPhase, PanPhase, TouchPan};
use primitive_device::{log, profile};
use viewport::{NativeTouch, TouchPhase};

/// The turn the launcher draws in: 0 upright, 2 upside down. Touch and buttons follow it.
pub static TURN: AtomicU32 = AtomicU32::new(0);

const NATIVE_W: u32 = profile::ACTIVE.screen_w;
const NATIVE_H: u32 = profile::ACTIVE.screen_h;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0x00;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const MAX_TOUCH_SLOTS: usize = 16;
const TWO_FINGER_TAP_AXIS_PX: f32 = 38.0;
const TWO_FINGER_PAN_AXIS_PX: f32 = 66.0;
const KEY_PAGEUP: u16 = profile::ACTIVE.page_back_key;
const KEY_PAGEDOWN: u16 = profile::ACTIVE.page_forward_key;
const DEFAULT_LONG_PRESS_INTERVAL_MS: u32 = 500;
const DEFAULT_SWIPE_INTERVAL_MS: u32 = 900;
const MAX_LONG_PRESS_INTERVAL_MS: u32 = 19_900;
static LONG_PRESS_INTERVAL_MS: AtomicU32 = AtomicU32::new(DEFAULT_LONG_PRESS_INTERVAL_MS);
static SWIPE_INTERVAL_MS: AtomicU32 = AtomicU32::new(DEFAULT_SWIPE_INTERVAL_MS);
const HOLD_PAN_INTERVAL: Duration = Duration::from_millis(200);
const HOLD_PAN_MIN_DISTANCE: f32 = 6.0;
const PAN_START_DISTANCE: f32 = 40.0;

/// Set the app's press and swipe recognition intervals without restarting its input loop.
pub fn set_gesture_intervals(long_press_ms: u32, swipe_ms: u32) {
    LONG_PRESS_INTERVAL_MS.store(
        long_press_ms.clamp(100, MAX_LONG_PRESS_INTERVAL_MS),
        Ordering::Relaxed,
    );
    SWIPE_INTERVAL_MS.store(swipe_ms.clamp(100, 2_000), Ordering::Relaxed);
}

fn long_press_interval() -> Duration {
    Duration::from_millis(u64::from(LONG_PRESS_INTERVAL_MS.load(Ordering::Relaxed)))
}

/// Turn a point from the panel's native (upright) frame into the screen's frame.
pub fn turn_point(turn: u32, x: f32, y: f32) -> (f32, f32) {
    if turn == 2 {
        (NATIVE_W as f32 - 1.0 - x, NATIVE_H as f32 - 1.0 - y)
    } else {
        (x, y)
    }
}

/// Project a classified gesture into another orthogonal screen turn without changing distances.
pub fn project_multitouch(
    gesture: MultiTouch,
    project: impl Fn((f32, f32)) -> (f32, f32),
) -> MultiTouch {
    let project_direction = |direction| {
        let vector = match direction {
            MultiTouchDirection::Horizontal => (1.0, 0.0),
            MultiTouchDirection::Vertical => (0.0, 1.0),
            MultiTouchDirection::Diagonal => (1.0, 1.0),
        };
        let origin = project((0.0, 0.0));
        let end = project(vector);
        let dx = (end.0 - origin.0).abs();
        let dy = (end.1 - origin.1).abs();
        if direction == MultiTouchDirection::Diagonal {
            MultiTouchDirection::Diagonal
        } else if dx >= dy {
            MultiTouchDirection::Horizontal
        } else {
            MultiTouchDirection::Vertical
        }
    };
    match gesture {
        MultiTouch::TwoFingerTap {
            x,
            y,
            held_ms,
            fallback_x,
            fallback_y,
        } => {
            let (x, y) = project((x, y));
            let (fallback_x, fallback_y) = project((fallback_x, fallback_y));
            MultiTouch::TwoFingerTap {
                x,
                y,
                held_ms,
                fallback_x,
                fallback_y,
            }
        }
        MultiTouch::TwoFingerSwipe {
            dx,
            dy,
            start_x,
            start_y,
        } => {
            let start = project((start_x, start_y));
            let end = project((start_x + dx, start_y + dy));
            MultiTouch::TwoFingerSwipe {
                dx: end.0 - start.0,
                dy: end.1 - start.1,
                start_x: start.0,
                start_y: start.1,
            }
        }
        MultiTouch::DirectionalPinch {
            direction,
            distance,
        } => MultiTouch::DirectionalPinch {
            direction: project_direction(direction),
            distance,
        },
        MultiTouch::DirectionalSpread {
            direction,
            distance,
        } => MultiTouch::DirectionalSpread {
            direction: project_direction(direction),
            distance,
        },
        gesture => gesture,
    }
}

/// `_IOR('E', 0x40 + code, struct input_absinfo)` for the 24-byte absinfo.
const fn eviocgabs(code: u16) -> libc::c_ulong {
    (0x8000_0000u32 | (24 << 16) | (0x45 << 8) | (0x40 + code as u32)) as libc::c_ulong
}

#[repr(C)]
#[derive(Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// The kernel's `struct input_event` on the 32-bit Kindle kernel.
#[repr(C)]
struct InputEvent {
    tv_sec: i32,
    tv_usec: i32,
    kind: u16,
    code: u16,
    value: i32,
}

#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<InputEvent>() == 16);

/// Find an input device by part of its kernel name (e.g. "cyttsp", "gpio-keys").
pub fn find(name_hint: &str) -> Option<String> {
    for entry in fs::read_dir("/sys/class/input").ok()?.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.starts_with("event") {
            continue;
        }
        let name = fs::read_to_string(entry.path().join("device/name")).unwrap_or_default();
        if name.trim().contains(name_hint) {
            return Some(format!("/dev/input/{fname}"));
        }
    }
    None
}

fn abs_range(file: &File, code: u16) -> Option<AbsInfo> {
    let mut info = AbsInfo::default();
    // SAFETY: AbsInfo is plain data of the size encoded in the request.
    let rc = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            eviocgabs(code) as _,
            &mut info as *mut AbsInfo,
        )
    };
    (rc == 0).then_some(info)
}

fn scale(raw: i32, info: &AbsInfo, out: u32) -> f32 {
    let span = (info.maximum - info.minimum).max(1) as f32;
    ((raw - info.minimum) as f32 / span * (out as f32 - 1.0)).clamp(0.0, out as f32 - 1.0)
}

fn read_event(file: &mut File) -> Option<InputEvent> {
    let mut buf = [0u8; std::mem::size_of::<InputEvent>()];
    file.read_exact(&mut buf).ok()?;
    // SAFETY: InputEvent is repr(C) plain data and buf has its size.
    Some(unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const InputEvent) })
}

fn wait_for_event(file: &File, timeout: Option<Duration>) -> std::io::Result<bool> {
    let timeout_ms = timeout.map_or(-1, |duration| {
        duration.as_millis().min(i32::MAX as u128) as i32
    });
    let mut descriptor = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: descriptor is a valid, initialized pollfd for the open input file.
        let result = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
        if result == 0 {
            return Ok(false);
        }
        if result > 0 {
            return Ok(descriptor.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn held_milliseconds(duration: Duration) -> u32 {
    duration.as_millis().min(u128::from(u32::MAX)) as u32
}

fn is_hold_threshold_reached(duration: Duration) -> bool {
    duration >= long_press_interval()
}

/// The gesture for a finished touch: from its start and end points and how long it was held.
pub fn gesture(start: (f32, f32), end: (f32, f32), held: Duration) -> Input {
    let (dx, dy) = (end.0 - start.0, end.1 - start.1);
    let still = dx.abs() < PAN_START_DISTANCE && dy.abs() < PAN_START_DISTANCE;
    if still && held < long_press_interval() {
        Input::Tap(start.0, start.1)
    } else if still {
        Input::LongTap(start.0, start.1)
    } else {
        Input::Swipe {
            dx,
            dy,
            start_y: start.1,
        }
    }
}

fn page_button(code: u16, turn: u32) -> Option<Input> {
    page_button_for(code, turn == 2)
}

fn page_button_for(code: u16, swapped: bool) -> Option<Input> {
    match (code, swapped) {
        (KEY_PAGEDOWN, false) | (KEY_PAGEUP, true) => Some(Input::PageForward),
        (KEY_PAGEUP, false) | (KEY_PAGEDOWN, true) => Some(Input::PageBack),
        _ => None,
    }
}

/// The open touch device, for `grab_touch` (-1 until the touch loop opens it).
static TOUCH_FD: AtomicI32 = AtomicI32::new(-1);

/// `EVIOCGRAB`: `_IOW('E', 0x90, int)`.
const EVIOCGRAB: u32 = 0x4004_4590;

/// Take the touch screen for this process only (`true`), or give it back (`false`). While it is taken, no other
/// process gets touches: the system panel over an app keeps the app from seeing the taps meant for the panel.
/// Returns whether the device took the request.
pub fn grab_touch(on: bool) -> bool {
    let fd = TOUCH_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return false;
    }
    // SAFETY: EVIOCGRAB takes an int by value on an evdev descriptor this process opened and keeps open.
    unsafe { libc::ioctl(fd, EVIOCGRAB as _, on as libc::c_int) == 0 }
}

/// Read touches from the device and report completed gestures.
pub fn touch_loop(path: String, mut report: impl FnMut(Input)) {
    touch_loop_with_origin(path, |input, _| report(input));
}

/// Report completed gestures together with their horizontal start in screen coordinates.
pub fn touch_loop_with_origin(path: String, mut report: impl FnMut(Input, f32)) {
    read_touches(
        path,
        || (),
        || TURN.load(Ordering::Relaxed),
        |touch, (), turn| {
            let (input, origin) = touch.reduce(|(x, y)| turn_point(turn, x, y));
            report(input, origin.0);
        },
    );
}

struct Contact<Generation> {
    generation: Generation,
    pressed_at: Instant,
    first: Option<((f32, f32), u32)>,
    last: (f32, f32),
    hold_started: bool,
    last_pan: (f32, f32),
    last_pan_at: Instant,
    stream_pan: bool,
    pan_started_at: Option<Instant>,
}

enum NativeContact {
    Gesture(NativeTouch),
    Pan(TouchPan),
    MultiTouch(MultiTouch),
    MultiTouchHold(MultiTouchHold),
    Cancel,
}

#[derive(Default)]
struct TouchSlot {
    tracking_id: Option<i32>,
    raw_x: i32,
    raw_y: i32,
    seen_x: bool,
    seen_y: bool,
    track_index: Option<usize>,
}

#[derive(Clone, Copy)]
struct ContactTrack {
    start: Option<(f32, f32)>,
    last: Option<(f32, f32)>,
    pan_started: Option<Instant>,
    started: Instant,
    ended: Option<Instant>,
}

struct TouchCycle<Generation> {
    generation: Generation,
    turn: u32,
    tracks: Vec<ContactTrack>,
    saw_two_contacts: bool,
    invalid: bool,
    hold_started: Option<Instant>,
    hold_pan_at: Option<Instant>,
    hold_finished: bool,
}

impl<Generation> TouchCycle<Generation> {
    fn hold_deadline(&self) -> Option<Instant> {
        if self.invalid
            || self.hold_started.is_some()
            || self.tracks.len() != 2
            || self.tracks.iter().any(|track| track.pan_started.is_some())
        {
            return None;
        }
        self.tracks
            .iter()
            .map(|track| track.started)
            .max()
            .map(|second_contact| second_contact + long_press_interval())
    }

    fn timeout(&self, now: Instant) -> Option<Duration> {
        self.tracks
            .iter()
            .all(|track| track.ended.is_none())
            .then(|| self.hold_deadline())
            .flatten()
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    fn midpoint(&self, initial: bool) -> Option<(f32, f32)> {
        let first = self.tracks.first()?;
        let second = self.tracks.get(1)?;
        let first = if initial { first.start? } else { first.last? };
        let second = if initial { second.start? } else { second.last? };
        Some(((first.0 + second.0) / 2.0, (first.1 + second.1) / 2.0))
    }

    fn start_hold(&mut self, now: Instant) -> Option<MultiTouchHold> {
        let deadline = self.hold_deadline()?;
        if self
            .tracks
            .iter()
            .any(|track| track.ended.is_some_and(|ended| ended < deadline))
        {
            return None;
        }
        let elapsed = now.duration_since(self.tracks.iter().map(|track| track.started).max()?);
        let start = self.midpoint(true)?;
        let end = self.midpoint(false)?;
        self.hold_started = Some(now);
        Some(MultiTouchHold {
            start,
            end,
            elapsed,
            phase: MultiTouchHoldPhase::Start,
        })
    }

    fn hold_pan(&mut self, now: Instant) -> Option<MultiTouchHold> {
        if self.hold_started.is_none()
            || self.hold_finished
            || self
                .hold_pan_at
                .is_some_and(|last| now.duration_since(last) < HOLD_PAN_INTERVAL)
        {
            return None;
        }
        let [first, second] = self.tracks.as_slice() else {
            return None;
        };
        let (first_start, first_end) = (first.start?, first.last?);
        let (second_start, second_end) = (second.start?, second.last?);
        let first_delta = (first_end.0 - first_start.0, first_end.1 - first_start.1);
        let second_delta = (second_end.0 - second_start.0, second_end.1 - second_start.1);
        let first_direction = swipe_direction(first_delta.0, first_delta.1)?;
        let second_direction = swipe_direction(second_delta.0, second_delta.1)?;
        if first_direction != second_direction
            || first_delta.0.abs().max(first_delta.1.abs()) < TWO_FINGER_PAN_AXIS_PX
            || second_delta.0.abs().max(second_delta.1.abs()) < TWO_FINGER_PAN_AXIS_PX
        {
            return None;
        }
        let hold_start = self.midpoint(true)?;
        let hold_end = self.midpoint(false)?;
        self.hold_pan_at = Some(now);
        Some(MultiTouchHold {
            start: hold_start,
            end: hold_end,
            elapsed: now.duration_since(self.hold_started?),
            phase: MultiTouchHoldPhase::Pan,
        })
    }

    fn finish_hold(&mut self, now: Instant, phase: MultiTouchHoldPhase) -> Option<MultiTouchHold> {
        self.hold_started?;
        if self.hold_finished {
            return None;
        }
        self.hold_finished = true;
        Some(MultiTouchHold {
            start: self.midpoint(true)?,
            end: self.midpoint(false)?,
            elapsed: now.duration_since(self.hold_started?),
            phase,
        })
    }
}

fn update_track(track: &mut ContactTrack, point: (f32, f32), now: Instant) {
    let start = *track.start.get_or_insert(point);
    track.last = Some(point);
    if track.pan_started.is_none()
        && ((point.0 - start.0).abs() >= TWO_FINGER_PAN_AXIS_PX
            || (point.1 - start.1).abs() >= TWO_FINGER_PAN_AXIS_PX)
    {
        track.pan_started = Some(now);
    }
}

fn classify_multitouch(tracks: &[ContactTrack]) -> Option<MultiTouch> {
    classify_multitouch_with_interval(
        tracks,
        Duration::from_millis(u64::from(SWIPE_INTERVAL_MS.load(Ordering::Relaxed))),
    )
}

fn classify_multitouch_with_interval(
    tracks: &[ContactTrack],
    swipe_interval: Duration,
) -> Option<MultiTouch> {
    let [first, second] = tracks else {
        return None;
    };
    let (a0, b0, a1, b1) = (first.start?, second.start?, first.last?, second.last?);
    let center = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (start_x, start_y) = center(a0, b0);
    let (tap_x, tap_y) = center(a1, b1);
    let moved_a = (a1.0 - a0.0, a1.1 - a0.1);
    let moved_b = (b1.0 - b0.0, b1.1 - b0.1);
    let first_ended = first.ended?;
    let second_ended = second.ended?;
    let held = first_ended
        .duration_since(first.started)
        .max(second_ended.duration_since(second.started));

    if [moved_a, moved_b]
        .iter()
        .all(|(dx, dy)| dx.abs() < TWO_FINGER_TAP_AXIS_PX && dy.abs() < TWO_FINGER_TAP_AXIS_PX)
    {
        let first_lifted = if first_ended <= second_ended {
            first
        } else {
            second
        };
        let (fallback_x, fallback_y) = first_lifted.last?;
        return Some(MultiTouch::TwoFingerTap {
            x: tap_x,
            y: tap_y,
            held_ms: held.as_millis().min(u128::from(u32::MAX)) as u32,
            fallback_x,
            fallback_y,
        });
    }

    let (trigger, buddy, trigger_move, buddy_move) = match (first.pan_started, second.pan_started) {
        (Some(a), Some(b)) if a <= b => (first, second, moved_a, moved_b),
        (Some(_), Some(_)) | (Some(_), None) => (first, second, moved_a, moved_b),
        (None, Some(_)) => (second, first, moved_b, moved_a),
        (None, None) => return None,
    };
    if trigger_ended_too_slow(trigger, swipe_interval)
        || swipe_direction(trigger_move.0, trigger_move.1).is_none()
    {
        return None;
    }

    if buddy.pan_started.is_none() {
        let pivot = buddy.last?;
        let trigger_start = trigger.start?;
        let trigger_end = trigger.last?;
        let initial = (trigger_start.0 - pivot.0, trigger_start.1 - pivot.1);
        let final_vector = (trigger_end.0 - pivot.0, trigger_end.1 - pivot.1);
        let angle = (initial.0 * final_vector.1 - initial.1 * final_vector.0)
            .atan2(initial.0 * final_vector.0 + initial.1 * final_vector.1);
        return Some(if angle >= 0.0 {
            MultiTouch::RotateClockwise
        } else {
            MultiTouch::RotateCounterclockwise
        });
    }

    if swipe_direction(trigger_move.0, trigger_move.1)
        != swipe_direction(buddy_move.0, buddy_move.1)
    {
        let initial_distance = (b0.0 - a0.0).hypot(b0.1 - a0.1);
        let final_distance = (b1.0 - a1.0).hypot(b1.1 - a1.1);
        let relative_dx = moved_b.0 - moved_a.0;
        let relative_dy = moved_b.1 - moved_a.1;
        let (ax, ay) = (relative_dx.abs(), relative_dy.abs());
        let direction = if ay > 0.577 * ax && ay < 1.732 * ax {
            MultiTouchDirection::Diagonal
        } else if ax > ay {
            MultiTouchDirection::Horizontal
        } else {
            MultiTouchDirection::Vertical
        };
        let distance = (final_distance - initial_distance).abs() / 2.0;
        return Some(if final_distance < initial_distance {
            MultiTouch::DirectionalPinch {
                direction,
                distance,
            }
        } else {
            MultiTouch::DirectionalSpread {
                direction,
                distance,
            }
        });
    }

    Some(MultiTouch::TwoFingerSwipe {
        dx: trigger_move.0,
        dy: trigger_move.1,
        start_x,
        start_y,
    })
}

fn trigger_ended_too_slow(track: &ContactTrack, swipe_interval: Duration) -> bool {
    track
        .ended
        .is_none_or(|ended| ended.duration_since(track.started) >= swipe_interval)
}

fn swipe_direction(dx: f32, dy: f32) -> Option<u8> {
    if dx == 0.0 && dy == 0.0 {
        return None;
    }
    let (ax, ay) = (dx.abs(), dy.abs());
    Some(if ay > 0.577 * ax && ay < 1.732 * ax {
        match (dx > 0.0, dy > 0.0) {
            (true, true) => 3,
            (true, false) => 1,
            (false, true) => 5,
            (false, false) => 7,
        }
    } else if ax > ay {
        if dx > 0.0 { 2 } else { 6 }
    } else if dy > 0.0 {
        4
    } else {
        0
    })
}

fn incomplete_multitouch_fallback(tracks: &[ContactTrack]) -> Option<NativeTouch> {
    if tracks.len() != 2 {
        return None;
    }
    let valid: Vec<_> = tracks
        .iter()
        .filter_map(|track| Some((*track, track.start?, track.last?, track.ended?)))
        .collect();
    if valid.len() == 1 {
        let (track, start, end, ended) = valid[0];
        return Some(NativeTouch {
            start,
            end,
            phase: TouchPhase::Finished(ended.duration_since(track.started)),
        });
    }
    let [
        (first, _, first_end, first_time),
        (second, _, second_end, second_time),
    ] = valid.as_slice()
    else {
        return None;
    };
    if first.pan_started.is_some() || second.pan_started.is_some() {
        return None;
    }
    let held = first_time
        .duration_since(first.started)
        .max(second_time.duration_since(second.started));
    if held >= Duration::from_millis(500) {
        return None;
    }
    let fallback = if first_time <= second_time {
        *first_end
    } else {
        *second_end
    };
    Some(NativeTouch {
        start: fallback,
        end: fallback,
        phase: TouchPhase::Finished(held),
    })
}

impl<Generation: Copy> Contact<Generation> {
    fn new(pressed_at: Instant, generation: Generation) -> Self {
        Self {
            generation,
            pressed_at,
            first: None,
            last: (0.0, 0.0),
            hold_started: false,
            last_pan: (0.0, 0.0),
            last_pan_at: pressed_at,
            stream_pan: false,
            pan_started_at: None,
        }
    }

    fn timeout(&self, now: Instant) -> Option<Duration> {
        (self.first.is_some() && !self.hold_started && self.pan_started_at.is_none())
            .then(|| long_press_interval().saturating_sub(now.duration_since(self.pressed_at)))
    }

    fn emit(&self, phase: TouchPhase, report: &mut impl FnMut(NativeTouch, Generation, u32)) {
        if let Some((start, turn)) = self.first {
            let touch = NativeTouch {
                start,
                end: self.last,
                phase,
            };
            report(touch, self.generation, turn);
        }
    }

    fn last_in_legacy_view(&self) -> (f32, f32) {
        let turn = self.first.map_or(0, |(_, turn)| turn);
        turn_point(turn, self.last.0, self.last.1)
    }

    fn moved_since_last_pan(&self, distance: f32) -> bool {
        let (x, y) = self.last_in_legacy_view();
        (x - self.last_pan.0).abs() >= distance || (y - self.last_pan.1).abs() >= distance
    }

    fn idle(&mut self, now: Instant, report: &mut impl FnMut(NativeTouch, Generation, u32)) {
        if !self.hold_started && self.first.is_some() && self.pan_started_at.is_none() {
            self.emit(TouchPhase::HoldStart, report);
            self.hold_started = true;
            self.last_pan = self.last_in_legacy_view();
            self.last_pan_at = now;
        }
    }

    fn sample(
        &mut self,
        point: (f32, f32),
        now: Instant,
        first_turn: impl FnOnce() -> u32,
        report: &mut impl FnMut(NativeTouch, Generation, u32),
    ) {
        self.last = point;
        if self.first.is_none() {
            self.first = Some((point, first_turn()));
        } else if self.hold_started
            && self.moved_since_last_pan(HOLD_PAN_MIN_DISTANCE)
            && now.duration_since(self.last_pan_at) >= HOLD_PAN_INTERVAL
        {
            self.emit(TouchPhase::HoldPan, report);
            self.last_pan = self.last_in_legacy_view();
            self.last_pan_at = now;
        }
    }

    fn pan_event(&self, now: Instant, phase: PanPhase) -> Option<(TouchPan, u32)> {
        let (start, turn) = self.first?;
        Some((
            TouchPan {
                start,
                end: self.last,
                elapsed: now.duration_since(self.pan_started_at?),
                phase,
            },
            turn,
        ))
    }

    fn sample_pan(&mut self, now: Instant) -> Option<(TouchPan, u32)> {
        if !self.stream_pan || self.hold_started {
            return None;
        }
        if self.pan_started_at.is_none() {
            let (start, _) = self.first?;
            if now.duration_since(self.pressed_at) >= long_press_interval()
                || (self.last.0 - start.0)
                    .abs()
                    .max((self.last.1 - start.1).abs())
                    < PAN_START_DISTANCE
            {
                return None;
            }
            self.pan_started_at = Some(now);
        } else if !self.moved_since_last_pan(HOLD_PAN_MIN_DISTANCE)
            || now.duration_since(self.last_pan_at) < HOLD_PAN_INTERVAL
        {
            return None;
        }
        self.last_pan = self.last_in_legacy_view();
        self.last_pan_at = now;
        self.pan_event(now, PanPhase::Move)
    }

    fn finish(self, now: Instant, report: &mut impl FnMut(NativeTouch, Generation, u32)) {
        let held = now.duration_since(self.pressed_at);
        if self.hold_started || is_hold_threshold_reached(held) {
            if !self.hold_started {
                self.emit(TouchPhase::HoldStart, report);
            }
            if self.moved_since_last_pan(1.0) {
                self.emit(TouchPhase::HoldPan, report);
            }
            self.emit(
                TouchPhase::HoldRelease {
                    held_ms: held_milliseconds(held),
                },
                report,
            );
        } else {
            self.emit(TouchPhase::Finished(held), report);
        }
    }
}

fn read_touches<Generation: Copy>(
    path: String,
    on_press: impl FnMut() -> Generation,
    first_turn: impl FnMut() -> u32,
    mut report: impl FnMut(NativeTouch, Generation, u32),
) {
    read_touch_stream(
        path,
        on_press,
        first_turn,
        false,
        |event, generation, turn| {
            if let NativeContact::Gesture(touch) = event {
                report(touch, generation, turn);
            }
        },
    );
}

fn read_touch_stream<Generation: Copy>(
    path: String,
    mut on_press: impl FnMut() -> Generation,
    mut first_turn: impl FnMut() -> u32,
    stream_pan: bool,
    mut report: impl FnMut(NativeContact, Generation, u32),
) {
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => return log(&format!("cannot open {path}: {e}")),
    };
    let (Some(xi), Some(yi)) = (
        abs_range(&file, ABS_MT_POSITION_X),
        abs_range(&file, ABS_MT_POSITION_Y),
    ) else {
        return log("touch ranges unavailable");
    };
    TOUCH_FD.store(file.as_raw_fd(), Ordering::Relaxed);
    let slot_range = abs_range(&file, ABS_MT_SLOT);
    let (slot_min, slot_count) = slot_range.map_or((0, 1usize), |range| {
        (
            range.minimum,
            (range.maximum - range.minimum + 1).clamp(1, MAX_TOUCH_SLOTS as i32) as usize,
        )
    });
    log(&format!(
        "touch {path}: x {}..{} y {}..{} slots {}",
        xi.minimum, xi.maximum, yi.minimum, yi.maximum, slot_count
    ));
    let mut slots: Vec<TouchSlot> = (0..slot_count).map(|_| TouchSlot::default()).collect();
    let mut current_slot = 0usize;
    let mut contact: Option<Contact<Generation>> = None;
    let mut cycle: Option<TouchCycle<Generation>> = None;
    loop {
        let now = Instant::now();
        let contact_timeout = contact.as_ref().and_then(|touch| touch.timeout(now));
        let hold_timeout = cycle.as_ref().and_then(|cycle| cycle.timeout(now));
        let timeout = match (contact_timeout, hold_timeout) {
            (Some(contact), Some(hold)) => Some(contact.min(hold)),
            (Some(timeout), None) | (None, Some(timeout)) => Some(timeout),
            (None, None) => None,
        };
        let ready = match wait_for_event(&file, timeout) {
            Ok(ready) => ready,
            Err(error) => return log(&format!("touch poll failed: {error}")),
        };
        if !ready {
            let now = Instant::now();
            if let Some(touch) = contact.as_mut() {
                touch.idle(now, &mut |touch, generation, turn| {
                    report(NativeContact::Gesture(touch), generation, turn);
                });
            }
            if let Some(cycle) = cycle.as_mut()
                && cycle
                    .hold_deadline()
                    .is_some_and(|deadline| deadline <= now)
                && let Some(hold) = cycle.start_hold(now)
            {
                report(
                    NativeContact::MultiTouchHold(hold),
                    cycle.generation,
                    cycle.turn,
                );
            }
            continue;
        }
        let Some(ev) = read_event(&mut file) else {
            return log("touch read failed");
        };
        match (ev.kind, ev.code) {
            (EV_ABS, ABS_MT_SLOT) => {
                current_slot = (ev.value - slot_min).clamp(0, slot_count as i32 - 1) as usize;
            }
            (EV_ABS, ABS_MT_TRACKING_ID) if ev.value >= 0 => {
                let now = Instant::now();
                let active_before = slots
                    .iter()
                    .filter(|slot| slot.tracking_id.is_some())
                    .count();
                if active_before == 0 {
                    let generation = on_press();
                    let turn = first_turn();
                    cycle = Some(TouchCycle {
                        generation,
                        turn,
                        tracks: Vec::with_capacity(2),
                        saw_two_contacts: false,
                        invalid: false,
                    });
                    let mut touch = Contact::new(now, generation);
                    touch.stream_pan = stream_pan;
                    contact = Some(touch);
                }
                let index = cycle.as_ref().map_or(0, |cycle| cycle.tracks.len());
                if let Some(cycle) = cycle.as_mut() {
                    cycle.tracks.push(ContactTrack {
                        start: None,
                        last: None,
                        pan_started: None,
                        started: now,
                        ended: None,
                    });
                    if active_before > 0 {
                        cycle.saw_two_contacts = true;
                    }
                    if index >= 2 {
                        cycle.invalid = true;
                        if let Some(hold) = cycle.finish_hold(now, MultiTouchHoldPhase::Cancel) {
                            report(
                                NativeContact::MultiTouchHold(hold),
                                cycle.generation,
                                cycle.turn,
                            );
                        }
                    }
                }
                let slot = &mut slots[current_slot];
                if slot.tracking_id.is_some() {
                    if let Some(cycle) = cycle.as_mut() {
                        cycle.invalid = true;
                    }
                }
                slot.tracking_id = Some(ev.value);
                slot.seen_x = false;
                slot.seen_y = false;
                slot.track_index = Some(index);
                if active_before == 1 {
                    if let Some(previous) = contact.take() {
                        if let Some((pan, turn)) = previous.pan_event(now, PanPhase::Cancel) {
                            report(NativeContact::Pan(pan), previous.generation, turn);
                        }
                        if previous.hold_started {
                            report(
                                NativeContact::Cancel,
                                previous.generation,
                                cycle.as_ref().unwrap().turn,
                            );
                        }
                    }
                }
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                let now = Instant::now();
                let point = {
                    let slot = &slots[current_slot];
                    (slot.seen_x && slot.seen_y).then(|| {
                        (
                            scale(slot.raw_x, &xi, NATIVE_W),
                            scale(slot.raw_y, &yi, NATIVE_H),
                        )
                    })
                };
                let slot = &mut slots[current_slot];
                if slot.tracking_id.take().is_some() {
                    if let (Some(index), Some(cycle)) = (slot.track_index.take(), cycle.as_mut()) {
                        if let Some(point) = point {
                            update_track(&mut cycle.tracks[index], point, now);
                        }
                        cycle.tracks[index].ended = Some(now);
                    }
                }
            }
            (EV_ABS, ABS_MT_POSITION_X) => {
                slots[current_slot].raw_x = ev.value;
                slots[current_slot].seen_x = true;
            }
            (EV_ABS, ABS_MT_POSITION_Y) => {
                slots[current_slot].raw_y = ev.value;
                slots[current_slot].seen_y = true;
            }
            (EV_SYN, SYN_REPORT) => {
                let now = Instant::now();
                for slot in slots.iter().filter(|slot| slot.tracking_id.is_some()) {
                    if !slot.seen_x || !slot.seen_y {
                        continue;
                    }
                    let point = (
                        scale(slot.raw_x, &xi, NATIVE_W),
                        scale(slot.raw_y, &yi, NATIVE_H),
                    );
                    if let (Some(index), Some(cycle)) = (slot.track_index, cycle.as_mut()) {
                        update_track(&mut cycle.tracks[index], point, now);
                    }
                }
                let active = slots
                    .iter()
                    .filter(|slot| slot.tracking_id.is_some())
                    .count();
                if let Some(cycle) = cycle.as_mut() {
                    if active <= 2
                        && cycle
                            .hold_deadline()
                            .is_some_and(|deadline| deadline <= now)
                        && let Some(hold) = cycle.start_hold(now)
                    {
                        report(
                            NativeContact::MultiTouchHold(hold),
                            cycle.generation,
                            cycle.turn,
                        );
                    }
                    if active == 2
                        && let Some(hold) = cycle.hold_pan(now)
                    {
                        report(
                            NativeContact::MultiTouchHold(hold),
                            cycle.generation,
                            cycle.turn,
                        );
                    }
                    if active < 2
                        && let Some(hold) = cycle.finish_hold(now, MultiTouchHoldPhase::Release)
                    {
                        report(
                            NativeContact::MultiTouchHold(hold),
                            cycle.generation,
                            cycle.turn,
                        );
                    }
                }
                if let Some(touch) = contact.as_mut() {
                    if active == 1 {
                        let slot = slots.iter().find(|slot| slot.tracking_id.is_some());
                        let Some(slot) = slot.filter(|slot| slot.seen_x && slot.seen_y) else {
                            continue;
                        };
                        let point = (
                            scale(slot.raw_x, &xi, NATIVE_W),
                            scale(slot.raw_y, &yi, NATIVE_H),
                        );
                        touch.sample(
                            point,
                            now,
                            &mut first_turn,
                            &mut |touch, generation, turn| {
                                report(NativeContact::Gesture(touch), generation, turn);
                            },
                        );
                        if let Some((pan, turn)) = touch.sample_pan(now) {
                            report(NativeContact::Pan(pan), touch.generation, turn);
                        }
                    }
                }
                if active == 0 {
                    if let Some(finished) = cycle.take() {
                        if finished.saw_two_contacts
                            && finished.hold_started.is_none()
                            && !finished.hold_finished
                        {
                            if !finished.invalid {
                                if let Some(gesture) = classify_multitouch(&finished.tracks) {
                                    report(
                                        NativeContact::MultiTouch(gesture),
                                        finished.generation,
                                        finished.turn,
                                    );
                                } else if let Some(touch) =
                                    incomplete_multitouch_fallback(&finished.tracks)
                                {
                                    report(
                                        NativeContact::Gesture(touch),
                                        finished.generation,
                                        finished.turn,
                                    );
                                }
                            }
                        } else if let Some(touch) = contact.take() {
                            let ended = finished
                                .tracks
                                .first()
                                .and_then(|track| track.ended)
                                .unwrap_or(now);
                            if let Some((pan, turn)) = touch.pan_event(ended, PanPhase::Release) {
                                report(NativeContact::Pan(pan), touch.generation, turn);
                            } else {
                                touch.finish(ended, &mut |touch, generation, turn| {
                                    report(NativeContact::Gesture(touch), generation, turn);
                                });
                            }
                        }
                        for slot in &mut slots {
                            slot.track_index = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Page buttons: presses only. Upside down, forward and back trade places.
pub fn button_loop(path: String, mut report: impl FnMut(Input)) {
    read_buttons(path, |code| {
        if let Some(input) = page_button(code, TURN.load(Ordering::Relaxed)) {
            report(input);
        }
    });
}

fn read_buttons(path: String, mut report: impl FnMut(u16)) {
    read_buttons_with_clock(path, false, |code, _| report(code));
}

fn read_buttons_with_clock(path: String, timed: bool, mut report: impl FnMut(u16, Option<u64>)) {
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => return log(&format!("cannot open {path}: {e}")),
    };
    log(&format!("buttons {path}"));
    let monotonic = timed && use_monotonic_events(&file);
    if timed && !monotonic {
        log("page key timestamps are unavailable; Launcher overlay key filtering is disabled");
    }
    loop {
        let Some(ev) = read_event(&mut file) else {
            return log("button read failed");
        };
        if ev.kind != EV_KEY || ev.value != 1 {
            continue;
        }
        if matches!(ev.code, KEY_PAGEUP | KEY_PAGEDOWN) {
            let time = monotonic
                .then(|| monotonic_micros(ev.tv_sec.into(), ev.tv_usec.into()))
                .flatten();
            if monotonic && time.is_none() {
                continue;
            }
            report(ev.code, time);
        }
    }
}

fn use_monotonic_events(file: &File) -> bool {
    // _IOW('E', 0xa0, int) selects the clock for only this evdev descriptor.
    const EVIOCSCLOCKID: u32 = 0x4004_45a0;
    let clock = libc::CLOCK_MONOTONIC;
    // SAFETY: the kernel reads one initialized c_int from a live pointer.
    unsafe { libc::ioctl(file.as_raw_fd(), EVIOCSCLOCKID as _, &clock) == 0 }
}

fn monotonic_micros(seconds: i64, micros: i64) -> Option<u64> {
    if !(0..1_000_000).contains(&micros) {
        return None;
    }
    u64::try_from(seconds)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(micros as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_monotonic_microseconds_include_only_valid_timevals() {
        assert_eq!(monotonic_micros(24, 123), Some(24_000_123));
        assert_eq!(monotonic_micros(-1, 123), None);
        assert_eq!(monotonic_micros(3, -1), None);
        assert_eq!(monotonic_micros(3, 1_000_000), None);
        assert_eq!(monotonic_micros(i64::MAX, 1), None);
    }

    #[test]
    fn upside_down_turns_touches() {
        assert_eq!(turn_point(0, 10.0, 20.0), (10.0, 20.0));
        assert_eq!(turn_point(2, 0.0, 0.0), (1263.0, 1679.0));
    }

    #[test]
    fn page_buttons_follow_the_screen_turn() {
        assert_eq!(page_button(KEY_PAGEUP, 0), Some(Input::PageBack));
        assert_eq!(page_button(KEY_PAGEUP, 2), Some(Input::PageForward));
        assert_eq!(page_button(KEY_PAGEDOWN, 0), Some(Input::PageForward));
        assert_eq!(page_button(KEY_PAGEDOWN, 2), Some(Input::PageBack));
        assert_eq!(page_button(1, 0), None);
    }

    #[test]
    fn gestures_by_distance_and_time() {
        let short = Duration::from_millis(100);
        assert_eq!(
            gesture((10.0, 10.0), (20.0, 15.0), short),
            Input::Tap(10.0, 10.0)
        );
        assert_eq!(
            gesture((10.0, 10.0), (20.0, 15.0), Duration::from_secs(1)),
            Input::LongTap(10.0, 10.0)
        );
        assert_eq!(
            gesture((500.0, 10.0), (100.0, 30.0), short),
            Input::Swipe {
                dx: -400.0,
                dy: 20.0,
                start_y: 10.0
            }
        );
    }

    #[test]
    fn legacy_touch_latches_its_turn_at_the_first_sample_and_keeps_horizontal_origin() {
        let pressed = Instant::now();
        let mut touch = Contact::new(pressed, ());
        let mut events = Vec::new();
        let mut report = |native: NativeTouch, (), turn| {
            events.push(native.reduce(|(x, y)| turn_point(turn, x, y)));
        };
        touch.sample((10.0, 20.0), pressed, || 2, &mut report);
        touch.sample(
            (10.0, 220.0),
            pressed + Duration::from_millis(200),
            || 0,
            &mut report,
        );
        touch.finish(pressed + Duration::from_millis(300), &mut report);
        let (start_x, start_y) = turn_point(2, 10.0, 20.0);
        assert_eq!(
            events,
            [(
                Input::Swipe {
                    dx: 0.0,
                    dy: -200.0,
                    start_y
                },
                (start_x, start_y)
            )]
        );
    }

    #[test]
    fn held_selection_starts_at_the_long_press_threshold() {
        assert!(!is_hold_threshold_reached(Duration::from_millis(799)));
        assert!(is_hold_threshold_reached(Duration::from_millis(800)));
        assert_eq!(held_milliseconds(Duration::from_millis(1_234)), 1_234);
        assert_eq!(HOLD_PAN_INTERVAL, Duration::from_millis(200));
        assert_eq!(HOLD_PAN_MIN_DISTANCE, 6.0);
    }

    #[test]
    fn two_finger_hold_emits_live_start_pan_and_release_once() {
        let began = Instant::now();
        let second = began + Duration::from_millis(100);
        let mut cycle = TouchCycle {
            generation: 7,
            turn: 0,
            tracks: vec![
                ContactTrack {
                    start: Some((100.0, 100.0)),
                    last: Some((100.0, 100.0)),
                    pan_started: None,
                    started: began,
                    ended: None,
                },
                ContactTrack {
                    start: Some((250.0, 100.0)),
                    last: Some((250.0, 100.0)),
                    pan_started: None,
                    started: second,
                    ended: None,
                },
            ],
            saw_two_contacts: true,
            invalid: false,
            hold_started: None,
            hold_pan_at: None,
            hold_finished: false,
        };

        let started_at = second + long_press_interval();
        let start = cycle.start_hold(started_at).unwrap();
        assert_eq!(start.phase, MultiTouchHoldPhase::Start);
        assert_eq!(start.start, (175.0, 100.0));
        assert_eq!(start.end, (175.0, 100.0));
        assert_eq!(start.elapsed, long_press_interval());

        cycle.tracks[0].last = Some((180.0, 100.0));
        cycle.tracks[1].last = Some((330.0, 100.0));
        let pan = cycle.hold_pan(started_at + HOLD_PAN_INTERVAL).unwrap();
        assert_eq!(pan.phase, MultiTouchHoldPhase::Pan);
        assert_eq!(pan.start, (175.0, 100.0));
        assert_eq!(pan.end, (255.0, 100.0));

        let release = cycle
            .finish_hold(
                started_at + Duration::from_millis(250),
                MultiTouchHoldPhase::Release,
            )
            .unwrap();
        assert_eq!(release.phase, MultiTouchHoldPhase::Release);
        assert!(
            cycle
                .finish_hold(
                    started_at + Duration::from_millis(300),
                    MultiTouchHoldPhase::Release
                )
                .is_none()
        );
    }

    #[test]
    fn two_finger_hold_does_not_start_after_a_contact_lifts_before_the_threshold() {
        let began = Instant::now();
        let deadline = began + long_press_interval();
        let mut cycle = TouchCycle {
            generation: (),
            turn: 0,
            tracks: vec![
                ContactTrack {
                    start: Some((100.0, 100.0)),
                    last: Some((100.0, 100.0)),
                    pan_started: None,
                    started: began,
                    ended: Some(began + Duration::from_millis(300)),
                },
                ContactTrack {
                    start: Some((250.0, 100.0)),
                    last: Some((250.0, 100.0)),
                    pan_started: None,
                    started: began,
                    ended: None,
                },
            ],
            saw_two_contacts: true,
            invalid: false,
            hold_started: None,
            hold_pan_at: None,
            hold_finished: false,
        };
        assert!(cycle.start_hold(deadline).is_none());
    }

    #[test]
    fn extra_contact_cancels_a_live_two_finger_hold() {
        let began = Instant::now();
        let mut cycle = TouchCycle {
            generation: 1,
            turn: 0,
            tracks: vec![
                ContactTrack {
                    start: Some((100.0, 100.0)),
                    last: Some((100.0, 100.0)),
                    pan_started: None,
                    started: began,
                    ended: None,
                },
                ContactTrack {
                    start: Some((250.0, 100.0)),
                    last: Some((250.0, 100.0)),
                    pan_started: None,
                    started: began,
                    ended: None,
                },
            ],
            saw_two_contacts: true,
            invalid: false,
            hold_started: None,
            hold_pan_at: None,
            hold_finished: false,
        };
        cycle.start_hold(began + long_press_interval()).unwrap();
        cycle.tracks.push(ContactTrack {
            start: Some((450.0, 100.0)),
            last: Some((450.0, 100.0)),
            pan_started: None,
            started: began + Duration::from_millis(600),
            ended: None,
        });
        let cancel = cycle
            .finish_hold(
                began + Duration::from_millis(700),
                MultiTouchHoldPhase::Cancel,
            )
            .unwrap();
        assert_eq!(cancel.phase, MultiTouchHoldPhase::Cancel);
        assert_eq!(cancel.start, (175.0, 100.0));
    }

    fn track(
        start: (f32, f32),
        end: (f32, f32),
        began: Instant,
        ended_ms: u64,
        pan_ms: Option<u64>,
    ) -> ContactTrack {
        ContactTrack {
            start: Some(start),
            last: Some(end),
            pan_started: pan_ms.map(|ms| began + Duration::from_millis(ms)),
            started: began,
            ended: Some(began + Duration::from_millis(ended_ms)),
        }
    }

    #[test]
    fn multi_touch_recognizes_two_finger_tap_and_first_lift_fallback() {
        let began = Instant::now();
        let tracks = [
            track((100.0, 200.0), (110.0, 205.0), began, 100, None),
            track((300.0, 200.0), (290.0, 205.0), began, 130, None),
        ];
        assert_eq!(
            classify_multitouch(&tracks),
            Some(MultiTouch::TwoFingerTap {
                x: 200.0,
                y: 205.0,
                held_ms: 130,
                fallback_x: 110.0,
                fallback_y: 205.0,
            })
        );
    }

    #[test]
    fn multi_touch_classifies_synchronized_swipes_and_axis_preserving_pinches() {
        let began = Instant::now();
        let swipe = [
            track((100.0, 100.0), (220.0, 100.0), began, 300, Some(100)),
            track((250.0, 100.0), (370.0, 100.0), began, 300, Some(110)),
        ];
        assert_eq!(
            classify_multitouch_with_interval(&swipe, Duration::from_millis(900)),
            Some(MultiTouch::TwoFingerSwipe {
                dx: 120.0,
                dy: 0.0,
                start_x: 175.0,
                start_y: 100.0,
            })
        );

        let pinch = [
            track((100.0, 200.0), (180.0, 200.0), began, 300, Some(80)),
            track((300.0, 200.0), (220.0, 200.0), began, 300, Some(90)),
        ];
        assert_eq!(
            classify_multitouch(&pinch),
            Some(MultiTouch::DirectionalPinch {
                direction: MultiTouchDirection::Horizontal,
                distance: 80.0,
            })
        );
    }

    #[test]
    fn multi_touch_swipe_respects_the_saved_interval_and_viewport_turn() {
        let began = Instant::now();
        let tracks = [
            track((100.0, 100.0), (200.0, 100.0), began, 1_000, Some(100)),
            track((250.0, 100.0), (350.0, 100.0), began, 1_000, Some(110)),
        ];
        assert!(classify_multitouch_with_interval(&tracks, Duration::from_millis(900)).is_none());
        assert_eq!(
            project_multitouch(
                MultiTouch::TwoFingerSwipe {
                    dx: 80.0,
                    dy: 0.0,
                    start_x: 100.0,
                    start_y: 200.0,
                },
                |(x, y)| (1_679.0 - y, x),
            ),
            MultiTouch::TwoFingerSwipe {
                dx: 0.0,
                dy: 80.0,
                start_x: 1_479.0,
                start_y: 100.0,
            }
        );
    }
}
#[test]
fn live_pan_starts_on_movement_keeps_an_eink_pace_and_releases_after_the_hold_deadline() {
    let beginning = Instant::now();
    let at = |milliseconds| beginning + Duration::from_millis(milliseconds);
    let mut contact = Contact::new(beginning, ());
    contact.stream_pan = true;
    let mut reports = Vec::new();
    let mut report = |touch: NativeTouch, (), _| reports.push(touch.phase);
    contact.sample((500.0, 600.0), at(0), || 0, &mut report);
    contact.sample((500.0, 580.0), at(20), || 0, &mut report);
    assert!(contact.sample_pan(at(20)).is_none());
    contact.sample((500.0, 550.0), at(40), || 0, &mut report);
    let (first, _) = contact.sample_pan(at(40)).unwrap();
    assert_eq!(first.start, (500.0, 600.0));
    assert_eq!(first.end, (500.0, 550.0));
    assert_eq!(first.elapsed, Duration::ZERO);
    assert_eq!(first.phase, PanPhase::Move);
    assert_eq!(contact.timeout(at(100)), None);
    contact.sample((500.0, 480.0), at(200), || 0, &mut report);
    assert!(contact.sample_pan(at(200)).is_none());
    contact.sample((500.0, 460.0), at(245), || 0, &mut report);
    assert_eq!(contact.sample_pan(at(245)).unwrap().0.end.1, 460.0);
    contact.idle(at(900), &mut report);
    let (release, _) = contact.pan_event(at(950), PanPhase::Release).unwrap();
    assert_eq!(release.elapsed, Duration::from_millis(910));
    assert_eq!(release.phase, PanPhase::Release);
    assert!(reports.is_empty());
}

#[test]
fn a_stationary_hold_keeps_selection_events_even_with_live_pan_enabled() {
    let beginning = Instant::now();
    let at = |milliseconds| beginning + Duration::from_millis(milliseconds);
    let mut contact = Contact::new(beginning, ());
    contact.stream_pan = true;
    let mut reports = Vec::new();
    let mut report = |touch: NativeTouch, (), _| reports.push(touch.phase);
    contact.sample((500.0, 600.0), at(0), || 0, &mut report);
    contact.idle(at(800), &mut report);
    contact.sample((600.0, 600.0), at(1010), || 0, &mut report);
    assert!(contact.sample_pan(at(1010)).is_none());
    assert!(contact.pan_event(at(1120), PanPhase::Release).is_none());
    contact.finish(at(1120), &mut report);
    assert_eq!(
        reports,
        [
            TouchPhase::HoldStart,
            TouchPhase::HoldPan,
            TouchPhase::HoldRelease { held_ms: 1120 }
        ]
    );
}
