//! Quartz event, event-tap and window-list access.
use super::cf::{self, name, Cf, CfRef};
use crate::apple_input::{
    adl_mac_post_tagged_input, adl_mac_quartz_attach_tap, adl_mac_quartz_button_down,
    adl_mac_quartz_can_post, adl_mac_quartz_enable_tap, adl_mac_quartz_event_flags,
    adl_mac_quartz_event_source, adl_mac_quartz_event_unicode, adl_mac_quartz_event_value,
    adl_mac_quartz_invalidate_tap, adl_mac_quartz_key_down, adl_mac_quartz_key_event,
    adl_mac_quartz_listen_tap, adl_mac_quartz_location, adl_mac_quartz_mouse_event,
    adl_mac_quartz_scroll_event, adl_mac_quartz_tap_enabled, adl_mac_quartz_window_info,
    QuartzPoint, TapCallback,
};
use crate::util::Rect;
use std::ffi::c_void;
use std::ptr;

// CGEventField raw values.
pub const FIELD_KEYBOARD_KEYCODE: u32 = 9;
pub const FIELD_EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;
pub const FIELD_EVENT_SOURCE_USER_DATA: u32 = 42;

// CGWindowListOption raw values.
pub const WINDOW_LIST_ON_SCREEN_ONLY: u32 = 1 << 0;
pub const WINDOW_LIST_INCLUDING_WINDOW: u32 = 1 << 3;
pub const NULL_WINDOW: u32 = 0;

// CGEventFlags.maskCommand
pub const FLAG_MASK_COMMAND: u64 = 0x0010_0000;

// CGWindowLevelKey.cursorWindow (kCGCursorWindowLevelKey).
const CURSOR_WINDOW_LEVEL_KEY: i32 = 19;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowLevelForKey(key: i32) -> i32;
    fn CGRectMakeWithDictionaryRepresentation(dictionary: CfRef, rect: *mut RawRect) -> bool;
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> RawRect;
}

pub fn can_post() -> bool {
    adl_mac_quartz_can_post()
}

pub fn button_down(button: u32) -> bool {
    adl_mac_quartz_button_down(button)
}

pub fn key_down(key: u16) -> bool {
    adl_mac_quartz_key_down(key)
}

/// The system cursor level, used to ignore the cursor image in hit tests.
pub fn cursor_window_level() -> i32 {
    unsafe { CGWindowLevelForKey(CURSOR_WINDOW_LEVEL_KEY) }
}

/// One row of `CGWindowListCopyWindowInfo`.
#[derive(Clone, Debug, Default)]
pub struct WindowRow {
    pub number: Option<u32>,
    pub owner_pid: Option<i32>,
    pub alpha: Option<f64>,
    pub layer: Option<i64>,
    pub on_screen: Option<bool>,
    pub bounds: Option<Rect>,
}

fn number_of(row: CfRef, key: &str) -> Option<crate::ax_decode::Num> {
    cf::number_value(cf::dictionary_item(row, name(key)))
}

pub fn window_info(options: u32, relative_window: u32) -> Option<Vec<WindowRow>> {
    let array = unsafe { Cf::from_owned(adl_mac_quartz_window_info(options, relative_window)) }?;
    if !cf::is_array(array.as_ptr()) {
        return None;
    }
    let mut rows = Vec::new();
    for index in 0..cf::array_len(array.as_ptr()) {
        let row = cf::array_item(array.as_ptr(), index);
        if !cf::is_dictionary(row) {
            return None;
        }
        let bounds = {
            let dictionary = cf::dictionary_item(row, name("kCGWindowBounds"));
            let mut rect = RawRect::default();
            (cf::is_dictionary(dictionary)
                && unsafe { CGRectMakeWithDictionaryRepresentation(dictionary, &mut rect) })
            .then(|| Rect::new(rect.x, rect.y, rect.width, rect.height))
        };
        rows.push(WindowRow {
            number: number_of(row, "kCGWindowNumber").map(|n| n.as_i64() as u32),
            owner_pid: number_of(row, "kCGWindowOwnerPID").map(|n| n.as_i64() as i32),
            alpha: number_of(row, "kCGWindowAlpha").map(|n| n.as_f64()),
            layer: number_of(row, "kCGWindowLayer").map(|n| n.as_i64()),
            on_screen: number_of(row, "kCGWindowIsOnscreen").map(|n| n.as_bool()),
            bounds,
        });
    }
    Some(rows)
}

