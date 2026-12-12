use crate::config_io::{
    BACKUP, ConfigIo, EXISTS, FAILED, INVALID_UTF8, LOCK, MISSING, NOT_REGULAR, Operation, SYMLINK,
    TARGET, TEMP, TOO_LARGE,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Component, Path},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_CONFIG_BYTES: usize = 16 * 1024 * 1024;
pub const MANAGED_DESCRIPTOR_LIMIT: usize = 256 * 1024;
const OPERATION_CONTROL_LIMIT: usize = 512;
const MAX_MANAGED_RUNTIME: u64 = 128 * 1024 * 1024;
const DESCRIPTOR_TOO_LARGE: &str = "refusing: managed launch descriptor is larger than 256 KiB";
const DESCRIPTOR_MODE: &str = "refusing: managed launch descriptor permissions must be owner-only";
const PRIVATE_MODE_REQUIRED: i32 = -8;
const TRANSIENT_REPLACEMENT: i32 = -9;
const CONTROL_WRITE_PENDING: i32 = -10;
const CONTROL_SNAPSHOT_CHANGED: i32 = -11;
const ABSOLUTE_PATH: &str = "refusing: config path must be absolute";
const PARENT_LINK: &str = "refusing: a parent directory of the config is a symlink";
const PARENT_READ: &str = "cannot inspect the config directory";
const PARENT_WRITE: &str = "cannot create the config directory";

type ConfigResult<T> = Result<T, &'static str>;
type EffectResult<T> = Result<T, i32>;

#[derive(Clone, Copy)]
enum FilePolicy {
    Config,
    Descriptor,
    OperationControl,
}

impl FilePolicy {
    fn limit(self) -> usize {
        match self {
            Self::Config => MAX_CONFIG_BYTES,
            Self::Descriptor => MANAGED_DESCRIPTOR_LIMIT,
            Self::OperationControl => OPERATION_CONTROL_LIMIT,
        }
    }

    fn allows_mode(self, mode: u32) -> bool {
        !cfg!(unix) || matches!(self, Self::Config) || mode & 0o077 == 0
    }

