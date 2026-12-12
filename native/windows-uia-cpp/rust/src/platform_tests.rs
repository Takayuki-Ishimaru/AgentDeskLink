//! Windows platform contract tests ported from the C++ helper's test programs
//! (focus_identity_tests, value_text_tests, native_process_identity_tests,
//! transport_shutdown_tests, window_capture_tests and window_capture_abi).
//! Nothing here sends input, takes the foreground, creates a window or
//! captures the screen: the `--interactive` WGC fixture branch of
//! window_capture_tests.cpp is deliberately not ported.

use crate::{
    capture::wgc,
    native_identity::{
        adl_uia_canonical_path, adl_uia_executable_path, adl_uia_executable_path_for_pid,
        adl_uia_focus_identity, adl_uia_process_start, FOCUS_CAPACITY,
    },
    transport::{adl_uia_serve_requests, adl_uia_write_response},
    uia_read,
    value_text::logical_value_text,
    window_capture::{encode_window_pixels, read_window_pixels, WindowPixels},
    windows_com::Guid,
};
use std::{
    ffi::c_void,
    mem::{offset_of, size_of},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard,
    },
    thread,
    time::Duration,
};

const PATH_CAPACITY: usize = 4096; // kAdlUiaPathCapacity

#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
    #[allow(clashing_extern_declarations)]
    fn GetProcessTimes(
        process: *mut c_void,
        created: *mut [u32; 2],
        exited: *mut [u32; 2],
        kernel: *mut [u32; 2],
        user: *mut [u32; 2],
    ) -> i32;
    fn CreatePipe(
        read: *mut *mut c_void,
        write: *mut *mut c_void,
        attributes: *mut c_void,
        size: u32,
    ) -> i32;
    fn SetStdHandle(kind: u32, handle: *mut c_void) -> i32;
    fn GetStdHandle(kind: u32) -> *mut c_void;
    fn WriteFile(
        handle: *mut c_void,
        data: *const u8,
        length: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[link(name = "oleaut32")]
extern "system" {
    fn SafeArrayCreateVector(vartype: u16, lower: i32, count: u32) -> *mut c_void;
    fn SafeArrayCreate(vartype: u16, dimensions: u32, bounds: *const SafeArrayBound)
        -> *mut c_void;
    fn SafeArrayPutElement(array: *mut c_void, index: *const i32, value: *const c_void) -> i32;
    fn SafeArrayDestroy(array: *mut c_void) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, model: u32) -> i32;
    fn CoUninitialize();
}

#[link(name = "crypt32")]
extern "system" {
    fn CryptStringToBinaryA(
        text: *const u8,
        length: u32,
        flags: u32,
        binary: *mut u8,
        binary_length: *mut u32,
        skip: *mut u32,
        flags_used: *mut u32,
    ) -> i32;
}

#[repr(C)]
struct SafeArrayBound {
    elements: u32,
    lower: i32,
}

const VT_I4: u16 = 3;
const VT_I8: u16 = 20;
const STD_INPUT_HANDLE: u32 = (-10_i32) as u32;
const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;

// ---------------------------------------------------------------------------
// focus_identity_tests.cpp

/// Port of adl::FocusRuntimeIdentity: the identity text, empty when denied.
fn focus_runtime_identity(array: *mut c_void) -> String {
    let mut identity = [0_u8; FOCUS_CAPACITY];
    let length =
        unsafe { adl_uia_focus_identity(array, identity.as_mut_ptr(), identity.len()) };
    String::from_utf8_lossy(&identity[..length]).into_owned()
}

fn int_vector(lower: i32, count: u32, value_of: impl Fn(i32) -> i32) -> *mut c_void {
    let array = unsafe { SafeArrayCreateVector(VT_I4, lower, count) };
    assert!(!array.is_null());
    for offset in 0..count as i32 {
        let index = lower + offset;
        let value = value_of(offset);
        assert!(
            unsafe { SafeArrayPutElement(array, &index, (&value as *const i32).cast()) } >= 0
        );
    }
    array
}

