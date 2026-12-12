use super::{active_mouse_, macos_pinch, QUEUE};
use base::message_proto::{
    ControlKey, MacDesktopAction, MacPinchEvent, MacPinchPhase, MacScrollEvent, MacScrollPhase,
};
use cocoa::{
    base::{id, nil, NO, YES},
    foundation::NSString,
};
use core_graphics::{
    event::{CGEvent, CGEventFlags, CGEventTapLocation, EventField, KeyCode},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use hbb_common::{libc, protobuf::EnumOrUnknown};
use objc::{class, msg_send, rc::autoreleasepool, runtime::Class, sel, sel_impl};
use std::{
    cell::RefCell,
    ffi::CStr,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
};

use MacScrollPhase::*;

const MAX_DELTA: f64 = 4096.0;
const MAX_IN_FLIGHT: usize = 32;
// Named fields in the macOS SDK absent from core-graphics 0.22's EventField.
const SCROLL_PHASE: u32 = 99;
const MOMENTUM_PHASE: u32 = 123;
const SCROLL_UNIT_PIXEL: u32 = 0;

#[derive(Default)]
pub(in crate::server) struct MacInputSession {
    gate: Mutex<DispatchGate>,
    in_flight: AtomicUsize,
}

#[derive(Default)]
struct DispatchGate {
    generation: u64,
    dirty: bool,
    cancel_queued: bool,
}

pub(in crate::server) struct MacInput {
    session: Arc<MacInputSession>,
    generation: u64,
    conn: i32,
    event: MacInputEvent,
}

#[derive(Clone, Copy)]
enum MacInputEvent {
    Scroll(ScrollEvent),
    Pinch(PinchEvent),
    ToggleInput,
    DesktopAction { action: MacDesktopAction, key: u16 },
}

pub(in crate::server) fn macos_pinch_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut buffer = [0u8; 64];
        let mut len = buffer.len();
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        result == 0
            && buffer
                .get(..len)
                .and_then(|bytes| CStr::from_bytes_until_nul(bytes).ok())
                .and_then(|version| version.to_str().ok())
                .is_some_and(supports_pinch_on_version)
    })
}

fn supports_pinch_on_version(version: &str) -> bool {
    let mut parts = version.split('.');
    matches!((parts.next(), parts.next()), (Some("27"), Some("2")))
        && parts
            .next()
            .map_or(true, |patch| patch.parse::<u16>().is_ok())
        && parts.next().is_none()
}

impl MacInputSession {
    pub(in crate::server) fn scroll(
        self: &Arc<Self>,
        conn: i32,
        msg: &MacScrollEvent,
        modifiers: &[EnumOrUnknown<ControlKey>],
    ) -> Option<MacInput> {
        let event = ScrollEvent::from_wire(msg, modifiers)?;
        if event.is_cancel() {
            self.cancel(conn);
            return None;
        }
        self.queue(conn, MacInputEvent::Scroll(event))
    }

    pub(in crate::server) fn desktop_action(
        self: &Arc<Self>,
        conn: i32,
        action: EnumOrUnknown<MacDesktopAction>,
    ) -> Option<MacInput> {
        let action = action.enum_value().ok()?;
        if action == MacDesktopAction::MacDesktopToggleInput {
            return self.queue(conn, MacInputEvent::ToggleInput);
        }
        let key = desktop_action_key(action)?;
        self.queue(conn, MacInputEvent::DesktopAction { action, key })
    }

    pub(in crate::server) fn pinch(
        self: &Arc<Self>,
        conn: i32,
        msg: &MacPinchEvent,
    ) -> Option<MacInput> {
        let event = PinchEvent::from_wire(msg)?;
        if event.phase == MacPinchPhase::MacPinchCancelled {
            self.cancel(conn);
            return None;
        }
        self.queue(conn, MacInputEvent::Pinch(event))
    }

