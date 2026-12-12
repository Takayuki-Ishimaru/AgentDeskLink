use crate::input_ownership::{valid_bits, A, BACK, CTRL, LEFT, MAX_UNITS, UNICODE};
use std::{mem::size_of, slice};

const VK_LBUTTON: u16 = 0x01;
const VK_BACK: u16 = 0x08;
const VK_CONTROL: u16 = 0x11;
const VK_A: u16 = 0x41;
const VK_LCONTROL: u16 = 0xa2;
const VK_PACKET: u16 = 0xe7;

const INPUT_MOUSE: u32 = 0;
const INPUT_KEYBOARD: u32 = 1;
const MOUSE_MOVE_ABSOLUTE: u32 = 0x0001 | 0x2000 | 0x4000 | 0x8000;
const MOUSE_LEFTDOWN: u32 = 0x0002;
const MOUSE_LEFTUP: u32 = 0x0004;
const MOUSE_WHEEL: u32 = 0x0800;
const MOUSE_HWHEEL: u32 = 0x1000;
const KEY_UP: u32 = 0x0002;
const KEY_UNICODE: u32 = 0x0004;
const MAX_EVENTS: usize = 2 * MAX_UNITS;

pub(crate) const MOVE: u32 = 0;
pub(crate) const LEFT_DOWN: u32 = 1;
pub(crate) const LEFT_UP: u32 = 2;
pub(crate) const WHEEL: u32 = 3;
pub(crate) const HWHEEL: u32 = 4;
pub(crate) const KEY_DOWN: u32 = 5;
pub(crate) const KEY_RELEASE: u32 = 6;
pub(crate) const UNICODE_DOWN: u32 = 7;
pub(crate) const UNICODE_UP: u32 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputEvent {
    pub(crate) kind: u32,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) data: i32,
}

impl InputEvent {
    const fn simple(kind: u32, data: i32) -> Self {
        Self {
            kind,
            x: 0,
            y: 0,
            data,
        }
    }

