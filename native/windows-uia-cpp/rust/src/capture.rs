use std::slice;

use super::ffi_slice;

#[cfg(windows)]
#[path = "capture_wic.rs"]
pub(crate) mod wic;
#[cfg(windows)]
#[path = "capture_wgc.rs"]
pub(crate) mod wgc;

const MAX_SIDE: u32 = 4096;
const MAX_PIXELS: u32 = 4_194_304;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

fn checked_bgra_size(width: u32, height: u32) -> Option<usize> {
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return None;
    }
    let pixels = width * height;
    (pixels <= MAX_PIXELS).then_some(pixels as usize * 4)
}

#[no_mangle]
pub extern "C" fn adl_uia_capture_bgra_size(width: u32, height: u32) -> usize {
    checked_bgra_size(width, height).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn adl_uia_capture_geometry_matches(
    bounds: CaptureRect,
    width: u32,
    height: u32,
) -> bool {
    checked_bgra_size(width, height).is_some()
        && i64::from(bounds.right) - i64::from(bounds.left) == i64::from(width)
        && i64::from(bounds.bottom) - i64::from(bounds.top) == i64::from(height)
}

fn mapped_size(stride: usize, row_pitch: usize, height: usize) -> Option<usize> {
    if row_pitch < stride {
        return None;
    }
    let length = (height - 1).checked_mul(row_pitch)?.checked_add(stride)?;
    (length <= isize::MAX as usize).then_some(length)
}

/// # Safety
/// `source` is the live D3D11 mapped staging texture for the stated geometry
/// and pitch. It remains readable through the final pixel row. `output` points
/// to a separate, exclusively borrowed buffer of `output_length` bytes.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_capture_copy_bgra(
    source: *const u8,
    row_pitch: usize,
    width: u32,
    height: u32,
    output: *mut u8,
    output_length: usize,
) -> bool {
    if source.is_null()
        || output.is_null()
        || checked_bgra_size(width, height) != Some(output_length)
    {
        return false;
    }
    let stride = width as usize * 4;
    if mapped_size(stride, row_pitch, height as usize).is_none() {
        return false;
    }
    let output = unsafe { slice::from_raw_parts_mut(output, output_length) };
    for (index, to) in output.chunks_exact_mut(stride).enumerate() {
        // Borrow only the visible pixels. GPU row padding is not image data.
        let from = unsafe { slice::from_raw_parts(source.add(index * row_pitch), stride) };
        to.copy_from_slice(from);
        for pixel in to.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
    }
    true
}

fn mask_bgra(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    bounds: CaptureRect,
    mask: CaptureRect,
) -> bool {
    let Some(stride) = width.checked_mul(4) else {
        return false;
    };
    if stride.checked_mul(height) != Some(pixels.len()) {
        return false;
    }

    let left = mask.left.max(bounds.left);
    let top = mask.top.max(bounds.top);
    let right = mask.right.min(bounds.right);
    let bottom = mask.bottom.min(bounds.bottom);
    if left >= right || top >= bottom {
        return true;
    }

    // The intersection guarantees nonnegative offsets. Widen before subtracting
    // because capture coordinates are signed and can have a negative origin.
    let x_min = (i64::from(left) - i64::from(bounds.left)) as usize;
    let x_max = (i64::from(right) - i64::from(bounds.left)) as usize;
    let y_min = (i64::from(top) - i64::from(bounds.top)) as usize;
    let y_max = (i64::from(bottom) - i64::from(bounds.top)) as usize;
    if x_max > width || y_max > height {
        return false;
    }

    for row in pixels.chunks_exact_mut(stride).take(y_max).skip(y_min) {
        for pixel in row[x_min * 4..x_max * 4].chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
    true
}

fn encode_base64(input: &[u8], output: &mut [u8]) -> bool {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let chunks = input.chunks(3);
    if chunks.len().checked_mul(4) != Some(output.len()) {
        return false;
    }
    for (source, destination) in chunks.zip(output.chunks_exact_mut(4)) {
        let first = source[0];
        let second = source.get(1).copied().unwrap_or(0);
        let third = source.get(2).copied().unwrap_or(0);
        destination[0] = ALPHABET[(first >> 2) as usize];
        destination[1] = ALPHABET[(((first & 3) << 4) | (second >> 4)) as usize];
        destination[2] = if source.len() >= 2 {
            ALPHABET[(((second & 15) << 2) | (third >> 6)) as usize]
        } else {
            b'='
        };
        destination[3] = if source.len() == 3 {
            ALPHABET[(third & 63) as usize]
        } else {
            b'='
        };
    }
    true
}

/// # Safety
/// `data` must point to `length` writable bytes that are exclusively borrowed.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_mask_bgra(
    data: *mut u8,
    length: usize,
    width: usize,
    height: usize,
    bounds: CaptureRect,
    mask: CaptureRect,
) -> bool {
    let pixels = unsafe { ffi_slice_mut(data, length) };
    mask_bgra(pixels, width, height, bounds, mask)
}

