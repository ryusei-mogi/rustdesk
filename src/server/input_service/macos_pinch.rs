//! Builds an AppKit magnification event from trusted local fields.
//!
//! The gesture format is undocumented. This implementation follows the layout
//! documented by Scott Lamb in macos-trackpad-companion, commit 519edcd:
//! https://github.com/scottlamb/macos-trackpad-companion/blob/519edcd56295d1b037afd0c1bef3a39482660866/src/output.rs
//!
//! Copyright (c) 2026 Scott Lamb
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use core_foundation::{
    base::{CFAllocatorRef, TCFType},
    data::{CFData, CFDataRef},
};
use core_graphics::{
    event::{CGEvent, CGEventFlags, CGEventTapLocation},
    geometry::CGPoint,
    sys::{CGEventRef, CGEventSourceRef},
};
use foreign_types::ForeignType;
use hbb_common::libc;

// core-graphics uses an exhaustive Rust enum for the public CGEvent types.
// Pass the private wrapper value as a raw u32, never as that enum.
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventSetType(event: CGEventRef, event_type: u32);
    fn CGEventGetType(event: CGEventRef) -> u32;
    fn CGEventSetLocation(event: CGEventRef, location: CGPoint);
    fn CGEventSetTimestamp(event: CGEventRef, timestamp: u64);
    fn CGEventCreateData(allocator: CFAllocatorRef, event: CGEventRef) -> CFDataRef;
    fn CGEventCreateFromData(allocator: CFAllocatorRef, data: CFDataRef) -> CGEventRef;
}

extern "C" {
    fn clock_gettime_nsec_np(clock_id: libc::clockid_t) -> u64;
}

const GESTURE_TYPE: u32 = 29;
const ZOOM_SUBTYPE: u32 = 8;
const EMPTY_GESTURE_FIELDS: [u8; 24] = [
    0, 1, 0x40, 112, 0, 0, 0, 0, 0, 1, 0x40, 132, 0, 0, 0, 0, 0, 1, 0x40, 133, 0, 0, 0, 0,
];

#[derive(Clone, Copy, Debug)]
pub(super) enum Phase {
    Began = 1,
    Changed = 2,
    Ended = 4,
    Cancelled = 8,
}

pub(super) fn post(phase: Phase, delta: f64, location: CGPoint) -> bool {
    let Some(event) = synthesize(phase, delta, location) else {
        return false;
    };
    event.post(CGEventTapLocation::Session);
    true
}

fn synthesize(phase: Phase, delta: f64, location: CGPoint) -> Option<CGEvent> {
    // A negative relative change must still leave a nonzero scale.
    if !delta.is_finite()
        || delta <= -1.0
        || delta > 1.0
        || !location.x.is_finite()
        || !location.y.is_finite()
    {
        return None;
    }
    let amount = if matches!(phase, Phase::Changed) {
        let value = delta as f32;
        if value == 0.0 || value <= -1.0 {
            return None;
        }
        value
    } else {
        0.0
    };

    // Keep the clock consistent across both the Quartz and IOHID portions.
    let timestamp = unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) };
    let template = unsafe { CGEventCreate(std::ptr::null_mut()) };
    if template.is_null() {
        return None;
    }
    let template = unsafe { CGEvent::from_ptr(template) };
    template.set_flags(CGEventFlags::CGEventFlagNonCoalesced);
    let flattened = unsafe {
        CGEventSetType(template.as_ptr(), GESTURE_TYPE);
        CGEventSetLocation(template.as_ptr(), location);
        CGEventSetTimestamp(template.as_ptr(), timestamp);
        CGEventCreateData(std::ptr::null(), template.as_ptr())
    };
    if flattened.is_null() {
        return None;
    }
    let flattened = unsafe { CFData::wrap_under_create_rule(flattened) };

    // The Quartz trailer is private. Stop if its shape changes in macOS.
    let prefix = flattened.bytes().strip_suffix(&EMPTY_GESTURE_FIELDS)?;
    let mut bytes = Vec::with_capacity(prefix.len() + 260);
    bytes.extend_from_slice(prefix);
    append_digitizer(&mut bytes, timestamp);
    for (field, value) in [
        (110, ZOOM_SUBTYPE),
        (111, 0),
        (112, 0),
        (132, phase as u32),
        (133, 0),
    ] {
        append_field(&mut bytes, 0x40, field, value);
    }
    for (field, value) in [(113, amount), (139, 0.0), (140, 0.0)] {
        append_field(&mut bytes, 0xc0, field, value.to_bits());
    }

    // The serialized bytes are entirely local. No peer can supply a Quartz
    // event or modify the event type, IOHID layout, flags, or timestamp.
    let packed = CFData::from_buffer(&bytes);
    let raw = unsafe { CGEventCreateFromData(std::ptr::null(), packed.as_concrete_TypeRef()) };
    if raw.is_null() {
        return None;
    }
    let event = unsafe { CGEvent::from_ptr(raw) };
    (unsafe { CGEventGetType(raw) } == GESTURE_TYPE
        && event.get_integer_value_field(110) == i64::from(ZOOM_SUBTYPE)
        && event.get_integer_value_field(132) == phase as i64)
        .then_some(event)
}

