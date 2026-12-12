use std::ffi::c_void;
use std::{slice, str};

const MAX_SURFACES: usize = 16;
const MAX_SURFACE_ID_UNITS: usize = 100;
const MAX_SURFACE_ID_BYTES: usize = MAX_SURFACE_ID_UNITS * 3;
const SURFACE_LIMIT: i32 = 4096;
const MAX_POINTS: usize = 64;
const MAX_TIME_MS: i64 = 5000;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Some tags originate only in the C++ JSON projection.
pub enum JsonKind {
    Missing = 0,
    Null = 1,
    Object = 2,
    Array = 3,
    String = 4,
    Boolean = 5,
    Integer = 6,
    Number = 7,
}

// Views borrow already-parsed nlohmann values, preserving its integer and
// floating-point conversions without a second JSON parser or wire encoding.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct JsonValue {
    pub(crate) node: *const c_void,
    pub(crate) text: *const u8,
    pub(crate) len: usize,
    pub(crate) integer: i64,
    pub(crate) number: f64,
    pub(crate) kind: JsonKind,
}

pub(crate) type JsonRead = unsafe extern "C" fn(*const c_void, *const u8, usize, usize) -> JsonValue;

struct Json {
    value: JsonValue,
    read: JsonRead,
}

impl Json {
    fn member(&self, key: &[u8]) -> Self {
        Self {
            value: unsafe { (self.read)(self.value.node, key.as_ptr(), key.len(), 0) },
            read: self.read,
        }
    }

    fn item(&self, index: usize) -> Self {
        Self {
            value: unsafe { (self.read)(self.value.node, std::ptr::null(), 0, index) },
            read: self.read,
        }
    }

    fn exact_fields(&self, allowed: &[&[u8]]) -> bool {
        self.value.kind == JsonKind::Object
            && self.value.len
                == allowed
                    .iter()
                    .filter(|key| self.member(key).value.kind != JsonKind::Missing)
                    .count()
    }

    fn text(&self) -> Option<&[u8]> {
        if self.value.kind != JsonKind::String {
            return None;
        }
        if self.value.len == 0 {
            return Some(&[]);
        }
        if self.value.text.is_null() || self.value.len > isize::MAX as usize {
            return None;
        }
        Some(unsafe { slice::from_raw_parts(self.value.text, self.value.len) })
    }

    fn integer(&self) -> Option<i64> {
        (self.value.kind == JsonKind::Integer).then_some(self.value.integer)
    }

