//! Windows UIA backend: exact process/window binding, read-only snapshots and
//! pattern-only semantic mutations by default. Physical input requires the
//! separate trusted interactive_desktop lease and current observation proof
//! (see `uia_interactive`).

use crate::application_lifecycle::{
    adl_uia_application_create, adl_uia_application_destroy, adl_uia_application_pid,
    adl_uia_application_run, Application, ResultState, Stage, Status as LifeStatus,
};
use crate::input_host::{no_held_input, InputLease, InputMonitor};
use crate::interactive::{adl_uia_interactive_config, InputSurface, SwipeBackend};
use crate::interactive_json;
use crate::json::{object, Json};
use crate::native_identity::adl_uia_canonical_path;
use crate::protocol::{
    broad_target_enumeration, is_consequential_text, is_sensitive_text, new_opaque_handle,
    ActionRequest, ApplicationResult, Backend, ControlsTable, ElemInfo, FocusProbe, Session,
    SnapshotResult, Status, TargetObservation, MAX_TARGETS, MAX_TREE_NODES,
};
use crate::retained_targets::{
    adl_uia_bound_capture_context, adl_uia_bound_destroy, adl_uia_bound_generation_live,
    adl_uia_bound_pid, adl_uia_bound_revalidate, adl_uia_bound_root, adl_uia_bound_window_live,
    adl_uia_retained_bind, adl_uia_retained_create, adl_uia_retained_destroy,
    adl_uia_retained_prune, adl_uia_retained_refresh, BindingStatus, BoundWindow,
    RetainedObservation, RetainedRegistry,
};
use crate::uia_connection::{adl_uia_ensure_automation, ComRef, UiaInitStatus};
use crate::uia_focus::{
    adl_uia_human_focus_sample, adl_uia_human_focus_start, adl_uia_human_focus_stop,
    adl_uia_sample_current_focus, FocusSample, FocusStatus, HumanFocus,
};
use crate::uia_patterns::{adl_uia_pattern_dispatch, adl_uia_read_element_value, PatternResult};
use crate::uia_read::{
    adl_uia_compare_elements, adl_uia_get_focused_element, adl_uia_get_pattern,
    adl_uia_get_raw_tree_walker, adl_uia_read_element_bounds, adl_uia_read_element_integer,
    adl_uia_read_element_text, runtime_id, Raw,
};
use crate::uia_tree::{adl_uia_scan_tree, TreeResult};
use crate::value_text::logical_value_text;
use crate::window_capture::{encode_window_pixels, read_window_pixels, WindowPixels};
use crate::window_observation::{
    adl_uia_enumerate_windows, adl_uia_window_metadata, Metadata, MetadataStatus,
};
use crate::windows_com::Guid;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub(crate) use crate::uia_interactive::{InputConfirmation, InputProof};

// ---- raw Win32 / OLE ---------------------------------------------------

pub(crate) type Out = *mut Raw;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Point {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

#[repr(C)]
pub(crate) struct Variant {
    vt: u16,
    reserved: [u16; 3],
    value: [u64; 2],
}

impl Variant {
    pub(crate) fn zeroed() -> Self {
        Self { vt: 0, reserved: [0; 3], value: [0; 2] }
    }
    pub(crate) fn vt(&self) -> u16 {
        self.vt
    }
    pub(crate) fn bool_value(&self) -> i16 {
        (self.value[0] & 0xffff) as i16
    }
}

pub(crate) unsafe fn variant_init(variant: *mut Variant) {
    unsafe { VariantInit(variant) };
}

pub(crate) unsafe fn variant_clear(variant: *mut Variant) {
    unsafe { VariantClear(variant) };
}

pub(crate) fn bstr_length(value: *mut u16) -> usize {
    unsafe { SysStringLen(value) as usize }
}

#[allow(clashing_extern_declarations)]
#[link(name = "user32")]
extern "system" {
    pub(crate) fn GetForegroundWindow() -> Raw;
    pub(crate) fn GetWindowThreadProcessId(window: Raw, pid: *mut u32) -> u32;
    fn GetClassNameW(window: Raw, text: *mut u16, count: i32) -> i32;
    fn SendMessageTimeoutW(
        window: Raw,
        message: u32,
        wparam: usize,
        lparam: isize,
        flags: u32,
        timeout: u32,
        result: *mut usize,
    ) -> isize;
    pub(crate) fn GetCursorPos(point: *mut Point) -> i32;
    pub(crate) fn WindowFromPoint(point: Point) -> Raw;
    pub(crate) fn GetAncestor(window: Raw, flags: u32) -> Raw;
    pub(crate) fn IsChild(parent: Raw, child: Raw) -> i32;
    pub(crate) fn GetGUIThreadInfo(thread: u32, info: *mut GuiThreadInfo) -> i32;
    fn SetProcessDpiAwarenessContext(context: isize) -> i32;
    fn GetThreadDpiAwarenessContext() -> isize;
    fn AreDpiAwarenessContextsEqual(a: isize, b: isize) -> i32;
}

#[repr(C)]
pub(crate) struct GuiThreadInfo {
    pub(crate) size: u32,
    pub(crate) flags: u32,
    pub(crate) active: Raw,
    pub(crate) focus: Raw,
    pub(crate) capture: Raw,
    pub(crate) menu_owner: Raw,
    pub(crate) move_size: Raw,
    pub(crate) caret: Raw,
    pub(crate) caret_rect: Rect,
}

#[link(name = "kernel32")]
extern "system" {
    pub(crate) fn GetTickCount64() -> u64;
    pub(crate) fn Sleep(milliseconds: u32);
}

#[link(name = "dwmapi")]
extern "system" {
    pub(crate) fn DwmGetWindowAttribute(window: Raw, attribute: u32, value: *mut c_void, size: u32) -> i32;
}

#[link(name = "oleaut32")]
extern "system" {
    fn SysStringLen(value: *mut u16) -> u32;
    pub(crate) fn SysFreeString(value: *mut u16);
    fn VariantInit(variant: *mut Variant);
    fn VariantClear(variant: *mut Variant) -> i32;
    fn SafeArrayGetLBound(array: Raw, dim: u32, bound: *mut i32) -> i32;
    fn SafeArrayGetUBound(array: Raw, dim: u32, bound: *mut i32) -> i32;
    fn SafeArrayGetElement(array: Raw, indices: *mut i32, value: *mut c_void) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: Raw, flags: u32) -> i32;
    fn CoUninitialize();
}

pub(crate) const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

pub(crate) fn make_per_monitor_aware_v2() -> bool {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
            return true;
        }
        AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ) != 0
    }
}

/// COM multithreaded apartment for the request thread.
pub(crate) struct ComApartment;
impl ComApartment {
    pub(crate) fn enter() -> Option<Self> {
        (unsafe { CoInitializeEx(ptr::null_mut(), 0) } >= 0).then_some(Self)
    }
}
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Calls the COM method at `index` of `object`'s vtable.
pub(crate) unsafe fn method<F: Copy>(object: Raw, index: usize) -> F {
    let table = unsafe { *object.cast::<*const usize>() };
    unsafe { std::mem::transmute_copy(&*table.add(index)) }
}

/// Acquires an interface through a method that fills one output pointer.
pub(crate) fn acquire(call: impl FnOnce(Out) -> i32) -> Option<ComRef> {
    let mut out = ComRef(ptr::null_mut());
    let hr = call(&mut out.0);
    (hr >= 0 && !out.0.is_null()).then_some(out)
}


const SLOT_NATIVE_WINDOW_HANDLE: usize = 36;
const SLOT_TOGGLE_STATE: usize = 4;
const SLOT_SELECTION_ITEM_SELECTED: usize = 6;

pub(crate) const UIA_TEXT_PATTERN_ID: i32 = 10014;
pub(crate) const UIA_VALUE_PATTERN_ID: i32 = 10002;
const UIA_TOGGLE_PATTERN_ID: i32 = 10015;
const UIA_SELECTION_ITEM_PATTERN_ID: i32 = 10010;
pub(crate) const UIA_IS_TEXT_PATTERN_AVAILABLE: i32 = 30040;
const UIA_MENU_BAR_CONTROL_TYPE: i32 = 50010;

