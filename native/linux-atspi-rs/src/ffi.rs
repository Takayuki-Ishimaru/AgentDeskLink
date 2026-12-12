//! Thin single-threaded bindings to the stable libatspi, GLib and GObject ABIs.
//! All returned GObjects, strings, arrays and boxed events are released here.

use libloading::Library;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{c_char, c_double, c_int, c_uint, c_void, CStr, CString};
use std::process::{Command, Stdio};
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

type Ptr = *mut c_void;
type ErrorOut = *mut Ptr;
type Callback = unsafe extern "C" fn(*mut Event, Ptr);
type DestroyNotify = unsafe extern "C" fn(Ptr);

// GArray is a public GLib struct; the relation array contains AtspiRelation pointers.
#[repr(C)]
struct GArray {
    data: Ptr,
    len: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rect {
    pub x: c_int,
    pub y: c_int,
    pub width: c_int,
    pub height: c_int,
}

// Only the common header of the boxed AtspiEvent is read before g_boxed_free.
#[repr(C)]
struct Event {
    event_type: *const c_char,
    source: Ptr,
}

// The public header of every AtspiAccessible (atspi-object.h): the GObject instance
// followed by the application (one per accessibility bus connection) it belongs to.
#[repr(C)]
struct AtspiObject {
    class: Ptr,
    ref_count: c_uint,
    qdata: Ptr,
    application: Ptr,
}

/// Identity of the application connection that owns `accessible`, read without a bus call.
unsafe fn application_key(accessible: Ptr) -> usize {
    unsafe { (*accessible.cast::<AtspiObject>()).application as usize }
}

macro_rules! library_api {
    ($( $library:ident = $soname:literal { $(fn $name:ident($($args:ty),*) -> $ret:ty;)* } )*) => {
        struct Api {
            $($library: Library,
            $($name: unsafe extern "C" fn($($args),*) -> $ret,)*)*
        }

        impl Api {
            fn load() -> Result<Self, libloading::Error> {
                // Keep the handles in Api for the lifetime of all resolved functions.
                unsafe {
                    $(let $library = Library::new($soname)?;
                    $(let $name = *$library.get(concat!(stringify!($name), "\0").as_bytes())?;)*)*
                    Ok(Self { $($library, $($name,)*)* })
                }
            }
        }
    };
}

library_api! {
    _atspi = "libatspi.so.0" {
        fn atspi_init() -> c_int;
        fn atspi_get_desktop(c_int) -> Ptr;
        fn atspi_set_timeout(c_int, c_int) -> ();
        fn atspi_accessible_get_child_count(Ptr, ErrorOut) -> c_int;
        fn atspi_accessible_get_child_at_index(Ptr, c_int, ErrorOut) -> Ptr;
        fn atspi_accessible_get_parent(Ptr, ErrorOut) -> Ptr;
        fn atspi_accessible_get_index_in_parent(Ptr, ErrorOut) -> c_int;
        fn atspi_accessible_get_process_id(Ptr, ErrorOut) -> c_uint;
        fn atspi_accessible_get_name(Ptr, ErrorOut) -> *mut c_char;
        fn atspi_accessible_get_role_name(Ptr, ErrorOut) -> *mut c_char;
        fn atspi_accessible_get_accessible_id(Ptr, ErrorOut) -> *mut c_char;
        fn atspi_accessible_get_toolkit_name(Ptr, ErrorOut) -> *mut c_char;
        fn atspi_accessible_get_toolkit_version(Ptr, ErrorOut) -> *mut c_char;
        fn atspi_accessible_get_state_set(Ptr) -> Ptr;
        fn atspi_accessible_get_relation_set(Ptr, ErrorOut) -> *mut GArray;
        fn atspi_accessible_get_component_iface(Ptr) -> Ptr;
        fn atspi_accessible_get_action_iface(Ptr) -> Ptr;
        fn atspi_accessible_get_editable_text_iface(Ptr) -> Ptr;
        fn atspi_accessible_get_text_iface(Ptr) -> Ptr;
        fn atspi_accessible_get_selection_iface(Ptr) -> Ptr;
        fn atspi_accessible_get_value_iface(Ptr) -> Ptr;
        fn atspi_accessible_get_collection_iface(Ptr) -> Ptr;
        fn atspi_state_set_new(*mut GArray) -> Ptr;
        fn atspi_state_set_add(Ptr, c_int) -> ();
        fn atspi_match_rule_new(Ptr, c_int, Ptr, c_int, *mut GArray, c_int, *mut GArray, c_int, c_int) -> Ptr;
        fn atspi_collection_get_matches(Ptr, Ptr, c_int, c_int, c_int, ErrorOut) -> *mut GArray;
        fn atspi_state_set_contains(Ptr, c_int) -> c_int;
        fn atspi_state_set_get_states(Ptr) -> *mut GArray;
        fn atspi_relation_get_relation_type(Ptr) -> c_int;
        fn atspi_relation_get_n_targets(Ptr) -> c_int;
        fn atspi_relation_get_target(Ptr, c_int) -> Ptr;
        fn atspi_component_get_extents(Ptr, c_int, ErrorOut) -> *mut Rect;
        fn atspi_action_get_n_actions(Ptr, ErrorOut) -> c_int;
        fn atspi_action_get_action_name(Ptr, c_int, ErrorOut) -> *mut c_char;
        fn atspi_action_do_action(Ptr, c_int, ErrorOut) -> c_int;
        fn atspi_editable_text_set_text_contents(Ptr, *const c_char, ErrorOut) -> c_int;
        fn atspi_text_get_character_count(Ptr, ErrorOut) -> c_int;
        fn atspi_text_get_text(Ptr, c_int, c_int, ErrorOut) -> *mut c_char;
        fn atspi_selection_get_n_selected_children(Ptr, ErrorOut) -> c_int;
        fn atspi_selection_get_selected_child(Ptr, c_int, ErrorOut) -> Ptr;
        fn atspi_selection_select_child(Ptr, c_int, ErrorOut) -> c_int;
        fn atspi_value_get_current_value(Ptr, ErrorOut) -> c_double;
        fn atspi_value_get_minimum_value(Ptr, ErrorOut) -> c_double;
        fn atspi_value_get_maximum_value(Ptr, ErrorOut) -> c_double;
        fn atspi_value_get_minimum_increment(Ptr, ErrorOut) -> c_double;
        fn atspi_value_set_current_value(Ptr, c_double, ErrorOut) -> c_int;
        fn atspi_event_get_type() -> usize;
        fn atspi_event_listener_new(Callback, Ptr, Option<DestroyNotify>) -> Ptr;
        fn atspi_event_listener_register(Ptr, *const c_char, ErrorOut) -> c_int;
        fn atspi_event_listener_deregister(Ptr, *const c_char, ErrorOut) -> c_int;
    }
    _gobject = "libgobject-2.0.so.0" {
        fn g_object_ref(Ptr) -> Ptr;
        fn g_object_unref(Ptr) -> ();
        fn g_boxed_free(usize, Ptr) -> ();
    }
    _glib = "libglib-2.0.so.0" {
        fn g_error_free(Ptr) -> ();
        fn g_free(Ptr) -> ();
        fn g_array_unref(*mut GArray) -> ();
        fn g_main_context_pending(Ptr) -> c_int;
        fn g_main_context_iteration(Ptr, c_int) -> c_int;
    }
}

static API: OnceLock<Result<Api, libloading::Error>> = OnceLock::new();

fn api() -> Option<&'static Api> {
    API.get_or_init(Api::load).as_ref().ok()
}