#[test]
fn missing_runtime_id_denied_and_previous_value_cleared() {
    // The C++ wrapper assigned the empty identity over the previous "old".
    assert_eq!(focus_runtime_identity(ptr::null_mut()), "");
}

#[test]
fn complete_runtime_id_beyond_old_24_integer_cap_accepted() {
    let array = int_vector(-7, 25, |offset| offset);
    let identity = focus_runtime_identity(array);
    unsafe { SafeArrayDestroy(array) };
    assert_eq!(identity.len(), 202);
}

#[test]
fn last_runtime_id_integer_changes_the_identity() {
    let array = int_vector(-7, 25, |offset| offset);
    let before = focus_runtime_identity(array);
    let index = 17;
    let value = 999;
    assert!(unsafe { SafeArrayPutElement(array, &index, (&value as *const i32).cast()) } >= 0);
    let after = focus_runtime_identity(array);
    unsafe { SafeArrayDestroy(array) };
    assert!(!after.is_empty() && after != before);
}

#[test]
fn wrong_array_element_type_denied() {
    let array = unsafe { SafeArrayCreateVector(VT_I8, 0, 3) };
    assert!(!array.is_null());
    let identity = focus_runtime_identity(array);
    unsafe { SafeArrayDestroy(array) };
    assert_eq!(identity, "");
}

#[test]
fn multidimensional_runtime_id_denied() {
    let dimensions = [
        SafeArrayBound {
            elements: 2,
            lower: 0,
        },
        SafeArrayBound {
            elements: 2,
            lower: 0,
        },
    ];
    let array = unsafe { SafeArrayCreate(VT_I4, 2, dimensions.as_ptr()) };
    assert!(!array.is_null());
    let identity = focus_runtime_identity(array);
    unsafe { SafeArrayDestroy(array) };
    assert_eq!(identity, "");
}

#[test]
fn empty_runtime_id_denied() {
    let array = unsafe { SafeArrayCreateVector(VT_I4, 0, 0) };
    let identity = focus_runtime_identity(array);
    if !array.is_null() {
        unsafe { SafeArrayDestroy(array) };
    }
    assert_eq!(identity, "");
}

#[test]
fn oversized_runtime_id_denied_instead_of_truncated() {
    let array = unsafe { SafeArrayCreateVector(VT_I4, 0, 257) };
    assert!(!array.is_null());
    let identity = focus_runtime_identity(array);
    unsafe { SafeArrayDestroy(array) };
    assert_eq!(identity, "");
}

#[test]
fn maximum_signed_array_index_and_negative_integer_preserved() {
    let array = unsafe { SafeArrayCreateVector(VT_I4, i32::MAX, 1) };
    assert!(!array.is_null());
    let index = i32::MAX;
    let value = -1;
    assert!(unsafe { SafeArrayPutElement(array, &index, (&value as *const i32).cast()) } >= 0);
    let identity = focus_runtime_identity(array);
    unsafe { SafeArrayDestroy(array) };
    assert_eq!(identity, "r:ffffffff");
}

// ---------------------------------------------------------------------------
// value_text_tests.cpp

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn value_case(uia: &[u16], native: &[u16], want: &[u16], verified: bool) {
    assert_eq!(logical_value_text(uia, native, verified), want);
}

#[test]
fn value_empty_rich_edit_paragraph() {
    value_case(&units("\r"), &[], &[], true);
}

#[test]
fn value_unicode_value() {
    value_case(
        &units("AgentDeskLink 日本語\r"),
        &units("AgentDeskLink 日本語"),
        &units("AgentDeskLink 日本語"),
        true,
    );
}

#[test]
fn value_intentional_final_cr_stays() {
    value_case(&units("text\r\r"), &units("text\r"), &units("text\r"), true);
}

#[test]
fn value_multiple_empty_paragraphs_stay() {
    value_case(&units("\r\r\r"), &units("\r\r"), &units("\r\r"), true);
}

#[test]
fn value_ordinary_edit_is_not_normalized() {
    value_case(&units("text\r"), &units("text"), &units("text\r"), false);
}