pub(crate) const IID_TEXT_PATTERN: Guid = Guid::from_u128(0x32eba289_3583_42c9_9c59_3b6d9a1e9b6a);
pub(crate) const IID_VALUE_PATTERN: Guid = Guid::from_u128(0xa94cd8b1_0844_4cd6_9d2d_640537ab39e9);
const IID_TOGGLE_PATTERN: Guid = Guid::from_u128(0x94cf8058_9b8d_4ab9_8bfd_4cd0a33c8c70);
const IID_SELECTION_ITEM_PATTERN: Guid = Guid::from_u128(0xa8efa66a_0fda_421a_9194_38021f3578ea);
const CLSID_CUIAUTOMATION8: Guid = Guid::from_u128(0xe22ad333_b25f_460c_83d0_0581107395c9);
const IID_IUIAUTOMATION2: Guid = Guid::from_u128(0x34723aff_0c9d_49d0_9896_7ab52df8cd8a);
const IID_IUNKNOWN: Guid = Guid::from_u128(0x00000000_0000_0000_c000_000000000046);

// Element integer properties understood by adl_uia_read_element_integer.
pub(crate) const PROP_PROCESS_ID: u8 = 0;
pub(crate) const PROP_CONTROL_TYPE: u8 = 1;
pub(crate) const PROP_ENABLED: u8 = 2;
pub(crate) const PROP_PASSWORD: u8 = 3;
pub(crate) const PROP_KEYBOARD_FOCUS: u8 = 4;
pub(crate) const PROP_OFFSCREEN: u8 = 5;

pub(crate) fn read_int(element: Raw, property: u8) -> Result<i32, i32> {
    let mut value = 0;
    let hr = unsafe { adl_uia_read_element_integer(element, property, &mut value) };
    if hr >= 0 {
        Ok(value)
    } else {
        Err(hr)
    }
}

pub(crate) fn element_bounds(element: Raw) -> Option<Rect> {
    let mut bounds = [0_i32; 4];
    if unsafe { adl_uia_read_element_bounds(element, &mut bounds) } < 0 {
        return None;
    }
    Some(Rect {
        left: bounds[0],
        top: bounds[1],
        right: bounds[2],
        bottom: bounds[3],
    })
}

pub(crate) fn same_element(automation: Raw, a: Raw, b: Raw) -> Option<bool> {
    let mut same = 0;
    (unsafe { adl_uia_compare_elements(automation, a, b, &mut same) } >= 0).then_some(same != 0)
}

fn bstr_units<'a>(value: *mut u16) -> &'a [u16] {
    if value.is_null() {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(value, SysStringLen(value) as usize) }
}

fn bstr_to_utf8(value: *mut u16) -> String {
    if value.is_null() {
        return String::new();
    }
    let units = bstr_units(value);
    if units.len() > 4096 {
        return "[oversize]".to_owned();
    }
    String::from_utf16_lossy(units)
}

pub(crate) fn to_wide(text: &str) -> Vec<u16> {
    if text.is_empty() || text.contains('\0') {
        return Vec::new();
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.len() > 4096 {
        return Vec::new();
    }
    wide
}

fn role_name(id: i32) -> &'static str {
    match id {
        50000 => "button",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "hyperlink",
        50007 => "listitem",
        50009 => "menu",
        50011 => "menuitem",
        50013 => "radiobutton",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50018 => "tab",
        50019 => "tabitem",
        50020 => "text",
        50021 => "toolbar",
        50023 => "tree",
        50024 => "treeitem",
        50032 => "window",
        50033 => "pane",
        50026 => "group",
        50030 => "document",
        50029 => "dataitem",
        _ => "unknown",
    }
}

pub(crate) fn role_of(id: i32) -> String {
    role_name(id).to_owned()
}

unsafe extern "C" fn text_sink(context: Raw, value: *mut u16) -> bool {
    let out = unsafe { &mut *context.cast::<String>() };
    *out = bstr_to_utf8(value);
    out != "[oversize]"
}

pub(crate) fn try_text_of(element: Raw, property: u8, out: &mut String) -> bool {
    unsafe { adl_uia_read_element_text(element, property, text_sink, (out as *mut String).cast()) }
}

fn logical_value_of(element: Raw, value: *mut u16) -> String {
    if value.is_null() {
        return String::new();
    }
    let observed = bstr_units(value);
    if observed.len() > 4097 {
        return "[oversize]".to_owned();
    }
    let mut logical = observed.to_vec();
    if observed.last() == Some(&13) {
        let mut native: isize = 0;
        let fetched = unsafe {
            method::<unsafe extern "system" fn(Raw, *mut isize) -> i32>(element, SLOT_NATIVE_WINDOW_HANDLE)(
                element,
                &mut native,
            )
        } >= 0;
        if fetched && native != 0 {
            if let Ok(process_id) = read_int(element, PROP_PROCESS_ID) {
                let window = native as Raw;
                let mut native_pid = 0_u32;
                unsafe { GetWindowThreadProcessId(window, &mut native_pid) };
                let mut class = [0_u16; 64];
                let length = unsafe { GetClassNameW(window, class.as_mut_ptr(), 64) };
                let name = String::from_utf16_lossy(&class[..length.max(0) as usize]);
                let rich = native_pid == process_id as u32
                    && length > 0
                    && ["RICHEDIT50W", "RichEdit20W", "RichEdit20A", "RICHEDIT"]
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(&name));
                if rich {
                    const WM_GETTEXT: u32 = 0x000d;
                    const SMTO_ABORTIFHUNG_BLOCK: u32 = 3;
                    let mut text = [0_u16; 4098];
                    let mut count = 0_usize;
                    let sent = unsafe {
                        SendMessageTimeoutW(
                            window,
                            WM_GETTEXT,
                            4098,
                            text.as_mut_ptr() as isize,
                            SMTO_ABORTIFHUNG_BLOCK,
                            50,
                            &mut count,
                        )
                    };
                    if sent != 0 && count < 4098 {
                        logical = logical_value_text(observed, &text[..count], true);
                    }
                }
            }
        }
    }
    if logical.len() > 4096 {
        return "[oversize]".to_owned();
    }
    String::from_utf16_lossy(&logical)
}

struct ValueOutput {
    element: Raw,
    value: String,
}

unsafe extern "C" fn value_sink(context: Raw, value: *mut u16) -> bool {
    let state = unsafe { &mut *context.cast::<ValueOutput>() };
    state.value = logical_value_of(state.element, value);
    true
}

pub(crate) fn value_of(element: Raw) -> String {
    let mut state = ValueOutput {
        element,
        value: String::new(),
    };
    unsafe { adl_uia_read_element_value(element, value_sink, (&mut state as *mut ValueOutput).cast()) };
    state.value
}

pub(crate) fn pattern_of(element: Raw, id: i32, iid: &Guid) -> Option<ComRef> {
    let mut value: Raw = ptr::null_mut();
    let found = unsafe { adl_uia_get_pattern(element, id, iid, &mut value) };
    found.then(|| ComRef(value)).filter(|pattern| !pattern.0.is_null())
}

pub(crate) fn raw_tree_walker(automation: Raw) -> Option<ComRef> {
    let mut walker: Raw = ptr::null_mut();
    let found = unsafe { adl_uia_get_raw_tree_walker(automation, &mut walker) };
    found.then(|| ComRef(walker)).filter(|walker| !walker.0.is_null())
}

pub(crate) fn focused_element(automation: Raw) -> Option<ComRef> {
    let mut element: Raw = ptr::null_mut();
    let found = unsafe { adl_uia_get_focused_element(automation, &mut element) };
    found.then(|| ComRef(element)).filter(|element| !element.0.is_null())
}

/// Retains an extra reference to a borrowed element.
pub(crate) fn retain(element: Raw) -> ComRef {
    let borrowed = std::mem::ManuallyDrop::new(ComRef(element));
    unsafe { borrowed.retain() }
}

// Visitor result codes and traversal modes of adl_uia_scan_tree.
pub(crate) const VISIT_CONTINUE: u8 = 0;
pub(crate) const VISIT_DONT_PUBLISH_CHILDREN: u8 = 1;
pub(crate) const VISIT_PRUNE: u8 = 2;
pub(crate) const VISIT_STOP: u8 = 3;
pub(crate) const MODE_DEPTH_FIRST: u8 = 0;
pub(crate) const MODE_BREADTH_FIRST: u8 = 1;
pub(crate) const MODE_ANCESTORS: u8 = 2;

