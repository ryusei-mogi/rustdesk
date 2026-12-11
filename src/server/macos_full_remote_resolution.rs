use std::sync::Mutex;

use base::message_proto::{DisplayResolution, Resolution};
use core_foundation::{
    array::CFArray,
    base::{CFRetain, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    string::CFString,
};
use core_graphics::display::{
    kCGDisplayShowDuplicateLowResolutionModes, CGConfigureOption, CGDisplay,
    CGDisplayCopyAllDisplayModes, CGDisplayMode, CGDisplayModeCopyPixelEncoding,
};
use foreign_types::ForeignType;
use hbb_common::{log, ResultType};

use super::connection::{AuthConnType, AuthedConn, AUTHED_CONNS};

// Callers changing connection membership or an existing mode hold AUTHED_CONNS
// first. A second peer cannot start seeing a display while it is being fitted.
static TEMPORARY_FIT: Mutex<Option<Fit>> = Mutex::new(None);

struct Fit {
    owner: i32,
    display: u32,
    original: i32,
    original_size: (i32, i32),
    applied: i32,
}

pub(super) fn fit(conn: i32, request: &DisplayResolution) {
    let connections = AUTHED_CONNS.lock().unwrap();
    if !is_sole_remote(&connections, conn) {
        return;
    }
    let Some(target) = request.resolution.as_ref().filter(|mode| valid_size(mode)) else {
        return;
    };
    let Ok(index) = usize::try_from(request.display) else {
        return;
    };
    let Ok(displays) = super::display_service::try_get_displays() else {
        return;
    };
    let Some(display) = displays.get(index) else {
        return;
    };
    let name = display.name();
    let Ok(id) = name.parse() else {
        return;
    };
    let display = CGDisplay { id };
    let mut fit = TEMPORARY_FIT.lock().unwrap();
    if fit.is_some() {
        return;
    }
    let Some(original) = display.display_mode() else {
        return;
    };
    let resolutions = crate::platform::resolutions(&name);
    let Some(size) = closest_size(&resolutions, target) else {
        return;
    };
    if original.width() == size.width as u64 && original.height() == size.height as u64 {
        return;
    }
    let Some(modes) = display_modes(display) else {
        return;
    };
    let encoding = pixel_encoding(&original);
    let Some(applied) = modes
        .iter()
        .filter(|mode| {
            mode.width() == size.width as u64
                && mode.height() == size.height as u64
                && mode.refresh_rate() == original.refresh_rate()
                && pixel_encoding(mode) == encoding
        })
        .max_by_key(|mode| mode.pixel_width() > mode.width())
    else {
        return;
    };
    if let Err(error) = apply_mode(display, applied) {
        log::warn!("Failed to fit macOS remote display: {error}");
        return;
    }
    *fit = Some(Fit {
        owner: conn,
        display: id,
        original: original.mode_id(),
        original_size: (original.width() as i32, original.height() as i32),
        applied: applied.mode_id(),
    });
    log::info!(
        "Fitted macOS remote display to {}x{} for a {}x{} viewport",
        size.width,
        size.height,
        target.width,
        target.height
    );
}

fn is_sole_remote(connections: &[AuthedConn], conn: i32) -> bool {
    let mut remote = connections
        .iter()
        .filter(|c| c.conn_type == AuthConnType::Remote);
    remote.next().is_some_and(|c| c.conn_id == conn) && remote.next().is_none()
}

fn valid_size(mode: &Resolution) -> bool {
    (1..=16384).contains(&mode.width) && (1..=16384).contains(&mode.height)
}

fn closest_size<'a>(supported: &'a [Resolution], target: &Resolution) -> Option<&'a Resolution> {
    let (w, h) = (i64::from(target.width), i64::from(target.height));
    supported
        .iter()
        .filter(|size| valid_size(size))
        .min_by_key(|size| {
            let (x, y) = (i64::from(size.width), i64::from(size.height));
            // Compare dimensions relative to the local viewport and favor matching aspect ratios.
            let distance = (x * h - w * h).abs() + (y * w - w * h).abs();
            let aspect = (x * h - y * w).abs();
            (distance + 2 * aspect, x > w || y > h)
        })
}