#[test]
fn value_native_disagreement_is_not_hidden() {
    value_case(
        &units("text\r"),
        &units("different"),
        &units("text\r"),
        true,
    );
}

#[test]
fn value_line_ending_conversion_is_not_guessed() {
    value_case(&units("a\rb\r"), &units("a\r\nb"), &units("a\rb\r"), true);
}

#[test]
fn value_no_extra_marker() {
    value_case(&units("text"), &units("text"), &units("text"), true);
}

#[test]
fn value_empty_ordinary_value() {
    value_case(&[], &[], &[], false);
}

#[test]
fn value_crlf_data_stays() {
    value_case(&units("a\r\n\r"), &units("a\r\n"), &units("a\r\n"), true);
}

#[test]
fn value_embedded_nul_is_part_of_the_value() {
    let with_marker = [u16::from(b'a'), 0, u16::from(b'b'), 0x0d];
    let native = [u16::from(b'a'), 0, u16::from(b'b')];
    value_case(&with_marker, &native, &native, true);
}

#[test]
fn value_unpaired_surrogate_remains_a_code_unit() {
    value_case(&[0xd800, 0x0d], &[0xd800], &[0xd800], true);
}

#[test]
fn value_bounded_maximum_data() {
    let mut uia = vec![u16::from(b'x'); 4096];
    let native = uia.clone();
    uia.push(0x0d);
    value_case(&uia, &native, &native, true);
}

// ---------------------------------------------------------------------------
// native_process_identity_tests.cpp (runtime half)

fn path(buffer: &[u16], length: usize) -> &[u16] {
    &buffer[..length]
}

fn module_path() -> Vec<u16> {
    let mut module = vec![0_u16; PATH_CAPACITY];
    let length = unsafe { GetModuleFileNameW(ptr::null_mut(), module.as_mut_ptr(), PATH_CAPACITY as u32) }
        as usize;
    assert!(length != 0 && length < PATH_CAPACITY);
    module.truncate(length);
    module.push(0);
    module
}

#[test]
fn retained_handle_and_pid_query_identify_the_same_executable() {
    let mut by_handle = vec![0_u16; PATH_CAPACITY];
    let mut by_pid = vec![0_u16; PATH_CAPACITY];
    let handle_length = unsafe {
        adl_uia_executable_path(GetCurrentProcess(), by_handle.as_mut_ptr(), PATH_CAPACITY)
    };
    let pid_length = unsafe {
        adl_uia_executable_path_for_pid(GetCurrentProcessId(), by_pid.as_mut_ptr(), PATH_CAPACITY)
    };
    assert!(handle_length != 0 && pid_length != 0);
    assert_eq!(path(&by_handle, handle_length), path(&by_pid, pid_length));
}

#[test]
fn file_handle_canonicalization_agrees_with_the_process_path() {
    let mut by_handle = vec![0_u16; PATH_CAPACITY];
    let mut canonical = vec![0_u16; PATH_CAPACITY];
    let handle_length = unsafe {
        adl_uia_executable_path(GetCurrentProcess(), by_handle.as_mut_ptr(), PATH_CAPACITY)
    };
    let module = module_path();
    let canonical_length =
        unsafe { adl_uia_canonical_path(module.as_ptr(), canonical.as_mut_ptr(), PATH_CAPACITY) };
    assert!(canonical_length != 0 && handle_length != 0);
    assert_eq!(
        path(&canonical, canonical_length),
        path(&by_handle, handle_length)
    );
}

#[test]
fn process_creation_filetime_is_preserved_exactly() {
    let mut created = [0_u32; 2];
    let mut exited = [0_u32; 2];
    let mut kernel = [0_u32; 2];
    let mut user = [0_u32; 2];
    let mut started = 0_u64;
    let process = unsafe { GetCurrentProcess() };
    assert!(
        unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
            != 0
    );
    assert!(unsafe { adl_uia_process_start(process, &mut started) });
    // FILETIME is { low, high }.
    assert_eq!(started, (u64::from(created[1]) << 32) | u64::from(created[0]));
}