    fn too_large(self) -> &'static str {
        match self {
            Self::Config => "refusing: config file is larger than 16 MiB",
            Self::Descriptor => DESCRIPTOR_TOO_LARGE,
            Self::OperationControl => "refusing: operation control file is larger than 512 bytes",
        }
    }

    fn private_mode_error(self) -> &'static str {
        match self {
            Self::OperationControl => {
                "refusing: operation control file permissions must be owner-only"
            }
            _ => DESCRIPTOR_MODE,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileKey(u64, u64);

#[derive(PartialEq, Eq)]
struct FileInfo {
    key: FileKey,
    size: u64,
    mode: u32,
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        io::{Error, ErrorKind},
        mem::{MaybeUninit, offset_of, size_of},
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
        path::{PathBuf, Prefix},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GENERIC_READ,
            GENERIC_WRITE,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
            FileDispositionInfo, FileRenameInfo, GetFileInformationByHandle, GetFileType,
            SetFileInformationByHandle,
        },
    };

    const OPEN_NOFOLLOW: u32 = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;
    const SHARE_DATA: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
    const SHARE_ALL: u32 = SHARE_DATA | FILE_SHARE_DELETE;

    pub(super) struct Directory {
        path: PathBuf,
        // Windows denies renames and deletion of a directory while a handle
        // to it omits FILE_SHARE_DELETE. Keep the whole ancestor chain pinned.
        anchors: Vec<File>,
    }

    pub(super) fn validate_path(path: &Path) -> ConfigResult<()> {
        if !matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)
                    | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
        ) {
            return Err(ABSOLUTE_PATH);
        }
        for component in path.components() {
            let Component::Normal(component) = component else {
                continue;
            };
            let name = component.to_string_lossy();
            if name.contains([':', '\0']) || name.ends_with(['.', ' ']) {
                return Err("refusing: config path has an invalid Windows component");
            }
            let stem = name
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|digit| {
                        matches!(
                            digit,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })
            {
                return Err("refusing: config path names a Windows device");
            }
        }
        Ok(())
    }

    fn status(error: Error) -> i32 {
        match error.kind() {
            ErrorKind::NotFound => MISSING,
            ErrorKind::AlreadyExists => EXISTS,
            _ => FAILED,
        }
    }

    fn attributes(file: &File) -> EffectResult<BY_HANDLE_FILE_INFORMATION> {
        let handle = file.as_raw_handle();
        let mut info = MaybeUninit::uninit();
        // The owned file supplies a live handle and info has storage for the
        // complete Win32 output structure.
        unsafe {
            if GetFileType(handle) != FILE_TYPE_DISK {
                return Err(NOT_REGULAR);
            }
            if GetFileInformationByHandle(handle, info.as_mut_ptr()) == 0 {
                return Err(status(Error::last_os_error()));
            }
            let info = info.assume_init();
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(SYMLINK);
            }
            Ok(info)
        }
    }

    pub(super) fn file_info(file: &File) -> EffectResult<FileInfo> {
        let info = attributes(file)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(NOT_REGULAR);
        }
        Ok(FileInfo {
            key: FileKey(
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            ),
            size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            // Match the permission bits exposed by Windows config reads.
            mode: if info.dwFileAttributes & FILE_ATTRIBUTE_READONLY == 0 {
                0o666
            } else {
                0o444
            },
        })
    }

    pub(super) fn set_mode(file: &File, mode: u32) -> EffectResult<()> {
        let mut permissions = file.metadata().map_err(status)?.permissions();
        let readonly = mode & 0o222 == 0;
        if permissions.readonly() != readonly {
            permissions.set_readonly(readonly);
            file.set_permissions(permissions).map_err(status)?;
        }
        Ok(())
    }

    fn open_attributes(path: &Path, share: u32) -> EffectResult<File> {
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(share)
            .custom_flags(OPEN_NOFOLLOW)
            .open(path)
            .map_err(status)
    }

    fn open_directory(path: &Path) -> EffectResult<File> {
        let file = open_attributes(path, SHARE_DATA)?;
        if attributes(&file)?.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(NOT_REGULAR);
        }
        Ok(file)
    }

    fn parent_error(status: i32, otherwise: &'static str) -> &'static str {
        if status == SYMLINK {
            PARENT_LINK
        } else {
            otherwise
        }
    }

    impl Directory {
        pub(super) fn open(path: &Path, create: bool) -> ConfigResult<Option<Self>> {
            let message = if create { PARENT_WRITE } else { PARENT_READ };
            let mut parts = path.components();
            let prefix = parts.next().ok_or(ABSOLUTE_PATH)?;
            let root = parts.next().ok_or(ABSOLUTE_PATH)?;
            let mut parent = PathBuf::from(prefix.as_os_str());
            parent.push(root.as_os_str());
            let mut anchors = match open_directory(&parent) {
                Ok(file) => vec![file],
                Err(MISSING) if !create => return Ok(None),
                Err(error) => return Err(parent_error(error, message)),
            };
            for part in parts {
                let Component::Normal(name) = part else {
                    continue;
                };
                parent.push(name);
                match open_directory(&parent) {
                    Ok(file) => anchors.push(file),
                    Err(MISSING) if !create => return Ok(None),
                    Err(MISSING) => {
                        match fs::create_dir(&parent).map_err(status) {
                            Ok(()) | Err(EXISTS) => {}
                            Err(error) => return Err(parent_error(error, message)),
                        }
                        anchors.push(
                            open_directory(&parent)
                                .map_err(|error| parent_error(error, message))?,
                        );
                    }
                    Err(error) => return Err(parent_error(error, message)),
                }
            }
            Ok(Some(Self {
                path: parent,
                anchors,
            }))
        }

        pub(super) fn check_attached(&self) -> EffectResult<()> {
            for directory in &self.anchors {
                attributes(directory)?;
            }
            Ok(())
        }

        pub(super) fn stat(&self, name: &OsStr) -> EffectResult<FileInfo> {
            self.check_attached()?;
            file_info(&open_attributes(&self.path.join(name), SHARE_ALL)?)
        }

        pub(super) fn read(&self, name: &OsStr) -> EffectResult<File> {
            self.check_attached()?;
            OpenOptions::new()
                .read(true)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_NOFOLLOW)
                .open(self.path.join(name))
                .map_err(status)
        }

        pub(super) fn exclusive(&self, name: &OsStr) -> EffectResult<File> {
            OpenOptions::new()
                .read(true)
                .write(true)
                .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_NOFOLLOW)
                .create_new(true)
                .open(self.path.join(name))
                .map_err(status)
        }

        pub(super) fn replace(
            &self,
            _: &OsStr,
            to: &OsStr,
            file: &File,
            replace_existing: bool,
        ) -> EffectResult<()> {
            let name: Vec<u16> = self.path.join(to).as_os_str().encode_wide().collect();
            let name_bytes = name.len().checked_mul(size_of::<u16>()).ok_or(FAILED)?;
            let size = (offset_of!(FILE_RENAME_INFO, FileName) + name_bytes + size_of::<u16>())
                .max(size_of::<FILE_RENAME_INFO>());
            let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
            let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
            // FILE_RENAME_INFO has a trailing UTF-16 array. The word-aligned
            // zeroed buffer includes the fixed fields, whole name and NUL.
            unsafe {
                (*info).Anonymous.ReplaceIfExists = replace_existing;
                (*info).FileNameLength = name_bytes.try_into().map_err(|_| FAILED)?;
                ptr::copy_nonoverlapping(
                    name.as_ptr(),
                    ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                    name.len(),
                );
                if SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileRenameInfo,
                    info.cast(),
                    size.try_into().map_err(|_| FAILED)?,
                ) == 0
                {
                    let error = Error::last_os_error();
                    return Err(match error.raw_os_error().map(|code| code as u32) {
                        Some(
                            ERROR_ACCESS_DENIED | ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION,
                        ) => TRANSIENT_REPLACEMENT,
                        _ => status(error),
                    });
                }
            }
            Ok(())
        }

        pub(super) fn remove(&self, _: &OsStr, file: &File) -> EffectResult<()> {
            set_mode(file, 0o600)?;
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            // Removing through the original handle cannot delete a file
            // substituted at its former path.
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    ptr::from_ref(&info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            } == 0
            {
                return Err(status(Error::last_os_error()));
            }
            Ok(())
        }
    }
}

/// Read the bytes and permission mode of a regular configuration file.
///
/// An absent file or parent returns `Ok(None)`. Descendant symlinks and
/// Windows reparse points are refused even if their targets are regular.
pub fn read_config_file(path: &Path) -> ConfigResult<Option<(Vec<u8>, u32)>> {
    let (parent, name) = split_path(path)?;
    let Some(directory) = platform::Directory::open(parent, false)? else {
        return Ok(None);
    };
    let mut io = NativeIo::new(directory, name, None, FilePolicy::Config);
    // The OS binding has already checked and anchored the parent path.
    ConfigIo::new(|operation, subject| io.effect(operation, subject), 0).read()?;
    Ok(io.captured)
}

/// Read a private, bounded managed launcher descriptor without following links.
pub fn read_config_descriptor(path: &Path) -> ConfigResult<Option<(Vec<u8>, u32)>> {
    read_private_file(path, FilePolicy::Descriptor, false)
}

/// Install the native runtime beside the disabled descriptor reserved by this host.
pub fn install_managed_runtime(source: &Path, descriptor: &Path, generation: &str) -> ConfigResult<()> {
    let (parent, name) = split_path(descriptor)?;
    if name != "launch.json" || parent.file_name() != Some(OsStr::new("ai-clients")) {
        return Err("invalid managed runtime destination");
    }
    if generation.is_empty() || generation.len() > 128 {
        return Err("invalid managed runtime reservation");
    }
    let directory = platform::Directory::open(parent, false)?.ok_or(PARENT_READ)?;
    require_runtime_reservation(&directory, generation)?;
    copy_managed_runtime(source, &directory, generation)
}

