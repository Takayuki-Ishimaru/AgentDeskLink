use std::{ffi::c_char, slice};

const MAX_DIMENSION: i64 = 4096;
const MAX_PIXELS: i64 = 4_194_304;
const EPOCH_LABEL_BYTES: usize = 64;

#[derive(Debug, PartialEq, Eq)]
#[repr(C)]
pub enum CaptureStatus {
    Ok = 0,
    InvalidTarget = 1,
    Limit = 2,
}

#[repr(C)]
pub struct CaptureSize {
    pub status: CaptureStatus,
    pub width: u32,
    pub height: u32,
}

impl CaptureSize {
    fn failure(status: CaptureStatus) -> Self {
        Self {
            status,
            width: 0,
            height: 0,
        }
    }
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn valid_frame(x: f64, y: f64, width: f64, height: f64) -> bool {
    x.is_finite() && y.is_finite() && positive(width) && positive(height)
}

#[no_mangle]
pub extern "C" fn adl_mac_capture_image_fits(width: i64, height: i64) -> bool {
    (1..=MAX_DIMENSION).contains(&width)
        && (1..=MAX_DIMENSION).contains(&height)
        && width * height <= MAX_PIXELS
}

#[no_mangle]
pub extern "C" fn adl_mac_capture_dimensions(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
) -> CaptureSize {
    if !valid_frame(x, y, width, height) || !positive(scale) {
        return CaptureSize::failure(CaptureStatus::InvalidTarget);
    }

    let width = width * scale;
    let height = height * scale;
    if !width.is_finite() || !height.is_finite() {
        return CaptureSize::failure(CaptureStatus::Limit);
    }

    let ratio = 1.0_f64
        .min(MAX_DIMENSION as f64 / width)
        .min(MAX_DIMENSION as f64 / height)
        .min((MAX_PIXELS as f64 / width / height).sqrt());
    let width = (width * ratio).floor().max(1.0) as i64;
    let height = (height * ratio).floor().max(1.0) as i64;
    if !adl_mac_capture_image_fits(width, height) {
        return CaptureSize::failure(CaptureStatus::Limit);
    }

    CaptureSize {
        status: CaptureStatus::Ok,
        width: width as u32,
        height: height as u32,
    }
}

#[repr(C)]
pub struct CaptureProjection {
    pub status: CaptureStatus,
    pub origin_x: f64,
    pub origin_y: f64,
    pub scale_x: f64,
    pub scale_y: f64,
    pub device_scale_factor: f64,
}

impl CaptureProjection {
    fn failure(status: CaptureStatus) -> Self {
        Self {
            status,
            origin_x: 0.0,
            origin_y: 0.0,
            scale_x: 0.0,
            scale_y: 0.0,
            device_scale_factor: 0.0,
        }
    }
}

#[no_mangle]
pub extern "C" fn adl_mac_capture_projection(
    x: f64,
    y: f64,
    window_width: f64,
    window_height: f64,
    image_width: i64,
    image_height: i64,
) -> CaptureProjection {
    if !adl_mac_capture_image_fits(image_width, image_height) {
        return CaptureProjection::failure(CaptureStatus::Limit);
    }
    if !valid_frame(x, y, window_width, window_height) {
        return CaptureProjection::failure(CaptureStatus::InvalidTarget);
    }
    let scale_x = window_width / image_width as f64;
    let scale_y = window_height / image_height as f64;
    let device_scale_factor = image_width as f64 / window_width;
    if !positive(scale_x) || !positive(scale_y) || !positive(device_scale_factor) {
        return CaptureProjection::failure(CaptureStatus::InvalidTarget);
    }
    CaptureProjection {
        status: CaptureStatus::Ok,
        origin_x: x,
        origin_y: y,
        scale_x,
        scale_y,
        device_scale_factor,
    }
}

#[repr(C)]
pub struct CaptureGeneration {
    pub revision: i64,
    epoch_label: [u8; EPOCH_LABEL_BYTES],
}

#[no_mangle]
pub extern "C" fn adl_mac_capture_generation() -> CaptureGeneration {
    CaptureGeneration {
        revision: 0,
        epoch_label: [0; EPOCH_LABEL_BYTES],
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_capture_observe(
    generation: *mut CaptureGeneration,
    epoch_label: *const c_char,
    length: usize,
) -> bool {
    if epoch_label.is_null() || length != EPOCH_LABEL_BYTES {
        return false;
    }
    let Some(generation) = (unsafe { generation.as_mut() }) else {
        return false;
    };
    // The Swift caller holds both the session and this fixed byte span during the call.
    let label = unsafe { slice::from_raw_parts(epoch_label.cast::<u8>(), length) };
    if !label
        .iter()
        .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    if generation.epoch_label == label {
        return true;
    }
    let Some(next) = generation.revision.checked_add(1) else {
        return false;
    };
    generation.epoch_label.copy_from_slice(label);
    generation.revision = next;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_preserves_scaling_and_desktop_origins_within_caps() {
        for (width, height, scale, expected) in [
            (800.0, 400.0, 2.0, (1600, 800)),
            (10_000.0, 10_000.0, 2.0, (2048, 2048)),
            (50_000.0, 1.0, 1.0, (4096, 1)),
            (1.0, 50_000.0, 1.0, (1, 4096)),
            (0.5, 0.25, 1.0, (1, 1)),
        ] {
            let size = adl_mac_capture_dimensions(-40.0, -20.0, width, height, scale);
            assert_eq!(size.status, CaptureStatus::Ok);
            assert_eq!((size.width, size.height), expected);
        }
    }

    #[test]
    fn invalid_frame_and_scaled_overflow_have_distinct_errors() {
        for (x, y, width, height, scale) in [
            (f64::INFINITY, 0.0, 3.0, 3.0, 1.0),
            (0.0, f64::NAN, 3.0, 3.0, 1.0),
            (0.0, 0.0, 0.0, 3.0, 1.0),
            (0.0, 0.0, 3.0, -1.0, 1.0),
            (0.0, 0.0, 3.0, 3.0, 0.0),
            (0.0, 0.0, 3.0, 3.0, f64::NAN),
            (0.0, 0.0, f64::INFINITY, 3.0, 1.0),
        ] {
            let size = adl_mac_capture_dimensions(x, y, width, height, scale);
            assert_eq!(size.status, CaptureStatus::InvalidTarget);
        }
        let size = adl_mac_capture_dimensions(0.0, 0.0, f64::MAX, 1.0, 2.0);
        assert_eq!(size.status, CaptureStatus::Limit);
    }

    #[test]
    fn decoded_image_dimensions_respect_both_caps() {
        assert!(adl_mac_capture_image_fits(4096, 1024));
        assert!(!adl_mac_capture_image_fits(4096, 1025));
        assert!(!adl_mac_capture_image_fits(4097, 1));
        assert!(!adl_mac_capture_image_fits(0, 1));
        assert!(!adl_mac_capture_image_fits(i64::MAX, i64::MAX));
    }

    #[test]
    fn projection_keeps_each_axis_and_the_raster_budget() {
        let projection = adl_mac_capture_projection(-30.5, 12.25, 8.0, 4.0, 4, 1);
        assert_eq!(projection.status, CaptureStatus::Ok);
        assert_eq!((projection.origin_x, projection.origin_y), (-30.5, 12.25));
        assert_eq!((projection.scale_x, projection.scale_y), (2.0, 4.0));
        assert_eq!(projection.device_scale_factor, 0.5);
        assert_eq!(
            adl_mac_capture_projection(-30.5, 12.25, 8.0, 4.0, 4096, 1025).status,
            CaptureStatus::Limit
        );
        for width in [0.0, f64::NAN, f64::from_bits(1)] {
            assert_eq!(
                adl_mac_capture_projection(-30.5, 12.25, width, 4.0, 4, 1).status,
                CaptureStatus::InvalidTarget
            );
        }
    }

    fn observe(generation: &mut CaptureGeneration, label: &[u8]) -> bool {
        unsafe { adl_mac_capture_observe(generation, label.as_ptr().cast(), label.len()) }
    }

    #[test]
    fn generations_are_session_local_and_track_observed_epoch_transitions() {
        let mut first = adl_mac_capture_generation();
        let mut second = adl_mac_capture_generation();
        assert_eq!((first.revision, second.revision), (0, 0));
        let initial = [b'0'; EPOCH_LABEL_BYTES];
        let mut moved = initial;
        moved[EPOCH_LABEL_BYTES - 1] = b'a';
        for (label, expected) in [(&initial, 1), (&initial, 1), (&moved, 2), (&initial, 3)] {
            assert!(observe(&mut first, label));
            assert_eq!(first.revision, expected);
        }
        assert!(observe(&mut second, &moved));
        assert_eq!(second.revision, 1);
        assert_eq!(first.epoch_label, initial);
    }

    #[test]
    fn invalid_epoch_and_overflow_leave_the_current_revision_and_label_intact() {
        let mut current = adl_mac_capture_generation();
        let initial = [b'b'; EPOCH_LABEL_BYTES];
        assert!(observe(&mut current, &initial));
        assert!(!observe(&mut current, &initial[..EPOCH_LABEL_BYTES - 1]));
        assert!(!observe(&mut current, &[b'A'; EPOCH_LABEL_BYTES]));
        assert!(!observe(&mut current, &[0; EPOCH_LABEL_BYTES]));
        assert!(!unsafe {
            adl_mac_capture_observe(&mut current, std::ptr::null(), EPOCH_LABEL_BYTES)
        });
        assert!(!unsafe {
            adl_mac_capture_observe(
                std::ptr::null_mut(),
                initial.as_ptr().cast(),
                EPOCH_LABEL_BYTES,
            )
        });
        assert_eq!(current.revision, 1);
        current.revision = i64::MAX;
        assert!(observe(&mut current, &initial));
        assert!(!observe(&mut current, &[b'0'; EPOCH_LABEL_BYTES]));
        assert_eq!(current.revision, i64::MAX);
        assert_eq!(current.epoch_label, initial);
    }
}