#[test]
fn unavailable_process_clears_the_creation_time_output() {
    let mut started = 7_u64;
    assert!(!unsafe { adl_uia_process_start(ptr::null_mut(), &mut started) });
    assert_eq!(started, 0);
}

#[test]
fn unavailable_or_overflowing_paths_fail_closed() {
    let mut by_pid = vec![0_u16; PATH_CAPACITY];
    let mut by_handle = vec![0_u16; PATH_CAPACITY];
    let mut canonical = vec![0_u16; PATH_CAPACITY];
    let module = module_path();
    unsafe {
        assert_eq!(
            adl_uia_executable_path_for_pid(0, by_pid.as_mut_ptr(), PATH_CAPACITY),
            0
        );
        assert_eq!(
            adl_uia_executable_path(ptr::null_mut(), by_handle.as_mut_ptr(), PATH_CAPACITY),
            0
        );
        assert_eq!(
            adl_uia_executable_path(GetCurrentProcess(), by_handle.as_mut_ptr(), 1),
            0
        );
        assert_eq!(adl_uia_canonical_path(module.as_ptr(), canonical.as_mut_ptr(), 1), 0);
    }
}

// ---------------------------------------------------------------------------
// transport_shutdown_tests.cpp. Both tests swap process-global standard
// handles, so they are serialized and always restore the original handle.

static STD_HANDLES: Mutex<()> = Mutex::new(());

fn lock_std_handles() -> MutexGuard<'static, ()> {
    STD_HANDLES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

const FRAME: &[u8] = b"test request\n";

unsafe extern "C" fn classify(
    _frame: *const u8,
    _length: usize,
    _id: *mut u8,
    _capacity: usize,
    length: *mut usize,
) -> bool {
    unsafe { *length = 0 };
    false
}

unsafe extern "C" fn dispatch(
    context: *mut c_void,
    frame: *const u8,
    length: usize,
    oversized: bool,
) -> bool {
    let matched = !oversized
        && length == FRAME.len() - 1
        && unsafe { std::slice::from_raw_parts(frame, length) } == &FRAME[..length];
    unsafe { *context.cast::<bool>() = matched };
    // The writer stays open and sends no further data. Give the reader time to
    // enter the next synchronous pipe read before asking the pump to shut down.
    thread::sleep(Duration::from_millis(100));
    true
}

unsafe extern "C" fn cancel(context: *mut c_void, cancelled: bool) {
    unsafe { &*context.cast::<AtomicBool>() }.store(cancelled, Ordering::SeqCst);
}

fn stops_with_blocked_input() -> bool {
    let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
    if unsafe { CreatePipe(&mut read, &mut write, ptr::null_mut(), 0) } == 0 {
        return false;
    }
    let original = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut written = 0_u32;
    let size = FRAME.len() as u32;
    let ready = unsafe { SetStdHandle(STD_INPUT_HANDLE, read) } != 0
        && unsafe { WriteFile(write, FRAME.as_ptr(), size, &mut written, ptr::null_mut()) } != 0
        && written == size;
    let mut dispatched = false;
    let cancelled = AtomicBool::new(false);
    let stopped = ready
        && unsafe {
            adl_uia_serve_requests(
                classify,
                dispatch,
                (&mut dispatched as *mut bool).cast(),
                cancel,
                (&cancelled as *const AtomicBool).cast_mut().cast(),
            )
        };
    unsafe {
        SetStdHandle(STD_INPUT_HANDLE, original);
        CloseHandle(write);
        CloseHandle(read);
    }
    stopped && dispatched && cancelled.load(Ordering::SeqCst)
}

fn detects_broken_output() -> bool {
    let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
    if unsafe { CreatePipe(&mut read, &mut write, ptr::null_mut(), 0) } == 0 {
        return false;
    }
    let original = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    unsafe { CloseHandle(read) };
    let failed = unsafe { SetStdHandle(STD_OUTPUT_HANDLE, write) } != 0
        && !unsafe { adl_uia_write_response(FRAME.as_ptr(), FRAME.len() - 1) };
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, original);
        CloseHandle(write);
    }
    failed
}