#[derive(Debug)]
pub enum InitError {
    LibrariesMissing,
    BusUnreachable,
    BusTimeout,
}

pub const PROBE_FLAG: &str = "--internal-probe-atspi";
/// libatspi's defaults for one method call and for the grace period of a newly seen
/// application. It offers no getter, so the values are restored by name after the one
/// call that is allowed longer.
const METHOD_TIMEOUT_MS: c_int = 800;
const STARTUP_TIMEOUT_MS: c_int = 15_000;
const FOCUS_QUERY_TIMEOUT_MS: c_int = 2000;
pub const MAX_FOCUSED: usize = 8;

pub fn probe() -> bool {
    api().is_some_and(|api| matches!(unsafe { (api.atspi_init)() }, 0 | 1))
}

pub struct Atspi(&'static Api, std::marker::PhantomData<Rc<()>>);

impl Atspi {
    pub fn initialize() -> Result<Self, InitError> {
        let api = api().ok_or(InitError::LibrariesMissing)?;
        // libatspi can terminate callers when it cannot connect. Probe in the same binary
        // with the same environment before initializing the helper's long-lived connection.
        let mut child = Command::new("/proc/self/exe")
            .arg(PROBE_FLAG)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| InitError::BusUnreachable)?;
        let timeout = Instant::now() + Duration::from_secs(8);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return Err(InitError::BusUnreachable),
                Ok(None) if Instant::now() < timeout => thread::sleep(Duration::from_millis(25)),
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(if result.is_ok() {
                        InitError::BusTimeout
                    } else {
                        InitError::BusUnreachable
                    });
                }
            }
        }
        if probe() {
            Ok(Self(api, std::marker::PhantomData))
        } else {
            Err(InitError::BusUnreachable)
        }
    }

    pub fn desktop(&self) -> Option<Node> {
        // Desktop index zero is the only virtual desktop supported by libatspi.
        Node::owned(self.0, unsafe { (self.0.atspi_get_desktop)(0) })
    }

    pub fn pump(&self) {
        // A null context selects GLib's default context. No iteration blocks waiting for work.
        for _ in 0..256 {
            if unsafe { (self.0.g_main_context_pending)(ptr::null_mut()) } == 0 {
                break;
            }
            unsafe { (self.0.g_main_context_iteration)(ptr::null_mut(), 0) };
        }
    }

    /// The nodes of `window`, itself included, that have the focused state, as the
    /// application reports them in one query over all descendants (AT-SPI Collection),
    /// each confirmed by its own current state. `None` when the application does not
    /// offer the query, does not answer within the focus deadline, reports more than
    /// `MAX_FOCUSED` nodes or contradicts itself.
    pub fn focused_in(&self, window: &Node) -> Option<Vec<Node>> {
        if !window.has_interface(Interface::Collection) {
            return None;
        }
        // The application visits its whole tree for this one call, so it gets the
        // focus deadline instead of the timeout of a single-node call.
        unsafe { (self.0.atspi_set_timeout)(FOCUS_QUERY_TIMEOUT_MS, STARTUP_TIMEOUT_MS) };
        let found = window.focused_descendants(MAX_FOCUSED);
        unsafe { (self.0.atspi_set_timeout)(METHOD_TIMEOUT_MS, STARTUP_TIMEOUT_MS) };
        let mut nodes = found?;
        let focused = |node: &Node| {
            node.states()
                .filter(|states| !states.has(State::Defunct))
                .map(|states| states.has(State::Focused))
        };
        if nodes.iter().all(|node| !node.same_as(window)) && focused(window)? {
            nodes.push(window.clone());
        }
        nodes
            .iter()
            .all(|node| focused(node) == Some(true))
            .then_some(nodes)
    }

    pub fn watch(&self) -> Option<EventWatch> {
        let listener = Object::owned(self.0, unsafe {
            (self.0.atspi_event_listener_new)(on_event, ptr::null_mut(), None)
        })?;
        let mut watch = EventWatch {
            listener,
            registrations: Vec::new(),
        };
        for &name in EVENT_TYPES {
            let registered = self.0.call(|error| unsafe {
                (self.0.atspi_event_listener_register)(watch.listener.ptr(), name.as_ptr(), error)
            });
            if !registered.is_some_and(|status| status != 0) {
                // Drop deregisters the partial subscription so a later request can retry.
                return None;
            }
            watch.registrations.push(name);
        }
        Some(watch)
    }
}

