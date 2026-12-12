use super::{checked_bgra_size, encode_base64, mask_bgra, CaptureRect};
use crate::windows_com::{CoCreateInstance, Guid};
use std::{ffi::c_void, mem, ptr, slice};

const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
const CLSCTX_INPROC_SERVER: u32 = 1;
const WIC_BITMAP_ENCODER_NO_CACHE: i32 = 2;
const STATFLAG_NONAME: u32 = 1;
type Com = *mut c_void;
type HResult = i32;

// The SDK supplies the actual GUIDs, including its target-specific alias for
// CLSID_WICImagingFactory. No codec identifier comes from a capture request.
#[repr(C)]
pub struct WicFormats {
    pub(crate) factory_class: *const Guid,
    pub(crate) factory_interface: *const Guid,
    pub(crate) png_container: *const Guid,
    pub(crate) bgra_pixels: *const Guid,
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum EncodeStatus {
    Ok = 0,
    Buffer = 1,
    Mask = 2,
    PngSize = 3,
    Backend = 4,
}

// Windows SDK C interface slots. Unused methods are pointer-sized fields so
// that the methods called here stay at their declared positions.
#[repr(C)]
struct UnknownVtable {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(Com) -> u32,
}

#[repr(C)]
struct FactoryVtable {
    unknown: UnknownVtable,
    decoder_from_filename: usize,
    decoder_from_stream: usize,
    decoder_from_handle: usize,
    component_info: usize,
    decoder: usize,
    create_encoder: unsafe extern "system" fn(Com, *const Guid, *const Guid, *mut Com) -> HResult,
}

#[repr(C)]
struct EncoderVtable {
    unknown: UnknownVtable,
    initialize: unsafe extern "system" fn(Com, Com, i32) -> HResult,
    container_format: usize,
    encoder_info: usize,
    color_contexts: usize,
    palette: usize,
    thumbnail: usize,
    preview: usize,
    create_frame: unsafe extern "system" fn(Com, *mut Com, *mut Com) -> HResult,
    commit: unsafe extern "system" fn(Com) -> HResult,
}

#[repr(C)]
struct FrameVtable {
    unknown: UnknownVtable,
    initialize: unsafe extern "system" fn(Com, Com) -> HResult,
    set_size: unsafe extern "system" fn(Com, u32, u32) -> HResult,
    resolution: usize,
    set_pixel_format: unsafe extern "system" fn(Com, *mut Guid) -> HResult,
    color_contexts: usize,
    palette: usize,
    thumbnail: usize,
    write_pixels: unsafe extern "system" fn(Com, u32, u32, u32, *mut u8) -> HResult,
    write_source: usize,
    commit: unsafe extern "system" fn(Com) -> HResult,
}

#[repr(C, align(8))]
struct StreamStat {
    name: *mut u16,
    kind: u32,
    size: u64,
    modified: [u32; 2],
    created: [u32; 2],
    accessed: [u32; 2],
    mode: u32,
    lock_support: u32,
    class: Guid,
    state: u32,
    reserved: u32,
}

#[repr(C)]
struct StreamVtable {
    unknown: UnknownVtable,
    read: usize,
    write: usize,
    seek: usize,
    set_size: usize,
    copy_to: usize,
    commit: usize,
    revert: usize,
    lock_region: usize,
    unlock_region: usize,
    stat: unsafe extern "system" fn(Com, *mut StreamStat, u32) -> HResult,
}

#[link(name = "ole32")]
extern "system" {
    fn CreateStreamOnHGlobal(
        memory: *mut c_void,
        delete_on_release: i32,
        output: *mut Com,
    ) -> HResult;
    fn GetHGlobalFromStream(stream: Com, memory: *mut *mut c_void) -> HResult;
}

extern "system" {
    fn GlobalLock(memory: *mut c_void) -> *mut c_void;
    fn GlobalSize(memory: *mut c_void) -> usize;
    fn GlobalUnlock(memory: *mut c_void) -> i32;
}

struct OwnedCom(Com);

impl OwnedCom {
    // The supplied COM method initializes the out parameter with an owned
    // reference to the declared interface on success.
    fn acquire(call: impl FnOnce(*mut Com) -> HResult) -> Result<Self, EncodeStatus> {
        let mut raw = ptr::null_mut();
        let status = call(&mut raw);
        if raw.is_null() {
            return Err(EncodeStatus::Backend);
        }
        let object = Self(raw);
        if status < 0 {
            return Err(EncodeStatus::Backend);
        }
        Ok(object)
    }