pub(crate) fn scan_ui_tree<F: FnMut(Raw, bool) -> u8>(
    walker: Raw,
    root: Raw,
    mode: u8,
    limit: usize,
    mut visit: F,
) -> TreeResult {
    unsafe extern "C" fn bridge<F: FnMut(Raw, bool) -> u8>(context: Raw, element: Raw, hidden: bool) -> u8 {
        unsafe { (*context.cast::<F>())(element, hidden) }
    }
    unsafe {
        adl_uia_scan_tree(
            walker,
            root,
            mode,
            limit,
            bridge::<F>,
            (&mut visit as *mut F).cast(),
        )
    }
}

fn identity_of(element: Raw) -> String {
    if let Ok(id) = unsafe { runtime_id(element) } {
        if !id.0.is_null() {
            let (mut low, mut high) = (0_i32, -1_i32);
            unsafe {
                SafeArrayGetLBound(id.0, 1, &mut low);
                SafeArrayGetUBound(id.0, 1, &mut high);
            }
            let mut out = String::from("r:");
            let mut index = low;
            while index <= high && index - low < 24 {
                let mut value = 0_i32;
                if unsafe { SafeArrayGetElement(id.0, &mut index, (&mut value as *mut i32).cast()) } >= 0 {
                    out.push_str(&format!("{:08x}", value as u32));
                }
                index += 1;
            }
            if out.len() > 2 {
                return out;
            }
        }
    }
    format!("p:0x{:x}", element as usize)
}

// ---- backend state -----------------------------------------------------

pub(crate) struct Identity {
    pub(crate) element: ComRef,
    pub(crate) token: String,
}

/// Per opened session state: its own process handle and root element, so one
/// session closing never releases another session's resources.
pub(crate) struct SessionState {
    pub(crate) input_lease: Option<InputLease>,
    pub(crate) lease_human_sequence: u64,
    pub(crate) input_proof: InputProof,
    pub(crate) confirmation: InputConfirmation,
    pub(crate) pid: u32,
    pub(crate) bound: *mut BoundWindow,
    pub(crate) visual_epoch: String,
    pub(crate) visual_bounds: Rect,
    pub(crate) root: Raw, // borrowed from `bound`
    pub(crate) by_identity: HashMap<String, ComRef>,
    pub(crate) identities: HashMap<String, Identity>,
    pub(crate) previous_identities: HashMap<String, Identity>,
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.root = ptr::null_mut();
        self.by_identity.clear();
        self.identities.clear();
        self.previous_identities.clear();
        if !self.bound.is_null() {
            unsafe { adl_uia_bound_destroy(self.bound) };
        }
    }
}

pub(crate) fn state_of(session: &mut Session) -> Option<&mut SessionState> {
    session.state.as_mut()?.downcast_mut::<SessionState>()
}

/// Launch-time facts, taken only from our own command line; the caller of the
/// protocol can never supply a PID or an OS handle.
pub(crate) struct LaunchConfig {
    pub(crate) app_id: String,
    pub(crate) input_cancelled: Arc<AtomicBool>,
    pub(crate) interactive_config: Json,
    pub(crate) visual_enabled: bool,
    pub(crate) lifecycle_enabled: bool,
    pub(crate) allow_all: bool,
    pub(crate) all_apps: bool,
    pub(crate) restrict_targets: bool,
    pub(crate) operation_mode: String,
    pub(crate) app_path: String,
}

pub(crate) struct WindowsBackend {
    pub(crate) app_id: String,
    pub(crate) visual_enabled: bool,
    pub(crate) lifecycle_enabled: bool,
    pub(crate) allow_all: bool,
    pub(crate) all_apps: bool,
    pub(crate) restrict_targets: bool,
    pub(crate) tier: bool,
    human_probe: *mut HumanFocus,
    application: *mut Application,
    pub(crate) interactive_enabled: bool,
    pub(crate) input_leased: Cell<bool>,
    pub(crate) input_surfaces: Vec<InputSurface>,
    pub(crate) input_monitor: InputMonitor,
    pub(crate) input_cancelled: Arc<AtomicBool>,
    want_path: Vec<u16>, // canonical executable path, NUL terminated
    automation: RefCell<(ComRef, ComRef)>, // (application object, IUIAutomation2)
    targets: *mut RetainedRegistry,
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        if !self.targets.is_null() {
            unsafe { adl_uia_retained_destroy(self.targets) };
        }
        *self.automation.borrow_mut() = (ComRef(ptr::null_mut()), ComRef(ptr::null_mut()));
        if !self.human_probe.is_null() {
            unsafe { adl_uia_human_focus_stop(self.human_probe) };
        }
        if !self.application.is_null() {
            unsafe { adl_uia_application_destroy(self.application) };
        }
    }
}

fn canonical_path(path: &[u16]) -> Vec<u16> {
    let mut input = path.to_vec();
    input.push(0);
    let mut canonical = vec![0_u16; 4096];
    let length = unsafe { adl_uia_canonical_path(input.as_ptr(), canonical.as_mut_ptr(), 4096) };
    canonical.truncate(length);
    canonical
}

fn binding_status(status: BindingStatus) -> Status {
    use BindingStatus as Code;
    let not_found = |message: &'static str| Status::fail("E_TARGET_NOT_FOUND", message);
    match status {
        Code::Ok => Status::ok(),
        Code::CandidateClosed => not_found("candidate window closed"),
        Code::CannotOpenIdentity => not_found("cannot open the target process identity"),
        Code::UnverifiedCandidate => not_found("target process identity could not be verified"),
        Code::RootUnavailable => not_found("cannot resolve the target root element"),
        Code::WatchLimit => Status::fail("E_RESOURCE_LIMIT", "window lifetime watch limit"),
        Code::TokenUnavailable => Status::fail("E_INTERNAL", "could not allocate an opaque root token"),
        Code::NotInRegistry => not_found("selected target is not in the native registry"),
        Code::SelectedRootChanged => not_found("selected root generation changed"),
        Code::SelectedWindowGone => not_found("selected target window is gone"),
        Code::SelectedProcessChanged => not_found("selected target process identity changed"),
        Code::SelectedAutomationChanged => not_found("selected target root element changed"),
        Code::CannotOpenProcess => not_found("cannot open the target process"),
        Code::ProcessGenerationChanged => not_found("selected process generation changed"),
        Code::DestroyedBeforeBind => not_found("window destroyed before bind"),
        Code::InvalidSession => Status::fail("E_SESSION_INVALID", "no bound root element"),
        Code::Retired => not_found("window generation retired"),
        Code::ProcessExited => not_found("target process exited"),
        Code::ProcessIdentityChanged => not_found("target process identity changed"),
        Code::WindowIdentityChanged => not_found("target window handle no longer belongs to the process"),
        Code::HiddenOrMinimized => {
            Status::fail("E_UNSUPPORTED_ACTION", "minimized windows cannot be observed or mutated")
        }
        Code::AutomationChanged => not_found("target root automation element changed"),
    }
}

struct PatternReadback<'a> {
    element: Raw,
    expected: &'a str,
}

unsafe extern "C" fn readback_matches(context: Raw, value: *mut u16) -> bool {
    let readback = unsafe { &*context.cast::<PatternReadback>() };
    logical_value_of(readback.element, value) == readback.expected
}

unsafe extern "C" fn focus_sequence(context: Raw) -> u64 {
    unsafe {
        crate::native_input_monitor::adl_uia_input_monitor_sequence(
            context.cast::<crate::native_input_monitor::Monitor>(),
            1,
        )
    }
}

fn project_focus(status: FocusStatus, sample: &FocusSample, out: &mut FocusProbe) -> Status {
    let fail = |message: &'static str| Status::fail("E_FOCUS_PROBE", message);
    match status {
        FocusStatus::Ok => {
            out.foreground = sample.foreground;
            out.cursor_x = i64::from(sample.cursor_x);
            out.cursor_y = i64::from(sample.cursor_y);
            out.input_sequence = sample.input_sequence;
            out.focus_identity = String::from_utf8_lossy(&sample.identity[..sample.length]).into_owned();
            Status::ok()
        }
        FocusStatus::WindowUnavailable => fail("cannot sample the foreground window"),
        FocusStatus::CursorUnavailable => fail("cannot sample the cursor position"),
        FocusStatus::ElementUnavailable => fail("cannot sample the focused UI Automation element"),
        FocusStatus::IdentityUnavailable => fail("cannot establish a complete focused element identity"),
        FocusStatus::NativeFocusUnavailable => fail("cannot sample the focused native window"),
        FocusStatus::HumanDesktopChanged => fail("human input desktop changed"),
        FocusStatus::HumanNativeUnavailable => fail("human native focus unavailable"),
        FocusStatus::HumanElementUnavailable => fail("human UIA focus unavailable"),
        FocusStatus::HumanIdentityUnavailable => fail("human focus identity unavailable"),
        FocusStatus::TimedOut => fail("human focus probe timed out"),
        FocusStatus::HumanProbeUnavailable => fail("human probe unavailable"),
    }
}

