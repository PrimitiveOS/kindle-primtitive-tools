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

pub use kl_core::{Input, MultiTouch};
use pan::{PanPhase, TouchPan};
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
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_SLOT: u16 = 0x2f;
/// Contacts the reader keeps apart (multi-touch protocol B slots); more are ignored.
const SLOTS: usize = 10;
/// How far (native pixels) two fingers must move together or apart to count as a pinch or a spread.
const PINCH_DISTANCE: f32 = 80.0;
const KEY_PAGEUP: u16 = profile::ACTIVE.page_back_key;
const KEY_PAGEDOWN: u16 = profile::ACTIVE.page_forward_key;
const HOLD_START: Duration = Duration::from_millis(800);
const HOLD_PAN_INTERVAL: Duration = Duration::from_millis(200);
const HOLD_PAN_MIN_DISTANCE: f32 = 6.0;
const PAN_START_DISTANCE: f32 = 40.0;

/// Turn a point from the panel's native (upright) frame into the screen's frame.
pub fn turn_point(turn: u32, x: f32, y: f32) -> (f32, f32) {
    if turn == 2 {
        (NATIVE_W as f32 - 1.0 - x, NATIVE_H as f32 - 1.0 - y)
    } else {
        (x, y)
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
    duration >= HOLD_START
}

/// The gesture for a finished touch: from its start and end points and how long it was held.
pub fn gesture(start: (f32, f32), end: (f32, f32), held: Duration) -> Input {
    let (dx, dy) = (end.0 - start.0, end.1 - start.1);
    let still = dx.abs() < PAN_START_DISTANCE && dy.abs() < PAN_START_DISTANCE;
    if still && held < Duration::from_millis(800) {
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
pub fn touch_loop_with_origin(path: String, report: impl FnMut(Input, f32)) {
    touch_loop_with_multi(path, report, |_| {});
}

/// Like [`touch_loop_with_origin`], and also report two-finger gestures (a pinch or a spread).
/// A contact that became a two-finger gesture reports nothing as a one-finger gesture.
pub fn touch_loop_with_multi(
    path: String,
    mut report: impl FnMut(Input, f32),
    mut multi: impl FnMut(MultiTouch),
) {
    read_touch_stream(
        path,
        || (),
        || TURN.load(Ordering::Relaxed),
        false,
        |event, (), turn| match event {
            NativeContact::Gesture(touch) => {
                let (input, origin) = touch.reduce(|(x, y)| turn_point(turn, x, y));
                report(input, origin.0);
            }
            NativeContact::Multi(gesture) => multi(gesture),
            NativeContact::Pan(_) => {}
        },
    );
}

#[derive(Clone, Copy, Default)]
struct Finger {
    down: bool,
    raw: (i32, i32),
}

/// What one evdev event means for the one-finger reader.
#[derive(Debug, PartialEq)]
enum FingerEvent {
    /// The first finger touched.
    Press,
    /// The only finger lifted.
    Release,
    /// A report frame for the one finger, at this raw point.
    Sample((i32, i32)),
    /// The last of two or more fingers lifted: the gesture, if it was one.
    Multi(Option<MultiTouch>),
    Nothing,
}

/// Keeps the contacts of a multi-touch panel apart (protocol B slots). One finger is passed on as
/// before; a second finger turns the contact into a two-finger gesture, classified when the last
/// finger lifts. A panel without slots reports everything in slot 0, as one finger.
#[derive(Default)]
struct Fingers {
    slot: usize,
    fingers: [Finger; SLOTS],
    primary: Option<usize>,
    /// Two fingers down: the distance between them when both were first seen, and the latest.
    two: Option<(Option<f32>, f32)>,
}

impl Fingers {
    fn two_down(&self) -> bool {
        self.two.is_some()
    }

    fn event(
        &mut self,
        kind: u16,
        code: u16,
        value: i32,
        to_px: impl Fn((i32, i32)) -> (f32, f32),
    ) -> FingerEvent {
        match (kind, code) {
            (EV_ABS, ABS_MT_SLOT) => {
                self.slot = usize::try_from(value).unwrap_or(0).min(SLOTS - 1);
                FingerEvent::Nothing
            }
            (EV_ABS, ABS_MT_TRACKING_ID) if value >= 0 => {
                self.fingers[self.slot].down = true;
                if self.two.is_some() {
                    return FingerEvent::Nothing;
                }
                match self.primary {
                    Some(primary) if primary != self.slot => {
                        self.two = Some((None, 0.0));
                        FingerEvent::Nothing
                    }
                    _ => {
                        self.primary = Some(self.slot);
                        FingerEvent::Press
                    }
                }
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                self.fingers[self.slot].down = false;
                if let Some((start, last)) = self.two {
                    if self.fingers.iter().any(|f| f.down) {
                        return FingerEvent::Nothing;
                    }
                    self.two = None;
                    self.primary = None;
                    let gesture = start.and_then(|start| {
                        let change = last - start;
                        if change >= PINCH_DISTANCE {
                            Some(MultiTouch::Spread)
                        } else if change <= -PINCH_DISTANCE {
                            Some(MultiTouch::Pinch)
                        } else {
                            None
                        }
                    });
                    return FingerEvent::Multi(gesture);
                }
                if self.primary == Some(self.slot) {
                    self.primary = None;
                    FingerEvent::Release
                } else {
                    FingerEvent::Nothing
                }
            }
            (EV_ABS, ABS_MT_POSITION_X) => {
                self.fingers[self.slot].raw.0 = value;
                FingerEvent::Nothing
            }
            (EV_ABS, ABS_MT_POSITION_Y) => {
                self.fingers[self.slot].raw.1 = value;
                FingerEvent::Nothing
            }
            (EV_SYN, SYN_REPORT) => {
                if let Some((start, last)) = self.two.as_mut() {
                    let mut down = self.fingers.iter().filter(|f| f.down);
                    if let (Some(a), Some(b)) = (down.next(), down.next()) {
                        let (a, b) = (to_px(a.raw), to_px(b.raw));
                        let distance = (a.0 - b.0).hypot(a.1 - b.1);
                        start.get_or_insert(distance);
                        *last = distance;
                    }
                    return FingerEvent::Nothing;
                }
                match self.primary {
                    Some(primary) => FingerEvent::Sample(self.fingers[primary].raw),
                    None => FingerEvent::Nothing,
                }
            }
            _ => FingerEvent::Nothing,
        }
    }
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
    Multi(MultiTouch),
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
            .then(|| HOLD_START.saturating_sub(now.duration_since(self.pressed_at)))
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
            if now.duration_since(self.pressed_at) >= HOLD_START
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
    log(&format!(
        "touch {path}: x {}..{} y {}..{}",
        xi.minimum, xi.maximum, yi.minimum, yi.maximum
    ));
    TOUCH_FD.store(file.as_raw_fd(), Ordering::Relaxed);
    let mut fingers = Fingers::default();
    let mut contact: Option<Contact<Generation>> = None;
    let to_px = |(x, y): (i32, i32)| (scale(x, &xi, NATIVE_W), scale(y, &yi, NATIVE_H));
    loop {
        let timeout = contact
            .as_ref()
            .filter(|_| !fingers.two_down())
            .and_then(|touch| touch.timeout(Instant::now()));
        let ready = match wait_for_event(&file, timeout) {
            Ok(ready) => ready,
            Err(error) => return log(&format!("touch poll failed: {error}")),
        };
        if !ready {
            if let Some(touch) = contact.as_mut() {
                touch.idle(Instant::now(), &mut |touch, generation, turn| {
                    report(NativeContact::Gesture(touch), generation, turn);
                });
            }
            continue;
        }
        let Some(ev) = read_event(&mut file) else {
            return log("touch read failed");
        };
        match fingers.event(ev.kind, ev.code, ev.value, to_px) {
            FingerEvent::Press => {
                let now = Instant::now();
                if let Some((pan, generation, turn)) = contact.as_ref().and_then(|previous| {
                    let (pan, turn) = previous.pan_event(now, PanPhase::Cancel)?;
                    Some((pan, previous.generation, turn))
                }) {
                    report(NativeContact::Pan(pan), generation, turn);
                }
                let mut touch = Contact::new(now, on_press());
                touch.stream_pan = stream_pan;
                contact = Some(touch);
            }
            FingerEvent::Release => {
                if let Some(touch) = contact.take() {
                    let now = Instant::now();
                    if let Some((pan, turn)) = touch.pan_event(now, PanPhase::Release) {
                        report(NativeContact::Pan(pan), touch.generation, turn);
                    } else {
                        touch.finish(now, &mut |touch, generation, turn| {
                            report(NativeContact::Gesture(touch), generation, turn);
                        });
                    }
                }
            }
            FingerEvent::Multi(gesture) => {
                // The first finger's contact ends without a one-finger gesture.
                if let Some(touch) = contact.take() {
                    let now = Instant::now();
                    let turn = touch.first.map_or(0, |(_, turn)| turn);
                    if let Some((pan, turn)) = touch.pan_event(now, PanPhase::Cancel) {
                        report(NativeContact::Pan(pan), touch.generation, turn);
                    }
                    if let Some(gesture) = gesture {
                        report(NativeContact::Multi(gesture), touch.generation, turn);
                    }
                }
            }
            FingerEvent::Sample(raw) => {
                if let Some(touch) = contact.as_mut() {
                    let point = to_px(raw);
                    let now = Instant::now();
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
            FingerEvent::Nothing => {}
        }
    }
}

/// Page buttons: presses only. Upside down, forward and back trade places.
/// Like `button_loop`, and also reports every press (`down` true) and release (`down` false) of each key, so a launcher
/// can time a hold of two keys. Autorepeat (value 2) is not reported.
pub fn button_loop_keys(path: String, mut report: impl FnMut(Input), mut key: impl FnMut(u16, bool)) {
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => return log(&format!("cannot open {path}: {e}")),
    };
    log(&format!("buttons {path}"));
    loop {
        let Some(ev) = read_event(&mut file) else {
            return log("button read failed");
        };
        if ev.kind != EV_KEY || ev.value == 2 {
            continue;
        }
        key(ev.code, ev.value == 1);
        if ev.value == 1 {
            if let Some(input) = page_button(ev.code, TURN.load(Ordering::Relaxed)) {
                report(input);
            }
        }
    }
}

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

    /// Feed evdev events (`kind`, `code`, `value`) to a slot tracker; raw values are pixels here.
    fn feed(fingers: &mut Fingers, events: &[(u16, u16, i32)]) -> Vec<FingerEvent> {
        events
            .iter()
            .map(|&(kind, code, value)| {
                fingers.event(kind, code, value, |(x, y)| (x as f32, y as f32))
            })
            .filter(|e| *e != FingerEvent::Nothing)
            .collect()
    }

    fn down(slot: i32, id: i32, x: i32, y: i32) -> [(u16, u16, i32); 5] {
        [
            (EV_ABS, ABS_MT_SLOT, slot),
            (EV_ABS, ABS_MT_TRACKING_ID, id),
            (EV_ABS, ABS_MT_POSITION_X, x),
            (EV_ABS, ABS_MT_POSITION_Y, y),
            (EV_SYN, SYN_REPORT, 0),
        ]
    }

    fn moved(slot: i32, x: i32, y: i32) -> [(u16, u16, i32); 4] {
        [
            (EV_ABS, ABS_MT_SLOT, slot),
            (EV_ABS, ABS_MT_POSITION_X, x),
            (EV_ABS, ABS_MT_POSITION_Y, y),
            (EV_SYN, SYN_REPORT, 0),
        ]
    }

    fn up(slot: i32) -> [(u16, u16, i32); 3] {
        [
            (EV_ABS, ABS_MT_SLOT, slot),
            (EV_ABS, ABS_MT_TRACKING_ID, -1),
            (EV_SYN, SYN_REPORT, 0),
        ]
    }

    #[test]
    fn one_finger_is_passed_on_as_before_with_or_without_slots() {
        let mut fingers = Fingers::default();
        let mut events = feed(&mut fingers, &down(0, 7, 100, 200));
        events.extend(feed(&mut fingers, &moved(0, 110, 200)));
        events.extend(feed(&mut fingers, &up(0)));
        assert_eq!(
            events,
            [
                FingerEvent::Press,
                FingerEvent::Sample((100, 200)),
                FingerEvent::Sample((110, 200)),
                FingerEvent::Release
            ]
        );
        // a panel without slots
        let mut fingers = Fingers::default();
        let plain = [
            (EV_ABS, ABS_MT_TRACKING_ID, 3),
            (EV_ABS, ABS_MT_POSITION_X, 5),
            (EV_ABS, ABS_MT_POSITION_Y, 6),
            (EV_SYN, SYN_REPORT, 0),
            (EV_ABS, ABS_MT_TRACKING_ID, -1),
            (EV_SYN, SYN_REPORT, 0),
        ];
        assert_eq!(
            feed(&mut fingers, &plain),
            [
                FingerEvent::Press,
                FingerEvent::Sample((5, 6)),
                FingerEvent::Release
            ]
        );
    }

    #[test]
    fn two_fingers_apart_spread_and_together_pinch() {
        for (end, gesture) in [
            ((100, 900), Some(MultiTouch::Spread)),
            ((500, 640), Some(MultiTouch::Pinch)),
            ((400, 700), None),
        ] {
            let mut fingers = Fingers::default();
            let mut events = feed(&mut fingers, &down(0, 1, 400, 600));
            events.extend(feed(&mut fingers, &down(1, 2, 600, 800)));
            events.extend(feed(&mut fingers, &moved(0, end.0, end.1)));
            events.extend(feed(&mut fingers, &up(1)));
            events.extend(feed(&mut fingers, &up(0)));
            assert_eq!(
                events,
                [
                    FingerEvent::Press,
                    FingerEvent::Sample((400, 600)),
                    FingerEvent::Multi(gesture)
                ],
                "{end:?}"
            );
            // the next touch is one finger again
            assert_eq!(
                feed(&mut fingers, &down(1, 3, 10, 10))[0],
                FingerEvent::Press
            );
        }
    }

    #[test]
    fn the_first_finger_lifting_first_still_ends_as_one_gesture() {
        let mut fingers = Fingers::default();
        feed(&mut fingers, &down(0, 1, 500, 800));
        feed(&mut fingers, &down(1, 2, 560, 860));
        feed(&mut fingers, &moved(1, 900, 1200));
        assert!(
            feed(&mut fingers, &up(0)).is_empty(),
            "one finger is still down"
        );
        assert!(fingers.two_down());
        assert_eq!(
            feed(&mut fingers, &up(1)),
            [FingerEvent::Multi(Some(MultiTouch::Spread))]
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
