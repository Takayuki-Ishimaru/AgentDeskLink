use std::{ffi::c_char, slice};

const MAX_CONFIG_BYTES: usize = 8192;
const MAX_SURFACES: usize = 16;
const MAX_FRAME_COORDINATE: f64 = 4096.0;
const KIND_DRAG: u32 = 1 << 0;
const KIND_SWIPE: u32 = 1 << 1;

const MAX_POINTS: usize = 64;
const MAX_DURATION_MS: f64 = 5000.0;
const SAMPLE_INTERVAL_MS: f64 = 16.0;
const MAX_SAMPLES: usize = 375;
const KEY_UNICODE_LIMIT: usize = 32;

/// Take the first Quartz-sized portion of a valid UTF-16 string. Swift supplies
/// the borrowed UTF-16 buffer and posts the resulting units through CoreGraphics.
#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_unicode_chunk(units: *const u16, length: usize) -> usize {
    if units.is_null() || length == 0 {
        return 0;
    }
    if length <= KEY_UNICODE_LIMIT {
        return length;
    }
    // Read only the pair crossing the proposed cut, never the entire string.
    let prefix = unsafe { slice::from_raw_parts(units, KEY_UNICODE_LIMIT + 1) };
    let crosses_pair = (0xd800..=0xdbff).contains(&prefix[KEY_UNICODE_LIMIT - 1])
        && (0xdc00..=0xdfff).contains(&prefix[KEY_UNICODE_LIMIT]);
    KEY_UNICODE_LIMIT - usize::from(crosses_pair)
}