impl WindowsBackend {
    /// `None` when the launch configuration cannot be honoured.
    pub(crate) fn create(config: &LaunchConfig) -> Option<Self> {
        let canonical = canonical_path(&to_wide(&config.app_path));
        if canonical.is_empty() {
            return None;
        }
        let mut surfaces = [unsafe { std::mem::zeroed::<InputSurface>() }; 16];
        let mut enabled = false;
        let mut count = 0_usize;
        let wire = interactive_json::wire(&config.interactive_config);
        let parsed = unsafe {
            adl_uia_interactive_config(
                wire,
                interactive_json::read,
                surfaces.as_mut_ptr(),
                surfaces.len(),
                &mut enabled,
                &mut count,
            )
        };
        let mut backend = Self {
            app_id: config.app_id.clone(),
            visual_enabled: config.visual_enabled && !config.lifecycle_enabled,
            lifecycle_enabled: config.lifecycle_enabled,
            allow_all: config.allow_all,
            all_apps: config.all_apps,
            restrict_targets: config.restrict_targets,
            tier: config.operation_mode == "standard" || config.operation_mode == "ask",
            human_probe: ptr::null_mut(),
            application: ptr::null_mut(),
            interactive_enabled: enabled,
            input_leased: Cell::new(false),
            input_surfaces: surfaces[..count.min(16)].to_vec(),
            input_monitor: InputMonitor::new(),
            input_cancelled: Arc::clone(&config.input_cancelled),
            want_path: {
                let mut path = canonical.clone();
                path.push(0);
                path
            },
            automation: RefCell::new((ComRef(ptr::null_mut()), ComRef(ptr::null_mut()))),
            targets: ptr::null_mut(),
        };
        if !parsed || (backend.interactive_enabled && !backend.visual_enabled) {
            return None;
        }
        let monitor_started = backend.input_monitor.start();
        if backend.interactive_enabled && !monitor_started {
            return None;
        }
        if config.lifecycle_enabled {
            if !crate::lifecycle_desktop::adl_uia_on_lifecycle_desktop() || backend.interactive_enabled {
                return None;
            }
            let mut path = canonical.clone();
            path.push(0);
            backend.application = unsafe { adl_uia_application_create(path.as_ptr(), path.len()) };
            if backend.application.is_null() {
                return None;
            }
            backend.human_probe =
                unsafe { adl_uia_human_focus_start(&CLSID_CUIAUTOMATION8, &IID_IUIAUTOMATION2) };
            if backend.human_probe.is_null() {
                return None;
            }
        }
        backend.targets = unsafe { adl_uia_retained_create(canonical.as_ptr(), canonical.len()) };
        if backend.targets.is_null() {
            return None;
        }
        Some(backend)
    }

    pub(crate) fn automation(&self) -> Raw {
        self.automation.borrow().1 .0
    }

    /// One IUIAutomation2 object per helper process, created on the MTA thread
    /// that also serves requests. AutoSetFocus must be off before use.
    pub(crate) fn ensure_uia(&self) -> Status {
        let mut slot = self.automation.borrow_mut();
        let mut app: Raw = ptr::null_mut();
        let mut automation: Raw = ptr::null_mut();
        let status = unsafe {
            adl_uia_ensure_automation(
                &CLSID_CUIAUTOMATION8,
                &IID_IUNKNOWN,
                &IID_IUIAUTOMATION2,
                slot.1 .0,
                &mut app,
                &mut automation,
            )
        };
        match status {
            UiaInitStatus::Ok => {
                if !automation.is_null() {
                    *slot = (ComRef(app), ComRef(automation));
                }
                Status::ok()
            }
            UiaInitStatus::AutomationUnavailable => {
                Status::fail("E_UIA_INIT", "UI Automation is unavailable on this host")
            }
            UiaInitStatus::InterfaceUnavailable => Status::fail("E_UIA_INIT", "IUIAutomation2 is unavailable"),
            UiaInitStatus::CannotDisableFocus => Status::fail("E_UIA_INIT", "cannot disable UIA AutoSetFocus"),
            _ => Status::fail("E_UIA_INIT", "UIA AutoSetFocus verification failed"),
        }
    }

    fn sample_node(
        &self,
        ss: &mut SessionState,
        element: Raw,
        out: &mut Vec<ElemInfo>,
        nonclient_menu: bool,
    ) -> u8 {
        let mut info = ElemInfo::default();
        let runtime = identity_of(element);
        let reused = ss.previous_identities.get(&runtime).and_then(|prior| {
            same_element(self.automation(), prior.element.0, element)
                .filter(|same| *same)
                .map(|_| prior.token.clone())
        });
        info.identity = reused.unwrap_or_else(new_opaque_handle);
        if info.identity.is_empty() {
            return VISIT_STOP;
        }
        ss.identities.insert(
            runtime,
            Identity {
                element: retain(element),
                token: info.identity.clone(),
            },
        );
        let control_type = read_int(element, PROP_CONTROL_TYPE);
        let enabled = read_int(element, PROP_ENABLED);
        let password = read_int(element, PROP_PASSWORD);
        let process_id = read_int(element, PROP_PROCESS_ID);
        match process_id {
            Ok(pid) if pid as u32 == ss.pid => {}
            _ => return VISIT_PRUNE,
        }
        info.role = role_of(*control_type.as_ref().unwrap_or(&0));
        let name_ok = try_text_of(element, 0, &mut info.name);
        let id_ok = try_text_of(element, 1, &mut info.automation_id);
        // Win32's non-client system-menu proxy recreates its virtual menu item on
        // every read. It is window chrome, not an application control. Keep counting
        // and traversing its raw nodes, but issue no actionable/public handles for
        // that exact branch; otherwise an unchanged form is permanently stale.
        let system_menu = nonclient_menu
            || (control_type.is_ok()
                && id_ok
                && control_type == Ok(UIA_MENU_BAR_CONTROL_TYPE)
                && info.automation_id == "SystemMenuBar");
        info.enabled = matches!(enabled, Ok(value) if value != 0);
        info.is_password = matches!(password, Ok(value) if value != 0);
        info.sensitive = !name_ok
            || !id_ok
            || control_type.is_err()
            || enabled.is_err()
            || password.is_err()
            || info.is_password
            || info.name == "[oversize]"
            || info.automation_id == "[oversize]"
            || is_sensitive_text(&info.name)
            || is_sensitive_text(&info.automation_id);
        if !info.is_password && !info.sensitive {
            info.value = value_of(element);
            if info.value == "[oversize]" || is_sensitive_text(&info.value) {
                info.sensitive = true;
            }
        }
        if let Some(toggle) = pattern_of(element, UIA_TOGGLE_PATTERN_ID, &IID_TOGGLE_PATTERN) {
            let mut state = 2; // ToggleState_Indeterminate
            let hr = unsafe {
                method::<unsafe extern "system" fn(Raw, *mut i32) -> i32>(toggle.0, SLOT_TOGGLE_STATE)(
                    toggle.0, &mut state,
                )
            };
            if hr >= 0 && state != 2 {
                info.has_checked = true;
                info.checked = state == 1;
            }
        }
        if let Some(item) = pattern_of(element, UIA_SELECTION_ITEM_PATTERN_ID, &IID_SELECTION_ITEM_PATTERN) {
            let mut selected = 0;
            let hr = unsafe {
                method::<unsafe extern "system" fn(Raw, *mut i32) -> i32>(item.0, SLOT_SELECTION_ITEM_SELECTED)(
                    item.0,
                    &mut selected,
                )
            };
            if hr >= 0 {
                info.has_selected = true;
                info.selected = selected != 0;
            }
        }
        if !system_menu {
            ss.by_identity.insert(info.identity.clone(), retain(element));
            out.push(info);
        }
        if system_menu {
            VISIT_DONT_PUBLISH_CHILDREN
        } else {
            VISIT_CONTINUE
        }
    }