#[test]
fn windows_blocked_reader_stopped() {
    let _serialized = lock_std_handles();
    assert!(stops_with_blocked_input());
}

const BROKEN_OUTPUT_CHILD: &str = "ADL_PLATFORM_TEST_BROKEN_OUTPUT_CHILD";
const BROKEN_OUTPUT_TEST: &str = "platform_tests::windows_broken_output_detected";

/// The test harness prints through the same process-global standard output
/// handle, so the swap happens in a child test process (this test re-runs
/// itself there with `--test-threads=1`) and never races the parent's harness.
#[test]
fn windows_broken_output_detected() {
    if std::env::var_os(BROKEN_OUTPUT_CHILD).is_some() {
        assert!(detects_broken_output());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", BROKEN_OUTPUT_TEST, "--test-threads=1", "--nocapture"])
        .env(BROKEN_OUTPUT_CHILD, "1")
        .output()
        .expect("child test process");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "child failed: {} {}",
        text,
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// window_capture_tests.cpp (default path) and its WIC decoder

type Com = *mut c_void;
type HResult = i32;

const IID_WIC_IMAGING_FACTORY_CLSID: Guid = Guid::from_u128(0x317d06e8_5f24_433d_bdf7_79ce68d8abc2);
const IID_WIC_IMAGING_FACTORY: Guid = Guid::from_u128(0xec5ec8a9_c395_4314_9c77_54d7a935ff70);
const GUID_WIC_PIXEL_FORMAT_32BPP_BGRA: Guid =
    Guid::from_u128(0x6fddc324_4e03_4bfe_b185_3d77768dc90f);
const CLSCTX_INPROC_SERVER: u32 = 1;
const COINIT_MULTITHREADED: u32 = 0;
const WIC_DECODE_METADATA_CACHE_ON_LOAD: u32 = 1;
const CRYPT_STRING_BASE64: u32 = 1;

// Slots of the SDK's wincodec.h C vtables (IUnknown occupies 0..=2; verified
// by listing each IWIC*Vtbl member in order).
#[repr(C)]
struct Factory {
    base: [usize; 4],
    create_decoder_from_stream:
        unsafe extern "system" fn(Com, Com, *const Guid, u32, *mut Com) -> HResult,
    before_create_format_converter: [usize; 5],
    create_format_converter: unsafe extern "system" fn(Com, *mut Com) -> HResult,
    before_create_stream: [usize; 3],
    create_stream: unsafe extern "system" fn(Com, *mut Com) -> HResult,
}

#[repr(C)]
struct Stream {
    base: [usize; 16],
    initialize_from_memory: unsafe extern "system" fn(Com, *const u8, u32) -> HResult,
}

#[repr(C)]
struct Decoder {
    base: [usize; 13],
    get_frame: unsafe extern "system" fn(Com, u32, *mut Com) -> HResult,
}

#[repr(C)]
struct Source {
    base: [usize; 3],
    get_size: unsafe extern "system" fn(Com, *mut u32, *mut u32) -> HResult,
    before_copy_pixels: [usize; 3],
    copy_pixels: unsafe extern "system" fn(Com, *const c_void, u32, u32, *mut u8) -> HResult,
}

#[repr(C)]
struct Converter {
    source: Source,
    initialize: unsafe extern "system" fn(Com, Com, *const Guid, i32, Com, f64, i32) -> HResult,
}

fn vtable<T>(object: Com) -> &'static T {
    unsafe { &**(object.cast::<*const T>()) }
}

struct Owned(Com);
impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let release = vtable::<[usize; 3]>(self.0)[2];
            let release: unsafe extern "system" fn(Com) -> u32 =
                unsafe { std::mem::transmute(release) };
            unsafe { release(self.0) };
        }
    }
}

