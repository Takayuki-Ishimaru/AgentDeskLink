use super::{
    adl_uia_capture_copy_bgra, adl_uia_capture_geometry_matches, checked_bgra_size, CaptureRect,
};
use crate::windows_com::Guid;
use std::{ffi::c_void, mem::size_of, ptr};

type Raw = *mut c_void;
type HResult = i32;
type Out = *mut Raw;
type ObjectMethod = unsafe extern "system" fn(Raw, Out) -> HResult;
type StatusMethod = unsafe extern "system" fn(Raw) -> HResult;

const ITEM_INTEROP: Guid = Guid::from_u128(0x3628e81b_3cac_4c60_b7f4_23ce0e0c3356);
const CAPTURE_ITEM: Guid = Guid::from_u128(0x79c3f95b_31f7_4ec2_a464_632ef5d30760);
const SESSION_STATICS: Guid = Guid::from_u128(0x2224a540_5974_49aa_b232_0882536f4cb5);
const SESSION2: Guid = Guid::from_u128(0x2c39ae40_7d2e_5044_804e_8b6799d4cf9e);
const POOL_STATICS2: Guid = Guid::from_u128(0x589b103f_6bbc_5df5_a991_02e28b3b66d5);
const DXGI_DEVICE: Guid = Guid::from_u128(0x54ec77fa_1377_44e6_8c32_88fd5f44c84c);
const DIRECT3D_DEVICE: Guid = Guid::from_u128(0xa37624ab_8d5f_4650_9d3e_9eae3d9bc670);
const DXGI_ACCESS: Guid = Guid::from_u128(0xa9b3d012_3df2_4ee3_b8d1_8695f457d3c1);
const TEXTURE2D: Guid = Guid::from_u128(0x6f15aaf2_d208_4e89_9ab4_489535d34f9c);
const CLOSABLE: Guid = Guid::from_u128(0x30d5a829_7fa4_4026_83bb_d75bae4ea99e);

const ITEM_CLASS: &str = "Windows.Graphics.Capture.GraphicsCaptureItem";
const SESSION_CLASS: &str = "Windows.Graphics.Capture.GraphicsCaptureSession";
const POOL_CLASS: &str = "Windows.Graphics.Capture.Direct3D11CaptureFramePool";
const ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;
const DXGI_UNSUPPORTED: i32 = 0x887a_0004_u32 as i32;
const DXGI_STILL_DRAWING: i32 = 0x887a_000a_u32 as i32;
const BGRA_UNORM: u32 = 87;
const CAPTURE_TIMEOUT_MS: u64 = 1500;

// WinRT interfaces extend IInspectable (six slots), while D3D11 and
// interop interfaces extend IUnknown (three slots). The SDK contract checks
// the positions of every interface member used here.
#[repr(C)]
pub(crate) struct Unknown {
    pub(crate) query: unsafe extern "system" fn(Raw, *const Guid, Out) -> HResult,
    pub(crate) add_ref: usize,
    pub(crate) release: unsafe extern "system" fn(Raw) -> u32,
}

#[repr(C)]
struct ItemInterop {
    base: Unknown,
    create_for_window: unsafe extern "system" fn(Raw, Raw, *const Guid, Out) -> HResult,
}

#[repr(C)]
pub(crate) struct Item {
    pub(crate) base: [usize; 7],
    pub(crate) get_size: unsafe extern "system" fn(Raw, *mut Size) -> HResult,
}

#[repr(C)]
pub(crate) struct SessionStatics {
    pub(crate) base: [usize; 6],
    pub(crate) is_supported: unsafe extern "system" fn(Raw, *mut u8) -> HResult,
}

#[repr(C)]
pub(crate) struct PoolStatic2 {
    pub(crate) base: [usize; 6],
    pub(crate) create_free_threaded: unsafe extern "system" fn(Raw, Raw, i32, i32, Size, Out) -> HResult,
}

#[repr(C)]
pub(crate) struct Pool {
    pub(crate) base: [usize; 7],
    pub(crate) try_get_frame: ObjectMethod,
    pub(crate) frame_event: [usize; 2],
    pub(crate) create_session: unsafe extern "system" fn(Raw, Raw, Out) -> HResult,
}

#[repr(C)]
pub(crate) struct Session {
    pub(crate) base: [usize; 6],
    pub(crate) start: StatusMethod,
}