    fn queue(self: &Arc<Self>, conn: i32, event: MacInputEvent) -> Option<MacInput> {
        if self
            .in_flight
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_IN_FLIGHT).then_some(count + 1)
            })
            .is_err()
        {
            self.cancel(conn);
            return None;
        }
        let mut gate = self.gate.lock().unwrap();
        gate.dirty = true;
        Some(MacInput {
            session: self.clone(),
            generation: gate.generation,
            conn,
            event,
        })
    }

    pub(in crate::server) fn cancel(self: &Arc<Self>, conn: i32) {
        let mut gate = self.gate.lock().unwrap();
        if !gate.dirty {
            return;
        }
        gate.dirty = false;
        gate.generation = gate.generation.wrapping_add(1);
        if gate.cancel_queued {
            return;
        }
        gate.cancel_queued = true;
        let session = self.clone();
        QUEUE.exec_async(move || {
            let mut gate = session.gate.lock().unwrap();
            gate.cancel_queued = false;
            POSTED.with(|posted| {
                let mut posted = posted.borrow_mut();
                if posted.as_ref().is_some_and(|scroll| {
                    scroll.conn == conn && scroll.generation != gate.generation
                }) {
                    if let Some(scroll) = posted.take() {
                        scroll.cancel();
                    }
                }
            });
        });
    }
}

impl MacInput {
    pub(in crate::server) fn post(self) {
        QUEUE.exec_async(move || {
            let gate = self.session.gate.lock().unwrap();
            if gate.generation != self.generation
                || super::EXITING.load(Ordering::SeqCst)
                || !active_mouse_(self.conn)
            {
                return;
            }
            match self.event {
                MacInputEvent::ToggleInput => {
                    extern "C" {
                        fn macToggleRemoteInputSource();
                    }
                    unsafe { macToggleRemoteInputSource() };
                }
                MacInputEvent::Scroll(event) => self.post_scroll(event),
                MacInputEvent::Pinch(event) => self.post_pinch(event),
                MacInputEvent::DesktopAction { action, key } => {
                    POSTED.with(|posted| {
                        let mut posted = posted.borrow_mut();
                        if posted
                            .as_ref()
                            .is_some_and(|scroll| scroll.conn == self.conn)
                        {
                            if let Some(scroll) = posted.take() {
                                scroll.cancel();
                            }
                        }
                    });
                    post_desktop_action(action, key);
                }
            }
        });
    }

    fn post_scroll(&self, event: ScrollEvent) {
        POSTED.with(|posted| {
            let mut posted = posted.borrow_mut();
            let previous = posted.as_ref().copied();
            let current = previous.and_then(|posted| match posted.gesture {
                Gesture::Scroll(sequence)
                    if self.owns(posted) && !(sequence.momentum && event.starts_finger()) =>
                {
                    Some(sequence)
                }
                _ => None,
            });
            let Some(next) = current.unwrap_or_default().advance(event) else {
                return;
            };
            if current.is_none() {
                if let Some(scroll) = posted.take() {
                    scroll.cancel();
                }
            }
            if event.post() {
                *posted = Some(PostedGesture {
                    conn: self.conn,
                    generation: self.generation,
                    gesture: Gesture::Scroll(next),
                });
            }
        });
    }

    fn owns(&self, gesture: PostedGesture) -> bool {
        gesture.conn == self.conn && gesture.generation == self.generation
    }

    fn post_pinch(&self, event: PinchEvent) {
        use MacPinchPhase::*;
        POSTED.with(|posted| {
            let mut posted = posted.borrow_mut();
            let current = posted
                .as_ref()
                .copied()
                .and_then(|posted| match posted.gesture {
                    Gesture::Pinch(location) if self.owns(posted) => Some(location),
                    _ => None,
                });
            match (event.phase, current) {
                (MacPinchBegan, None) => {
                    let Some((x, y)) = crate::get_cursor_pos() else {
                        return;
                    };
                    let location = CGPoint::new(x.into(), y.into());
                    if let Some(previous) = posted.take() {
                        previous.cancel();
                    }
                    if macos_pinch::post(macos_pinch::Phase::Began, 0.0, location) {
                        *posted = Some(PostedGesture {
                            conn: self.conn,
                            generation: self.generation,
                            gesture: Gesture::Pinch(location),
                        });
                    }
                }
                (MacPinchChanged, Some(location)) => {
                    macos_pinch::post(macos_pinch::Phase::Changed, event.delta, location);
                }
                (MacPinchEnded, Some(location)) => {
                    if macos_pinch::post(macos_pinch::Phase::Ended, 0.0, location) {
                        *posted = None;
                    }
                }
                _ => {}
            }
        });
    }
}