/// A multithreaded COM apartment for the current test thread.
struct Apartment;
impl Apartment {
    fn enter() -> Self {
        assert!(unsafe { CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED) } >= 0);
        Apartment
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn decode(encoded: &str) -> Vec<u8> {
    let mut size = 0_u32;
    if unsafe {
        CryptStringToBinaryA(
            encoded.as_ptr(),
            encoded.len() as u32,
            CRYPT_STRING_BASE64,
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    } == 0
    {
        return Vec::new();
    }
    let mut bytes = vec![0_u8; size as usize];
    if unsafe {
        CryptStringToBinaryA(
            encoded.as_ptr(),
            encoded.len() as u32,
            CRYPT_STRING_BASE64,
            bytes.as_mut_ptr(),
            &mut size,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    } == 0
    {
        return Vec::new();
    }
    let ok = |result: HResult| result >= 0;
    let mut factory = ptr::null_mut();
    if !ok(unsafe {
        crate::windows_com::CoCreateInstance(
            &IID_WIC_IMAGING_FACTORY_CLSID,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_WIC_IMAGING_FACTORY,
            &mut factory,
        )
    }) {
        return Vec::new();
    }
    let factory = Owned(factory);
    let table = vtable::<Factory>(factory.0);
    let (mut stream, mut decoder, mut frame, mut convert) =
        (ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    if !ok(unsafe { (table.create_stream)(factory.0, &mut stream) }) {
        return Vec::new();
    }
    let stream = Owned(stream);
    if !ok(unsafe {
        (vtable::<Stream>(stream.0).initialize_from_memory)(stream.0, bytes.as_ptr(), size)
    }) || !ok(unsafe {
        (table.create_decoder_from_stream)(
            factory.0,
            stream.0,
            ptr::null(),
            WIC_DECODE_METADATA_CACHE_ON_LOAD,
            &mut decoder,
        )
    }) {
        return Vec::new();
    }
    let decoder = Owned(decoder);
    if !ok(unsafe { (vtable::<Decoder>(decoder.0).get_frame)(decoder.0, 0, &mut frame) }) {
        return Vec::new();
    }
    let frame = Owned(frame);
    if !ok(unsafe { (table.create_format_converter)(factory.0, &mut convert) }) {
        return Vec::new();
    }
    let convert = Owned(convert);
    let converter = vtable::<Converter>(convert.0);
    if !ok(unsafe {
        (converter.initialize)(
            convert.0,
            frame.0,
            &GUID_WIC_PIXEL_FORMAT_32BPP_BGRA,
            0, // WICBitmapDitherTypeNone
            ptr::null_mut(),
            0.0,
            0, // WICBitmapPaletteTypeCustom
        )
    }) {
        return Vec::new();
    }
    let (mut width, mut height) = (0_u32, 0_u32);
    if !ok(unsafe { (converter.source.get_size)(convert.0, &mut width, &mut height) }) {
        return Vec::new();
    }
    let mut pixels = vec![0_u8; width as usize * height as usize * 4];
    if !ok(unsafe {
        (converter.source.copy_pixels)(
            convert.0,
            ptr::null(),
            width * 4,
            pixels.len() as u32,
            pixels.as_mut_ptr(),
        )
    }) {
        return Vec::new();
    }
    pixels
}

fn sample_pixels() -> WindowPixels {
    let mut pixels = WindowPixels {
        bounds: [-10, 20, -6, 23],
        width: 4,
        height: 3,
        bgra: vec![255; 48],
        captured_at: String::new(),
    };
    for pixel in pixels.bgra.chunks_exact_mut(4) {
        pixel[0] = 191;
        pixel[1] = 67;
        pixel[2] = 23;
    }
    pixels
}

/// Encodes the sample frame with a mask that starts inside it and extends far
/// beyond its bounds, then decodes the PNG back to BGRA.
fn masked_sample() -> Vec<u8> {
    let mut pixels = sample_pixels();
    let mut encoded = String::new();
    let status = encode_window_pixels(&mut pixels, &[[-9, 21, 9000, 9000]], &mut encoded);
    assert!(status.code.is_none(), "{}", status.message);
    decode(&encoded)
}

#[test]
fn com_apartment_initializes() {
    let _apartment = Apartment::enter();
}

#[test]
fn png_encode_with_negative_origin_and_oversized_mask_succeeds() {
    let _apartment = Apartment::enter();
    let mut pixels = sample_pixels();
    let mut encoded = String::new();
    assert!(
        encode_window_pixels(&mut pixels, &[[-9, 21, 9000, 9000]], &mut encoded)
            .code
            .is_none()
    );
    assert!(!encoded.is_empty());
}

#[test]
fn png_decodes_to_the_frame_size() {
    let _apartment = Apartment::enter();
    assert_eq!(masked_sample().len(), 48);
}

#[test]
fn png_pixel_outside_mask_keeps_its_blue_channel() {
    let _apartment = Apartment::enter();
    let decoded = masked_sample();
    assert_eq!(decoded.len(), 48);
    assert_eq!(decoded[0], 191);
}

#[test]
fn png_masked_pixel_is_black() {
    let _apartment = Apartment::enter();
    let decoded = masked_sample();
    assert_eq!(decoded.len(), 48);
    assert_eq!(decoded[4 * 5], 0);
}

#[test]
fn png_masked_pixel_is_opaque() {
    let _apartment = Apartment::enter();
    let decoded = masked_sample();
    assert_eq!(decoded.len(), 48);
    assert_eq!(decoded[4 * 5 + 3], 255);
}

#[test]
fn png_pixel_left_of_mask_in_masked_row_is_unmasked() {
    let _apartment = Apartment::enter();
    let decoded = masked_sample();
    assert_eq!(decoded.len(), 48);
    assert_eq!(decoded[4 * 4], 191);
}

#[test]
fn oversized_width_is_rejected_and_output_cleared() {
    let _apartment = Apartment::enter();
    let mut invalid = WindowPixels {
        width: 4097,
        height: 1,
        ..WindowPixels::default()
    };
    let mut encoded = String::from("old");
    assert!(encode_window_pixels(&mut invalid, &[], &mut encoded)
        .code
        .is_some());
    assert!(encoded.is_empty());
}

#[test]
fn short_pixel_buffer_reports_resource_limit_and_clears_output() {
    let _apartment = Apartment::enter();
    let mut short_pixels = sample_pixels();
    short_pixels.bgra.pop();
    let mut encoded = String::from("old");
    let status = encode_window_pixels(&mut short_pixels, &[], &mut encoded);
    assert_eq!(status.code, Some("E_RESOURCE_LIMIT"));
    assert_eq!(status.message, "invalid bounded capture buffer");
    assert!(encoded.is_empty());
}

#[test]
fn mask_outside_frame_geometry_reports_resource_limit_and_clears_output() {
    let _apartment = Apartment::enter();
    let mut mismatched = sample_pixels();
    mismatched.bounds[2] = 100;
    let mut encoded = String::from("old");
    let status = encode_window_pixels(&mut mismatched, &[[-9, 21, 90, 22]], &mut encoded);
    assert_eq!(status.code, Some("E_RESOURCE_LIMIT"));
    assert_eq!(status.message, "invalid capture mask geometry");
    assert!(encoded.is_empty());
}

/// The closed-target half of the live fixture check: a target that is no
/// longer live is refused before any window or capture API is touched, so no
/// real window is needed.
unsafe extern "C" fn never_live(_generation: *const c_void) -> bool {
    false
}

#[test]
fn closed_target_fails_with_not_found_and_leaves_no_pixels() {
    let mut pixels = sample_pixels();
    pixels.captured_at = "old".into();
    let generation = AtomicBool::new(true);
    let status = unsafe {
        read_window_pixels(
            ptr::null_mut(),
            never_live,
            (&generation as *const AtomicBool).cast(),
            &mut pixels,
        )
    };
    assert_eq!(status.code, Some("E_TARGET_NOT_FOUND"));
    assert_eq!(status.message, "capture target is not live");
    assert!(pixels.bgra.is_empty());
    assert_eq!((pixels.width, pixels.height), (0, 0));
    assert!(pixels.captured_at.is_empty());
}

// ---------------------------------------------------------------------------
// native_process_identity_tests.cpp / window_capture_abi.cpp: SDK vtable slots
// of the structs that platform tests can reach. SLOT(table, member, n) of the
// C++ becomes `offset_of!(Struct, field) == n * size_of::<usize>()`.

const POINTER: usize = size_of::<usize>();

macro_rules! slot {
    ($table:ty, $member:ident, $position:expr) => {
        assert_eq!(
            offset_of!($table, $member),
            $position * POINTER,
            concat!(stringify!($table), "::", stringify!($member))
        );
    };
}

#[test]
fn uia_automation_vtable_slots_match_sdk() {
    slot!(uia_read::Automation, compare_elements, 3);
    slot!(uia_read::Automation, get_element_from_window, 6);
    slot!(uia_read::Automation, get_element_from_point, 7);
    slot!(uia_read::Automation, get_focused_element, 8);
    slot!(uia_read::Automation, get_raw_view_walker, 16);
}

#[test]
fn uia_element_vtable_slots_match_sdk() {
    slot!(uia_read::Element, runtime_id, 4);
    slot!(uia_read::Element, pattern_as, 14);
    slot!(uia_read::Element, pattern, 16);
    slot!(uia_read::Element, process_id, 20);
    slot!(uia_read::Element, control_type, 21);
    slot!(uia_read::Element, name, 23);
    slot!(uia_read::Element, has_keyboard_focus, 26);
    slot!(uia_read::Element, enabled, 28);
    slot!(uia_read::Element, automation_id, 29);
    slot!(uia_read::Element, password, 35);
    slot!(uia_read::Element, offscreen, 38);
    slot!(uia_read::Element, bounds, 43);
}

#[test]
fn com_and_winrt_capture_slots_match_sdk() {
    slot!(wgc::Unknown, release, 2);
    slot!(wgc::Item, get_size, 7);
    slot!(wgc::SessionStatics, is_supported, 6);
    slot!(wgc::PoolStatic2, create_free_threaded, 6);
    slot!(wgc::Pool, try_get_frame, 7);
    slot!(wgc::Pool, create_session, 10);
    slot!(wgc::Session, start, 6);
    slot!(wgc::Session2, put_capture_cursor, 7);
    slot!(wgc::Close, close, 6);
    slot!(wgc::Frame, get_surface, 6);
    slot!(wgc::Frame, get_content_size, 8);
}

#[test]
fn d3d11_slots_match_sdk() {
    slot!(wgc::Device, create_texture, 5);
    slot!(wgc::Texture, get_desc, 10);
    slot!(wgc::Context, map, 14);
    slot!(wgc::Context, unmap, 15);
    slot!(wgc::Context, copy_region, 46);
    slot!(wgc::Context, flush, 111);
}

#[test]
fn wic_decoder_vtable_slots_match_sdk() {
    // The decoder used by this module's tests; slots from wincodec.h.
    slot!(Factory, create_decoder_from_stream, 4);
    slot!(Factory, create_format_converter, 10);
    slot!(Factory, create_stream, 14);
    slot!(Stream, initialize_from_memory, 16);
    slot!(Decoder, get_frame, 13);
    assert_eq!(offset_of!(Source, get_size), 3 * POINTER);
    assert_eq!(offset_of!(Source, copy_pixels), 7 * POINTER);
    assert_eq!(offset_of!(Converter, initialize), 8 * POINTER);
}

#[test]
fn sdk_struct_sizes_match() {
    assert_eq!(size_of::<wgc::TextureDesc>(), 44);
    assert_eq!(size_of::<wgc::Box3d>(), 24);
    assert_eq!(size_of::<wgc::Mapped>(), POINTER + 8);
    assert_eq!(size_of::<uia_read::Point>(), 2 * size_of::<i32>());
    assert_eq!(size_of::<u16>(), 2); // sizeof(wchar_t)
}