/// Active displays as `(display id, bounds)` in the top-left desktop space,
/// with the main display first.
pub fn displays() -> Vec<(u32, Rect)> {
    let mut ids = [0_u32; 32];
    let mut count = 0_u32;
    if unsafe { CGGetActiveDisplayList(32, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    let main = unsafe { CGMainDisplayID() };
    let mut list: Vec<u32> = ids[..count.min(32) as usize].to_vec();
    list.sort_by_key(|id| *id != main);
    list.into_iter()
        .map(|id| {
            let rect = unsafe { CGDisplayBounds(id) };
            (id, Rect::new(rect.x, rect.y, rect.width, rect.height))
        })
        .collect()
}

pub struct EventSource(Cf);
pub struct Event(Cf);

impl EventSource {
    pub fn new() -> Option<Self> {
        unsafe { Cf::from_owned(adl_mac_quartz_event_source()) }.map(Self)
    }
}

impl Event {
    pub fn raw(&self) -> CfRef {
        self.0.as_ptr()
    }

    pub fn mouse(source: &EventSource, kind: u32, x: f64, y: f64) -> Option<Self> {
        let event = unsafe { adl_mac_quartz_mouse_event(source.0.as_ptr(), kind, QuartzPoint { x, y }) };
        unsafe { Cf::from_owned(event) }.map(Self)
    }

    pub fn key(source: &EventSource, key: u16, down: bool) -> Option<Self> {
        let event = unsafe { adl_mac_quartz_key_event(source.0.as_ptr(), key, down) };
        unsafe { Cf::from_owned(event) }.map(Self)
    }

    pub fn scroll(source: &EventSource, vertical: i32, horizontal: i32) -> Option<Self> {
        let event = unsafe { adl_mac_quartz_scroll_event(source.0.as_ptr(), vertical, horizontal) };
        unsafe { Cf::from_owned(event) }.map(Self)
    }

    pub fn set_flags(&self, flags: u64) {
        unsafe { adl_mac_quartz_event_flags(self.raw(), flags) };
    }

    pub fn set_unicode(&self, text: &[u16]) {
        unsafe { adl_mac_quartz_event_unicode(self.raw(), text.as_ptr(), text.len()) };
    }

    /// Post to the fixed HID tap after attaching the session tag.
    pub fn post_tagged(&self, tag: i64) -> bool {
        unsafe { adl_mac_post_tagged_input(self.raw(), tag) }
    }
}

/// The cursor location (an event's location, or a fresh sample when `None`).
pub fn location(event: Option<CfRef>) -> Option<(f64, f64)> {
    let mut point = QuartzPoint::default();
    let read = unsafe { adl_mac_quartz_location(event.unwrap_or(ptr::null()), &mut point) };
    read.then_some((point.x, point.y))
}

/// An integer field of a borrowed event (for example inside a tap callback).
pub fn event_value(event: CfRef, field: u32) -> i64 {
    unsafe { adl_mac_quartz_event_value(event, field) }
}

/// A listen-only session tap. Invalidate before dropping the last reference.
pub struct Tap(Cf);

impl Tap {
    /// `context` is passed through to `callback` unchanged.
    pub fn listen(mask: u64, callback: TapCallback, context: *mut c_void) -> Option<Self> {
        let tap = unsafe { adl_mac_quartz_listen_tap(mask, Some(callback), context) };
        unsafe { Cf::from_owned(tap) }.map(Self)
    }

    /// Attach to the current run loop and enable.
    pub fn attach(&self) -> bool {
        unsafe { adl_mac_quartz_attach_tap(self.0.as_ptr()) }
    }

    pub fn enable(&self) {
        unsafe { adl_mac_quartz_enable_tap(self.0.as_ptr()) };
    }

    pub fn enabled(&self) -> bool {
        unsafe { adl_mac_quartz_tap_enabled(self.0.as_ptr()) }
    }

    pub fn invalidate(&self) {
        unsafe { adl_mac_quartz_invalidate_tap(self.0.as_ptr()) };
    }
}