fn append_digitizer(bytes: &mut Vec<u8>, timestamp: u64) {
    const QUEUE_SIZE: u16 = 24;
    const HAND_SIZE: u16 = 96;
    const VENDOR_HEADER_SIZE: u16 = 32;
    const VENDOR_DATA_SIZE: u16 = 40;
    const VENDOR_SIZE: u16 = VENDOR_HEADER_SIZE + VENDOR_DATA_SIZE;

    bytes.extend_from_slice(&(QUEUE_SIZE + HAND_SIZE + VENDOR_SIZE).to_be_bytes());
    bytes.extend_from_slice(&[0x10, 0x6d]);

    // IOHID queue header. Sender is unspecified, and the event has two children.
    bytes.extend_from_slice(&timestamp.to_ne_bytes());
    bytes.extend_from_slice(&0u64.to_ne_bytes());
    bytes.extend_from_slice(&2u32.to_ne_bytes()); // collection
    bytes.extend_from_slice(&2u32.to_ne_bytes()); // count

    let mut hand = [0; HAND_SIZE as usize];
    hand[0..4].copy_from_slice(&u32::from(HAND_SIZE).to_ne_bytes());
    hand[4..8].copy_from_slice(&11u32.to_ne_bytes()); // digitizer
    hand[8..16].copy_from_slice(&timestamp.to_ne_bytes());
    hand[16..20].copy_from_slice(&2u32.to_ne_bytes()); // collection
    hand[36..40].copy_from_slice(&0x23u32.to_ne_bytes()); // hand transducer
    hand[68..72].copy_from_slice(&2u32.to_ne_bytes()); // orientation quality
    bytes.extend_from_slice(&hand);

    let mut vendor = [0; VENDOR_SIZE as usize];
    vendor[0..4].copy_from_slice(&u32::from(VENDOR_SIZE).to_ne_bytes());
    vendor[4..8].copy_from_slice(&1u32.to_ne_bytes()); // vendor defined
    vendor[8..16].copy_from_slice(&timestamp.to_ne_bytes());
    vendor[20..22].copy_from_slice(&0xff00u16.to_ne_bytes());
    vendor[22..24].copy_from_slice(&0x1777u16.to_ne_bytes());
    vendor[24..28].copy_from_slice(&1u32.to_ne_bytes()); // token version
    vendor[28..32].copy_from_slice(&u32::from(VENDOR_DATA_SIZE).to_ne_bytes());
    bytes.extend_from_slice(&vendor);
}

fn append_field(bytes: &mut Vec<u8>, encoding: u8, field: u8, value: u32) {
    bytes.extend_from_slice(&[0, 1, encoding, field]);
    bytes.extend_from_slice(&value.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_magnification_without_posting() {
        for delta in [
            f64::NAN,
            f64::INFINITY,
            -1.0,
            -1.0 + f64::EPSILON,
            0.0,
            f64::MIN_POSITIVE,
            1.01,
        ] {
            assert!(synthesize(Phase::Changed, delta, CGPoint::new(10., 20.)).is_none());
        }
        assert!(synthesize(Phase::Began, 0.0, CGPoint::new(f64::NAN, 20.)).is_none());
    }

    #[test]
    #[ignore = "offline macOS 27.2.x private-format probe"]
    fn macos_27_2_pinch_round_trip_without_posting() {
        let location = CGPoint::new(10., 20.);
        for (phase, delta) in [
            (Phase::Began, 0.),
            (Phase::Changed, 0.05),
            (Phase::Changed, -0.06),
            (Phase::Ended, 0.),
            (Phase::Cancelled, 0.),
        ] {
            let event =
                synthesize(phase, delta, location).expect("pinch event must decode locally");
            assert_eq!(event.get_integer_value_field(132), phase as i64);
            assert!((event.get_double_value_field(113) - delta).abs() < 0.000_001);
            let actual = event.location();
            assert_eq!((actual.x, actual.y), (location.x, location.y));
        }
    }
}