// A manual change made at the host takes precedence, including while another
// remote connection is arriving or a display is being unplugged.
fn restore_if(matching: impl FnOnce(&Fit) -> bool) {
    let mut state = TEMPORARY_FIT.lock().unwrap();
    let Some(fit) = state.as_ref().filter(|fit| matching(fit)) else {
        return;
    };
    let display = CGDisplay { id: fit.display };
    let Some(current) = display.display_mode() else {
        return;
    };
    if current.mode_id() == fit.applied && fit.original != fit.applied {
        if let Err(error) = restore_mode(display, fit.original) {
            log::warn!("Failed to restore macOS remote display mode: {error}");
            return;
        }
        log::info!("Restored original macOS remote display mode");
    }
    *state = None;
}

fn display_modes(display: CGDisplay) -> Option<Vec<CGDisplayMode>> {
    let duplicate_modes =
        unsafe { CFString::wrap_under_get_rule(kCGDisplayShowDuplicateLowResolutionModes) };
    let options = CFDictionary::from_CFType_pairs(&[(duplicate_modes, CFBoolean::true_value())]);
    let modes =
        unsafe { CGDisplayCopyAllDisplayModes(display.id, options.as_concrete_TypeRef().cast()) };
    if modes.is_null() {
        return None;
    }
    let modes: CFArray = unsafe { CFArray::wrap_under_create_rule(modes) };
    Some(
        modes
            .get_all_values()
            .into_iter()
            .map(|value| unsafe {
                // The array owns its elements. Retain each mode before giving Rust ownership.
                CGDisplayMode::from_ptr(CFRetain(value).cast_mut().cast())
            })
            .collect(),
    )
}

fn pixel_encoding(mode: &CGDisplayMode) -> Option<CFString> {
    let encoding = unsafe { CGDisplayModeCopyPixelEncoding(mode.as_ptr()) };
    (!encoding.is_null()).then(|| unsafe { CFString::wrap_under_create_rule(encoding) })
}

fn restore_mode(display: CGDisplay, mode_id: i32) -> Result<(), String> {
    let mode = display_modes(display)
        .and_then(|modes| modes.into_iter().find(|mode| mode.mode_id() == mode_id))
        .ok_or_else(|| format!("original mode {mode_id} is no longer available"))?;
    apply_mode(display, &mode)
}

fn apply_mode(display: CGDisplay, mode: &CGDisplayMode) -> Result<(), String> {
    let configuration = display
        .begin_configuration()
        .map_err(|error| error.to_string())?;
    if let Err(error) = display.configure_display_with_display_mode(&configuration, mode) {
        let _ = display.cancel_configuration(&configuration);
        return Err(error.to_string());
    }
    display
        .complete_configuration(&configuration, CGConfigureOption::ConfigureForSession)
        .map_err(|error| error.to_string())
}

pub(super) fn peer_arriving(connections: &[AuthedConn]) {
    restore_if(|fit| {
        connections
            .iter()
            .all(|conn| conn.conn_type != AuthConnType::Remote || conn.conn_id == fit.owner)
    });
}

pub(super) fn restore_when_idle() {
    restore_if(|_| true);
}

pub(super) fn apply_manual_change(name: &str, resolution: &Resolution) -> Option<ResultType<()>> {
    let id = name.parse().ok()?;
    let mut state = TEMPORARY_FIT.lock().unwrap();
    let fit = state.as_ref().filter(|fit| fit.display == id)?;
    let current = CGDisplay { id }.display_mode()?;
    let requested = (resolution.width, resolution.height);
    let current_size = (current.width() as i32, current.height() as i32);
    let result = crate::platform::change_resolution(name, requested.0 as _, requested.1 as _);
    if result.is_ok() && current_size != requested {
        let original = if current.mode_id() == fit.applied {
            fit.original_size
        } else {
            current_size
        };
        super::display_service::set_last_changed_resolution(name, original, requested);
        *state = None;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collected_modes_remain_valid_after_the_array_is_released() {
        let display = CGDisplay::main();
        let Some(current) = display.display_mode() else {
            return;
        };
        for _ in 0..2 {
            let modes = display_modes(display).unwrap();
            assert!(modes.iter().any(|mode| mode.mode_id() == current.mode_id()));
        }
    }

    #[test]
    fn prefers_exact_then_similarly_proportioned_modes() {
        let resolution = |width, height| Resolution {
            width,
            height,
            ..Default::default()
        };
        let target = resolution(1512, 982);
        let modes = [
            resolution(0, 982),
            resolution(1280, 800),
            resolution(1440, 900),
            resolution(1920, 1080),
            resolution(1512, 982),
        ];
        assert_eq!(closest_size(&modes, &target), Some(&modes[4]));
        assert_eq!(closest_size(&modes[..4], &target), Some(&modes[2]));
        assert_eq!(closest_size(&modes[..1], &target), None);
    }
}
