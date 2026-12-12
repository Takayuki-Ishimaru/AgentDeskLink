use std::{
    ffi::c_void,
    slice,
    sync::atomic::{AtomicU64, Ordering},
};

const MAGIC: u32 = 0x4144_4c49;
const VERSION: u32 = 1;
pub(crate) const LEFT: u32 = 1;
pub(crate) const CTRL: u32 = 2;
pub(crate) const A: u32 = 4;
pub(crate) const BACK: u32 = 8;
pub(crate) const UNICODE: u32 = 16;
const ALL: u32 = LEFT | CTRL | A | BACK | UNICODE;
pub(crate) const MAX_UNITS: usize = 16;
const RECORD_BYTES: usize = 64;
const CHECKSUM_OFFSET: usize = 56;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct JournalState {
    sequence: u64,
    pub(crate) bits: u32,
    pub(crate) count: u32,
    pub(crate) units: [u16; MAX_UNITS],
}

pub(crate) fn valid_bits(bits: u32, count: usize) -> bool {
    bits & !ALL == 0 && count <= MAX_UNITS && ((bits & UNICODE != 0) == (count != 0))
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(2_166_136_261_u32, |value, &byte| {
        (value ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

fn read_u32(bytes: &[u8; RECORD_BYTES], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

impl JournalState {
    fn decode(bytes: &[u8; RECORD_BYTES]) -> Option<Self> {
        let sequence = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let bits = read_u32(bytes, 16);
        let count = read_u32(bytes, 20);
        if sequence == 0
            || read_u32(bytes, 8) != MAGIC
            || read_u32(bytes, 12) != VERSION
            || !valid_bits(bits, count as usize)
            || read_u32(bytes, CHECKSUM_OFFSET) != checksum(&bytes[..CHECKSUM_OFFSET])
        {
            return None;
        }
        let mut units = [0; MAX_UNITS];
        for (unit, source) in units
            .iter_mut()
            .zip(bytes[24..CHECKSUM_OFFSET].chunks_exact(2))
        {
            *unit = u16::from_le_bytes(source.try_into().unwrap());
        }
        Some(Self {
            sequence,
            bits,
            count,
            units,
        })
    }

    fn encode(self) -> [u8; RECORD_BYTES] {
        let mut record = [0; RECORD_BYTES];
        record[..8].copy_from_slice(&self.sequence.to_le_bytes());
        record[8..12].copy_from_slice(&MAGIC.to_le_bytes());
        record[12..16].copy_from_slice(&VERSION.to_le_bytes());
        record[16..20].copy_from_slice(&self.bits.to_le_bytes());
        record[20..24].copy_from_slice(&self.count.to_le_bytes());
        for (destination, unit) in record[24..CHECKSUM_OFFSET]
            .chunks_exact_mut(2)
            .zip(self.units)
        {
            destination.copy_from_slice(&unit.to_le_bytes());
        }
        let signature = checksum(&record[..CHECKSUM_OFFSET]);
        record[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4].copy_from_slice(&signature.to_le_bytes());
        record
    }

    fn load(bytes: &[u8]) -> Option<Self> {
        let mut records = bytes.chunks_exact(RECORD_BYTES);
        let mut next = || {
            records
                .next()
                .and_then(|record| Self::decode(record.try_into().unwrap()))
        };
        match (next(), next()) {
            (Some(first), Some(second)) if first.sequence > second.sequence => Some(first),
            (_, Some(second)) => Some(second),
            (first, None) => first,
        }
    }

    fn persist(
        &mut self,
        next: Self,
        writer: &mut impl FnMut(usize, &[u8; RECORD_BYTES]) -> bool,
    ) -> bool {
        let offset = ((next.sequence - 1) % 2) as usize * RECORD_BYTES;
        if !writer(offset, &next.encode()) {
            return false;
        }
        // Publish exactly after a successful write and flush of this slot.
        *self = next;
        true
    }

    fn store(
        &mut self,
        bits: u32,
        units: &[u16],
        mut writer: impl FnMut(usize, &[u8; RECORD_BYTES]) -> bool,
    ) -> bool {
        if !valid_bits(bits, units.len()) || self.sequence == u64::MAX {
            return false;
        }
        let mut next = Self {
            sequence: self.sequence + 1,
            bits,
            count: units.len() as u32,
            units: [0; MAX_UNITS],
        };
        next.units[..units.len()].copy_from_slice(units);
        if !self.persist(next, &mut writer) {
            return false;
        }
        // Verified release clears the earlier slot as well, so neither
        // durable copy retains UTF-16 units from the previous ownership.
        if bits == 0 && next.sequence < u64::MAX {
            next.sequence += 1;
            return self.persist(next, &mut writer);
        }
        true
    }
}

/// # Safety
/// Non-null `bytes` contains a bounded and initialized read of the Windows v1
/// journal. `output` points to writable and disjoint state storage.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_journal_load(
    bytes: *const u8,
    length: usize,
    output: *mut JournalState,
) -> bool {
    if bytes.is_null() || output.is_null() || !(RECORD_BYTES..=RECORD_BYTES * 2).contains(&length) {
        return false;
    }
    let Some(state) = JournalState::load(unsafe { slice::from_raw_parts(bytes, length) }) else {
        return false;
    };
    unsafe { output.write(state) };
    true
}

type WriteSlot = unsafe extern "C" fn(*mut c_void, usize, *const u8, usize) -> bool;

/// # Safety
/// `state` is unique mutable journal state, the input units are separately
/// borrowed, and `writer` is synchronous. It returns true only after a full
/// write and successful flush, and cannot access `state`, retain the slot
/// bytes or unwind into Rust.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_journal_store(
    state: *mut JournalState,
    bits: u32,
    units: *const u16,
    count: usize,
    writer: WriteSlot,
    context: *mut c_void,
) -> bool {
    if state.is_null() || !valid_bits(bits, count) || (count != 0 && units.is_null()) {
        return false;
    }
    let units = if count == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(units, count) }
    };
    let state = unsafe { &mut *state };
    state.store(bits, units, |offset, record| unsafe {
        writer(context, offset, record.as_ptr(), record.len())
    })
}

#[no_mangle]
pub extern "C" fn adl_uia_is_physical_input(flags: u32, injected_flag: u32) -> bool {
    flags & injected_flag == 0
}

#[derive(Default)]
pub struct InputReceipts {
    activity: AtomicU64,
    physical: AtomicU64,
    owned: AtomicU64,
}

impl InputReceipts {
    pub(crate) fn record(&self, flags: u32, injected_flag: u32, wire_tag: usize, own_tag: usize) {
        // A matching tag only credits injected input. Hardware and unknown
        // injections still increase the lease-invalidating activity count.
        if adl_uia_is_physical_input(flags, injected_flag) {
            self.activity.fetch_add(1, Ordering::SeqCst);
            self.physical.fetch_add(1, Ordering::SeqCst);
        } else if own_tag != 0 && wire_tag == own_tag {
            self.owned.fetch_add(1, Ordering::SeqCst);
        } else {
            self.activity.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn get(&self, kind: u8) -> u64 {
        match kind {
            0 => self.activity.load(Ordering::SeqCst),
            1 => self.physical.load(Ordering::SeqCst),
            2 => self.owned.load(Ordering::SeqCst),
            _ => 0,
        }
    }
}

#[no_mangle]
pub extern "C" fn adl_uia_input_receipts_new() -> *mut InputReceipts {
    Box::into_raw(Box::new(InputReceipts::default()))
}

/// # Safety
/// Consume a receipt state allocated by `adl_uia_input_receipts_new` exactly
/// once, after its native hook thread has joined. Null is a no-op.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_receipts_free(state: *mut InputReceipts) {
    if !state.is_null() {
        drop(unsafe { Box::from_raw(state) });
    }
}

/// # Safety
/// `state` is a live receipt state shared with the native monitor thread.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_receipts_record(
    state: *const InputReceipts,
    flags: u32,
    injected_flag: u32,
    wire_tag: usize,
    own_tag: usize,
) {
    if let Some(state) = unsafe { state.as_ref() } {
        state.record(flags, injected_flag, wire_tag, own_tag);
    }
}

/// # Safety
/// `state` is a live receipt state shared with the native monitor thread.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_receipts_get(state: *const InputReceipts, kind: u8) -> u64 {
    unsafe { state.as_ref() }.map_or(0, |state| state.get(kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_complete_slot_wins_and_failed_load_leaves_state_untouched() {
        let first = JournalState {
            sequence: 7,
            bits: 1,
            ..JournalState::default()
        };
        let second = JournalState {
            sequence: 8,
            bits: 2,
            ..JournalState::default()
        };
        let mut bytes = [first.encode(), second.encode()].concat();
        assert_eq!(JournalState::load(&bytes), Some(second));
        assert_eq!(JournalState::load(&bytes[..127]), Some(first));
        bytes[64 + CHECKSUM_OFFSET] ^= 1;
        assert_eq!(JournalState::load(&bytes), Some(first));
        bytes[CHECKSUM_OFFSET] ^= 1;
        let mut state = second;
        assert!(!unsafe { adl_uia_input_journal_load(bytes.as_ptr(), bytes.len(), &mut state) });
        assert_eq!(state, second);
        let tied = JournalState {
            sequence: first.sequence,
            bits: 2,
            ..JournalState::default()
        };
        assert_eq!(
            JournalState::load(&[first.encode(), tied.encode()].concat()),
            Some(tied)
        );
    }

    #[test]
    fn exact_legacy_fields_and_utf16_are_retained() {
        let mut state = JournalState::default();
        let mut slot = [0; RECORD_BYTES];
        assert!(
            state.store(UNICODE | 1, &[0xd83d, 0xde80], |offset, record| {
                assert_eq!(offset, 0);
                slot = *record;
                true
            })
        );
        assert_eq!(
            &slot[..24],
            &[1, 0, 0, 0, 0, 0, 0, 0, 0x49, 0x4c, 0x44, 0x41, 1, 0, 0, 0, 17, 0, 0, 0, 2, 0, 0, 0]
        );
        assert_eq!(&slot[24..28], &[0x3d, 0xd8, 0x80, 0xde]);
        assert_eq!(&slot[60..], &[0; 4]);
        assert_eq!(JournalState::decode(&slot), Some(state));
        // The legacy reserved bytes are ignored and outside the checksum.
        slot[63] = 99;
        assert_eq!(JournalState::decode(&slot), Some(state));
    }

    #[test]
    fn published_state_tracks_each_successful_flush_and_scrubs_both_slots() {
        let mut state = JournalState::default();
        assert!(state.store(UNICODE, &[0x41], |_, _| true));
        let prior = state;
        assert!(!state.store(0, &[], |_, _| false));
        assert_eq!(state, prior);
        let mut calls = 0;
        assert!(!state.store(0, &[], |offset, record| {
            assert_eq!(offset, 64 - calls * 64);
            assert_eq!(JournalState::decode(record).unwrap().bits, 0);
            calls += 1;
            calls == 1
        }));
        assert_eq!(state.sequence, 2);
        assert_eq!(state.units, [0; MAX_UNITS]);
        let mut slots = [[0xff; RECORD_BYTES]; 2];
        assert!(state.store(0, &[], |offset, record| {
            slots[offset / RECORD_BYTES] = *record;
            true
        }));
        assert_eq!(state.sequence, 4);
        assert!(slots.iter().all(|slot| slot[24..56] == [0; 32]));
    }

    #[test]
    fn rejects_invalid_ownership_and_preserves_sequence_exhaustion() {
        let mut state = JournalState::default();
        for (bits, units) in [
            (32, &[][..]),
            (UNICODE, &[][..]),
            (0, &[65][..]),
            (UNICODE, &[0; MAX_UNITS + 1][..]),
        ] {
            assert!(!state.store(bits, units, |_, _| panic!("invalid ownership was written")));
        }
        state.sequence = u64::MAX - 1;
        let mut calls = 0;
        assert!(state.store(0, &[], |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 1);
        assert_eq!(state.sequence, u64::MAX);
        assert!(!state.store(0, &[], |_, _| panic!("exhausted sequence was written")));
    }

    #[test]
    fn only_exact_tagged_injections_count_as_owned_receipts() {
        let receipts = adl_uia_input_receipts_new();
        unsafe {
            adl_uia_input_receipts_record(receipts, 0, 1, 77, 77);
            adl_uia_input_receipts_record(receipts, 1, 1, 12, 77);
            adl_uia_input_receipts_record(receipts, 16, 16, 77, 77);
            assert_eq!(adl_uia_input_receipts_get(receipts, 0), 2);
            assert_eq!(adl_uia_input_receipts_get(receipts, 1), 1);
            assert_eq!(adl_uia_input_receipts_get(receipts, 2), 1);
            assert_eq!(adl_uia_input_receipts_get(receipts, 3), 0);
            adl_uia_input_receipts_record(receipts, 1, 1, 0, 0);
            assert_eq!(adl_uia_input_receipts_get(receipts, 0), 3);
            assert_eq!(adl_uia_input_receipts_get(receipts, 2), 1);
            adl_uia_input_receipts_free(receipts);
        }
    }
}