#[repr(C)]
pub(crate) struct Session2 {
    pub(crate) base: [usize; 7],
    pub(crate) put_capture_cursor: unsafe extern "system" fn(Raw, u8) -> HResult,
}

#[repr(C)]
pub(crate) struct Close {
    pub(crate) base: [usize; 6],
    pub(crate) close: StatusMethod,
}

#[repr(C)]
pub(crate) struct Frame {
    pub(crate) base: [usize; 6],
    pub(crate) get_surface: ObjectMethod,
    pub(crate) system_time: usize,
    pub(crate) get_content_size: unsafe extern "system" fn(Raw, *mut Size) -> HResult,
}

#[repr(C)]
struct DxgiAccess {
    base: Unknown,
    get_interface: unsafe extern "system" fn(Raw, *const Guid, Out) -> HResult,
}

#[repr(C)]
pub(crate) struct Device {
    pub(crate) base: [usize; 5],
    pub(crate) create_texture: unsafe extern "system" fn(Raw, *const TextureDesc, Raw, Out) -> HResult,
}

#[repr(C)]
pub(crate) struct Texture {
    pub(crate) base: [usize; 10],
    pub(crate) get_desc: unsafe extern "system" fn(Raw, *mut TextureDesc),
}

#[repr(C)]
pub(crate) struct Context {
    pub(crate) base: [usize; 14],
    pub(crate) map: unsafe extern "system" fn(Raw, Raw, u32, u32, u32, *mut Mapped) -> HResult,
    pub(crate) unmap: unsafe extern "system" fn(Raw, Raw, u32),
    pub(crate) before_copy_region: [usize; 30],
    pub(crate) copy_region: unsafe extern "system" fn(Raw, Raw, u32, u32, u32, u32, Raw, u32, *const Box3d),
    pub(crate) through_clear_state: [usize; 64],
    pub(crate) flush: unsafe extern "system" fn(Raw),
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Size {
    width: i32,
    height: i32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct TextureDesc {
    width: u32,
    height: u32,
    mip_levels: u32,
    array_size: u32,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    usage: u32,
    bind_flags: u32,
    cpu_access: u32,
    misc_flags: u32,
}

#[repr(C)]
pub(crate) struct Box3d {
    left: u32,
    top: u32,
    front: u32,
    right: u32,
    bottom: u32,
    back: u32,
}

#[repr(C)]
pub(crate) struct Mapped {
    data: Raw,
    row_pitch: u32,
    depth_pitch: u32,
}

#[repr(C)]
#[derive(Default)]
struct SystemTime {
    year: u16,
    month: u16,
    weekday: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    millisecond: u16,
}

#[link(name = "runtimeobject")]
extern "system" {
    fn RoInitialize(kind: u32) -> HResult;
    fn RoUninitialize();
    fn RoGetActivationFactory(class: Raw, iid: *const Guid, factory: Out) -> HResult;
    fn WindowsCreateString(text: *const u16, length: u32, output: Out) -> HResult;
    fn WindowsDeleteString(text: Raw) -> HResult;
}

#[link(name = "d3d11")]
extern "system" {
    fn D3D11CreateDevice(
        adapter: Raw,
        driver: u32,
        software: Raw,
        flags: u32,
        levels: *const u32,
        level_count: u32,
        sdk: u32,
        device: Out,
        selected_level: *mut u32,
        context: Out,
    ) -> HResult;
    fn CreateDirect3D11DeviceFromDXGIDevice(device: Raw, output: Out) -> HResult;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(window: Raw, attribute: u32, output: Raw, bytes: u32) -> HResult;
}

#[link(name = "user32")]
extern "system" {
    fn IsWindow(window: Raw) -> i32;
    fn IsWindowVisible(window: Raw) -> i32;
    fn IsIconic(window: Raw) -> i32;
}

extern "system" {
    fn GetTickCount64() -> u64;
    fn GetSystemTime(time: *mut SystemTime);
    fn Sleep(milliseconds: u32);
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStatus {
    Ok,
    Backend,
    NotLive,
    Unsupported,
    BoundsLimit,
    GeometryMismatch,
    Closed,
    FrameTimeout,
    Resized,
    ReadbackTimeout,
    MovedOrClosed,
    Denied,
}

type CaptureResult<T> = Result<T, CaptureStatus>;

fn status(code: HResult) -> CaptureResult<()> {
    match code {
        ACCESS_DENIED => Err(CaptureStatus::Denied),
        code if code < 0 => Err(CaptureStatus::Backend),
        _ => Ok(()),
    }
}

struct Runtime;
impl Runtime {
    fn initialize() -> CaptureResult<Self> {
        const RO_INIT_MULTITHREADED: u32 = 1;
        if unsafe { RoInitialize(RO_INIT_MULTITHREADED) } < 0 {
            return Err(CaptureStatus::Backend);
        }
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

struct Com(Raw);
impl Com {
    fn acquire(call: impl FnOnce(Out) -> HResult) -> CaptureResult<Self> {
        Self::optional(call)?.ok_or(CaptureStatus::Backend)
    }

    fn optional(call: impl FnOnce(Out) -> HResult) -> CaptureResult<Option<Self>> {
        let mut output = Self(ptr::null_mut());
        status(call(&mut output.0))?;
        Ok((!output.0.is_null()).then_some(output))
    }

    fn query(&self, iid: &Guid) -> CaptureResult<Self> {
        Self::acquire(|output| unsafe { (self.vtable::<Unknown>().query)(self.0, iid, output) })
    }

    // The caller must identify the exact interface for this COM pointer.
    unsafe fn vtable<T>(&self) -> &T {
        unsafe { &**self.0.cast::<*const T>() }
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { (self.vtable::<Unknown>().release)(self.0) };
        }
    }
}

struct Closable {
    object: Com,
}
impl Drop for Closable {
    fn drop(&mut self) {
        if let Ok(closable) = self.object.query(&CLOSABLE) {
            unsafe { (closable.vtable::<Close>().close)(closable.0) };
        }
    }
}

struct Mapping<'a> {
    context: &'a Com,
    texture: &'a Com,
    mapped: Mapped,
}
impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        unsafe { (self.context.vtable::<Context>().unmap)(self.context.0, self.texture.0, 0) };
    }
}

fn factory(class: &str, iid: &Guid) -> CaptureResult<Com> {
    let text: Vec<u16> = class.encode_utf16().collect();
    let mut hstring = ptr::null_mut();
    status(unsafe { WindowsCreateString(text.as_ptr(), text.len() as u32, &mut hstring) })?;
    let result = Com::acquire(|output| unsafe { RoGetActivationFactory(hstring, iid, output) });
    unsafe { WindowsDeleteString(hstring) };
    result
}

fn device_context() -> CaptureResult<(Com, Com)> {
    const DRIVER_HARDWARE: u32 = 1;
    const DRIVER_WARP: u32 = 5;
    const BGRA_SUPPORT: u32 = 0x20;
    const SDK_VERSION: u32 = 7;
    let mut last = DXGI_UNSUPPORTED;
    for driver in [DRIVER_HARDWARE, DRIVER_WARP] {
        if last != DXGI_UNSUPPORTED {
            break;
        }
        let mut device = Com(ptr::null_mut());
        let mut context = Com(ptr::null_mut());
        last = unsafe {
            D3D11CreateDevice(
                ptr::null_mut(),
                driver,
                ptr::null_mut(),
                BGRA_SUPPORT,
                ptr::null(),
                0,
                SDK_VERSION,
                &mut device.0,
                ptr::null_mut(),
                &mut context.0,
            )
        };
        if last >= 0 && !device.0.is_null() && !context.0.is_null() {
            return Ok((device, context));
        }
    }
    Err(CaptureStatus::Backend)
}

type StillOwned = unsafe extern "C" fn(*const c_void) -> bool;
type ReservePixels = unsafe extern "C" fn(Raw, usize) -> *mut u8;

struct Window {
    hwnd: Raw,
    is_owned: StillOwned,
    ownership: *const c_void,
}

impl Window {
    fn live(&self) -> bool {
        unsafe {
            (self.is_owned)(self.ownership)
                && IsWindow(self.hwnd) != 0
                && IsWindowVisible(self.hwnd) != 0
                && IsIconic(self.hwnd) == 0
        }
    }