    pub(crate) fn verify_unique_live_element(
        &self,
        ss: &SessionState,
        target: Raw,
        automation_id: &str,
        expected_role: &str,
    ) -> Status {
        let Some(walker) = raw_tree_walker(self.automation()) else {
            return Status::fail("E_UIA_INIT", "cannot create a raw-view walker");
        };
        let mut matches = 0;
        let mut exact = false;
        let mut status = Status::ok();
        let broad = self.allow_all || self.tier;
        let automation = self.automation();
        let result = scan_ui_tree(walker.0, ss.root, MODE_BREADTH_FIRST, MAX_TREE_NODES, |current, _| {
            let mut stop = |code: &'static str, message: &'static str| {
                status = Status::fail(code, message);
                VISIT_STOP
            };
            let Ok(process_id) = read_int(current, PROP_PROCESS_ID) else {
                return stop("E_UIA_READ_FAILED", "cannot verify element process identity");
            };
            if process_id as u32 != ss.pid {
                return VISIT_PRUNE;
            }
            let mut current_id = String::new();
            if !try_text_of(current, 1, &mut current_id) {
                return stop("E_UIA_READ_FAILED", "cannot establish all control identities");
            }
            let Ok(current_type) = read_int(current, PROP_CONTROL_TYPE) else {
                return stop("E_UIA_READ_FAILED", "cannot establish all control types");
            };
            if current_id == automation_id && role_name(current_type) == expected_role {
                let Some(same) = same_element(automation, target, current) else {
                    return stop("E_UIA_READ_FAILED", "cannot compare the retained control");
                };
                // Broader policies rely on the retained UIA identity even if the provider repeats an AutomationId.
                if !broad || same {
                    matches += 1;
                }
                if same {
                    exact = true;
                }
            }
            VISIT_CONTINUE
        });
        match result {
            TreeResult::Stopped => status,
            TreeResult::BoundExceeded => Status::fail(
                "E_STALE_ELEMENT",
                "bounded tree scan cannot establish unique element identity",
            ),
            TreeResult::Complete => {
                if matches != 1 || !exact {
                    Status::fail("E_STALE_ELEMENT", "element is stale or its AutomationId is not unique")
                } else {
                    Status::ok()
                }
            }
            _ => Status::fail("E_UIA_READ_FAILED", "cannot establish the full control tree"),
        }
    }

    fn observe_window(&self, window: Raw, root: Raw, observation: &mut TargetObservation) -> Status {
        unsafe extern "C" fn collect(context: Raw, ordinals: *const u32, count: usize) {
            let ids = unsafe { &mut *context.cast::<Vec<String>>() };
            for index in 0..count {
                ids.push(format!("display_{}", unsafe { *ordinals.add(index) }));
            }
        }
        let mut metadata: Metadata = unsafe { std::mem::zeroed() };
        let mut ids: Vec<String> = Vec::new();
        let read = unsafe {
            adl_uia_window_metadata(window, root, &mut metadata, collect, (&mut ids as *mut Vec<String>).cast())
        };
        observation.display_ids = ids;
        match read {
            MetadataStatus::Bounds => {
                return Status::fail("E_UIA_READ_FAILED", "cannot read the window rectangle")
            }
            MetadataStatus::Displays => {
                return Status::fail("E_UIA_READ_FAILED", "cannot enumerate the displays under the window")
            }
            MetadataStatus::Ok => {}
        }
        let length = (metadata.title_length as usize).min(metadata.title.len());
        observation.label = String::from_utf16_lossy(&metadata.title[..length]);
        observation.x = i64::from(metadata.bounds[0]);
        observation.y = i64::from(metadata.bounds[1]);
        observation.width = i64::from(metadata.bounds[2]) - observation.x;
        observation.height = i64::from(metadata.bounds[3]) - observation.y;
        observation.minimized = metadata.minimized;
        Status::ok()
    }

    fn refresh_retained(&self, window: Raw, all_apps: bool, observed: &mut RetainedObservation) -> Status {
        unsafe extern "C" fn make_token(_: Raw, output: *mut u8, length: usize) -> bool {
            let token = format!("r-{}", new_opaque_handle());
            if token.len() != length {
                return false;
            }
            unsafe { ptr::copy_nonoverlapping(token.as_ptr(), output, length) };
            true
        }
        let status = unsafe {
            adl_uia_retained_refresh(
                &mut *self.targets,
                self.automation(),
                window,
                all_apps,
                make_token,
                ptr::null_mut(),
                observed,
            )
        };
        binding_status(status)
    }

    fn prune_retained(&self, live: &[Raw]) {
        unsafe { adl_uia_retained_prune(&mut *self.targets, live.as_ptr(), live.len()) };
    }

    pub(crate) fn probe_focus(&self, out: &mut FocusProbe) -> Status {
        if !self.input_monitor.healthy() {
            return Status::fail("E_FOCUS_PROBE", "human input monitor unavailable");
        }
        if self.lifecycle_enabled {
            let mut sample: FocusSample = unsafe { std::mem::zeroed() };
            let status = unsafe { adl_uia_human_focus_sample(self.human_probe, &mut sample) };
            let projected = project_focus(status, &sample, out);
            if projected.is_ok() {
                out.input_sequence = self.input_monitor.physical_sequence();
            }
            return projected;
        }
        let mut sample: FocusSample = unsafe { std::mem::zeroed() };
        let status = unsafe {
            adl_uia_sample_current_focus(
                self.automation(),
                focus_sequence,
                self.input_monitor.as_ptr().cast_mut().cast(),
                &mut sample,
            )
        };
        project_focus(status, &sample, out)
    }

    /// Full-tree traversal with mask geometry for every editable or sensitive control.
    fn capture_masks(
        &self,
        session: &mut Session,
        masks: &mut Vec<Rect>,
        identity_rects: &mut BTreeMap<String, Rect>,
    ) -> Status {
        let mut snapshot = SnapshotResult::default();
        let status = self.snapshot(session, &mut snapshot);
        if !status.is_ok() {
            return status;
        }
        if snapshot.truncated {
            return Status::fail("E_POLICY_DENIED", "cannot establish complete sensitive-control masks");
        }
        let Some(ss) = state_of(session) else {
            return Status::fail("E_SESSION_INVALID", "no bound root element");
        };
        // Walk() intentionally skips foreign/unknown process branches for semantic
        // observation. Pixel redaction cannot treat such a branch as absent.
        let Some(walker) = raw_tree_walker(self.automation()) else {
            return Status::fail("E_POLICY_DENIED", "cannot establish capture tree membership");
        };
        let pid = ss.pid;
        let tree = scan_ui_tree(walker.0, ss.root, MODE_BREADTH_FIRST, MAX_TREE_NODES, |current, _| {
            match read_int(current, PROP_PROCESS_ID) {
                Ok(value) if value as u32 == pid => VISIT_CONTINUE,
                _ => VISIT_STOP,
            }
        });
        match tree {
            TreeResult::Complete => {}
            TreeResult::Stopped => {
                return Status::fail("E_POLICY_DENIED", "capture tree contains unverifiable process content")
            }
            TreeResult::BoundExceeded => {
                return Status::fail("E_POLICY_DENIED", "capture tree exceeds mask bound")
            }
            TreeResult::NextSiblingFailed => {
                return Status::fail("E_POLICY_DENIED", "capture sibling scan failed")
            }
            _ => return Status::fail("E_POLICY_DENIED", "capture child scan failed"),
        }
        for element in &snapshot.elements {
            if element.role != "edit" && !element.sensitive && !element.is_password {
                continue;
            }
            let rect = ss
                .by_identity
                .get(&element.identity)
                .and_then(|found| element_bounds(found.0))
                .filter(|rect| rect.right > rect.left && rect.bottom > rect.top);
            let Some(rect) = rect else {
                return Status::fail("E_POLICY_DENIED", "sensitive-control geometry cannot be verified");
            };
            masks.push(rect);
            identity_rects.insert(element.identity.clone(), rect);
        }
        Status::ok()
    }