impl Api {
    fn call<T>(&self, function: impl FnOnce(ErrorOut) -> T) -> Option<T> {
        checked(function, drop, |error| unsafe {
            (self.g_error_free)(error)
        })
    }

    fn call_owned<T>(
        &self,
        function: impl FnOnce(ErrorOut) -> *mut T,
        release: impl FnOnce(NonNull<T>),
    ) -> Option<NonNull<T>> {
        checked(
            |error| NonNull::new(function(error)),
            |value| {
                if let Some(value) = value {
                    release(value);
                }
            },
            |error| unsafe { (self.g_error_free)(error) },
        )?
    }

    fn call_allocated<T>(&self, function: impl FnOnce(ErrorOut) -> *mut T) -> Option<NonNull<T>> {
        self.call_owned(function, |value| unsafe {
            (self.g_free)(value.as_ptr().cast())
        })
    }

    fn call_node(&'static self, function: impl FnOnce(ErrorOut) -> Ptr) -> Option<Node> {
        let value = self.call_owned(function, |object| unsafe {
            (self.g_object_unref)(object.as_ptr())
        })?;
        Node::owned(self, value.as_ptr())
    }

    fn call_string(&self, function: impl FnOnce(ErrorOut) -> *mut c_char) -> Option<String> {
        let value = self.call_allocated(function)?.as_ptr();
        // These functions give the caller a GLib-allocated, NUL-terminated string.
        let text = unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned();
        unsafe { (self.g_free)(value.cast()) };
        Some(text)
    }
}