    fn bounds(&self) -> CaptureResult<CaptureRect> {
        const EXTENDED_FRAME_BOUNDS: u32 = 9;
        let mut bounds = CaptureRect::default();
        let result = unsafe {
            DwmGetWindowAttribute(
                self.hwnd,
                EXTENDED_FRAME_BOUNDS,
                (&mut bounds as *mut CaptureRect).cast(),
                size_of::<CaptureRect>() as u32,
            )
        };
        if result < 0 {
            return Err(CaptureStatus::Backend);
        }
        Ok(bounds)
    }

    fn check_deadline(&self, deadline: u64, timeout: CaptureStatus) -> CaptureResult<()> {
        if !self.live() {
            return Err(CaptureStatus::Closed);
        }
        if unsafe { GetTickCount64() } >= deadline {
            return Err(timeout);
        }
        Ok(())
    }
}

fn capture_frame(window: &Window, pool: &Com, deadline: u64) -> CaptureResult<Com> {
    loop {
        window.check_deadline(deadline, CaptureStatus::FrameTimeout)?;
        if let Some(frame) =
            Com::optional(|out| unsafe { (pool.vtable::<Pool>().try_get_frame)(pool.0, out) })?
        {
            return Ok(frame);
        }
        unsafe { Sleep(5) };
    }
}

fn readback<'a>(
    window: &Window,
    context: &'a Com,
    texture: &'a Com,
    deadline: u64,
) -> CaptureResult<Mapping<'a>> {
    const MAP_READ: u32 = 1;
    const MAP_DO_NOT_WAIT: u32 = 0x10_0000;
    loop {
        window.check_deadline(deadline, CaptureStatus::ReadbackTimeout)?;
        let mut mapped = Mapped {
            data: ptr::null_mut(),
            row_pitch: 0,
            depth_pitch: 0,
        };
        let code = unsafe {
            (context.vtable::<Context>().map)(
                context.0,
                texture.0,
                0,
                MAP_READ,
                MAP_DO_NOT_WAIT,
                &mut mapped,
            )
        };
        if code != DXGI_STILL_DRAWING {
            status(code)?;
            return Ok(Mapping {
                context,
                texture,
                mapped,
            });
        }
        unsafe { Sleep(5) };
    }
}