fn require_runtime_reservation(directory: &platform::Directory, generation: &str) -> ConfigResult<()> {
    let (bytes, _) = read_bytes(directory, OsStr::new("launch.json"), FilePolicy::Descriptor)
        .map_err(|_| "cannot read the managed runtime reservation")?;
    let reservation: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| "invalid managed runtime reservation")?;
    if reservation["generation"] != generation
        || reservation["schemaVersion"] != 2
        || reservation["enabled"] != false
    {
        return Err("managed runtime reservation changed");
    }
    Ok(())
}

fn publish_reserved_runtime(
    directory: &platform::Directory,
    generation: &str,
    publish: impl FnOnce() -> ConfigResult<()>,
) -> ConfigResult<()> {
    let lock_name = OsStr::new("launch.json.agentdesklink.lock");
    let lock = directory
        .exclusive(lock_name)
        .map_err(|_| "cannot lock the managed runtime reservation")?;
    let key = platform::file_info(&lock)
        .map_err(|_| "cannot inspect the managed runtime lock")?
        .key;
    let result = require_runtime_reservation(directory, generation).and_then(|()| publish());
    let unlocked = remove_owned_sibling(directory, lock_name, &lock, key);
    result.and(unlocked.map_err(|_| "cannot release the managed runtime lock"))
}

fn copy_managed_runtime(
    source: &Path,
    directory: &platform::Directory,
    generation: &str,
) -> ConfigResult<()> {
    const READ_SOURCE: &str = "cannot read the native runtime executable";
    const READ_TARGET: &str = "cannot inspect the managed runtime executable";
    const WRITE_TARGET: &str = "cannot install the managed runtime executable";
    let (parent, name) = split_path(source)?;
    let source_dir = platform::Directory::open(parent, false)?.ok_or(READ_SOURCE)?;
    let mut input = source_dir.read(name).map_err(|_| READ_SOURCE)?;
    let info = platform::file_info(&input).map_err(|_| READ_SOURCE)?;
    let digest = runtime_digest(&mut input, &info).map_err(|_| READ_SOURCE)?;

    let target = OsStr::new(if cfg!(windows) { "agentdesklink.exe" } else { "agentdesklink" });
    let previous = match directory.read(target) {
        Ok(mut file) => {
            let previous = platform::file_info(&file).map_err(|_| READ_TARGET)?;
            if previous.size == info.size
                && (!cfg!(unix) || previous.mode == 0o700)
                && runtime_digest(&mut file, &previous).map_err(|_| READ_TARGET)? == digest
            {
                return if directory.stat(target).ok().as_ref() == Some(&previous) {
                    require_runtime_reservation(directory, generation)
                } else {
                    Err("managed runtime executable changed during installation")
                };
            }
            Some(previous)
        }
        Err(MISSING) => None,
        Err(_) => return Err(READ_TARGET),
    };
    let temporary = with_suffix(target, &format!(".agentdesklink.tmp-{}", std::process::id()));
    let mut staged = directory.exclusive(&temporary).map_err(|_| WRITE_TARGET)?;
    let key = platform::file_info(&staged).map_err(|_| WRITE_TARGET)?.key;
    let result = (|| {
        input.rewind().map_err(|_| WRITE_TARGET)?;
        if io::copy(&mut (&mut input).take(info.size + 1), &mut staged).map_err(|_| WRITE_TARGET)?
            != info.size
        {
            return Err(WRITE_TARGET);
        }
        let staged_info = platform::file_info(&staged).map_err(|_| WRITE_TARGET)?;
        if runtime_digest(&mut staged, &staged_info).map_err(|_| WRITE_TARGET)? != digest {
            return Err(WRITE_TARGET);
        }
        platform::set_mode(&staged, 0o700).map_err(|_| WRITE_TARGET)?;
        staged.sync_all().map_err(|_| WRITE_TARGET)?;
        // Let a later editor reserve or disable while the executable is staged.
        publish_reserved_runtime(directory, generation, || {
            let observed = match directory.stat(target) {
                Ok(info) => Some(info),
                Err(MISSING) => None,
                Err(_) => return Err(READ_TARGET),
            };
            if observed != previous || directory.stat(&temporary).map_err(|_| WRITE_TARGET)?.key != key {
                return Err("managed runtime executable changed during installation");
            }
            directory
                .replace(&temporary, target, &staged, previous.is_some())
                .map_err(|_| WRITE_TARGET)
        })
    })();
    if result.is_err() {
        let _ = remove_owned_sibling(directory, &temporary, &staged, key);
    }
    result
}

fn runtime_digest(file: &mut File, info: &FileInfo) -> EffectResult<[u8; 32]> {
    if info.size == 0 || info.size > MAX_MANAGED_RUNTIME {
        return Err(TOO_LARGE);
    }
    file.rewind().map_err(|_| FAILED)?;
    let mut digest = Sha256::new();
    if io::copy(&mut file.take(info.size + 1), &mut digest).map_err(|_| FAILED)? != info.size {
        return Err(FAILED);
    }
    Ok(digest.finalize().into())
}

fn remove_owned_sibling(
    directory: &platform::Directory,
    name: &OsStr,
    file: &File,
    key: FileKey,
) -> EffectResult<()> {
    if directory.stat(name)?.key != key {
        return Err(FAILED);
    }
    directory.remove(name, file)
}

/// Read operation authority only while the private snapshot is stable.
pub fn read_operation_control(path: &Path) -> ConfigResult<Option<(Vec<u8>, u32)>> {
    read_private_file(path, FilePolicy::OperationControl, true)
}