impl Drop for MacInput {
    fn drop(&mut self) {
        self.session.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

fn desktop_action_key(action: MacDesktopAction) -> Option<u16> {
    use MacDesktopAction::*;
    match action {
        MacDesktopNone | MacDesktopToggleInput => None,
        MacDesktopPreviousSpace => Some(KeyCode::LEFT_ARROW),
        MacDesktopNextSpace => Some(KeyCode::RIGHT_ARROW),
        MacDesktopMissionControl => Some(KeyCode::UP_ARROW),
        MacDesktopAppExpose => Some(KeyCode::DOWN_ARROW),
    }
}

fn desktop_action_events(key: u16) -> Option<[CGEvent; 2]> {
    let source = CGEventSource::new(CGEventSourceStateID::Private).ok()?;
    let press = CGEvent::new_keyboard_event(source.clone(), key, true).ok()?;
    let release = CGEvent::new_keyboard_event(source, key, false).ok()?;
    for event in [&press, &release] {
        // macOS symbolic hotkeys include the numeric-pad flag on arrow keys.
        event.set_flags(CGEventFlags::CGEventFlagControl | CGEventFlags::CGEventFlagNumericPad);
    }
    Some([press, release])
}

fn open_mission_control(mode: &str) -> bool {
    const APP: &str = "/System/Applications/Mission Control.app";
    let Some(configuration_class) = Class::get("NSWorkspaceOpenConfiguration") else {
        return false;
    };
    if !Path::new(APP).is_dir() {
        return false;
    }
    autoreleasepool(|| unsafe {
        let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let configuration: id = msg_send![configuration_class, configuration];
        let path: id = msg_send![NSString::alloc(nil).init_str(APP), autorelease];
        let mode: id = msg_send![NSString::alloc(nil).init_str(mode), autorelease];
        let url: id = msg_send![class!(NSURL), fileURLWithPath: path];
        let args: id = msg_send![class!(NSArray), arrayWithObject: mode];
        let () = msg_send![configuration, setActivates: NO];
        let () = msg_send![configuration, setCreatesNewApplicationInstance: YES];
        let () = msg_send![configuration, setArguments: args];
        let () = msg_send![workspace, openApplicationAtURL: url configuration: configuration completionHandler: nil];
    });
    true
}

fn post_desktop_action(action: MacDesktopAction, key: u16) {
    // The built-in app asks Dock to open the requested view in the current
    // login session. Launch it in the background so App Exposé uses the
    // application that is already frontmost.
    let mode = match action {
        MacDesktopAction::MacDesktopMissionControl => Some("0"),
        MacDesktopAction::MacDesktopAppExpose => Some("2"),
        _ => None,
    };
    if mode.is_some_and(open_mission_control) {
        hbb_common::throttled_log!(
            std::time::Duration::from_millis(500),
            debug,
            "macOS remote desktop action requested from the Mission Control app"
        );
        return;
    }
    let submitted = desktop_action_events(key)
        .map(|events| {
            for event in events {
                event.post(CGEventTapLocation::HID);
            }
        })
        .is_some();
    hbb_common::throttled_log!(
        std::time::Duration::from_millis(500),
        debug,
        "macOS remote desktop action submitted to Quartz: {submitted}"
    );
}

thread_local! {
    static POSTED: RefCell<Option<PostedGesture>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
struct PostedGesture {
    conn: i32,
    generation: u64,
    gesture: Gesture,
}

#[derive(Clone, Copy)]
enum Gesture {
    Scroll(ScrollSequence),
    Pinch(CGPoint),
}

impl PostedGesture {
    fn cancel(self) {
        match self.gesture {
            Gesture::Scroll(sequence) => {
                if matches!(sequence.finger, FingerPhase::Possible | FingerPhase::Active) {
                    ScrollEvent::termination(MacScrollCancelled, MacScrollNone).post();
                }
                if sequence.momentum {
                    ScrollEvent::termination(MacScrollNone, MacScrollEnded).post();
                }
            }
            Gesture::Pinch(location) => {
                macos_pinch::post(macos_pinch::Phase::Cancelled, 0.0, location);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PinchEvent {
    delta: f64,
    phase: MacPinchPhase,
}

impl PinchEvent {
    fn from_wire(msg: &MacPinchEvent) -> Option<Self> {
        use MacPinchPhase::*;
        let phase = msg.phase.enum_value().ok()?;
        let valid = match phase {
            MacPinchNone => false,
            MacPinchChanged => msg.delta > -1.0 && msg.delta <= 1.0 && msg.delta != 0.0,
            MacPinchBegan | MacPinchEnded | MacPinchCancelled => msg.delta == 0.0,
        };
        valid.then_some(Self {
            delta: msg.delta,
            phase,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum FingerPhase {
    #[default]
    Idle,
    Possible,
    Active,
    Ended,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ScrollSequence {
    finger: FingerPhase,
    momentum: bool,
}

impl ScrollSequence {
    fn advance(mut self, event: ScrollEvent) -> Option<Self> {
        use FingerPhase::*;
        self.finger = match (event.phase, self.finger) {
            (MacScrollNone, phase) => phase,
            (MacScrollMayBegin, Idle | Possible | Ended) => Possible,
            (MacScrollBegan, Idle | Possible | Ended) => Active,
            (MacScrollChanged, Active) => Active,
            (MacScrollEnded, Active) => Ended,
            (MacScrollEnded, Possible) => Idle,
            (MacScrollCancelled, Possible | Active) => Idle,
            _ => return None,
        };
        self.momentum = match (event.momentum, self.momentum) {
            (MacScrollNone, active) => active,
            (MacScrollBegan, false) if self.finger == Ended => true,
            (MacScrollChanged, true) => true,
            (MacScrollEnded | MacScrollCancelled, true) => {
                self.finger = Idle;
                false
            }
            _ => return None,
        };
        Some(self)
    }
}

#[derive(Clone, Copy)]
struct ScrollEvent {
    x: f64,
    y: f64,
    phase: MacScrollPhase,
    momentum: MacScrollPhase,
    flags: CGEventFlags,
}

impl ScrollEvent {
    fn from_wire(msg: &MacScrollEvent, modifiers: &[EnumOrUnknown<ControlKey>]) -> Option<Self> {
        if [msg.delta_x, msg.delta_y]
            .iter()
            .any(|delta| !(-MAX_DELTA..=MAX_DELTA).contains(delta))
            || modifiers.len() > 8
        {
            return None;
        }
        let phase = msg.phase.enum_value().ok()?;
        let momentum = msg.momentum_phase.enum_value().ok()?;
        if (phase == MacScrollNone && momentum == MacScrollNone) || momentum == MacScrollMayBegin {
            return None;
        }
        let mut flags = CGEventFlags::empty();
        for modifier in modifiers {
            flags |= match modifier.enum_value().ok()? {
                ControlKey::Shift | ControlKey::RShift => CGEventFlags::CGEventFlagShift,
                ControlKey::Alt | ControlKey::RAlt => CGEventFlags::CGEventFlagAlternate,
                ControlKey::Control | ControlKey::RControl => CGEventFlags::CGEventFlagControl,
                ControlKey::Meta => CGEventFlags::CGEventFlagCommand,
                _ => return None,
            };
        }
        Some(Self {
            x: msg.delta_x,
            y: msg.delta_y,
            phase,
            momentum,
            flags,
        })
    }

    fn termination(phase: MacScrollPhase, momentum: MacScrollPhase) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            phase,
            momentum,
            flags: CGEventFlags::empty(),
        }
    }

    fn is_cancel(self) -> bool {
        self.x == 0.0
            && self.y == 0.0
            && self.phase == MacScrollCancelled
            && self.momentum == MacScrollNone
    }

    fn starts_finger(self) -> bool {
        matches!(self.phase, MacScrollMayBegin | MacScrollBegan)
    }

    fn post(self) -> bool {
        let Ok(source) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) else {
            return false;
        };
        let Ok(event) = CGEvent::new_scroll_event(
            source,
            SCROLL_UNIT_PIXEL,
            2,
            self.y.round() as i32,
            self.x.round() as i32,
            0,
        ) else {
            return false;
        };
        event.set_flags(self.flags);
        event.set_double_value_field(
            EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1,
            self.y,
        );
        event.set_double_value_field(
            EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_2,
            self.x,
        );
        event.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS, 1);
        event.set_integer_value_field(
            SCROLL_PHASE,
            match self.phase {
                MacScrollNone => 0,
                MacScrollBegan => 1,
                MacScrollChanged => 2,
                MacScrollEnded => 4,
                MacScrollCancelled => 8,
                MacScrollMayBegin => 128,
            },
        );
        event.set_integer_value_field(
            MOMENTUM_PHASE,
            match self.momentum {
                MacScrollNone | MacScrollMayBegin => 0,
                MacScrollBegan => 1,
                MacScrollChanged => 2,
                MacScrollEnded | MacScrollCancelled => 3,
            },
        );
        event.post(CGEventTapLocation::HID);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinch_support_is_restricted_to_observed_os_family() {
        for version in ["27.2", "27.2.1", "27.2.190"] {
            assert!(supports_pinch_on_version(version));
        }
        for version in ["26.2", "27.1", "27.3", "27.20", "27.2.", "27.2.1.4", ""] {
            assert!(!supports_pinch_on_version(version));
        }
    }

    #[test]
    fn pinch_validates_the_phase_and_relative_magnification() {
        use MacPinchPhase::*;
        let accepts = |phase: MacPinchPhase, delta| {
            PinchEvent::from_wire(&MacPinchEvent {
                phase: phase.into(),
                delta,
                ..Default::default()
            })
            .is_some()
        };
        for delta in [f64::NAN, f64::INFINITY, -1.0, 0.0, 1.01] {
            assert!(!accepts(MacPinchChanged, delta));
        }
        for delta in [-0.2, 0.05, 1.0] {
            assert!(accepts(MacPinchChanged, delta));
        }
        for phase in [MacPinchBegan, MacPinchEnded, MacPinchCancelled] {
            assert!(accepts(phase, 0.0));
            assert!(!accepts(phase, 0.05));
        }
        assert!(!accepts(MacPinchNone, 0.0));
    }

    #[test]
    fn desktop_action_whitelist_maps_only_control_arrow_shortcuts() {
        use MacDesktopAction::*;
        assert_eq!(desktop_action_key(MacDesktopNone), None);
        assert_eq!(desktop_action_key(MacDesktopToggleInput), None);
        assert!(Arc::new(MacInputSession::default())
            .desktop_action(1, EnumOrUnknown::from_i32(6))
            .is_none());
        assert_eq!(
            desktop_action_key(MacDesktopPreviousSpace),
            Some(KeyCode::LEFT_ARROW)
        );
        assert_eq!(
            desktop_action_key(MacDesktopNextSpace),
            Some(KeyCode::RIGHT_ARROW)
        );
        assert_eq!(
            desktop_action_key(MacDesktopMissionControl),
            Some(KeyCode::UP_ARROW)
        );
        assert_eq!(
            desktop_action_key(MacDesktopAppExpose),
            Some(KeyCode::DOWN_ARROW)
        );
    }

    #[test]
    fn desktop_shortcut_marks_both_arrow_events_as_numeric_pad() {
        let events = desktop_action_events(KeyCode::UP_ARROW).unwrap();
        for event in events {
            assert!(event
                .get_flags()
                .contains(CGEventFlags::CGEventFlagControl | CGEventFlags::CGEventFlagNumericPad));
        }
    }

    #[test]
    fn rejects_unbounded_deltas_and_unknown_or_empty_phases() {
        for delta in [f64::NAN, f64::INFINITY, -MAX_DELTA - 1.0, MAX_DELTA + 1.0] {
            assert!(ScrollEvent::from_wire(
                &MacScrollEvent {
                    delta_x: delta,
                    phase: MacScrollBegan.into(),
                    ..Default::default()
                },
                &[]
            )
            .is_none());
        }
        assert!(ScrollEvent::from_wire(&MacScrollEvent::new(), &[]).is_none());
        assert!(ScrollEvent::from_wire(
            &MacScrollEvent {
                phase: EnumOrUnknown::from_i32(1000),
                ..Default::default()
            },
            &[]
        )
        .is_none());
    }

    #[test]
    fn requires_a_begin_and_keeps_momentum_separate_from_finger_motion() {
        let idle = ScrollSequence::default();
        assert!(idle
            .advance(ScrollEvent::termination(MacScrollChanged, MacScrollNone))
            .is_none());
        assert!(idle
            .advance(ScrollEvent::termination(MacScrollNone, MacScrollBegan))
            .is_none());
        let active = idle
            .advance(ScrollEvent::termination(MacScrollBegan, MacScrollNone))
            .unwrap();
        let ended = active
            .advance(ScrollEvent::termination(MacScrollEnded, MacScrollNone))
            .unwrap();
        let momentum = ended
            .advance(ScrollEvent::termination(MacScrollNone, MacScrollBegan))
            .unwrap();
        assert!(momentum.momentum);
        assert_eq!(
            momentum.advance(ScrollEvent::termination(MacScrollNone, MacScrollEnded)),
            Some(idle)
        );
    }

    #[test]
    fn finishes_possible_scroll_without_momentum() {
        let idle = ScrollSequence::default();
        let possible = idle
            .advance(ScrollEvent::termination(MacScrollMayBegin, MacScrollNone))
            .unwrap();
        for end in [MacScrollEnded, MacScrollCancelled] {
            assert_eq!(
                possible.advance(ScrollEvent::termination(end, MacScrollNone)),
                Some(idle)
            );
        }
    }
}