fn checked<T>(
    function: impl FnOnce(ErrorOut) -> T,
    discard: impl FnOnce(T),
    free_error: impl FnOnce(Ptr),
) -> Option<T> {
    let mut error = ptr::null_mut();
    let result = function(&mut error);
    if error.is_null() {
        Some(result)
    } else {
        // libatspi can return an owned fallback together with a GError.
        free_error(error);
        discard(result);
        None
    }
}

// A transferred GArray of owned GObject references (relations or accessibles).
struct Objects<'a> {
    api: &'a Api,
    array: NonNull<GArray>,
}

impl Objects<'_> {
    fn items(&self) -> &[Ptr] {
        // The transferred array owns its storage and each non-null object reference.
        unsafe {
            let array = self.array.as_ref();
            if array.data.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(array.data.cast(), array.len as usize)
            }
        }
    }
}

impl Drop for Objects<'_> {
    fn drop(&mut self) {
        for &relation in self.items() {
            if !relation.is_null() {
                unsafe { (self.api.g_object_unref)(relation) };
            }
        }
        unsafe { (self.api.g_array_unref)(self.array.as_ptr()) };
    }
}

struct Object {
    api: &'static Api,
    pointer: NonNull<c_void>,
    _thread_confined: std::marker::PhantomData<Rc<()>>,
}

impl Object {
    fn owned(api: &'static Api, pointer: Ptr) -> Option<Self> {
        Some(Self {
            api,
            pointer: NonNull::new(pointer)?,
            _thread_confined: std::marker::PhantomData,
        })
    }

    fn ptr(&self) -> Ptr {
        self.pointer.as_ptr()
    }
}

impl Clone for Object {
    fn clone(&self) -> Self {
        // GObject ref preserves the identity and returns an additional owned reference.
        unsafe { (self.api.g_object_ref)(self.ptr()) };
        Self {
            api: self.api,
            pointer: self.pointer,
            _thread_confined: std::marker::PhantomData,
        }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        unsafe { (self.api.g_object_unref)(self.ptr()) };
    }
}

#[derive(Clone)]
pub struct Node(Object);

/// The children of one node, fetched one at a time as the iterator advances.
pub struct Children {
    parent: Node,
    indices: std::ops::Range<i32>,
    complete: bool,
}

impl Children {
    /// False when the count was unavailable or above the maximum, or a child was
    /// missing or unreadable, so that the children seen may not be all of them.
    pub fn complete(&self) -> bool {
        self.complete
    }
}

impl Iterator for Children {
    type Item = Node;