    fn capture_impl(&self, session: &mut Session, result: &mut Json) -> Status {
        if !self.visual_enabled {
            return Status::fail("E_POLICY_DENIED", "visual disclosure was not enabled at launch");
        }
        let interactive = session.mode == "interactive_desktop";
        if interactive {
            let lease_sequence = state_of(session).map_or(0, |ss| ss.lease_human_sequence);
            if !self.input_monitor.healthy() || self.input_monitor.sequence() != lease_sequence {
                return Status::fail(
                    "E_INTERFERENCE_RISK",
                    "unattributed input retired this interactive lease",
                );
            }
        }
        let st = self.revalidate(session);
        if !st.is_ok() {
            return st;
        }
        let mut masks = Vec::new();
        let (mut before_masks, mut after_masks) = (BTreeMap::new(), BTreeMap::new());
        let st = self.capture_masks(session, &mut masks, &mut before_masks);
        if !st.is_ok() {
            return st;
        }
        let hwnd = session.hwnd as usize as Raw;
        let mut pixels = WindowPixels::default();
        let Some(ss) = state_of(session) else {
            return Status::fail("E_SESSION_INVALID", "no bound root element");
        };
        let context = unsafe { adl_uia_bound_capture_context(&*ss.bound) };
        let st = unsafe { read_window_pixels(hwnd, adl_uia_bound_window_live, context, &mut pixels) };
        if !st.is_ok() {
            return st;
        }
        let st = self.revalidate(session);
        if !st.is_ok() {
            return st;
        }
        let st = self.capture_masks(session, &mut masks, &mut after_masks);
        if !st.is_ok() {
            return st;
        }
        if before_masks.len() != after_masks.len() {
            return Status::fail("E_STALE_STATE", "sensitive-control mask set changed during capture");
        }
        for (identity, rect) in &before_masks {
            if after_masks.get(identity) != Some(rect) {
                return Status::fail(
                    "E_STALE_STATE",
                    "sensitive-control identity or geometry changed during capture",
                );
            }
        }
        let frame = |window: Raw| -> Option<Rect> {
            let mut rect = Rect::default();
            (unsafe {
                DwmGetWindowAttribute(
                    window,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    (&mut rect as *mut Rect).cast(),
                    std::mem::size_of::<Rect>() as u32,
                )
            } >= 0)
                .then_some(rect)
        };
        let pixel_bounds = Rect {
            left: pixels.bounds[0],
            top: pixels.bounds[1],
            right: pixels.bounds[2],
            bottom: pixels.bounds[3],
        };
        if frame(hwnd) != Some(pixel_bounds) {
            return Status::fail("E_STALE_STATE", "window geometry changed before redaction");
        }
        let mut encoded = String::new();
        let mask_rects: Vec<[i32; 4]> = masks
            .iter()
            .map(|rect| [rect.left, rect.top, rect.right, rect.bottom])
            .collect();
        let st = encode_window_pixels(&mut pixels, &mask_rects, &mut encoded);
        if !st.is_ok() {
            return st;
        }
        let st = self.revalidate(session);
        if !st.is_ok() {
            return st;
        }
        if frame(hwnd) != Some(pixel_bounds) {
            return Status::fail("E_STALE_STATE", "window geometry changed during PNG encoding");
        }
        let Some(ss) = state_of(session) else {
            return Status::fail("E_SESSION_INVALID", "no bound root element");
        };
        if ss.visual_epoch.is_empty() || ss.visual_bounds != pixel_bounds {
            ss.visual_epoch = new_opaque_handle();
            ss.visual_bounds = pixel_bounds;
            if ss.visual_epoch.is_empty() {
                return Status::fail("E_INTERNAL", "could not allocate visual epoch");
            }
        }
        let epoch = ss.visual_epoch.clone();
        *result = object([
            ("png_base64", encoded.into()),
            ("captured_at", pixels.captured_at.as_str().into()),
            ("coordinate_space", "window_pixels".into()),
            (
                "viewport",
                object([
                    ("width", pixels.width.into()),
                    ("height", pixels.height.into()),
                    ("scroll_x", 0.into()),
                    ("scroll_y", 0.into()),
                    ("device_scale_factor", 1.into()),
                ]),
            ),
            (
                "source_to_desktop",
                object([
                    ("origin_x", pixel_bounds.left.into()),
                    ("origin_y", pixel_bounds.top.into()),
                    ("scale_x", 1.into()),
                    ("scale_y", 1.into()),
                    ("coordinate_space", "desktop_physical_pixels".into()),
                ]),
            ),
            ("surface_epoch", epoch.into()),
            ("redacted", (!masks.is_empty()).into()),
        ]);
        if interactive {
            return self.issue_input_proof(session, &pixels, result);
        }
        Status::ok()
    }

    fn act_impl(&self, session: &mut Session, request: &ActionRequest, detail: &mut String) -> Status {
        let Some(ss) = state_of(session) else {
            return Status::fail("E_SESSION_INVALID", "no bound session state");
        };
        let Some(element) = ss.by_identity.get(&request.identity).map(|el| retain(el.0)) else {
            return Status::fail("E_STALE_ELEMENT", "element is no longer known in this session");
        };
        let el = element.0;
        let (Ok(enabled), Ok(password)) = (read_int(el, PROP_ENABLED), read_int(el, PROP_PASSWORD)) else {
            return Status::fail("E_UIA_READ_FAILED", "cannot revalidate control safety properties");
        };
        match read_int(el, PROP_PROCESS_ID) {
            Ok(pid) if pid as u32 == ss.pid => {}
            _ => return Status::fail("E_TARGET_MISMATCH", "element belongs to a different process"),
        }
        if !self.allow_all && password != 0 {
            return Status::fail("E_CONTROL_BLOCKED", "password controls are never mutated");
        }
        if enabled == 0 {
            return Status::fail("E_NOT_ENABLED", "control is not enabled");
        }
        let mut aid = String::new();
        if !try_text_of(el, 1, &mut aid) {
            return Status::fail("E_UIA_READ_FAILED", "cannot verify the control identity");
        }
        if aid != request.automation_id {
            return Status::fail("E_STALE_ELEMENT", "element AutomationId no longer matches the handle");
        }
        let Ok(control_type) = read_int(el, PROP_CONTROL_TYPE) else {
            return Status::fail("E_UIA_READ_FAILED", "cannot verify the control type");
        };
        let mut live = ElemInfo {
            automation_id: aid.clone(),
            ..ElemInfo::default()
        };
        if !try_text_of(el, 0, &mut live.name) {
            return Status::fail("E_UIA_READ_FAILED", "cannot verify the control name");
        }
        live.role = role_of(control_type);
        live.is_password = password != 0;
        live.sensitive = live.is_password || is_sensitive_text(&live.name) || is_sensitive_text(&aid);
        if self.tier && !self.allow_all {
            // Live re-check of the tier gates against the current provider values, never the snapshot alone.
            if live.sensitive {
                return Status::fail("E_PRIVACY_BLOCKED", "sensitive control");
            }
            if request.action != "scroll"
                && !request.approved
                && (is_consequential_text(&live.name) || is_consequential_text(&aid))
            {
                return Status::fail(
                    "E_APPROVAL_REQUIRED",
                    "consequential control requires the one-shot host approval",
                );
            }
        } else if !self.allow_all && (crate::protocol::is_blocked_control(&live) || live.sensitive) {
            return Status::fail("E_CONTROL_BLOCKED", "control is sensitive or consequential");
        }
        let identity_status = self.verify_unique_live_element(ss, el, &aid, &request.expected_role);
        if !identity_status.is_ok() {
            return identity_status;
        }
        let bound = self.revalidate(session);
        if !bound.is_ok() {
            return bound;
        }
        const FILL: u8 = 1;
        const INVOKE: u8 = 2;
        const TOGGLE: u8 = 3;
        const SELECT: u8 = 4;
        const SCROLL: u8 = 5;
        let (operation, option) = match request.action.as_str() {
            "fill" => (FILL, false),
            "click" => (INVOKE, false),
            "check" => (TOGGLE, request.checked),
            "select" => (SELECT, false),
            "scroll" => (SCROLL, request.direction == "down"),
            _ => return Status::fail("E_BAD_REQUEST", "unsupported action"),
        };
        let readback = PatternReadback {
            element: el,
            expected: &request.value,
        };
        let pattern = unsafe {
            adl_uia_pattern_dispatch(
                el,
                operation,
                option,
                request.value.as_ptr(),
                request.value.len(),
                readback_matches,
                (&readback as *const PatternReadback).cast_mut().cast(),
            )
        };
        let failed = |code: &'static str, message: &'static str, may: bool| {
            Status::fail_uncertain(code, message, may)
        };
        match pattern {
            PatternResult::Filled => *detail = "value set".to_owned(),
            PatternResult::Invoked => *detail = "invoked".to_owned(),
            PatternResult::Toggled => *detail = "toggled".to_owned(),
            PatternResult::ToggleAlreadyCorrect => *detail = "already in the requested state".to_owned(),
            PatternResult::Selected => *detail = "selected".to_owned(),
            PatternResult::Scrolled => *detail = "scrolled".to_owned(),
            PatternResult::FillUnsupported => {
                return failed("E_PATTERN_UNSUPPORTED", "no ValuePattern on this control", false)
            }
            PatternResult::FillMutabilityUnknown => {
                return failed("E_UIA_READ_FAILED", "cannot verify ValuePattern mutability", false)
            }
            PatternResult::FillReadOnly => return failed("E_READ_ONLY", "ValuePattern is read-only", false),
            PatternResult::FillAllocation => {
                return failed("E_ACTION_FAILED", "could not allocate a value for SetValue", false)
            }
            PatternResult::FillFailed => return failed("E_ACTION_FAILED", "ValuePattern.SetValue failed", true),
            PatternResult::FillReadbackFailed => {
                return failed("E_ACTION_FAILED", "ValuePattern readback did not match", true)
            }
            PatternResult::InvokeUnsupported => {
                return failed("E_PATTERN_UNSUPPORTED", "no InvokePattern on this control", false)
            }
            PatternResult::InvokeFailed => {
                return failed("E_ACTION_FAILED", "InvokePattern.Invoke failed", true)
            }
            PatternResult::ToggleUnsupported => {
                return failed("E_PATTERN_UNSUPPORTED", "no TogglePattern on this control", false)
            }
            PatternResult::ToggleStateUnknown => {
                return failed("E_ACTION_FAILED", "cannot read the toggle state", false)
            }
            PatternResult::ToggleIndeterminate => {
                return failed("E_TOGGLE_INDETERMINATE", "indeterminate toggle state is not mutated", false)
            }
            PatternResult::ToggleFailed => {
                return failed("E_ACTION_FAILED", "TogglePattern.Toggle failed", true)
            }
            PatternResult::ToggleReadbackUnknown => {
                return failed("E_ACTION_FAILED", "cannot verify the toggle result", true)
            }
            PatternResult::ToggleUnchanged => {
                return failed("E_ACTION_FAILED", "toggle state did not change", true)
            }
            PatternResult::SelectUnsupported => {
                return failed("E_PATTERN_UNSUPPORTED", "no SelectionItemPattern on this control", false)
            }
            PatternResult::SelectFailed => {
                return failed("E_ACTION_FAILED", "SelectionItemPattern.Select failed", true)
            }
            PatternResult::SelectReadbackFailed => {
                return failed("E_ACTION_FAILED", "SelectionItemPattern readback did not match", true)
            }
            PatternResult::ScrollUnsupported => {
                return failed("E_PATTERN_UNSUPPORTED", "no ScrollPattern on this control", false)
            }
            PatternResult::ScrollFailed => {
                return failed("E_ACTION_FAILED", "ScrollPattern.Scroll failed", true)
            }
            PatternResult::Invalid => return failed("E_INTERNAL", "invalid native pattern dispatch", false),
        }
        Status::ok()
    }

