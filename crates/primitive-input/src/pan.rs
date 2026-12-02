//! Opt-in contact movement, before the release gesture, in screen coordinates.
use std::time::Duration;

use crate::{Input, MultiTouch, project_multitouch, turn_point};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanPhase {
    Move,
    Release,
    Cancel,
}

/// One stage in KOReader's two-contact hold lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiTouchHoldPhase {
    Start,
    Pan,
    Release,
    Cancel,
}

/// A live two-finger hold, expressed as the path of the contacts' midpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MultiTouchHold {
    pub start: (f32, f32),
    pub end: (f32, f32),
    /// Time since the second contact went down.
    pub elapsed: Duration,
    pub phase: MultiTouchHoldPhase,
}

impl MultiTouchHold {
    pub(crate) fn project(self, project: impl Fn((f32, f32)) -> (f32, f32)) -> Self {
        Self {
            start: project(self.start),
            end: project(self.end),
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchPan {
    pub start: (f32, f32),
    pub end: (f32, f32),
    /// Time since the first detected movement in this contact.
    pub elapsed: Duration,
    pub phase: PanPhase,
}

impl TouchPan {
    pub fn swipe(self) -> Input {
        Input::Swipe {
            dx: self.end.0 - self.start.0,
            dy: self.end.1 - self.start.1,
            start_y: self.start.1,
        }
    }

    pub(crate) fn project(self, project: impl Fn((f32, f32)) -> (f32, f32)) -> Self {
        Self {
            start: project(self.start),
            end: project(self.end),
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContactEvent {
    Gesture(Input, f32),
    Pan(TouchPan),
    MultiTouch(MultiTouch),
    MultiTouchHold(MultiTouchHold),
    Cancel,
}

pub fn legacy_contact_loop(
    path: String,
    generation: &crate::viewport::ViewportGeneration,
    stream_pan: bool,
    mut report: impl FnMut(u64, ContactEvent),
) {
    use crate::{NativeContact, TURN, read_touch_stream};
    use std::sync::atomic::Ordering;

    read_touch_stream(
        path,
        || generation.current(),
        || TURN.load(Ordering::Relaxed),
        stream_pan,
        |event, generation, turn| {
            let project = |(x, y)| turn_point(turn, x, y);
            let event = match event {
                NativeContact::Gesture(touch) => {
                    let (input, origin) = touch.reduce(project);
                    ContactEvent::Gesture(input, origin.0)
                }
                NativeContact::Pan(pan) => ContactEvent::Pan(pan.project(project)),
                NativeContact::MultiTouch(gesture) => {
                    ContactEvent::MultiTouch(project_multitouch(gesture, project))
                }
                NativeContact::MultiTouchHold(hold) => {
                    ContactEvent::MultiTouchHold(hold.project(project))
                }
                NativeContact::Cancel => ContactEvent::Cancel,
            };
            report(generation, event);
        },
    );
}