    fn next(&mut self) -> Option<Node> {
        let api = self.parent.api();
        while let Some(index) = self.indices.next() {
            let child = api.call(|error| {
                Object::owned(api, unsafe {
                    (api.atspi_accessible_get_child_at_index)(self.parent.ptr(), index, error)
                })
            });
            match child {
                Some(Some(child)) => return Some(Node(child)),
                // Skip an empty index.
                Some(None) => self.complete = false,
                // A native error ends the enumeration.
                None => {
                    self.complete = false;
                    self.indices = 0..0;
                }
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
pub enum Interface {
    Action,
    EditableText,
    Selection,
    Text,
    Value,
    Component,
    Collection,
}

#[derive(Clone, Copy)]
#[repr(i32)]
pub enum State {
    Active = 1,
    Checked = 4,
    Defunct = 6,
    Editable = 7,
    Enabled = 8,
    Focused = 12,
    Iconified = 15,
    Pressed = 20,
    Selectable = 22,
    Selected = 23,
    Sensitive = 24,
    Showing = 25,
    Vertical = 29,
    Visible = 30,
    ReadOnly = 43,
}

pub struct States(u64);

impl States {
    pub fn has(&self, state: State) -> bool {
        self.0 & (1 << state as i32) != 0
    }
}

impl Node {
    fn owned(api: &'static Api, pointer: Ptr) -> Option<Self> {
        Object::owned(api, pointer).map(Self)
    }

    pub fn same_as(&self, other: &Self) -> bool {
        self.0.pointer == other.0.pointer
    }

    // Callers keep a Node alive for the full lifetime of an identity key.
    pub fn key(&self) -> usize {
        self.0.ptr() as usize
    }

    fn application_key(&self) -> usize {
        // A live AtspiAccessible always starts with the AtspiObject header.
        unsafe { application_key(self.ptr()) }
    }

    fn api(&self) -> &'static Api {
        self.0.api
    }
    fn ptr(&self) -> Ptr {
        self.0.ptr()
    }

    fn string(
        &self,
        function: unsafe extern "C" fn(Ptr, ErrorOut) -> *mut c_char,
    ) -> Option<String> {
        self.api()
            .call_string(|error| unsafe { function(self.ptr(), error) })
    }

    pub fn name(&self) -> Option<String> {
        self.string(self.api().atspi_accessible_get_name)
    }
    pub fn role_name(&self) -> Option<String> {
        self.string(self.api().atspi_accessible_get_role_name)
    }
    pub fn accessible_id(&self) -> Option<String> {
        self.string(self.api().atspi_accessible_get_accessible_id)
    }
    pub fn toolkit_name(&self) -> Option<String> {
        self.string(self.api().atspi_accessible_get_toolkit_name)
    }
    pub fn toolkit_version(&self) -> Option<String> {
        self.string(self.api().atspi_accessible_get_toolkit_version)
    }

    pub fn parent(&self) -> Option<Self> {
        self.api().call_node(|error| unsafe {
            (self.api().atspi_accessible_get_parent)(self.ptr(), error)
        })
    }

    pub fn process_id(&self) -> Option<u32> {
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_accessible_get_process_id)(self.ptr(), error)
            })
            .filter(|pid| *pid != 0)
    }