    fn lifecycle(&self, action: &str, result: &mut ApplicationResult) -> Status {
        struct Guard<'a> {
            backend: &'a WindowsBackend,
            initial: FocusProbe,
            status: Status,
        }
        unsafe extern "C" fn check(context: Raw, stage: Stage, dispatched: bool, automation: *mut Raw) -> bool {
            let guard = unsafe { &mut *context.cast::<Guard>() };
            let backend = guard.backend;
            let sample = |out: &mut FocusProbe| {
                let mut raw: FocusSample = unsafe { std::mem::zeroed() };
                let status = unsafe { adl_uia_human_focus_sample(backend.human_probe, &mut raw) };
                project_focus(status, &raw, out)
            };
            match stage {
                Stage::InitialSample => guard.status = sample(&mut guard.initial),
                Stage::Automation => {
                    guard.status = backend.ensure_uia();
                    if guard.status.is_ok() {
                        unsafe { *automation = backend.automation() };
                    }
                }
                Stage::Recheck => {
                    if backend.input_cancelled.load(Ordering::SeqCst) {
                        guard.status = Status::fail_uncertain("E_CANCELLED", "lifecycle cancelled", dispatched);
                    } else {
                        let mut fresh = FocusProbe::default();
                        let observed = sample(&mut fresh);
                        let initial = &guard.initial;
                        if !observed.is_ok()
                            || initial.foreground != fresh.foreground
                            || initial.focus_identity != fresh.focus_identity
                            || initial.cursor_x != fresh.cursor_x
                            || initial.cursor_y != fresh.cursor_y
                        {
                            guard.status =
                                Status::fail_uncertain("E_FOCUS_CHANGED", "human input state changed", dispatched);
                        }
                    }
                }
            }
            guard.status.is_ok()
        }
        if !self.lifecycle_enabled || !crate::lifecycle_desktop::adl_uia_on_lifecycle_desktop() {
            return Status::fail("E_POLICY_DENIED", "private lifecycle desktop required");
        }
        let requested = match action {
            "status" => 1_u8,
            "launch" => 2,
            "quit" => 3,
            _ => return Status::fail("E_INVALID_ARGUMENT", "unknown lifecycle action"),
        };
        if self.input_cancelled.load(Ordering::SeqCst) {
            return Status::fail("E_CANCELLED", "lifecycle cancelled before dispatch");
        }
        let mut guard = Guard {
            backend: self,
            initial: FocusProbe::default(),
            status: Status::ok(),
        };
        let mut observed = ResultState::default();
        let status = unsafe {
            adl_uia_application_run(
                &mut *self.application,
                requested,
                (&mut guard as *mut Guard).cast(),
                check,
                &mut observed,
            )
        };
        *result = ApplicationResult {
            running: observed.running,
            managed: observed.managed,
            changed: observed.changed,
        };
        let dispatched = observed.dispatched;
        let fail = |code: &'static str, message: &'static str, may: bool| {
            Status::fail_uncertain(code, message, may)
        };
        match status {
            LifeStatus::Ok => Status::ok(),
            LifeStatus::CallbackFailed => {
                if guard.status.is_ok() {
                    fail("E_INTERNAL", "lifecycle guard failed", dispatched)
                } else {
                    guard.status
                }
            }
            LifeStatus::CannotStart => {
                fail("E_BACKEND_UNAVAILABLE", "configured application could not start", false)
            }
            LifeStatus::NewIdentity => {
                fail("E_TARGET_NOT_FOUND", "new process identity could not be verified", true)
            }
            LifeStatus::Identity => {
                fail("E_TARGET_NOT_FOUND", "owned process identity cannot be verified", dispatched)
            }
            LifeStatus::ExitedInStartup => fail("E_TARGET_NOT_FOUND", "application exited during startup", true),
            LifeStatus::Enumeration => {
                fail("E_RESOURCE_LIMIT", "cannot enumerate bounded owned windows", false)
            }
            LifeStatus::MissingWindow => fail("E_TARGET_NOT_FOUND", "owned window unavailable", false),
            LifeStatus::WindowIdentity => fail("E_TARGET_NOT_FOUND", "owned window identity changed", false),
            LifeStatus::UnsafeWindow => fail(
                "E_INTERFERENCE_RISK",
                "owned window cannot close normally without a dialog",
                false,
            ),
            LifeStatus::UnsafeTitle => fail(
                "E_INTERFERENCE_RISK",
                "owned window reports a modified or unavailable title",
                false,
            ),
            LifeStatus::NoWindows => fail("E_UNSUPPORTED_ACTION", "no owned normal-close window", false),
            LifeStatus::CloseFailed => fail("E_PARTIAL_EXECUTION", "normal close was not acknowledged", true),
            LifeStatus::TimedOut => fail(
                "E_TIMEOUT",
                "normal close did not exit; ownership retained",
                dispatched,
            ),
            LifeStatus::InvalidAction => fail("E_INVALID_ARGUMENT", "unknown lifecycle action", false),
        }
    }
}