    fn to_native(self, tag: usize) -> Option<NativeInput> {
        let mouse = |flags| NativeInput {
            kind: INPUT_MOUSE,
            value: NativeInputValue {
                mouse: MouseInput {
                    x: self.x,
                    y: self.y,
                    data: self.data as u32,
                    flags,
                    time: 0,
                    tag,
                },
            },
        };
        match self.kind {
            MOVE if (0..=65535).contains(&self.x)
                && (0..=65535).contains(&self.y)
                && self.data == 0 =>
            {
                Some(mouse(MOUSE_MOVE_ABSOLUTE))
            }
            LEFT_DOWN if self.x == 0 && self.y == 0 && self.data == 0 => {
                Some(mouse(MOUSE_LEFTDOWN))
            }
            LEFT_UP if self.x == 0 && self.y == 0 && self.data == 0 => Some(mouse(MOUSE_LEFTUP)),
            WHEEL | HWHEEL if self.x == 0 && self.y == 0 && (-1200..=1200).contains(&self.data) => {
                Some(mouse(if self.kind == WHEEL {
                    MOUSE_WHEEL
                } else {
                    MOUSE_HWHEEL
                }))
            }
            KEY_DOWN | KEY_RELEASE | UNICODE_DOWN | UNICODE_UP if self.x == 0 && self.y == 0 => {
                let code = u16::try_from(self.data).ok()?;
                let unicode = matches!(self.kind, UNICODE_DOWN | UNICODE_UP);
                if !unicode && !matches!(code, VK_CONTROL | VK_A | VK_BACK) {
                    return None;
                }
                let up = matches!(self.kind, KEY_RELEASE | UNICODE_UP);
                Some(NativeInput {
                    kind: INPUT_KEYBOARD,
                    value: NativeInputValue {
                        keyboard: KeyboardInput {
                            key: if unicode { 0 } else { code },
                            scan: if unicode { code } else { 0 },
                            flags: (if up { KEY_UP } else { 0 })
                                | (if unicode { KEY_UNICODE } else { 0 }),
                            time: 0,
                            tag,
                        },
                    },
                })
            }
            _ => None,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    pub(crate) x: i32,
    pub(crate) y: i32,
    data: u32,
    flags: u32,
    time: u32,
    tag: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyboardInput {
    key: u16,
    scan: u16,
    flags: u32,
    time: u32,
    tag: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
union NativeInputValue {
    mouse: MouseInput,
    keyboard: KeyboardInput,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeInput {
    pub(crate) kind: u32,
    value: NativeInputValue,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct InputDispatch {
    pub(crate) requested: u32,
    pub(crate) sent: u32,
}

#[repr(C)]
pub(crate) struct CursorPoint {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

#[link(name = "user32")]
extern "system" {
    fn SendInput(count: u32, events: *const NativeInput, event_size: i32) -> u32;
    fn GetSystemMetrics(index: i32) -> i32;
    pub(crate) fn GetCursorPos(point: *mut CursorPoint) -> i32;
    fn GetAsyncKeyState(key: i32) -> i16;
}

extern "system" {
    fn Sleep(milliseconds: u32);
}

fn dispatch(
    events: &[InputEvent],
    tag: usize,
    send: impl FnOnce(&[NativeInput]) -> u32,
) -> InputDispatch {
    if events.is_empty() || events.len() > MAX_EVENTS {
        return InputDispatch::default();
    }
    let mut packets = [InputEvent::simple(LEFT_UP, 0).to_native(tag).unwrap(); MAX_EVENTS];
    for (packet, &event) in packets.iter_mut().zip(events) {
        let Some(native) = event.to_native(tag) else {
            return InputDispatch::default();
        };
        *packet = native;
    }
    InputDispatch {
        requested: events.len() as u32,
        sent: send(&packets[..events.len()]),
    }
}

fn send_native(packets: &[NativeInput]) -> u32 {
    unsafe {
        SendInput(
            packets.len() as u32,
            packets.as_ptr(),
            size_of::<NativeInput>() as i32,
        )
    }
}

/// Dispatch an already guarded batch and report the exact count for low-level
/// hook receipt verification. Invalid batches never reach SendInput.
///
/// # Safety
/// `events` points to `count` initialized events for this synchronous call.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_dispatch_input(
    events: *const InputEvent,
    count: usize,
    tag: usize,
) -> InputDispatch {
    if events.is_null() || count == 0 || count > MAX_EVENTS {
        return InputDispatch::default();
    }
    dispatch(
        unsafe { slice::from_raw_parts(events, count) },
        tag,
        send_native,
    )
}

fn release_events(bits: u32, units: &[u16], crash_recovery: bool, out: &mut [InputEvent]) -> usize {
    let mut count = 0;
    let mut push = |event| {
        out[count] = event;
        count += 1;
    };
    if bits & LEFT != 0 {
        push(InputEvent::simple(LEFT_UP, 0));
    }
    // Preserve each path's release order, including control before A for an
    // abandoned journal and A before control during an active sequence.
    let keys = if crash_recovery {
        [(CTRL, VK_CONTROL), (A, VK_A)]
    } else {
        [(A, VK_A), (CTRL, VK_CONTROL)]
    };
    for (mask, code) in keys.into_iter().chain([(BACK, VK_BACK)]) {
        if bits & mask != 0 {
            push(InputEvent::simple(KEY_RELEASE, i32::from(code)));
        }
    }
    for &unit in units {
        push(InputEvent::simple(UNICODE_UP, i32::from(unit)));
    }
    count
}

/// # Safety
/// Nonempty `units` points to `count` persisted UTF-16 code units.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_dispatch_owned_release(
    bits: u32,
    units: *const u16,
    count: usize,
    tag: usize,
    crash_recovery: bool,
) -> InputDispatch {
    if bits == 0 || !valid_bits(bits, count) || (count != 0 && units.is_null()) {
        return InputDispatch::default();
    }
    let units = if count == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(units, count) }
    };
    let mut events = [InputEvent::simple(LEFT_UP, 0); 4 + MAX_UNITS];
    let length = release_events(bits, units, crash_recovery, &mut events);
    dispatch(&events[..length], tag, send_native)
}

fn normalize(point: i32, origin: i32, size: i32) -> Option<i32> {
    let offset = i64::from(point) - i64::from(origin);
    (size > 1 && (0..i64::from(size)).contains(&offset))
        .then(|| (((2 * offset + 1) * 65536) / (2 * i64::from(size))) as i32)
}

#[no_mangle]
pub extern "C" fn adl_uia_desktop_mouse_move(x: i32, y: i32, output: &mut InputEvent) -> bool {
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    let [origin_x, origin_y, width, height] = [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|metric| unsafe { GetSystemMetrics(metric) });
    let x = normalize(x, origin_x, width);
    let y = normalize(y, origin_y, height);
    match (x, y) {
        (Some(x), Some(y)) => {
            *output = InputEvent {
                kind: MOVE,
                x,
                y,
                data: 0,
            };
            true
        }
        _ => false,
    }
}

#[no_mangle]
pub extern "C" fn adl_uia_wait_for_cursor(x: i32, y: i32) -> bool {
    for _ in 0..20 {
        let mut point = CursorPoint { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut point) } != 0 && point.x == x && point.y == y {
            return true;
        }
        unsafe { Sleep(2) };
    }
    false
}

fn key_is_held(key: u16) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

fn allowed_held_key(key: u16, owned: u32) -> bool {
    let mask = match key {
        VK_LBUTTON => LEFT,
        VK_CONTROL | VK_LCONTROL => CTRL,
        VK_A => A,
        VK_BACK => BACK,
        VK_PACKET => UNICODE,
        _ => return false,
    };
    owned & mask != 0
}

#[no_mangle]
pub extern "C" fn adl_uia_no_unowned_held_input(owned: u32) -> bool {
    (1..256).all(|key| !key_is_held(key) || allowed_held_key(key, owned))
}

#[no_mangle]
pub extern "C" fn adl_uia_wait_for_owned_release(owned: u32, crash_recovery: bool) -> bool {
    for _ in 0..if crash_recovery { 100 } else { 50 } {
        let held = [
            (LEFT, VK_LBUTTON),
            (CTRL, VK_CONTROL),
            (A, VK_A),
            (BACK, VK_BACK),
        ]
        .into_iter()
        .fold(false, |held, (mask, key)| {
            held | (owned & mask != 0 && key_is_held(key))
        });
        if !held {
            return true;
        }
        unsafe { Sleep(2) };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_input_layout_and_flags_are_exact() {
        let pointer = size_of::<usize>();
        assert_eq!(size_of::<NativeInput>(), if pointer == 8 { 40 } else { 28 });
        assert_eq!(size_of::<MouseInput>(), if pointer == 8 { 32 } else { 24 });
        assert_eq!(
            size_of::<KeyboardInput>(),
            if pointer == 8 { 24 } else { 16 }
        );
        let mouse = InputEvent::simple(HWHEEL, -1200).to_native(61).unwrap();
        let keyboard = InputEvent::simple(UNICODE_UP, 0xd83d)
            .to_native(61)
            .unwrap();
        unsafe {
            assert_eq!(
                (
                    mouse.kind,
                    mouse.value.mouse.data,
                    mouse.value.mouse.flags,
                    mouse.value.mouse.tag
                ),
                (INPUT_MOUSE, (-1200_i32) as u32, MOUSE_HWHEEL, 61)
            );
            assert_eq!(
                (
                    keyboard.kind,
                    keyboard.value.keyboard.key,
                    keyboard.value.keyboard.scan,
                    keyboard.value.keyboard.flags,
                    keyboard.value.keyboard.tag
                ),
                (INPUT_KEYBOARD, 0, 0xd83d, KEY_UP | KEY_UNICODE, 61)
            );
        }
    }

    #[test]
    fn rejects_invalid_batches_atomically_and_preserves_partial_receipt_count() {
        let valid = [
            InputEvent::simple(LEFT_DOWN, 0),
            InputEvent::simple(LEFT_UP, 0),
        ];
        let invalid = [valid[0], InputEvent::simple(KEY_DOWN, 0x5b)];
        assert_eq!(
            dispatch(&invalid, 5, |_| panic!("invalid batch sent")),
            InputDispatch::default()
        );
        assert_eq!(
            dispatch(&[valid[0]; MAX_EVENTS + 1], 5, |_| panic!(
                "oversized batch sent"
            )),
            InputDispatch::default()
        );
        let result = dispatch(&valid, 5, |packets| {
            assert_eq!(packets.len(), 2);
            assert!(packets.iter().all(|p| unsafe { p.value.mouse.tag } == 5));
            1
        });
        assert_eq!(
            result,
            InputDispatch {
                requested: 2,
                sent: 1
            }
        );
    }

    #[test]
    fn release_emits_only_owned_inputs_and_preserves_the_two_control_key_orders() {
        let mut events = [InputEvent::simple(LEFT_UP, 0); 4 + MAX_UNITS];
        let owned = LEFT | CTRL | A | BACK | UNICODE;
        let units = [0xd83d, 0xde80];
        for (recovery, first, second) in [(true, VK_CONTROL, VK_A), (false, VK_A, VK_CONTROL)] {
            let length = release_events(owned, &units, recovery, &mut events);
            let actual: Vec<_> = events[..length]
                .iter()
                .map(|event| (event.kind, event.data))
                .collect();
            assert_eq!(
                actual,
                [
                    (LEFT_UP, 0),
                    (KEY_RELEASE, i32::from(first)),
                    (KEY_RELEASE, i32::from(second)),
                    (KEY_RELEASE, i32::from(VK_BACK)),
                    (UNICODE_UP, 0xd83d),
                    (UNICODE_UP, 0xde80)
                ]
            );
        }
        assert_eq!(release_events(BACK, &[], false, &mut events), 1);
        assert_eq!(
            (events[0].kind, events[0].data),
            (KEY_RELEASE, i32::from(VK_BACK))
        );
    }

    #[test]
    fn maps_exact_signed_desktop_pixels_without_integer_wrap_and_only_known_keys_are_exempt() {
        assert_eq!(normalize(-1920, -1920, 1920), Some(17));
        assert_eq!(normalize(-1, -1920, 1920), Some(65518));
        assert_eq!(normalize(0, -1920, 1920), None);
        assert_eq!(normalize(i32::MAX, i32::MIN, i32::MAX), None);
        assert_eq!(normalize(1, 1, 1), None);
        assert!(allowed_held_key(VK_CONTROL, CTRL) && allowed_held_key(VK_LCONTROL, CTRL));
        assert!(allowed_held_key(VK_PACKET, UNICODE));
        assert!(!allowed_held_key(0xa3, CTRL)); // Right control was never owned.
        assert!(!allowed_held_key(VK_A, LEFT | BACK));
    }
}