    pub fn index_in_parent(&self) -> Option<i32> {
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_accessible_get_index_in_parent)(self.ptr(), error)
            })
            .filter(|index| *index >= 0)
    }

    pub fn child_at(&self, index: i32) -> Option<Self> {
        self.api().call_node(|error| unsafe {
            (self.api().atspi_accessible_get_child_at_index)(self.ptr(), index, error)
        })
    }

    pub fn child_count(&self) -> Option<i32> {
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_accessible_get_child_count)(self.ptr(), error)
            })
            .filter(|count| *count >= 0)
    }

    pub fn children(&self, maximum: i32) -> Children {
        let count = self.child_count();
        Children {
            parent: self.clone(),
            indices: 0..count.unwrap_or_default().min(maximum),
            complete: count.is_some_and(|count| count <= maximum),
        }
    }

    fn state_set(&self) -> Option<Object> {
        Object::owned(self.api(), unsafe {
            (self.api().atspi_accessible_get_state_set)(self.ptr())
        })
    }

    pub fn states(&self) -> Option<States> {
        let set = self.state_set()?;
        let array = NonNull::new(unsafe { (self.api().atspi_state_set_get_states)(set.ptr()) })?;
        // A state set may be uncached. Read its states once and test the resulting mask locally.
        let mut mask = 0_u64;
        unsafe {
            let states = array.as_ref();
            if !states.data.is_null() {
                for &state in
                    std::slice::from_raw_parts(states.data.cast::<c_int>(), states.len as usize)
                {
                    if (0..64).contains(&state) {
                        mask |= 1 << state;
                    }
                }
            }
            (self.api().g_array_unref)(array.as_ptr());
        }
        Some(States(mask))
    }

    pub fn has(&self, state: State) -> bool {
        self.state_set().is_some_and(|set| unsafe {
            (self.api().atspi_state_set_contains)(set.ptr(), state as c_int) != 0
        })
    }

    pub fn labels(&self) -> Vec<Self> {
        const LABELLED_BY: c_int = 2;
        let api = self.api();
        let Some(relations) = api
            .call(|error| {
                NonNull::new(unsafe { (api.atspi_accessible_get_relation_set)(self.ptr(), error) })
                    .map(|array| Objects { api, array })
            })
            .flatten()
        else {
            return Vec::new();
        };
        unsafe {
            let Some(&relation) = relations.items().iter().find(|&&relation| {
                !relation.is_null()
                    && (api.atspi_relation_get_relation_type)(relation) == LABELLED_BY
            }) else {
                return Vec::new();
            };
            let count = (api.atspi_relation_get_n_targets)(relation).min(4);
            (0..count)
                .filter_map(|index| {
                    Node::owned(api, (api.atspi_relation_get_target)(relation, index))
                })
                .collect()
        }
    }

    fn focused_descendants(&self, maximum: usize) -> Option<Vec<Self>> {
        const MATCH_ALL: c_int = 1;
        const SORT_CANONICAL: c_int = 1;
        let api = self.api();
        let collection = self.interface(Interface::Collection)?;
        let states = Object::owned(api, unsafe { (api.atspi_state_set_new)(ptr::null_mut()) })?;
        unsafe { (api.atspi_state_set_add)(states.ptr(), State::Focused as c_int) };
        // Empty attribute, role and interface sets match every object.
        let rule = Object::owned(api, unsafe {
            (api.atspi_match_rule_new)(
                states.ptr(),
                MATCH_ALL,
                ptr::null_mut(),
                MATCH_ALL,
                ptr::null_mut(),
                MATCH_ALL,
                ptr::null_mut(),
                MATCH_ALL,
                0,
            )
        })?;
        let limit = c_int::try_from(maximum).ok()?.checked_add(1)?;
        let matches = api
            .call(|error| {
                NonNull::new(unsafe {
                    (api.atspi_collection_get_matches)(
                        collection.ptr(),
                        rule.ptr(),
                        SORT_CANONICAL,
                        limit,
                        1,
                        error,
                    )
                })
                .map(|array| Objects { api, array })
            })
            .flatten()?;
        let items = matches.items();
        if items.len() > maximum || items.iter().any(|item| item.is_null()) {
            return None;
        }
        Some(
            items
                .iter()
                .map(|&item| {
                    // The array keeps its own reference; take another for the node.
                    unsafe { (api.g_object_ref)(item) };
                    Node(Object {
                        api,
                        pointer: NonNull::new(item).expect("checked non-null"),
                        _thread_confined: std::marker::PhantomData,
                    })
                })
                .collect(),
        )
    }

    fn interface(&self, interface: Interface) -> Option<Object> {
        let api = self.api();
        let getter = match interface {
            Interface::Action => api.atspi_accessible_get_action_iface,
            Interface::EditableText => api.atspi_accessible_get_editable_text_iface,
            Interface::Selection => api.atspi_accessible_get_selection_iface,
            Interface::Text => api.atspi_accessible_get_text_iface,
            Interface::Value => api.atspi_accessible_get_value_iface,
            Interface::Component => api.atspi_accessible_get_component_iface,
            Interface::Collection => api.atspi_accessible_get_collection_iface,
        };
        Object::owned(api, unsafe { getter(self.ptr()) })
    }

    pub fn has_interface(&self, interface: Interface) -> bool {
        self.interface(interface).is_some()
    }

    pub fn bounds(&self) -> Option<Rect> {
        let api = self.api();
        let component = self.interface(Interface::Component)?;
        const SCREEN: c_int = 0;
        let rect = api.call_allocated(|error| unsafe {
            (api.atspi_component_get_extents)(component.ptr(), SCREEN, error)
        })?;
        // AtspiRect is a boxed value allocated with g_new(); it contains plain integers.
        let result = unsafe { *rect.as_ptr() };
        unsafe { (api.g_free)(rect.as_ptr().cast()) };
        Some(result)
    }

    pub fn text(&self, maximum: i32) -> Option<String> {
        let api = self.api();
        let text = self.interface(Interface::Text)?;
        let count =
            api.call(|error| unsafe { (api.atspi_text_get_character_count)(text.ptr(), error) })?;
        if count < 0 || (maximum < 0 && count > 4096) {
            return None;
        }
        let count = if maximum >= 0 {
            count.min(maximum)
        } else {
            count
        };
        api.call_string(|error| unsafe { (api.atspi_text_get_text)(text.ptr(), 0, count, error) })
    }

    pub fn set_text(&self, contents: &str) -> Option<bool> {
        let edit = self.interface(Interface::EditableText)?;
        let contents = CString::new(contents).ok()?;
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_editable_text_set_text_contents)(
                    edit.ptr(),
                    contents.as_ptr(),
                    error,
                )
            })
            .map(|ok| ok != 0)
    }

    pub fn actions(&self) -> Vec<String> {
        let api = self.api();
        let Some(action) = self.interface(Interface::Action) else {
            return Vec::new();
        };
        let count = api
            .call(|error| unsafe { (api.atspi_action_get_n_actions)(action.ptr(), error) })
            .unwrap_or_default();
        (0..count.min(16))
            .map(|index| {
                api.call_string(|error| unsafe {
                    (api.atspi_action_get_action_name)(action.ptr(), index, error)
                })
                .unwrap_or_default()
                .to_lowercase()
            })
            .collect()
    }

    pub fn do_action(&self, index: i32) -> Option<bool> {
        let action = self.interface(Interface::Action)?;
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_action_do_action)(action.ptr(), index, error)
            })
            .map(|ok| ok != 0)
    }

    pub fn selected(&self) -> Option<Self> {
        let api = self.api();
        let selection = self.interface(Interface::Selection)?;
        if api.call(|error| unsafe {
            (api.atspi_selection_get_n_selected_children)(selection.ptr(), error)
        })? < 1
        {
            return None;
        }
        api.call_node(|error| unsafe {
            (api.atspi_selection_get_selected_child)(selection.ptr(), 0, error)
        })
    }

    pub fn select_child(&self, index: i32) -> Option<bool> {
        let selection = self.interface(Interface::Selection)?;
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_selection_select_child)(selection.ptr(), index, error)
            })
            .map(|ok| ok != 0)
    }

    pub fn current_value(&self) -> Option<f64> {
        let value = self.interface(Interface::Value)?;
        self.api()
            .call(|error| unsafe { (self.api().atspi_value_get_current_value)(value.ptr(), error) })
    }

    pub fn value_range(&self) -> Option<(f64, f64, f64)> {
        let api = self.api();
        let value = self.interface(Interface::Value)?;
        let from =
            api.call(|error| unsafe { (api.atspi_value_get_minimum_value)(value.ptr(), error) })?;
        let to =
            api.call(|error| unsafe { (api.atspi_value_get_maximum_value)(value.ptr(), error) })?;
        let step = api
            .call(|error| unsafe { (api.atspi_value_get_minimum_increment)(value.ptr(), error) })?;
        (from.is_finite() && to.is_finite() && step.is_finite() && from <= to)
            .then_some((from, to, step))
    }

    pub fn set_value(&self, wanted: f64) -> Option<bool> {
        let value = self.interface(Interface::Value)?;
        self.api()
            .call(|error| unsafe {
                (self.api().atspi_value_set_current_value)(value.ptr(), wanted, error)
            })
            .map(|ok| ok != 0)
    }
}

