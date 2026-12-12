use crate::{
    copy_exact, directory, invalid, open_regular, unused_output, Cpu, Platform, Target, MAX_BYTES,
    MAX_HELPER, MAX_RUNTIME,
};
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(super) fn open_input(path: &Path, limit: u64) -> io::Result<(File, u64)> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("input must name a file"))?;
    open_regular(&directory(parent, "input directory")?, name, limit)
}

struct Assembly<'a> {
    root: &'a Path,
    total: u64,
    buffer: Vec<u8>,
}

impl Assembly<'_> {
    fn count(&mut self, size: u64) -> io::Result<()> {
        self.total += size;
        if self.total > MAX_BYTES {
            return Err(invalid("prepared runtime exceeds total size budget"));
        }
        Ok(())
    }

    fn destination(&self, relative: &str) -> io::Result<(PathBuf, File)> {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        Ok((path, file))
    }

    fn copy(&mut self, input: (File, u64), name: &str) -> io::Result<()> {
        let (file, size) = input;
        self.count(size)?;
        let (_, mut output) = self.destination(name)?;
        copy_exact(file, size, name, false, &mut output, &mut self.buffer)?;
        output.sync_all()
    }

    fn copy_program(
        &mut self,
        input: (File, u64),
        name: &str,
        target: Target,
    ) -> io::Result<String> {
        let (file, size) = input;
        self.count(size)?;
        let (path, mut output) = self.destination(name)?;
        let checksum = copy_exact(file, size, name, true, &mut output, &mut self.buffer)?
            .ok_or_else(|| invalid("missing program checksum"))?;
        if !matches_program(&mut File::open(&path)?, size, target)? {
            return Err(invalid(format!(
                "{name} does not match target {}",
                target.name
            )));
        }
        #[cfg(unix)]
        if target.unix_executables() {
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        output.sync_all()?;
        Ok(checksum)
    }
}

fn matches_program(input: &mut File, size: u64, target: Target) -> io::Result<bool> {
    if size < 64 {
        return Ok(false);
    }
    let mut header = [0; 64];
    input.read_exact(&mut header)?;
    let word = |bytes: &[u8]| u16::from_le_bytes(bytes.try_into().unwrap());
    let dword = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap());
    Ok(match target.platform {
        Platform::Linux => {
            let machine = match target.cpu {
                Cpu::X64 => 62,
                Cpu::Arm64 => 183,
            };
            &header[..7] == b"\x7fELF\x02\x01\x01"
                && matches!(header[7], 0 | 3)
                && matches!(word(&header[16..18]), 2 | 3)
                && word(&header[18..20]) == machine
                && dword(&header[20..24]) == 1
                && word(&header[52..54]) == 64
        }
        Platform::Mac => {
            let machine = match target.cpu {
                Cpu::X64 => 0x0100_0007,
                Cpu::Arm64 => 0x0100_000c,
            };
            dword(&header[..4]) == 0xfeed_facf
                && dword(&header[4..8]) == machine
                && dword(&header[12..16]) == 2
                && matches_macos(input, size, dword(&header[16..20]), dword(&header[20..24]))?
        }
        Platform::Windows => {
            let offset = u64::from(dword(&header[60..64]));
            if &header[..2] != b"MZ" || offset < 64 || offset + 26 > size {
                return Ok(false);
            }
            input.seek(SeekFrom::Start(offset))?;
            let mut pe = [0; 26];
            input.read_exact(&mut pe)?;
            let machine = match target.cpu {
                Cpu::X64 => 0x8664,
                Cpu::Arm64 => 0xaa64,
            };
            let flags = word(&pe[22..24]);
            &pe[..4] == b"PE\0\0"
                && word(&pe[4..6]) == machine
                && word(&pe[20..22]) >= 2
                && flags & 0x2002 == 0x0002
                && word(&pe[24..26]) == 0x020b
        }
    })
}

fn matches_macos(
    input: &mut File,
    bytes: u64,
    commands: u32,
    command_bytes: u32,
) -> io::Result<bool> {
    let mut offset = 32;
    let end = offset + u64::from(command_bytes);
    if commands > 1024 || end > bytes {
        return Ok(false);
    }
    let mut macos = false;
    for _ in 0..commands {
        if offset + 8 > end {
            return Ok(false);
        }
        input.seek(SeekFrom::Start(offset))?;
        let mut command = [0; 8];
        input.read_exact(&mut command)?;
        let kind = u32::from_le_bytes(command[..4].try_into().unwrap());
        let length = u64::from(u32::from_le_bytes(command[4..].try_into().unwrap()));
        if length < 8 || offset + length > end {
            return Ok(false);
        }
        match kind {
            0x32 if length >= 24 => {
                // LC_BUILD_VERSION distinguishes macOS (1) from other Mach-O platforms.
                let mut platform = [0; 4];
                input.read_exact(&mut platform)?;
                if u32::from_le_bytes(platform) != 1 {
                    return Ok(false);
                }
                macos = true;
            }
            0x24 if length >= 16 => macos = true, // LC_VERSION_MIN_MACOSX
            0x25 | 0x2f | 0x30 => return Ok(false),
            _ => {}
        }
        offset += length;
    }
    Ok(macos && offset == end)
}

pub fn prepare_runtime(
    project: &Path,
    target: Target,
    server: &Path,
    helper: &Path,
    server_notices: &Path,
    output: &Path,
) -> io::Result<()> {
    let output = unused_output(output)?;
    let project = directory(project, "project root")?;
    let staging = tempfile::tempdir_in(output.parent().unwrap())?;
    let mut assembly = Assembly {
        root: staging.path(),
        total: 0,
        buffer: vec![0; 64 * 1024],
    };
    let sha256 =
        assembly.copy_program(open_input(server, MAX_RUNTIME)?, target.executable, target)?;
    let helper_sha256 =
        assembly.copy_program(open_input(helper, MAX_HELPER)?, target.helper, target)?;
    assembly.copy(
        open_input(server_notices, MAX_RUNTIME)?,
        "agentdesklink.NOTICES.txt",
    )?;
    if let Some((destination, source)) = target.notices {
        assembly.copy(open_regular(&project, source, MAX_RUNTIME)?, destination)?;
    }
    let manifest = json!({
        "schemaVersion": 4,
        "target": target.name,
        "executable": target.executable,
        "sha256": sha256,
        "helper": {
            "executable": target.helper,
            "sha256": helper_sha256,
        },
    });
    let mut bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|error| invalid(error.to_string()))?;
    bytes.push(b'\n');
    assembly.count(bytes.len() as u64)?;
    let (_, mut manifest_file) = assembly.destination("manifest.json")?;
    manifest_file.write_all(&bytes)?;
    manifest_file.sync_all()?;
    drop(manifest_file);
    publish(staging.path(), &output)?;
    let _ = staging.keep();
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // Both parent paths are the same directory. The flag forbids replacement atomically.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub(crate) fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let from: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain([0]).collect();
    // Without MOVEFILE_REPLACE_EXISTING, publication cannot overwrite a racing destination.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn publish(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic runtime publication is unsupported on this host",
    ))
}