#[cfg(test)]
#[test]
fn quartz_unicode_chunks_preserve_scalar_boundaries() {
    for text in [
        String::new(),
        "漢語".repeat(80),
        format!("{}🙂abc🙂", "a".repeat(31)),
        "a🙂界".repeat(40),
    ] {
        let original: Vec<_> = text.encode_utf16().collect();
        let mut remaining = original.as_slice();
        let mut joined = String::new();
        while !remaining.is_empty() {
            let length =
                unsafe { adl_mac_input_unicode_chunk(remaining.as_ptr(), remaining.len()) };
            assert!((1..=32).contains(&length));
            joined.push_str(&String::from_utf16(&remaining[..length]).unwrap());
            remaining = &remaining[length..];
        }
        assert_eq!(joined, text);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwipeBackend {
    Absent = 0,
    Scroll = 1,
    Touch = 2,
    Invalid = 3,
}

unsafe fn keyword<'a>(text: *const c_char, length: usize) -> &'a [u8] {
    if text.is_null() || !(4..=6).contains(&length) {
        return &[];
    }
    // Keywords are UTF-8 spans borrowed from the synchronous Swift caller.
    unsafe { slice::from_raw_parts(text.cast(), length) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_gesture_kind(text: *const c_char, length: usize) -> u32 {
    match unsafe { keyword(text, length) } {
        b"drag" => KIND_DRAG,
        b"swipe" => KIND_SWIPE,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_swipe_backend(
    text: *const c_char,
    length: usize,
) -> SwipeBackend {
    match unsafe { keyword(text, length) } {
        b"scroll" => SwipeBackend::Scroll,
        b"touch" => SwipeBackend::Touch,
        _ => SwipeBackend::Invalid,
    }
}

#[repr(C)]
pub struct InteractiveSurface {
    pub canonical_id: u32,
    pub kind_mask: u32,
    pub backend: u32,
    pub id_utf16_units: usize,
    pub kind_count: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl InteractiveSurface {
    fn valid(&self) -> bool {
        let backend_allowed = self.backend == SwipeBackend::Scroll as u32
            || self.backend == SwipeBackend::Touch as u32
            || (self.backend == SwipeBackend::Absent as u32 && self.kind_mask & KIND_SWIPE == 0);
        (1..=100).contains(&self.id_utf16_units)
            && self.canonical_id < MAX_SURFACES as u32
            && self.kind_mask != 0
            && self.kind_mask & !(KIND_DRAG | KIND_SWIPE) == 0
            && self.kind_mask.count_ones() as usize == self.kind_count
            && backend_allowed
            && self.x >= 0.0
            && self.y >= 0.0
            && self.width > 0.0
            && self.height > 0.0
            && self.x + self.width <= MAX_FRAME_COORDINATE
            && self.y + self.height <= MAX_FRAME_COORDINATE
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_interactive_config_valid(
    encoded_bytes: usize,
    surfaces: *const InteractiveSurface,
    count: usize,
) -> bool {
    if !(1..=MAX_CONFIG_BYTES).contains(&encoded_bytes) || count > MAX_SURFACES {
        return false;
    }
    if count == 0 {
        return true;
    }
    if surfaces.is_null() {
        return false;
    }
    // Swift interns identity slots using its canonical String equality and preserves input order.
    let surfaces = unsafe { slice::from_raw_parts(surfaces, count) };
    let mut seen = 0_u16;
    for surface in surfaces {
        if !surface.valid() {
            return false;
        }
        let bit = 1_u16 << surface.canonical_id;
        if seen & bit != 0 {
            return false;
        }
        seen |= bit;
    }
    true
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GesturePoint {
    pub x: f64,
    pub y: f64,
    pub time_ms: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GestureBounds {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl GestureBounds {
    fn contains(&self, point: GesturePoint, width: f64, height: f64) -> bool {
        point.x >= 0.0
            && point.x < width
            && point.y >= 0.0
            && point.y < height
            && point.x >= self.min_x
            && point.x < self.max_x
            && point.y >= self.min_y
            && point.y < self.max_y
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_gesture_plan(
    points: *const GesturePoint,
    count: usize,
    frame_width: i64,
    frame_height: i64,
    bounds: GestureBounds,
    output: *mut GesturePoint,
    capacity: usize,
) -> usize {
    if !(2..=MAX_POINTS).contains(&count) || points.is_null() || output.is_null() {
        return 0;
    }
    // The ABI takes disjoint buffers. The output may be uninitialized.
    let points = unsafe { slice::from_raw_parts(points, count) };
    let (width, height) = (frame_width as f64, frame_height as f64);
    let first = points[0];
    if first.time_ms != 0.0 || !bounds.contains(first, width, height) {
        return 0;
    }
    let mut segment_samples = [0; MAX_POINTS - 1];
    let mut total_samples = 0;
    let mut moved = false;
    for (pair, samples) in points.windows(2).zip(segment_samples.iter_mut()) {
        let (from, to) = (pair[0], pair[1]);
        if !(to.time_ms > from.time_ms && to.time_ms <= MAX_DURATION_MS)
            || !bounds.contains(to, width, height)
        {
            return 0;
        }
        moved |= to.x != first.x || to.y != first.y;
        *samples = ((to.time_ms - from.time_ms) / SAMPLE_INTERVAL_MS)
            .ceil()
            .max(1.0) as usize;
        total_samples += *samples;
    }
    // At most ceil(5000/16) + 62: 63 segments can add at most 62 extra roundups.
    if !moved || total_samples > MAX_SAMPLES || total_samples > capacity {
        return 0;
    }

    let mut index = 0;
    for (pair, steps) in points.windows(2).zip(segment_samples) {
        let (from, to) = (pair[0], pair[1]);
        for step in 1..=steps {
            let fraction = step as f64 / steps as f64;
            let sample = GesturePoint {
                x: from.x + (to.x - from.x) * fraction,
                y: from.y + (to.y - from.y) * fraction,
                time_ms: from.time_ms + (to.time_ms - from.time_ms) * fraction,
            };
            unsafe { output.add(index).write(sample) };
            index += 1;
        }
    }
    total_samples
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(canonical_id: u32, kind_mask: u32, backend: SwipeBackend) -> InteractiveSurface {
        InteractiveSurface {
            canonical_id,
            kind_mask,
            backend: backend as u32,
            id_utf16_units: 100,
            kind_count: kind_mask.count_ones() as usize,
            x: 0.0,
            y: 0.25,
            width: 4096.0,
            height: 4095.75,
        }
    }

    fn config(bytes: usize, rows: &[InteractiveSurface]) -> bool {
        unsafe { adl_mac_interactive_config_valid(bytes, rows.as_ptr(), rows.len()) }
    }

    #[test]
    fn validates_exact_gesture_keywords_and_backend_labels() {
        let kind = |s: &[u8]| unsafe { adl_mac_input_gesture_kind(s.as_ptr().cast(), s.len()) };
        let backend = |s: &[u8]| unsafe { adl_mac_input_swipe_backend(s.as_ptr().cast(), s.len()) };
        assert_eq!(kind(b"drag"), KIND_DRAG);
        assert_eq!(kind(b"swipe"), KIND_SWIPE);
        for unknown in [b"Drag".as_slice(), b"drag\0", b"touch", b"swipe\n", b""] {
            assert_eq!(kind(unknown), 0);
        }
        assert_eq!(backend(b"scroll"), SwipeBackend::Scroll);
        assert_eq!(backend(b"touch"), SwipeBackend::Touch);
        assert_eq!(backend(b"Scroll"), SwipeBackend::Invalid);
        assert_eq!(backend(b""), SwipeBackend::Invalid);
    }

    #[test]
    fn config_bounds_and_canonical_identity_duplicates_are_checked_independently() {
        let make_rows = |count| {
            (0..count)
                .map(|slot| surface(slot, KIND_DRAG, SwipeBackend::Absent))
                .collect::<Vec<_>>()
        };
        assert!(config(32, &[]));
        assert!(config(8192, &make_rows(16)));
        assert!(!config(8193, &make_rows(16)));
        assert!(!config(8192, &make_rows(17)));
        assert!(!config(
            128,
            &[surface(16, KIND_DRAG, SwipeBackend::Absent)]
        ));
        let mut rows = make_rows(2);
        rows[1].canonical_id = rows[0].canonical_id;
        assert!(!config(128, &rows));
        let mut row = surface(0, KIND_DRAG, SwipeBackend::Absent);
        row.id_utf16_units = 101;
        assert!(!config(128, &[row]));
        let mut row = surface(0, KIND_DRAG, SwipeBackend::Absent);
        row.id_utf16_units = 0;
        assert!(!config(128, &[row]));
        let mut row = surface(0, KIND_DRAG, SwipeBackend::Absent);
        row.x = 0.01;
        assert!(!config(128, &[row]));
        let mut row = surface(0, KIND_DRAG, SwipeBackend::Absent);
        row.height = f64::INFINITY;
        assert!(!config(128, &[row]));
    }

    #[test]
    fn configs_require_distinct_known_kinds_and_a_known_backend_for_swipes() {
        assert!(config(128, &[surface(0, KIND_DRAG, SwipeBackend::Touch)]));
        assert!(config(128, &[surface(0, KIND_SWIPE, SwipeBackend::Touch)]));
        assert!(config(
            128,
            &[surface(0, KIND_DRAG | KIND_SWIPE, SwipeBackend::Scroll)]
        ));
        assert!(!config(
            128,
            &[surface(0, KIND_SWIPE, SwipeBackend::Absent)]
        ));
        assert!(!config(128, &[surface(0, 0, SwipeBackend::Scroll)]));
        assert!(!config(
            128,
            &[surface(0, KIND_DRAG, SwipeBackend::Invalid)]
        ));
        let mut duplicate = surface(0, KIND_DRAG, SwipeBackend::Absent);
        duplicate.kind_count = 2;
        assert!(!config(128, &[duplicate]));
        assert!(!config(
            128,
            &[surface(0, KIND_DRAG | 0x40, SwipeBackend::Scroll)]
        ));
    }

    const BOUNDS: GestureBounds = GestureBounds {
        min_x: 1.0,
        min_y: 2.0,
        max_x: 101.0,
        max_y: 102.0,
    };
    const EMPTY: GesturePoint = GesturePoint {
        x: 0.0,
        y: 0.0,
        time_ms: 0.0,
    };

    fn point(x: f64, y: f64, time_ms: f64) -> GesturePoint {
        GesturePoint { x, y, time_ms }
    }

    fn plan(points: &[GesturePoint], out: &mut [GesturePoint]) -> usize {
        unsafe {
            adl_mac_input_gesture_plan(
                points.as_ptr(),
                points.len(),
                100,
                100,
                BOUNDS,
                out.as_mut_ptr(),
                out.len(),
            )
        }
    }

    #[test]
    fn plan_uses_half_open_bounds_and_keeps_fractional_sample_values() {
        let mut out = [EMPTY; 5];
        let points = [
            point(1.0, 2.0, -0.0),
            point(3.0, 8.0, 16.25),
            point(99.5, 99.25, 17.0),
        ];
        assert_eq!(plan(&points, &mut out), 3);
        assert_eq!(out[..3], [point(2.0, 5.0, 8.125), points[1], points[2]]);
        for end in [
            point(100.0, 50.0, 1.0),
            point(3.0, 100.0, 1.0),
            point(0.99, 3.0, 1.0),
            point(1.0, 1.99, 1.0),
        ] {
            assert_eq!(plan(&[points[0], end], &mut out), 0);
        }
        let exact_region_max = [points[0], point(101.0, 15.0, 1.0)];
        assert_eq!(
            unsafe {
                adl_mac_input_gesture_plan(
                    exact_region_max.as_ptr(),
                    2,
                    128,
                    128,
                    BOUNDS,
                    out.as_mut_ptr(),
                    out.len(),
                )
            },
            0
        );
    }

    #[test]
    fn plan_is_atomic_on_invalid_paths_or_capacity_and_respects_the_global_sample_limit() {
        let start = point(1.0, 2.0, 0.0);
        let mut out = [EMPTY; MAX_SAMPLES];
        assert_eq!(plan(&[start; MAX_POINTS + 1], &mut out), 0);
        for invalid in [
            [start, point(1.0, 2.0, 20.0)],
            [start, point(2.0, 2.0, 0.0)],
            [start, point(2.0, 2.0, 5000.001)],
            [start, point(f64::NAN, 2.0, 20.0)],
            [start, point(2.0, 2.0, f64::INFINITY)],
        ] {
            assert_eq!(plan(&invalid, &mut out), 0);
        }
        assert_eq!(plan(&[start, point(2.0, 2.0, 16.1)], &mut out[..1]), 0);
        assert_eq!(out, [EMPTY; MAX_SAMPLES]);
        let mut path = [start; MAX_POINTS];
        for (i, point) in path.iter_mut().enumerate().skip(1).take(MAX_POINTS - 2) {
            point.time_ms = i as f64 * 0.001;
        }
        path[MAX_POINTS - 1] = point(8.0, 20.0, 5000.0);
        assert_eq!(plan(&path, &mut out), MAX_SAMPLES);
        assert_eq!(out[MAX_SAMPLES - 1], path[MAX_POINTS - 1]);
        assert_eq!(
            plan(&[start, point(2.0, 2.0, f64::from_bits(1))], &mut out),
            1
        );
    }
}