    // `V` must describe the prefix of the vtable of this exact COM interface.
    unsafe fn vtable<V>(&self) -> &V {
        unsafe { &**self.0.cast::<*const V>() }
    }
}

impl Drop for OwnedCom {
    fn drop(&mut self) {
        unsafe { (self.vtable::<UnknownVtable>().release)(self.0) };
    }
}

struct LockedGlobal(*mut c_void);

impl Drop for LockedGlobal {
    fn drop(&mut self) {
        unsafe { GlobalUnlock(self.0) };
    }
}

type ReserveOutput = unsafe extern "C" fn(*mut c_void, usize) -> *mut u8;

fn encode(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    formats: &WicFormats,
    reserve: ReserveOutput,
    context: *mut c_void,
) -> Result<(), EncodeStatus> {
    if formats.factory_class.is_null()
        || formats.factory_interface.is_null()
        || formats.png_container.is_null()
        || formats.bgra_pixels.is_null()
    {
        return Err(EncodeStatus::Backend);
    }
    let factory = OwnedCom::acquire(|out| unsafe {
        CoCreateInstance(
            formats.factory_class,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            formats.factory_interface,
            out,
        )
    })?;
    let stream =
        OwnedCom::acquire(|out| unsafe { CreateStreamOnHGlobal(ptr::null_mut(), 1, out) })?;
    let factory_methods = unsafe { factory.vtable::<FactoryVtable>() };
    let encoder = OwnedCom::acquire(|out| unsafe {
        (factory_methods.create_encoder)(factory.0, formats.png_container, ptr::null(), out)
    })?;
    let encoder_methods = unsafe { encoder.vtable::<EncoderVtable>() };
    if unsafe { (encoder_methods.initialize)(encoder.0, stream.0, WIC_BITMAP_ENCODER_NO_CACHE) } < 0
    {
        return Err(EncodeStatus::Backend);
    }
    let frame = OwnedCom::acquire(|out| unsafe {
        (encoder_methods.create_frame)(encoder.0, out, ptr::null_mut())
    })?;
    let frame_methods = unsafe { frame.vtable::<FrameVtable>() };
    let requested_format = unsafe { *formats.bgra_pixels };
    let mut pixel_format = requested_format;
    if unsafe { (frame_methods.initialize)(frame.0, ptr::null_mut()) } < 0
        || unsafe { (frame_methods.set_size)(frame.0, width, height) } < 0
        || unsafe { (frame_methods.set_pixel_format)(frame.0, &mut pixel_format) } < 0
        || pixel_format != requested_format
        || unsafe {
            (frame_methods.write_pixels)(
                frame.0,
                height,
                width * 4,
                pixels.len() as u32,
                pixels.as_mut_ptr(),
            )
        } < 0
        || unsafe { (frame_methods.commit)(frame.0) } < 0
        || unsafe { (encoder_methods.commit)(encoder.0) } < 0
    {
        return Err(EncodeStatus::Backend);
    }

    let stream_methods = unsafe { stream.vtable::<StreamVtable>() };
    // All fields of STATSTG are integers, GUID bytes, or pointers.
    let mut stat: StreamStat = unsafe { mem::zeroed() };
    if unsafe { (stream_methods.stat)(stream.0, &mut stat, STATFLAG_NONAME) } < 0 {
        return Err(EncodeStatus::Backend);
    }
    if stat.size > MAX_PNG_BYTES as u64 {
        return Err(EncodeStatus::PngSize);
    }
    let png_size = stat.size as usize;
    let mut memory = ptr::null_mut();
    if unsafe { GetHGlobalFromStream(stream.0, &mut memory) } < 0
        || memory.is_null()
        || unsafe { GlobalSize(memory) } < png_size
    {
        return Err(EncodeStatus::Backend);
    }
    let data = unsafe { GlobalLock(memory) };
    if data.is_null() {
        return Err(EncodeStatus::Backend);
    }
    let _locked = LockedGlobal(memory);
    let output_length = 4 * ((png_size + 2) / 3);
    let output = unsafe { reserve(context, output_length) };
    if output.is_null() {
        return Err(EncodeStatus::Backend);
    }
    let png = unsafe { slice::from_raw_parts(data.cast::<u8>(), png_size) };
    let output = unsafe { slice::from_raw_parts_mut(output, output_length) };
    encode_base64(png, output)
        .then_some(())
        .ok_or(EncodeStatus::Backend)
}

/// # Safety
/// Called on the thread owning the existing COM apartment. All supplied
/// buffers and format GUIDs are valid for this call. The output callback may
/// return null to refuse allocation and must not alias the input pixel buffer,
/// retain any Rust allocation, or unwind across FFI.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_encode_bgra_png(
    data: *mut u8,
    length: usize,
    width: u32,
    height: u32,
    bounds: CaptureRect,
    masks: *const CaptureRect,
    mask_count: usize,
    formats: *const WicFormats,
    reserve: ReserveOutput,
    context: *mut c_void,
) -> EncodeStatus {
    if data.is_null() || checked_bgra_size(width, height) != Some(length) {
        return EncodeStatus::Buffer;
    }
    if mask_count > isize::MAX as usize / mem::size_of::<CaptureRect>()
        || (mask_count != 0 && masks.is_null())
    {
        return EncodeStatus::Mask;
    }
    let pixels = unsafe { slice::from_raw_parts_mut(data, length) };
    if mask_count != 0 {
        let masks = unsafe { slice::from_raw_parts(masks, mask_count) };
        for &mask in masks {
            if !mask_bgra(pixels, width as usize, height as usize, bounds, mask) {
                return EncodeStatus::Mask;
            }
        }
    }
    let Some(formats) = (unsafe { formats.as_ref() }) else {
        return EncodeStatus::Backend;
    };
    encode(pixels, width, height, formats, reserve, context)
        .err()
        .unwrap_or(EncodeStatus::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wic_vtable_prefix_sizes_match_sdk_method_positions() {
        let pointer = mem::size_of::<usize>();
        assert_eq!(mem::size_of::<Guid>(), 16);
        assert_eq!(mem::size_of::<FactoryVtable>(), 9 * pointer);
        assert_eq!(mem::size_of::<EncoderVtable>(), 12 * pointer);
        assert_eq!(mem::size_of::<FrameVtable>(), 13 * pointer);
        assert_eq!(mem::size_of::<StreamVtable>(), 13 * pointer);
        assert_eq!(
            mem::size_of::<StreamStat>(),
            if pointer == 8 { 80 } else { 72 }
        );
    }
}