/// Read the raw operation-state snapshot when preparing a write transaction.
pub fn read_operation_control_snapshot(path: &Path) -> ConfigResult<Option<(Vec<u8>, u32)>> {
    read_private_file(path, FilePolicy::OperationControl, false)
}

fn read_private_file(
    path: &Path,
    policy: FilePolicy,
    verify_authority: bool,
) -> ConfigResult<Option<(Vec<u8>, u32)>> {
    let (parent, name) = split_path(path)?;
    let Some(directory) = platform::Directory::open(parent, false)? else {
        return Ok(None);
    };
    let raw = if verify_authority {
        read_operation_authority(&directory, name)
    } else {
        read_bytes(&directory, name, policy)
    };
    match raw {
        Ok((bytes, mode)) => {
            std::str::from_utf8(&bytes).map_err(|_| "refusing: config file is not valid UTF-8")?;
            Ok(Some((bytes, mode)))
        }
        Err(MISSING) => Ok(None),
        Err(SYMLINK) => Err("refusing: config file is a symlink"),
        Err(NOT_REGULAR) => Err("refusing: config path is not a regular file"),
        Err(TOO_LARGE) => Err(policy.too_large()),
        Err(PRIVATE_MODE_REQUIRED) => Err(policy.private_mode_error()),
        Err(CONTROL_WRITE_PENDING) => Err("operation control has an incomplete write"),
        Err(CONTROL_SNAPSHOT_CHANGED) => Err("operation control changed while being read"),
        Err(_) => Err("cannot read config file"),
    }
}

fn no_operation_writer(directory: &platform::Directory, name: &OsStr) -> EffectResult<()> {
    let lock = with_suffix(name, ".agentdesklink.lock");
    if matches!(directory.stat(&lock), Err(MISSING)) {
        Ok(())
    } else {
        Err(CONTROL_WRITE_PENDING)
    }
}

fn verify_operation_snapshot(
    directory: &platform::Directory,
    name: &OsStr,
    expected: Option<(FileKey, u32)>,
) -> EffectResult<()> {
    directory.check_attached()?;
    let observed = match directory.stat(name) {
        Ok(info) => Some((info.key, info.mode)),
        Err(MISSING) => None,
        Err(error) => return Err(error),
    };
    if observed != expected {
        return Err(CONTROL_SNAPSHOT_CHANGED);
    }
    no_operation_writer(directory, name)
}

fn read_operation_authority(
    directory: &platform::Directory,
    name: &OsStr,
) -> EffectResult<(Vec<u8>, u32)> {
    // An interrupted write keeps authority revoked until its lock is removed.
    no_operation_writer(directory, name)?;
    let file = match directory.read(name) {
        Ok(file) => file,
        Err(MISSING) => {
            verify_operation_snapshot(directory, name, None)?;
            return Err(MISSING);
        }
        Err(error) => return Err(error),
    };
    let key = platform::file_info(&file)?.key;
    let (bytes, mode) = read_open_file(&file, FilePolicy::OperationControl)?;
    verify_operation_snapshot(directory, name, Some((key, mode)))?;
    Ok((bytes, mode))
}

/// Check a configuration snapshot and publish the new bytes by atomic rename.
///
/// A missing snapshot requires an absent file. The writer owns the adjacent
/// lock to serialize cooperating writers. The temporary file name uses the
/// editor host PID. For an existing snapshot, `mode` is the permission mode
/// returned by the read; a concurrent permission change invalidates the edit.
pub fn write_config_file(
    path: &Path,
    snapshot: Option<&[u8]>,
    updated: &[u8],
    mode: u32,
    backup: bool,
    host_pid: u32,
) -> ConfigResult<()> {
    write_with_policy(
        path,
        Edit {
            snapshot,
            updated,
            mode,
            host_pid,
            backup: backup && snapshot.is_some(),
        },
        FilePolicy::Config,
    )
}

/// Publish a private managed launcher descriptor against the exact prior snapshot.
pub fn write_config_descriptor(
    path: &Path,
    snapshot: Option<&[u8]>,
    updated: &[u8],
    mode: u32,
    host_pid: u32,
) -> ConfigResult<()> {
    write_private_file(
        path,
        snapshot,
        updated,
        mode,
        host_pid,
        FilePolicy::Descriptor,
    )
}

/// Atomically publish a bounded operation control file against a prior snapshot.
pub fn write_operation_control(
    path: &Path,
    snapshot: Option<&[u8]>,
    updated: &[u8],
    mode: u32,
    host_pid: u32,
) -> ConfigResult<()> {
    write_private_file(
        path,
        snapshot,
        updated,
        mode,
        host_pid,
        FilePolicy::OperationControl,
    )
}

fn write_private_file(
    path: &Path,
    snapshot: Option<&[u8]>,
    updated: &[u8],
    mode: u32,
    host_pid: u32,
    policy: FilePolicy,
) -> ConfigResult<()> {
    write_with_policy(
        path,
        Edit {
            snapshot,
            updated,
            mode,
            host_pid,
            backup: false,
        },
        policy,
    )
}

fn write_with_policy(path: &Path, edit: Edit<'_>, policy: FilePolicy) -> ConfigResult<()> {
    let (parent, name) = split_path(path)?;
    if edit.mode > 0o777 {
        return Err("refusing: config permission mode is invalid");
    }
    if !policy.allows_mode(edit.mode)
        || (!matches!(policy, FilePolicy::Config) && edit.snapshot.is_none() && edit.mode != 0o600)
    {
        return Err(policy.private_mode_error());
    }
    if edit.host_pid == 0 {
        return Err("refusing: config host PID is invalid");
    }
    for bytes in edit.snapshot.into_iter().chain([edit.updated]) {
        if bytes.len() > policy.limit() {
            return Err(policy.too_large());
        }
        if std::str::from_utf8(bytes).is_err() {
            return Err("refusing: config file is not valid UTF-8");
        }
    }
    let directory = platform::Directory::open(parent, true)?.ok_or(PARENT_WRITE)?;
    let mut io = NativeIo::new(directory, name, Some(edit), policy);
    ConfigIo::new(|operation, subject| io.effect(operation, subject), 0).write(edit.backup)
}