/// # Safety
/// `data` and `output` must point to distinct input and writable output buffers
/// with the given lengths. The output must be exclusively borrowed.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_base64(
    data: *const u8,
    length: usize,
    output: *mut u8,
    output_length: usize,
) -> bool {
    let source = unsafe { ffi_slice(data, length) };
    let destination = unsafe { ffi_slice_mut(output, output_length) };
    encode_base64(source, destination)
}

unsafe fn ffi_slice_mut<'a>(data: *mut u8, length: usize) -> &'a mut [u8] {
    if length == 0 {
        return &mut [];
    }
    // SAFETY: The ABI caller provides a unique borrow of these initialized bytes.
    unsafe { slice::from_raw_parts_mut(data, length) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_padding() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut output = vec![0; expected.len()];
            assert!(encode_base64(input.as_bytes(), &mut output));
            assert_eq!(output, expected.as_bytes());
        }
        let mut undersized = [0; 3];
        assert!(!encode_base64(&[0b1111_1111], &mut undersized));
        assert_eq!(undersized, [0; 3]);
    }

    #[test]
    fn invalid_capture_geometry_does_not_write_past_the_buffer() {
        let mut pixels = [42; 16];
        let oversized = CaptureRect {
            left: i32::MIN,
            top: -1,
            right: i32::MAX,
            bottom: 1,
        };
        let mask = CaptureRect {
            left: -1,
            top: -1,
            right: 0,
            bottom: 0,
        };
        assert!(!mask_bgra(&mut pixels, 2, 2, oversized, mask));
        assert_eq!(pixels, [42; 16]);
    }

    #[test]
    fn copies_pitched_rows_and_discards_padding_and_alpha() {
        let source = [
            1, 2, 3, 4, 5, 6, 7, 8, 90, 91, 92, 93, 9, 10, 11, 12, 13, 14, 15, 16,
        ];
        let mut output = [42; 16];
        assert!(unsafe {
            adl_uia_capture_copy_bgra(source.as_ptr(), 12, 2, 2, output.as_mut_ptr(), output.len())
        });
        assert_eq!(
            output,
            [1, 2, 3, 255, 5, 6, 7, 255, 9, 10, 11, 255, 13, 14, 15, 255]
        );
        for pitch in [0, 7, usize::MAX] {
            output.fill(42);
            assert!(!unsafe {
                adl_uia_capture_copy_bgra(
                    source.as_ptr(),
                    pitch,
                    2,
                    2,
                    output.as_mut_ptr(),
                    output.len(),
                )
            });
            assert_eq!(output, [42; 16]);
        }
    }

    #[test]
    fn capture_dimensions_and_signed_frame_bounds_are_bounded() {
        assert_eq!(checked_bgra_size(4096, 1024), Some(16_777_216));
        assert_eq!(checked_bgra_size(4096, 1025), None);
        assert_eq!(checked_bgra_size(4097, 1), None);
        assert_eq!(checked_bgra_size(0, 1), None);
        let bounds = CaptureRect {
            left: -100,
            top: -20,
            right: -98,
            bottom: -17,
        };
        assert!(adl_uia_capture_geometry_matches(bounds, 2, 3));
        assert!(!adl_uia_capture_geometry_matches(bounds, 2, 2));
        let extreme = CaptureRect {
            left: i32::MIN,
            right: i32::MAX,
            ..bounds
        };
        assert!(!adl_uia_capture_geometry_matches(extreme, 2, 3));
    }
}