    fn number(&self) -> Option<f64> {
        matches!(self.value.kind, JsonKind::Integer | JsonKind::Number).then_some(self.value.number)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl InputRect {
    pub(crate) const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self { left, top, right, bottom }
    }

    fn contains(self, x: i32, y: i32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    fn source_offset(self, x: f64, y: f64) -> Option<(i32, i32)> {
        let width = self.right.checked_sub(self.left)?;
        let height = self.bottom.checked_sub(self.top)?;
        if !(0.0..f64::from(width)).contains(&x) || !(0.0..f64::from(height)).contains(&y) {
            return None;
        }
        Some((x.floor() as i32, y.floor() as i32))
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwipeBackend {
    None = 0,
    Scroll = 1,
    Touch = 2,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputSurface {
    pub(crate) region: InputRect,
    id: [u8; MAX_SURFACE_ID_BYTES],
    pub(crate) id_len: u16,
    pub(crate) drag: bool,
    pub(crate) swipe: bool,
    pub(crate) swipe_backend: SwipeBackend,
}

impl InputSurface {
    fn id(&self) -> Option<&[u8]> {
        self.id.get(..usize::from(self.id_len))
    }
}

fn parse_config(root: Json) -> Option<(bool, Vec<InputSurface>)> {
    if root.value.kind == JsonKind::Object && root.value.len == 0 {
        return Some((false, Vec::new()));
    }
    if !root.exact_fields(&[b"enabled", b"surfaces"]) {
        return None;
    }
    let enabled = root.member(b"enabled").value;
    let entries = root.member(b"surfaces");
    if enabled.kind != JsonKind::Boolean
        || entries.value.kind != JsonKind::Array
        || entries.value.len > MAX_SURFACES
    {
        return None;
    }
    let mut surfaces: Vec<InputSurface> = Vec::with_capacity(entries.value.len);
    for index in 0..entries.value.len {
        let surface = parse_surface(entries.item(index))?;
        if surfaces.iter().any(|other| other.id() == surface.id()) {
            return None;
        }
        surfaces.push(surface);
    }
    Some((enabled.integer != 0, surfaces))
}

fn parse_surface(entry: Json) -> Option<InputSurface> {
    if !entry.exact_fields(&[b"id", b"region", b"kinds", b"swipe_backend"]) {
        return None;
    }
    let id = entry.member(b"id");
    let id = str::from_utf8(id.text()?).ok()?;
    if id.is_empty() || id.contains('\0') || id.encode_utf16().count() > MAX_SURFACE_ID_UNITS {
        return None;
    }
    let region = entry.member(b"region");
    if !region.exact_fields(&[b"x", b"y", b"width", b"height"]) || region.value.len != 4 {
        return None;
    }
    let coordinate = |name: &[u8]| {
        let value = i32::try_from(region.member(name).integer()?).ok()?;
        (0..=SURFACE_LIMIT).contains(&value).then_some(value)
    };
    let (x, y) = (coordinate(b"x")?, coordinate(b"y")?);
    let (width, height) = (coordinate(b"width")?, coordinate(b"height")?);
    if width == 0 || height == 0 || x + width > SURFACE_LIMIT || y + height > SURFACE_LIMIT {
        return None;
    }
    let kinds = entry.member(b"kinds");
    if kinds.value.kind != JsonKind::Array || !(1..=2).contains(&kinds.value.len) {
        return None;
    }
    let (mut drag, mut swipe) = (false, false);
    for index in 0..kinds.value.len {
        match kinds.item(index).text()? {
            b"drag" if !drag => drag = true,
            b"swipe" if !swipe => swipe = true,
            _ => return None,
        }
    }
    let backend = entry.member(b"swipe_backend");
    let swipe_backend = match (backend.value.kind, backend.text()) {
        (JsonKind::Missing, _) if swipe => SwipeBackend::Scroll,
        (JsonKind::Missing, _) => SwipeBackend::None,
        (_, Some(b"scroll")) => SwipeBackend::Scroll,
        (_, Some(b"touch")) => SwipeBackend::Touch,
        _ => return None,
    };
    let mut stored_id = [0; MAX_SURFACE_ID_BYTES];
    stored_id
        .get_mut(..id.len())?
        .copy_from_slice(id.as_bytes());
    Some(InputSurface {
        region: InputRect {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        },
        id: stored_id,
        id_len: id.len() as u16,
        drag,
        swipe,
        swipe_backend,
    })
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureStatus {
    Ok = 0,
    Fields = 1,
    Kind = 2,
    Surface = 3,
    SwipeBackend = 4,
    DragBackend = 5,
    Point = 6,
    Time = 7,
    Bounds = 8,
    NoMovement = 9,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureKind {
    Drag = 0,
    Swipe = 1,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gesture {
    pub(crate) expected_revision: i64,
    pub(crate) surface_index: usize,
    pub(crate) kind: GestureKind,
}

fn gesture_header(root: &Json, surfaces: &[InputSurface]) -> Result<Gesture, GestureStatus> {
    if !root.exact_fields(&[
        b"op",
        b"request_id",
        b"target_id",
        b"session_id",
        b"expected_revision",
        b"input_token",
        b"surface_id",
        b"kind",
        b"points",
        b"swipe_backend",
    ]) {
        return Err(GestureStatus::Fields);
    }
    let surface_id = root.member(b"surface_id");
    let surface_id = surface_id.text().ok_or(GestureStatus::Fields)?;
    let kind = root.member(b"kind");
    let kind = kind.text().ok_or(GestureStatus::Fields)?;
    let expected_revision = root
        .member(b"expected_revision")
        .integer()
        .ok_or(GestureStatus::Fields)?;
    if root.member(b"input_token").value.kind != JsonKind::String || !gesture_points_field(root) {
        return Err(GestureStatus::Fields);
    }
    let kind = match kind {
        b"drag" => GestureKind::Drag,
        b"swipe" => GestureKind::Swipe,
        _ => return Err(GestureStatus::Kind),
    };
    let (surface_index, surface) = surfaces
        .iter()
        .enumerate()
        .find(|(_, surface)| surface.id() == Some(surface_id))
        .ok_or(GestureStatus::Surface)?;
    let backend = root.member(b"swipe_backend");
    match kind {
        GestureKind::Drag if !surface.drag => return Err(GestureStatus::Surface),
        GestureKind::Swipe if !surface.swipe => return Err(GestureStatus::Surface),
        GestureKind::Swipe
            if surface.swipe_backend != SwipeBackend::Scroll
                || backend.text() != Some(b"scroll") =>
        {
            return Err(GestureStatus::SwipeBackend);
        }
        GestureKind::Drag if backend.value.kind != JsonKind::Missing => {
            return Err(GestureStatus::DragBackend);
        }
        _ => {}
    }
    Ok(Gesture {
        expected_revision,
        surface_index,
        kind,
    })
}

fn gesture_points_field(root: &Json) -> bool {
    let points = root.member(b"points").value;
    points.kind == JsonKind::Array && (2..=MAX_POINTS).contains(&points.len)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputPoint {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) time_ms: u32,
}

fn point_offset(point: &Json, bounds: InputRect) -> Option<(i32, i32)> {
    bounds.source_offset(point.member(b"x").number()?, point.member(b"y").number()?)
}

fn gesture_plan(
    root: &Json,
    bounds: InputRect,
    region: InputRect,
) -> Result<Vec<InputPoint>, GestureStatus> {
    if !gesture_points_field(root) {
        return Err(GestureStatus::Fields);
    }
    let points = root.member(b"points");
    let mut plan = Vec::with_capacity(points.value.len);
    let mut previous_time = None;
    for index in 0..points.value.len {
        let point = points.item(index);
        if !point.exact_fields(&[b"x", b"y", b"t_ms"]) {
            return Err(GestureStatus::Point);
        }
        let time = point
            .member(b"t_ms")
            .integer()
            .ok_or(GestureStatus::Point)?;
        let (x, y) = point_offset(&point, bounds).ok_or(GestureStatus::Point)?;
        if !(0..=MAX_TIME_MS).contains(&time) {
            return Err(GestureStatus::Time);
        }
        if previous_time.map_or(time != 0, |previous| time <= previous) || !region.contains(x, y) {
            return Err(GestureStatus::Bounds);
        }
        plan.push(InputPoint {
            x: x + bounds.left,
            y: y + bounds.top,
            time_ms: time as u32,
        });
        previous_time = Some(time);
    }
    if plan
        .iter()
        .all(|point| (point.x, point.y) == (plan[0].x, plan[0].y))
    {
        return Err(GestureStatus::NoMovement);
    }
    Ok(plan)
}

/// # Safety
/// The view and callback must borrow stable JSON for the call. `surfaces`
/// provides `capacity` writable entries; `enabled` and `count` are writable.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_interactive_config(
    root: JsonValue,
    read: JsonRead,
    surfaces: *mut InputSurface,
    capacity: usize,
    enabled: *mut bool,
    count: *mut usize,
) -> bool {
    let Some((active, parsed)) = parse_config(Json { value: root, read }) else {
        return false;
    };
    if enabled.is_null() || count.is_null() || parsed.len() > capacity {
        return false;
    }
    if !parsed.is_empty() {
        if surfaces.is_null() {
            return false;
        }
        unsafe { surfaces.copy_from_nonoverlapping(parsed.as_ptr(), parsed.len()) };
    }
    unsafe {
        enabled.write(active);
        count.write(parsed.len())
    };
    true
}

/// # Safety
/// The view and callback must borrow stable JSON for the call. `surfaces`
/// provides `count` readable entries and `output` is writable.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_gesture_admission(
    root: JsonValue,
    read: JsonRead,
    surfaces: *const InputSurface,
    count: usize,
    output: *mut Gesture,
) -> GestureStatus {
    if count > MAX_SURFACES || (count != 0 && surfaces.is_null()) || output.is_null() {
        return GestureStatus::Fields;
    }
    let surfaces = unsafe { super::ffi_slice(surfaces, count) };
    match gesture_header(&Json { value: root, read }, surfaces) {
        Ok(gesture) => {
            unsafe { output.write(gesture) };
            GestureStatus::Ok
        }
        Err(status) => status,
    }
}

/// # Safety
/// The view and callback must borrow stable JSON for the call. `output`
/// provides `capacity` writable entries and `count` is writable.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_gesture_plan(
    root: JsonValue,
    read: JsonRead,
    bounds: InputRect,
    region: InputRect,
    output: *mut InputPoint,
    capacity: usize,
    count: *mut usize,
) -> GestureStatus {
    match gesture_plan(&Json { value: root, read }, bounds, region) {
        Ok(plan) if !output.is_null() && !count.is_null() && plan.len() <= capacity => {
            unsafe {
                output.copy_from_nonoverlapping(plan.as_ptr(), plan.len());
                count.write(plan.len());
            }
            GestureStatus::Ok
        }
        Ok(_) => GestureStatus::Fields,
        Err(status) => status,
    }
}

/// # Safety
/// `output` must be writable when non-null.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_source_point(
    x: f64,
    y: f64,
    bounds: InputRect,
    output: *mut InputPoint,
) -> bool {
    match bounds.source_offset(x, y) {
        Some((x, y)) if !output.is_null() => {
            unsafe {
                output.write(InputPoint {
                    x: x + bounds.left,
                    y: y + bounds.top,
                    time_ms: 0,
                })
            };
            true
        }
        _ => false,
    }
}