fn timestamp() -> CaptureResult<[u8; 24]> {
    let mut time = SystemTime::default();
    unsafe { GetSystemTime(&mut time) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        time.year, time.month, time.day, time.hour, time.minute, time.second, time.millisecond
    )
    .as_bytes()
    .try_into()
    .map_err(|_| CaptureStatus::Backend)
}

#[repr(C)]
pub struct CaptureMetadata {
    pub(crate) bounds: CaptureRect,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) time: [u8; 24],
}

fn capture(window: Window, reserve: ReservePixels, output: Raw) -> CaptureResult<CaptureMetadata> {
    if !window.live() {
        return Err(CaptureStatus::NotLive);
    }
    let _runtime = Runtime::initialize()?;
    let session_factory = factory(SESSION_CLASS, &SESSION_STATICS)?;
    let mut supported = 0;
    status(unsafe {
        (session_factory.vtable::<SessionStatics>().is_supported)(session_factory.0, &mut supported)
    })?;
    if supported == 0 {
        return Err(CaptureStatus::Unsupported);
    }
    let bounds = window.bounds()?;
    let (device, context) = device_context()?;
    let dxgi = device
        .query(&DXGI_DEVICE)
        .map_err(|_| CaptureStatus::Backend)?;
    let inspectable =
        Com::acquire(|out| unsafe { CreateDirect3D11DeviceFromDXGIDevice(dxgi.0, out) })?;
    let winrt_device = inspectable.query(&DIRECT3D_DEVICE)?;
    let item_factory = factory(ITEM_CLASS, &ITEM_INTEROP)?;
    let item = Com::acquire(|out| unsafe {
        (item_factory.vtable::<ItemInterop>().create_for_window)(
            item_factory.0,
            window.hwnd,
            &CAPTURE_ITEM,
            out,
        )
    })?;
    let mut size = Size::default();
    status(unsafe { (item.vtable::<Item>().get_size)(item.0, &mut size) })?;
    let (width, height) = (size.width as u32, size.height as u32);
    let length = checked_bgra_size(width, height).ok_or(CaptureStatus::BoundsLimit)?;
    // Redaction coordinates must match the actual physical capture pixels.
    if !adl_uia_capture_geometry_matches(bounds, width, height) {
        return Err(CaptureStatus::GeometryMismatch);
    }
    let pool_factory = factory(POOL_CLASS, &POOL_STATICS2)?;
    let pool = Closable {
        object: Com::acquire(|out| unsafe {
            (pool_factory.vtable::<PoolStatic2>().create_free_threaded)(
                pool_factory.0,
                winrt_device.0,
                BGRA_UNORM as i32,
                1,
                size,
                out,
            )
        })?,
    };
    let session = Closable {
        object: Com::acquire(|out| unsafe {
            (pool.object.vtable::<Pool>().create_session)(pool.object.0, item.0, out)
        })?,
    };
    let session2 = session.object.query(&SESSION2)?;
    status(unsafe { (session2.vtable::<Session2>().put_capture_cursor)(session2.0, 0) })?;
    let deadline = unsafe { GetTickCount64() }.saturating_add(CAPTURE_TIMEOUT_MS);
    status(unsafe { (session.object.vtable::<Session>().start)(session.object.0) })?;
    let frame = capture_frame(&window, &pool.object, deadline)?;
    let mut frame_size = Size::default();
    status(unsafe { (frame.vtable::<Frame>().get_content_size)(frame.0, &mut frame_size) })?;
    if frame_size != size {
        return Err(CaptureStatus::Resized);
    }
    let surface =
        Com::acquire(|out| unsafe { (frame.vtable::<Frame>().get_surface)(frame.0, out) })?;
    let access = surface.query(&DXGI_ACCESS)?;
    let source = Com::acquire(|out| unsafe {
        (access.vtable::<DxgiAccess>().get_interface)(access.0, &TEXTURE2D, out)
    })?;
    let mut desc = TextureDesc::default();
    unsafe { (source.vtable::<Texture>().get_desc)(source.0, &mut desc) };
    if desc.width < width || desc.height < height || desc.format != BGRA_UNORM {
        return Err(CaptureStatus::Backend);
    }
    const USAGE_STAGING: u32 = 3;
    const CPU_ACCESS_READ: u32 = 0x2_0000;
    let desc = TextureDesc {
        width,
        height,
        mip_levels: 1,
        array_size: 1,
        format: BGRA_UNORM,
        sample_count: 1,
        usage: USAGE_STAGING,
        cpu_access: CPU_ACCESS_READ,
        ..TextureDesc::default()
    };
    let staging = Com::acquire(|out| unsafe {
        (device.vtable::<Device>().create_texture)(device.0, &desc, ptr::null_mut(), out)
    })?;
    let region = Box3d {
        left: 0,
        top: 0,
        front: 0,
        right: width,
        bottom: height,
        back: 1,
    };
    unsafe {
        let vtable = context.vtable::<Context>();
        (vtable.copy_region)(context.0, staging.0, 0, 0, 0, 0, source.0, 0, &region);
        (vtable.flush)(context.0);
    }
    let mapped = readback(&window, &context, &staging, deadline)?;
    let pixels = unsafe { reserve(output, length) };
    let copied = unsafe {
        adl_uia_capture_copy_bgra(
            mapped.mapped.data.cast(),
            mapped.mapped.row_pitch as usize,
            width,
            height,
            pixels,
            length,
        )
    };
    if !copied {
        return Err(CaptureStatus::Backend);
    }
    if !window.live() || window.bounds() != Ok(bounds) {
        return Err(CaptureStatus::MovedOrClosed);
    }
    Ok(CaptureMetadata {
        bounds,
        width,
        height,
        time: timestamp()?,
    })
}

/// # Safety
/// Callback contexts must be valid for this synchronous capture. The pixel
/// sink returns a writable disjoint buffer of exactly the requested length.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_read_window_pixels(
    hwnd: Raw,
    is_owned: StillOwned,
    ownership: *const c_void,
    reserve: ReservePixels,
    output: Raw,
    metadata: &mut CaptureMetadata,
) -> CaptureStatus {
    match capture(
        Window {
            hwnd,
            is_owned,
            ownership,
        },
        reserve,
        output,
    ) {
        Ok(result) => {
            *metadata = result;
            CaptureStatus::Ok
        }
        Err(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_d3d_struct_sizes_match_sdk() {
        assert_eq!(size_of::<CaptureMetadata>(), 48);
        assert_eq!(size_of::<TextureDesc>(), 44);
        assert_eq!(size_of::<Box3d>(), 24);
        assert_eq!(size_of::<Mapped>(), size_of::<usize>() + 8);
        assert_eq!(size_of::<SystemTime>(), 16);
        assert_eq!(size_of::<Context>(), 112 * size_of::<usize>());
    }
}
