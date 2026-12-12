use crate::input_safety::{decode_journal, encode_journal, JOURNAL_BYTES};
use std::ffi::{c_char, CStr, OsStr};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::{path::Path, ptr};

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseResult {
    Ok = 0,
    Invalid = 1,
    Partial = 2,
}

pub struct InputLease {
    file: File,
    owned: u32,
}

fn checked_size(file: &File, uid: libc::uid_t) -> Option<u64> {
    let metadata = file.metadata().ok()?;
    (metadata.is_file()
        && metadata.uid() == uid
        && metadata.mode() & 0o777 == 0o600
        && metadata.nlink() == 1)
        .then_some(metadata.len())
}

impl InputLease {
    fn open(path: &Path, uid: libc::uid_t, recovery: bool) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        checked_size(&file, uid)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return None;
        }
        // Read the size while holding the lock. A prior owner can finish
        // writing the journal between the first metadata check and flock.
        let owned = match checked_size(&file, uid)? {
            0 => 0,
            size if size == JOURNAL_BYTES as u64 => {
                let mut bytes = [0; JOURNAL_BYTES];
                if file.read_at(&mut bytes, 0).ok()? != bytes.len() {
                    return None;
                }
                decode_journal(&bytes)?
            }
            _ => return None,
        };
        (recovery || owned == 0).then_some(Self { file, owned })
    }

    fn update(&mut self, bit: u32, pressed: bool) -> LeaseResult {
        let owned = if pressed {
            self.owned | bit
        } else {
            self.owned & !bit
        };
        let Some(bytes) = encode_journal(owned) else {
            return LeaseResult::Invalid;
        };
        if self.file.write_at(&bytes, 0).ok() != Some(bytes.len())
            || self.file.set_len(bytes.len() as u64).is_err()
            || unsafe { libc::fsync(self.file.as_raw_fd()) } != 0
        {
            return LeaseResult::Partial;
        }
        self.owned = owned;
        LeaseResult::Ok
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_lease_new(
    path: *const c_char,
    recovery: bool,
) -> *mut InputLease {
    let uid = unsafe { libc::getuid() };
    let default_path;
    let path = if path.is_null() {
        default_path = format!("/tmp/agentdesklink-input-{uid}.lock");
        Path::new(&default_path)
    } else {
        Path::new(OsStr::from_bytes(
            unsafe { CStr::from_ptr(path) }.to_bytes(),
        ))
    };
    InputLease::open(path, uid, recovery)
        .map_or(ptr::null_mut(), |lease| Box::into_raw(Box::new(lease)))
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_lease_owned(lease: *const InputLease) -> u32 {
    unsafe { lease.as_ref() }.map_or(0, |lease| lease.owned)
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_lease_update(
    lease: *mut InputLease,
    bit: u32,
    pressed: bool,
) -> LeaseResult {
    unsafe { lease.as_mut() }.map_or(LeaseResult::Invalid, |lease| lease.update(bit, pressed))
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_input_lease_free(lease: *mut InputLease) {
    if !lease.is_null() {
        // Closing the last descriptor releases its advisory flock.
        drop(unsafe { Box::from_raw(lease) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "adl-input-lease-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn open(&self, recovery: bool) -> Option<InputLease> {
            InputLease::open(&self.0.join("journal"), unsafe { libc::getuid() }, recovery)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn denies_competing_owners_and_requires_recovery_of_the_persisted_mask() {
        let tmp = TempDir::new();
        let mut normal = tmp.open(false).unwrap();
        assert!(tmp.open(true).is_none());
        assert_eq!(normal.update(7, true), LeaseResult::Ok);
        assert_eq!(normal.owned, 7);
        assert_eq!(
            fs::read(tmp.0.join("journal")).unwrap(),
            b"ADLINP1\n\x07\0\0\0"
        );
        drop(normal);
        assert!(tmp.open(false).is_none());
        let mut recovery = tmp.open(true).unwrap();
        assert_eq!(recovery.owned, 7);
        assert!(tmp.open(true).is_none());
        assert_eq!(recovery.update(3, false), LeaseResult::Ok);
        assert_eq!(recovery.owned, 4);
        assert_eq!(recovery.update(4, false), LeaseResult::Ok);
        drop(recovery);
        assert_eq!(tmp.open(false).unwrap().owned, 0);
    }

    #[test]
    fn rejects_links_unsafe_permissions_and_corrupt_journals() {
        let tmp = TempDir::new();
        let path = tmp.0.join("journal");
        drop(tmp.open(false).unwrap());
        let other = tmp.0.join("other");
        fs::hard_link(&path, &other).unwrap();
        assert!(tmp.open(true).is_none());
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(tmp.open(true).is_none());
        fs::remove_file(&path).unwrap();
        fs::rename(&other, &path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(tmp.open(true).is_none());
        assert!(InputLease::open(&tmp.0, unsafe { libc::getuid() }, true).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for bytes in [b"bad".as_slice(), b"ADLINP1\n\x08\0\0\0".as_slice()] {
            fs::write(&path, bytes).unwrap();
            assert!(tmp.open(true).is_none());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn invalid_masks_and_failed_writes_do_not_publish_ownership() {
        let tmp = TempDir::new();
        let mut normal = tmp.open(false).unwrap();
        assert_eq!(normal.update(8, true), LeaseResult::Invalid);
        assert_eq!(normal.owned, 0);
        assert_eq!(normal.file.metadata().unwrap().len(), 0);
        drop(normal);
        let mut read_only = InputLease {
            file: File::open(tmp.0.join("journal")).unwrap(),
            owned: 0,
        };
        assert_eq!(read_only.update(1, true), LeaseResult::Partial);
        assert_eq!(read_only.owned, 0);
    }
}