const MAX_FOCUS_SOURCES: usize = 256;

thread_local! {
    // libatspi delivers callbacks in the thread pumping GLib's default context.
    static WATCHING: Cell<Option<(usize, Instant)>> = const { Cell::new(None) };
    // Focus state changes seen per application connection, and a floor that moves
    // whenever the table is emptied so that a count never repeats an earlier value.
    static FOCUS_EVENTS: RefCell<HashMap<usize, u64>> = RefCell::new(HashMap::new());
    static FOCUS_FLOOR: Cell<u64> = const { Cell::new(0) };
}

const EVENT_TYPES: &[&CStr] = &[
    c"object:property-change:accessible-name",
    c"object:text-changed",
    c"object:children-changed",
    c"object:state-changed",
    c"object:property-change:accessible-value",
];
const FOCUS_EVENT: &[u8] = b"object:state-changed:focused";

unsafe extern "C" fn on_event(event: *mut Event, _: Ptr) {
    let (Some(api), Some(event)) = (api(), NonNull::new(event)) else {
        return;
    };
    let (event_type, source) = unsafe { (event.as_ref().event_type, event.as_ref().source) };
    if !source.is_null() {
        let application = unsafe { application_key(source) };
        if let Some((watched, _)) = WATCHING.get() {
            if watched == application {
                WATCHING.set(Some((watched, Instant::now())));
            }
        }
        if !event_type.is_null()
            && unsafe { CStr::from_ptr(event_type) }
                .to_bytes()
                .starts_with(FOCUS_EVENT)
        {
            FOCUS_EVENTS.with_borrow_mut(|events| {
                if events.len() >= MAX_FOCUS_SOURCES && !events.contains_key(&application) {
                    let highest = events.values().copied().max().unwrap_or_default();
                    FOCUS_FLOOR.set(FOCUS_FLOOR.get() + highest + 1);
                    events.clear();
                }
                *events.entry(application).or_default() += 1;
            });
        }
    }
    // AtspiEventListenerCB transfers ownership of this boxed event to us.
    unsafe { (api.g_boxed_free)((api.atspi_event_get_type)(), event.as_ptr().cast()) };
}