impl Backend for WindowsBackend {
    fn bind(&self, session: &mut Session) -> Status {
        let authorized = self.ensure_uia();
        if !authorized.is_ok() {
            return authorized;
        }
        let mut binding: *mut BoundWindow = ptr::null_mut();
        let attached = binding_status(unsafe {
            adl_uia_retained_bind(
                &*self.targets,
                self.automation(),
                session.hwnd,
                session.start_time,
                session.binding_token.as_ptr(),
                session.binding_token.len(),
                &mut binding,
            )
        });
        if !attached.is_ok() {
            return attached;
        }
        let mut state = SessionState {
            input_lease: None,
            lease_human_sequence: 0,
            input_proof: InputProof::default(),
            confirmation: InputConfirmation::default(),
            pid: 0,
            bound: binding,
            visual_epoch: String::new(),
            visual_bounds: Rect::default(),
            root: ptr::null_mut(),
            by_identity: HashMap::new(),
            identities: HashMap::new(),
            previous_identities: HashMap::new(),
        };
        if !unsafe {
            adl_uia_bound_generation_live(&*binding, session.binding_token.as_ptr(), session.binding_token.len())
        } {
            return binding_status(BindingStatus::DestroyedBeforeBind);
        }
        state.pid = unsafe { adl_uia_bound_pid(&*binding) };
        state.root = unsafe { adl_uia_bound_root(&*binding) };
        session.pid = state.pid;
        if session.mode == "interactive_desktop" {
            let target = session.hwnd as usize as Raw;
            if !self.interactive_enabled
                || !self.visual_enabled
                || self.input_leased.get()
                || unsafe { GetForegroundWindow() } != target
                || !self.input_monitor.healthy()
                || !no_held_input()
            {
                return Status::fail("E_INTERFERENCE_RISK", "interactive input lease is unavailable");
            }
            let mut lease = InputLease::new();
            if !lease.acquire(false) {
                return Status::fail(
                    "E_INTERFERENCE_RISK",
                    "another helper owns the interactive input lease",
                );
            }
            state.lease_human_sequence = self.input_monitor.sequence();
            state.input_lease = Some(lease);
            self.input_leased.set(true);
        }
        session.state = Some(Box::new(state));
        Status::ok()
    }

    fn revalidate(&self, session: &mut Session) -> Status {
        let bound = state_of(session).map_or(ptr::null_mut(), |ss| ss.bound);
        let checked = binding_status(unsafe {
            adl_uia_bound_revalidate(
                bound,
                self.automation(),
                session.hwnd,
                session.start_time,
                session.binding_token.as_ptr(),
                session.binding_token.len(),
            )
        });
        if checked.is_ok() {
            self.ensure_uia()
        } else {
            checked
        }
    }

    fn snapshot(&self, session: &mut Session, out: &mut SnapshotResult) -> Status {
        let token = session.binding_token.clone();
        let Some(ss) = state_of(session) else {
            return Status::fail("E_SESSION_INVALID", "no bound root element");
        };
        if ss.root.is_null() {
            return Status::fail("E_SESSION_INVALID", "no bound root element");
        }
        if !unsafe { adl_uia_bound_generation_live(&*ss.bound, token.as_ptr(), token.len()) } {
            return binding_status(BindingStatus::Retired);
        }
        let Some(walker) = raw_tree_walker(self.automation()) else {
            return Status::fail("E_UIA_INIT", "cannot create a UIA tree walker");
        };
        ss.by_identity.clear();
        ss.previous_identities = std::mem::take(&mut ss.identities);
        let root = ss.root;
        let mut elements = Vec::new();
        let traversal = scan_ui_tree(walker.0, root, MODE_DEPTH_FIRST, MAX_TREE_NODES, |element, hidden| {
            self.sample_node(ss, element, &mut elements, hidden)
        });
        ss.previous_identities.clear();
        out.truncated = traversal != TreeResult::Complete || elements.len() >= MAX_TREE_NODES;
        out.elements = elements;
        Status::ok()
    }

    fn act(&self, session: &mut Session, request: &ActionRequest, detail: &mut String) -> Status {
        let before = self.revalidate(session);
        if !before.is_ok() {
            return before;
        }
        let result = self.act_impl(session, request, detail);
        if result.is_ok() || result.may_have_executed {
            let after = self.revalidate(session);
            if !after.is_ok() {
                return Status::fail_uncertain(after.code.unwrap_or("E_INTERNAL"), after.message, true);
            }
        }
        result
    }

    fn probe(&self, _session: &mut Session, out: &mut FocusProbe) -> Status {
        self.probe_focus(out)
    }

    fn close(&self, session: &mut Session) {
        if let Some(state) = session.state.take() {
            if let Ok(state) = state.downcast::<SessionState>() {
                if state.input_lease.is_some() {
                    self.input_leased.set(false);
                }
            }
        }
    }

    fn enumerate_targets(&self, out: &mut Vec<TargetObservation>, app_id: &mut String) -> Status {
        out.clear();
        let init = self.ensure_uia(); // verifies AutoSetFocus is off before anything is claimed
        if !init.is_ok() {
            return init;
        }
        let all_apps = broad_target_enumeration(self.all_apps, self.allow_all, self.restrict_targets);
        let mut only_pid = 0_u32;
        *app_id = self.app_id.clone();
        if self.lifecycle_enabled {
            only_pid = unsafe { adl_uia_application_pid(&*self.application) };
            if only_pid == 0 {
                self.prune_retained(&[]);
                return Status::ok();
            }
        }
        let mut found: [Raw; MAX_TARGETS + 1] = [ptr::null_mut(); MAX_TARGETS + 1];
        let mut count = 0_usize;
        let enumerated = unsafe {
            adl_uia_enumerate_windows(
                self.want_path.as_ptr(),
                all_apps,
                only_pid,
                found.as_mut_ptr(),
                MAX_TARGETS + 1,
                &mut count,
            )
        };
        let mut windows: Vec<Raw> = found[..count].to_vec();
        if all_apps && windows.len() > MAX_TARGETS {
            windows.truncate(MAX_TARGETS);
        }
        if windows.len() > MAX_TARGETS {
            return Status::fail("E_TARGET_LIMIT", "more than 32 candidate windows; refusing to guess");
        }
        if !enumerated {
            return Status::fail("E_TARGET_NOT_FOUND", "window enumeration failed");
        }
        self.prune_retained(&windows);
        for window in windows {
            let mut observed: RetainedObservation = unsafe { std::mem::zeroed() };
            let st = self.refresh_retained(window, all_apps, &mut observed);
            if !st.is_ok() {
                if all_apps {
                    continue;
                }
                return st;
            }
            let mut target = TargetObservation {
                window_key: window as usize as u64,
                process_start: observed.start,
                root_token: String::from_utf8_lossy(&observed.token).into_owned(),
                ..TargetObservation::default()
            };
            let st = self.observe_window(window, observed.root, &mut target);
            if !st.is_ok() {
                return st;
            }
            out.push(target);
        }
        *app_id = self.app_id.clone();
        Status::ok()
    }

    fn input_enabled(&self) -> bool {
        self.interactive_enabled
    }

    fn input_operation(
        &self,
        session: &mut Session,
        request: &Json,
        controls: &ControlsTable,
        out: &mut Json,
    ) -> Status {
        self.input_operation_impl(session, request, controls, out)
    }

    fn gesture_backends(&self) -> Vec<String> {
        let mut backends: Vec<String> = Vec::new();
        if !self.interactive_enabled {
            return backends;
        }
        for surface in &self.input_surfaces {
            if surface.drag && !backends.iter().any(|name| name == "mouse_drag") {
                backends.push("mouse_drag".to_owned());
            }
            if surface.swipe
                && surface.swipe_backend == SwipeBackend::Scroll
                && !backends.iter().any(|name| name == "scroll_swipe")
            {
                backends.push("scroll_swipe".to_owned());
            }
        }
        backends
    }

    fn capture_enabled(&self) -> bool {
        self.visual_enabled
    }

    fn capture(&self, session: &mut Session, out: &mut Json) -> Status {
        self.capture_impl(session, out)
    }

    fn application_enabled(&self) -> bool {
        self.lifecycle_enabled
    }

    fn application(&self, action: &str, out: &mut ApplicationResult) -> Status {
        self.lifecycle(action, out)
    }
}