fn split_path(path: &Path) -> ConfigResult<(&Path, &OsStr)> {
    if !path.is_absolute() {
        return Err(ABSOLUTE_PATH);
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err("refusing: config path contains parent traversal");
    }
    let parent = path
        .parent()
        .ok_or("refusing: config path must name a file")?;
    let name = path
        .file_name()
        .ok_or("refusing: config path must name a file")?;
    platform::validate_path(path)?;
    Ok((parent, name))
}

#[derive(Clone, Copy)]
struct Edit<'a> {
    snapshot: Option<&'a [u8]>,
    updated: &'a [u8],
    mode: u32,
    host_pid: u32,
    backup: bool,
}

struct OwnedFile {
    file: File,
    key: FileKey,
}

struct NativeIo<'a> {
    directory: platform::Directory,
    names: BTreeMap<i32, OsString>,
    owned: BTreeMap<i32, OwnedFile>,
    captured: Option<(Vec<u8>, u32)>,
    edit: Option<Edit<'a>>,
    policy: FilePolicy,
}

fn with_suffix(name: &OsStr, suffix: &str) -> OsString {
    let mut result = name.to_os_string();
    result.push(suffix);
    result
}

fn backup_suffix(pid: u32) -> String {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = SERIAL.fetch_add(1, Ordering::Relaxed);
    format!(".agentdesklink.bak-{milliseconds}-{pid}-{sequence}")
}

impl<'a> NativeIo<'a> {
    fn new(
        directory: platform::Directory,
        target: &OsStr,
        edit: Option<Edit<'a>>,
        policy: FilePolicy,
    ) -> Self {
        let mut names = BTreeMap::from([(TARGET, target.to_os_string())]);
        if let Some(edit) = edit {
            names.insert(LOCK, with_suffix(target, ".agentdesklink.lock"));
            names.insert(
                TEMP,
                with_suffix(target, &format!(".agentdesklink.tmp-{}", edit.host_pid)),
            );
            if edit.backup {
                names.insert(BACKUP, with_suffix(target, &backup_suffix(edit.host_pid)));
            }
        }
        Self {
            directory,
            names,
            owned: BTreeMap::new(),
            captured: None,
            edit,
            policy,
        }
    }

    fn effect(&mut self, operation: Operation, subject: i32) -> i32 {
        self.run(operation, subject).unwrap_or_else(|status| status)
    }