pub struct EventWatch {
    listener: Object,
    registrations: Vec<&'static CStr>,
}

impl EventWatch {
    /// Start timing the events of the application that owns `node`.
    pub fn begin(&self, node: &Node, started: Instant) {
        WATCHING.set(Some((node.application_key(), started)));
    }
    pub fn last_event(&self) -> Option<Instant> {
        WATCHING.get().map(|(_, instant)| instant)
    }
    pub fn end(&self) {
        WATCHING.set(None);
    }
    /// A value that changes whenever a delivered event reports that an object of the
    /// application that owns `node` gained or lost the focused state.
    pub fn focus_events(&self, node: &Node) -> u64 {
        let application = node.application_key();
        FOCUS_FLOOR.get()
            + FOCUS_EVENTS.with_borrow(|events| events.get(&application).copied().unwrap_or(0))
    }
}

impl Drop for EventWatch {
    fn drop(&mut self) {
        self.end();
        let api = self.listener.api;
        for name in &self.registrations {
            api.call(|error| unsafe {
                (api.atspi_event_listener_deregister)(self.listener.ptr(), name.as_ptr(), error)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gerror_releases_owned_fallback_and_success_preserves_ownership() {
        let mut error_storage = 0u8;
        let error_pointer = ptr::from_mut(&mut error_storage).cast();
        let mut allocation = 0u8;
        let value_pointer = ptr::from_mut(&mut allocation);
        let released_results = Cell::new(0);
        let released_errors = Cell::new(0);
        let result = checked(
            |error| {
                unsafe { *error = error_pointer };
                value_pointer
            },
            |value| {
                assert_eq!(value, value_pointer);
                released_results.set(released_results.get() + 1);
            },
            |error| {
                assert_eq!(error, error_pointer);
                released_errors.set(released_errors.get() + 1);
            },
        );
        assert!(result.is_none());
        assert_eq!(released_results.get(), 1);
        assert_eq!(released_errors.get(), 1);

        let returned = checked(
            |_| value_pointer,
            |_| panic!("successful result was released"),
            |_| panic!("success has no error"),
        );
        assert_eq!(returned, Some(value_pointer));
    }
}
