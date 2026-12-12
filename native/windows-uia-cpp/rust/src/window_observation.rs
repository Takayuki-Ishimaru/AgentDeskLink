use crate::{
    native_identity::adl_uia_executable_path_for_pid,
    uia_read::{adl_uia_read_element_bounds, Raw},
};
use std::{ffi::c_void, mem::size_of, slice};

pub(crate) type Window = *mut c_void;

const PATH_CAPACITY: usize = 4096;
const GW_OWNER: u32 = 4;
const TITLE_CAPACITY: usize = 512;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
pub struct Metadata {
    pub(crate) bounds: [i32; 4],
    pub(crate) title: [u16; TITLE_CAPACITY],
    pub(crate) title_length: u32,
    pub(crate) minimized: bool,
}

#[repr(u32)]
pub enum MetadataStatus {
    Ok,
    Bounds,
    Displays,
}

#[link(name = "user32")]
extern "system" {
    fn EnumWindows(callback: unsafe extern "system" fn(Window, isize) -> i32, data: isize) -> i32;
    fn IsWindowVisible(window: Window) -> i32;
    fn GetWindow(window: Window, command: u32) -> Window;
    fn GetWindowThreadProcessId(window: Window, pid: *mut u32) -> u32;
    fn GetWindowTextW(window: Window, title: *mut u16, length: i32) -> i32;
    fn GetWindowRect(window: Window, bounds: &mut Rect) -> i32;
    fn IsIconic(window: Window) -> i32;
    fn EnumDisplayMonitors(
        dc: Raw,
        clip: *const Rect,
        visit: unsafe extern "system" fn(Raw, Raw, *mut Rect, isize) -> i32,
        context: isize,
    ) -> i32;
    fn GetMonitorInfoW(monitor: Raw, info: &mut MonitorInfo) -> i32;
}

extern "C" {
    fn _wcsicmp(a: *const u16, b: *const u16) -> i32;
}

struct Candidates<'a> {
    path: *const u16,
    all_apps: bool,
    only_pid: u32,
    windows: &'a mut [Window],
    count: usize,
}

unsafe extern "system" fn collect(window: Window, data: isize) -> i32 {
    let search = unsafe { &mut *(data as *mut Candidates<'_>) };
    if search.count >= search.windows.len()
        || unsafe { IsWindowVisible(window) } == 0
        || !unsafe { GetWindow(window, GW_OWNER) }.is_null()
    {
        return 1;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    if pid == 0 || (search.only_pid != 0 && search.only_pid != pid) {
        return 1;
    }
    let mut executable = [0_u16; PATH_CAPACITY];
    let size =
        unsafe { adl_uia_executable_path_for_pid(pid, executable.as_mut_ptr(), executable.len()) };
    if size == 0 {
        return 1;
    }
    executable[size] = 0;
    if !search.all_apps && unsafe { _wcsicmp(executable.as_ptr(), search.path) } != 0 {
        return 1;
    }
    search.windows[search.count] = window;
    search.count += 1;
    1
}

/// Retains the first output.len() matching windows in native enumeration order.
/// The caller passes one extra slot when it needs to detect overflow.
pub(crate) unsafe fn enumerate(
    path: *const u16,
    all_apps: bool,
    only_pid: u32,
    output: &mut [Window],
) -> (bool, usize) {
    if (!all_apps && path.is_null()) || output.is_empty() {
        return (false, 0);
    }
    let mut search = Candidates {
        path,
        all_apps,
        only_pid,
        windows: output,
        count: 0,
    };
    let enumerated = unsafe { EnumWindows(collect, &mut search as *mut Candidates<'_> as isize) };
    (enumerated != 0, search.count)
}

/// # Safety
/// The restricted path is NUL-terminated and the caller retains the supplied
/// output slots through synchronous window enumeration.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_enumerate_windows(
    path: *const u16,
    all_apps: bool,
    only_pid: u32,
    output: *mut Window,
    capacity: usize,
    count: &mut usize,
) -> bool {
    *count = 0;
    if output.is_null() || capacity == 0 || capacity > isize::MAX as usize / size_of::<Window>() {
        return false;
    }
    let (enumerated, found) =
        unsafe { enumerate(path, all_apps, only_pid, slice::from_raw_parts_mut(output, capacity)) };
    *count = found;
    enumerated
}

struct MonitorSearch {
    window: Rect,
    ordinal: u32,
    matched: Vec<u32>,
}

unsafe extern "system" fn collect_monitor(monitor: Raw, _: Raw, _: *mut Rect, data: isize) -> i32 {
    let state = unsafe { &mut *(data as *mut MonitorSearch) };
    let mut info = MonitorInfo {
        size: size_of::<MonitorInfo>() as u32,
        monitor: Rect::default(),
        work: Rect::default(),
        flags: 0,
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return 0;
    }
    if state.window.intersects(info.monitor) {
        state.matched.push(state.ordinal);
    }
    state.ordinal += 1;
    1
}

type DisplaySink = unsafe extern "C" fn(Raw, *const u32, usize);

/// Window/element are borrowed on the active UIA thread. The display list
/// is valid for the duration of the synchronous output callback.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_window_metadata(
    window: Window,
    element: Raw,
    metadata: &mut Metadata,
    displays: DisplaySink,
    context: Raw,
) -> MetadataStatus {
    metadata.title_length = unsafe {
        GetWindowTextW(window, metadata.title.as_mut_ptr(), TITLE_CAPACITY as i32)
    }
    .max(0) as u32;
    let mut bounds = Rect::default();
    if unsafe { GetWindowRect(window, &mut bounds) } == 0 {
        return MetadataStatus::Bounds;
    }
    let mut physical = [0_i32; 4];
    if unsafe { adl_uia_read_element_bounds(element, &mut physical) } >= 0
        && physical[2] > physical[0]
        && physical[3] > physical[1]
    {
        bounds = Rect {
            left: physical[0],
            top: physical[1],
            right: physical[2],
            bottom: physical[3],
        };
    }
    metadata.bounds = [bounds.left, bounds.top, bounds.right, bounds.bottom];
    metadata.minimized = unsafe { IsIconic(window) } != 0;
    let mut search = MonitorSearch {
        window: bounds,
        ordinal: 0,
        matched: Vec::new(),
    };
    if unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            collect_monitor,
            &mut search as *mut MonitorSearch as isize,
        )
    } == 0
    {
        return MetadataStatus::Displays;
    }
    unsafe { displays(context, search.matched.as_ptr(), search.matched.len()) };
    MetadataStatus::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_membership_uses_overlapping_signed_physical_pixels() {
        let window = Rect {left: -10,top: 20,right: 10,bottom: 60};
        assert!(window.intersects(Rect {left: -100,top: 0,right: 0,bottom: 100}));
        assert!(!window.intersects(Rect {left: -100,top: 0,right: -10,bottom: 100}));
        assert!(!window.intersects(Rect {left: 0,top: 60,right: 100,bottom: 100}));
        assert_eq!(size_of::<MonitorInfo>(), 40);
        assert_eq!(size_of::<Metadata>(), 1048);
    }
}