    fn run(&mut self, operation: Operation, subject: i32) -> EffectResult<i32> {
        let name = self.names.get(&subject).ok_or(FAILED)?;
        match operation {
            Operation::Stat => {
                let info = self.directory.stat(name)?;
                if info.size > self.policy.limit() as u64 {
                    return Err(TOO_LARGE);
                }
                Ok(info.mode as i32)
            }
            Operation::Read => {
                let (bytes, mode) = read_bytes(&self.directory, name, self.policy)?;
                std::str::from_utf8(&bytes).map_err(|_| INVALID_UTF8)?;
                self.captured = Some((bytes, mode));
                Ok(0)
            }
            Operation::MatchesSnapshot => Ok(i32::from(matches_snapshot(
                &self.directory,
                name,
                self.edit.ok_or(FAILED)?,
                self.policy,
            ))),
            Operation::MakeDirectory => {
                self.directory.check_attached()?;
                Ok(0)
            }
            Operation::OpenExclusive => {
                self.directory.check_attached()?;
                if subject == BACKUP && !self.target_matches()? {
                    return Err(FAILED);
                }
                let file = self.directory.exclusive(name)?;
                let key = platform::file_info(&file)?.key;
                self.owned.insert(subject, OwnedFile { file, key });
                Ok(0)
            }
            // Physical ownership stays tied to this descriptor until cleanup.
            Operation::Close => {
                self.owned
                    .get(&subject)
                    .ok_or(FAILED)?
                    .file
                    .sync_all()
                    .map_err(|_| FAILED)?;
                Ok(0)
            }
            Operation::Write => {
                let edit = self.edit.ok_or(FAILED)?;
                let bytes = if subject == BACKUP {
                    edit.snapshot.ok_or(FAILED)?
                } else {
                    edit.updated
                };
                self.owned
                    .get_mut(&subject)
                    .ok_or(FAILED)?
                    .file
                    .write_all(bytes)
                    .map_err(|_| FAILED)?;
                Ok(0)
            }
            Operation::SetMode => {
                let owned = self.owned.get(&subject).ok_or(FAILED)?;
                // Keep the private staging permissions when another writer
                // restricts or otherwise changes the source.
                if !self.target_matches()? {
                    return Err(FAILED);
                }
                platform::set_mode(&owned.file, self.edit.ok_or(FAILED)?.mode)?;
                Ok(0)
            }
            Operation::Replace => {
                let owned = self.owned.get(&subject).ok_or(FAILED)?;
                let edit = self.edit.ok_or(FAILED)?;
                let target = self.names.get(&TARGET).ok_or(FAILED)?;
                let mut retries =
                    if cfg!(windows) && matches!(self.policy, FilePolicy::OperationControl) {
                        40
                    } else {
                        0
                    };
                loop {
                    let mut staged = owned.file.try_clone().map_err(|_| FAILED)?;
                    staged.rewind().map_err(|_| FAILED)?;
                    if read_open_file(&staged, self.policy)?.0 != edit.updated {
                        return Err(FAILED);
                    }
                    self.directory.check_attached()?;
                    if self.directory.stat(name)?.key != owned.key {
                        return Err(FAILED);
                    }
                    if !matches_snapshot(&self.directory, target, edit, self.policy) {
                        return Err(FAILED);
                    }
                    match self
                        .directory
                        .replace(name, target, &owned.file, edit.snapshot.is_some())
                    {
                        Err(TRANSIENT_REPLACEMENT) if retries > 0 => {
                            retries -= 1;
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                        result => {
                            result?;
                            break;
                        }
                    }
                }
                self.owned.remove(&subject);
                Ok(0)
            }
            Operation::Remove => {
                let owned = self.owned.remove(&subject).ok_or(FAILED)?;
                if self.directory.stat(name)?.key != owned.key {
                    return Err(FAILED);
                }
                self.directory.remove(name, &owned.file)?;
                Ok(0)
            }
        }
    }

    fn target_matches(&self) -> EffectResult<bool> {
        let target = self.names.get(&TARGET).ok_or(FAILED)?;
        Ok(matches_snapshot(
            &self.directory,
            target,
            self.edit.ok_or(FAILED)?,
            self.policy,
        ))
    }
}

fn read_bytes(
    directory: &platform::Directory,
    name: &OsStr,
    policy: FilePolicy,
) -> EffectResult<(Vec<u8>, u32)> {
    read_open_file(&directory.read(name)?, policy)
}

fn matches_snapshot(
    directory: &platform::Directory,
    name: &OsStr,
    edit: Edit<'_>,
    policy: FilePolicy,
) -> bool {
    match read_bytes(directory, name, policy) {
        Ok((bytes, actual_mode)) => {
            let matching_mode = if cfg!(windows) {
                (actual_mode & 0o222 != 0) == (edit.mode & 0o222 != 0)
            } else {
                actual_mode == edit.mode
            };
            matching_mode && edit.snapshot == Some(bytes.as_slice())
        }
        Err(MISSING) => edit.snapshot.is_none(),
        Err(_) => false,
    }
}

fn read_open_file(mut file: &File, policy: FilePolicy) -> EffectResult<(Vec<u8>, u32)> {
    let info = platform::file_info(file)?;
    if !policy.allows_mode(info.mode) {
        return Err(PRIVATE_MODE_REQUIRED);
    }
    if info.size > policy.limit() as u64 {
        return Err(TOO_LARGE);
    }
    let mut bytes = Vec::with_capacity(info.size as usize);
    (&mut file)
        .take(info.size + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FAILED)?;
    if bytes.len() as u64 > info.size {
        return Err(if info.size == policy.limit() as u64 {
            TOO_LARGE
        } else {
            FAILED
        });
    }
    if platform::file_info(file)?.mode != info.mode {
        return Err(FAILED);
    }
    Ok((bytes, info.mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "adl-config-race{}",
                backup_suffix(std::process::id())
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn managed_runtime_install_reuses_identical_file_and_keeps_reservation() {
        let scratch = Scratch::new();
        let source = scratch.0.join("source");
        let destination = scratch.0.join("ai-clients");
        let descriptor = destination.join("launch.json");
        let target = destination.join(if cfg!(windows) { "agentdesklink.exe" } else { "agentdesklink" });
        let reservation = br#"{"schemaVersion":2,"enabled":false,"generation":"current"}"#;
        write_config_descriptor(&descriptor, None, reservation, 0o600, std::process::id()).unwrap();
        fs::write(&source, b"first runtime\x00\xff").unwrap();

        install_managed_runtime(&source, &descriptor, "current").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first runtime\x00\xff");
        let directory = platform::Directory::open(&destination, false).unwrap().unwrap();
        let name = target.file_name().unwrap();
        let original = directory.stat(name).unwrap();
        if cfg!(unix) {
            assert_eq!(original.mode, 0o700);
        }
        install_managed_runtime(&source, &descriptor, "current").unwrap();
        assert!(directory.stat(name).unwrap().key == original.key);

        fs::write(&source, b"second runtime\x00\xfe").unwrap();
        install_managed_runtime(&source, &descriptor, "current").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second runtime\x00\xfe");
        assert_eq!(fs::read(&descriptor).unwrap(), reservation);
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
    }

    #[test]
    fn managed_runtime_install_rejects_a_stale_reservation_or_another_writer() {
        let scratch = Scratch::new();
        let source = scratch.0.join("source");
        let destination = scratch.0.join("ai-clients");
        let descriptor = destination.join("launch.json");
        let lock = destination.join("launch.json.agentdesklink.lock");
        let reservation = br#"{"schemaVersion":2,"enabled":false,"generation":"other"}"#;
        write_config_descriptor(&descriptor, None, reservation, 0o600, std::process::id()).unwrap();
        fs::write(&source, b"source executable").unwrap();

        assert_eq!(install_managed_runtime(&source, &descriptor, "old"), Err("managed runtime reservation changed"));
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
        fs::write(&lock, b"another editor's write").unwrap();
        assert_eq!(install_managed_runtime(&source, &descriptor, "other"), Err("cannot lock the managed runtime reservation"));
        assert_eq!(fs::read(&lock).unwrap(), b"another editor's write");
        assert_eq!(fs::read(&descriptor).unwrap(), reservation);
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
    }

    #[test]
    fn managed_runtime_install_discards_staging_after_another_editor_disables() {
        let scratch = Scratch::new();
        let source = scratch.0.join("source");
        let destination = scratch.0.join("ai-clients");
        let descriptor = destination.join("launch.json");
        let reserved = br#"{"schemaVersion":2,"enabled":false,"generation":"enable"}"#;
        let disabled = br#"{"schemaVersion":2,"enabled":false,"generation":"disable"}"#;
        write_config_descriptor(&descriptor, None, reserved, 0o600, std::process::id()).unwrap();
        fs::write(&source, b"native executable bytes").unwrap();
        let directory = platform::Directory::open(&destination, false).unwrap().unwrap();

        require_runtime_reservation(&directory, "enable").unwrap();
        write_config_descriptor(&descriptor, Some(reserved), disabled, 0o600, std::process::id()).unwrap();
        assert_eq!(copy_managed_runtime(&source, &directory, "enable"), Err("managed runtime reservation changed"));
        assert_eq!(fs::read(&descriptor).unwrap(), disabled);
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
    }

    #[test]
    fn operation_authority_refuses_pending_and_replaced_snapshots() {
        let scratch = Scratch::new();
        let target = scratch.0.join("operations.json");
        let name = target.file_name().unwrap();
        let lock = scratch.0.join(with_suffix(name, ".agentdesklink.lock"));
        let directory = platform::Directory::open(&scratch.0, false)
            .unwrap()
            .unwrap();
        let pid = std::process::id();

        assert_eq!(read_operation_authority(&directory, name), Err(MISSING));
        // A malformed lock must veto authority even before the target exists.
        fs::create_dir(&lock).unwrap();
        assert_eq!(
            read_operation_authority(&directory, name),
            Err(CONTROL_WRITE_PENDING)
        );
        fs::remove_dir(&lock).unwrap();
        write_operation_control(&target, None, b"first", 0o600, pid).unwrap();
        assert_eq!(
            verify_operation_snapshot(&directory, name, None),
            Err(CONTROL_SNAPSHOT_CHANGED)
        );

        let file = directory.read(name).unwrap();
        let info = platform::file_info(&file).unwrap();
        let observed = Some((info.key, info.mode));
        let (bytes, mode) = read_open_file(&file, FilePolicy::OperationControl).unwrap();
        fs::write(&lock, b"stranded lock").unwrap();
        assert_eq!(
            verify_operation_snapshot(&directory, name, observed),
            Err(CONTROL_WRITE_PENDING)
        );
        assert_eq!(
            read_operation_control_snapshot(&target).unwrap(),
            Some((bytes.clone(), mode))
        );
        fs::remove_file(&lock).unwrap();
        assert_eq!(
            verify_operation_snapshot(&directory, name, observed),
            Ok(())
        );

        // Win32 can refuse replacement while a read handle is still open.
        drop(file);
        write_operation_control(&target, Some(&bytes), b"second", mode, pid).unwrap();
        assert_eq!(
            verify_operation_snapshot(&directory, name, observed),
            Err(CONTROL_SNAPSHOT_CHANGED)
        );
        assert_eq!(
            read_operation_authority(&directory, name).unwrap().0,
            b"second"
        );
    }

    #[test]
    fn late_config_or_temporary_replacement_does_not_overwrite_foreign_bytes() {
        for change_temp in [false, true] {
            let scratch = Scratch::new();
            let target = scratch.0.join("config.json");
            let host_pid = std::process::id();
            let temp = scratch
                .0
                .join(format!("config.json.agentdesklink.tmp-{host_pid}"));
            let moved = scratch.0.join("moved-temp");
            fs::write(&target, b"snapshot").unwrap();
            let (_, mode) = read_config_file(&target).unwrap().unwrap();
            let directory = platform::Directory::open(&scratch.0, false)
                .unwrap()
                .unwrap();
            let mut binding = NativeIo::new(
                directory,
                target.file_name().unwrap(),
                Some(Edit {
                    snapshot: Some(b"snapshot"),
                    updated: b"updated",
                    mode,
                    host_pid,
                    backup: false,
                }),
                FilePolicy::Config,
            );
            let result = ConfigIo::new(
                |operation, subject| {
                    if matches!(operation, Operation::Replace) {
                        if change_temp {
                            fs::rename(&temp, &moved).unwrap();
                            fs::write(&temp, b"another writer's file").unwrap();
                        } else {
                            fs::write(&target, b"another writer's file").unwrap();
                        }
                    }
                    binding.effect(operation, subject)
                },
                0,
            )
            .write(false);
            assert!(result.is_err());
            assert!(!scratch.0.join("config.json.agentdesklink.lock").exists());
            if change_temp {
                assert_eq!(fs::read(&target).unwrap(), b"snapshot");
                assert_eq!(fs::read(&temp).unwrap(), b"another writer's file");
                assert_eq!(fs::read(&moved).unwrap(), b"updated");
            } else {
                assert_eq!(fs::read(&target).unwrap(), b"another writer's file");
                assert!(!temp.exists());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn chmod_invalidates_snapshot_without_widening_backup_permissions() {
        use std::os::unix::fs::PermissionsExt;

        for after_staging in [false, true] {
            let scratch = Scratch::new();
            let target = scratch.0.join("config.toml");
            fs::write(&target, b"# original\n").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            let edit = Edit {
                snapshot: Some(b"# original\n"),
                updated: b"# updated\n",
                mode: 0o644,
                host_pid: std::process::id(),
                backup: true,
            };
            let directory = platform::Directory::open(&scratch.0, false)
                .unwrap()
                .unwrap();
            let mut binding = NativeIo::new(
                directory,
                target.file_name().unwrap(),
                Some(edit),
                FilePolicy::Config,
            );
            let backup = scratch.0.join(binding.names.get(&BACKUP).unwrap());
            if !after_staging {
                fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let mut backed_up_privately = false;
            let result = ConfigIo::new(
                |operation, subject| {
                    let changing_backup_mode =
                        matches!(operation, Operation::SetMode) && subject == BACKUP;
                    if changing_backup_mode {
                        assert!(after_staging);
                        assert_eq!(
                            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
                            0o600
                        );
                        backed_up_privately = true;
                        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    let status = binding.effect(operation, subject);
                    if changing_backup_mode {
                        assert_eq!(
                            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
                            0o600
                        );
                    }
                    status
                },
                0,
            )
            .write(true);
            assert!(result.is_err());
            assert_eq!(backed_up_privately, after_staging);
            assert_eq!(
                read_config_file(&target).unwrap(),
                Some((b"# original\n".to_vec(), 0o600)),
            );
            assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn publishing_an_absent_snapshot_has_kernel_no_clobber() {
        let scratch = Scratch::new();
        let directory = platform::Directory::open(&scratch.0, false)
            .unwrap()
            .unwrap();
        let from = OsStr::new("staged");
        let to = OsStr::new("config.json");
        let mut staged = directory.exclusive(from).unwrap();
        staged.write_all(b"updated").unwrap();
        fs::write(scratch.0.join(to), b"foreign").unwrap();
        assert!(directory.replace(from, to, &staged, false).is_err());
        assert_eq!(fs::read(scratch.0.join(to)).unwrap(), b"foreign");
        assert_eq!(fs::read(scratch.0.join(from)).unwrap(), b"updated");
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::{
        fd::OwnedFd,
        fs::{self, AtFlags, FileType, Mode, OFlags, Stat},
        io::Errno,
    };
    use std::{fs::Permissions, os::unix::fs::PermissionsExt, path::PathBuf};

    pub(super) struct Directory {
        path: PathBuf,
        fd: OwnedFd,
    }

    pub(super) fn validate_path(_: &Path) -> ConfigResult<()> {
        Ok(())
    }

    fn status(error: Errno) -> i32 {
        match error {
            Errno::NOENT => MISSING,
            Errno::EXIST => EXISTS,
            Errno::LOOP => SYMLINK,
            _ => FAILED,
        }
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary among Unix targets.
    fn key(info: &Stat) -> FileKey {
        FileKey(info.st_dev as u64, info.st_ino as u64)
    }

    #[allow(clippy::unnecessary_cast)] // st_mode may be a narrower type on other Unix hosts.
    fn info(raw: Stat) -> EffectResult<FileInfo> {
        match FileType::from_raw_mode(raw.st_mode) {
            FileType::RegularFile => Ok(FileInfo {
                key: key(&raw),
                size: u64::try_from(raw.st_size).map_err(|_| FAILED)?,
                mode: (raw.st_mode as u32) & 0o777,
            }),
            FileType::Symlink => Err(SYMLINK),
            _ => Err(NOT_REGULAR),
        }
    }

    pub(super) fn file_info(file: &File) -> EffectResult<FileInfo> {
        info(fs::fstat(file).map_err(status)?)
    }

    pub(super) fn set_mode(file: &File, mode: u32) -> EffectResult<()> {
        file.set_permissions(Permissions::from_mode(mode))
            .map_err(|_| FAILED)
    }

    impl Directory {
        pub(super) fn open(path: &Path, create: bool) -> ConfigResult<Option<Self>> {
            let message = if create { PARENT_WRITE } else { PARENT_READ };
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut fd = fs::open("/", flags, Mode::empty()).map_err(|_| message)?;
            for part in path.components() {
                let Component::Normal(name) = part else {
                    continue;
                };
                match fs::openat(&fd, name, flags, Mode::empty()) {
                    Ok(opened) => fd = opened,
                    Err(Errno::NOENT) if !create => return Ok(None),
                    Err(Errno::NOENT) => {
                        match fs::mkdirat(&fd, name, Mode::from_bits_truncate(0o700)) {
                            Ok(()) | Err(Errno::EXIST) => {}
                            Err(_) => return Err(message),
                        }
                        fd = fs::openat(&fd, name, flags, Mode::empty())
                            .map_err(|_| parent_error(&fd, name, message))?;
                    }
                    Err(_) => return Err(parent_error(&fd, name, message)),
                }
            }
            Ok(Some(Self {
                path: path.to_path_buf(),
                fd,
            }))
        }

        pub(super) fn check_attached(&self) -> EffectResult<()> {
            let located = Self::open(&self.path, false).ok().flatten().ok_or(FAILED)?;
            if key(&fs::fstat(&self.fd).map_err(status)?)
                != key(&fs::fstat(&located.fd).map_err(status)?)
            {
                return Err(FAILED);
            }
            Ok(())
        }

        pub(super) fn stat(&self, name: &OsStr) -> EffectResult<FileInfo> {
            info(fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(status)?)
        }

        pub(super) fn read(&self, name: &OsStr) -> EffectResult<File> {
            // The handle inspection after open also catches a concurrent
            // substitution of a directory, FIFO or other non-regular file.
            fs::openat(
                &self.fd,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map(File::from)
            .map_err(status)
        }

        pub(super) fn exclusive(&self, name: &OsStr) -> EffectResult<File> {
            fs::openat(
                &self.fd,
                name,
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .map(File::from)
            .map_err(status)
        }

        pub(super) fn replace(
            &self,
            from: &OsStr,
            to: &OsStr,
            _: &File,
            replace_existing: bool,
        ) -> EffectResult<()> {
            if replace_existing {
                return fs::renameat(&self.fd, from, &self.fd, to).map_err(status);
            }
            #[cfg(any(
                target_os = "linux",
                target_os = "android",
                target_vendor = "apple",
                target_os = "redox"
            ))]
            {
                fs::renameat_with(&self.fd, from, &self.fd, to, fs::RenameFlags::NOREPLACE)
                    .map_err(status)
            }
            #[cfg(not(any(
                target_os = "linux",
                target_os = "android",
                target_vendor = "apple",
                target_os = "redox"
            )))]
            {
                fs::linkat(&self.fd, from, &self.fd, to, AtFlags::empty()).map_err(status)?;
                // The destination now exists atomically. The adjacent link is
                // private to this writer and can be removed best-effort.
                let _ = fs::unlinkat(&self.fd, from, AtFlags::empty());
                Ok(())
            }
        }

        pub(super) fn remove(&self, name: &OsStr, _: &File) -> EffectResult<()> {
            fs::unlinkat(&self.fd, name, AtFlags::empty()).map_err(status)
        }
    }

    fn parent_error(parent: &OwnedFd, name: &OsStr, otherwise: &'static str) -> &'static str {
        if fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|info| FileType::from_raw_mode(info.st_mode) == FileType::Symlink)
        {
            PARENT_LINK
        } else {
            otherwise
        }
    }
}
