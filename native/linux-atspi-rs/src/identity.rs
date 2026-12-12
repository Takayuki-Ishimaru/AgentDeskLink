use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessIdentity {
    pub executable: PathBuf,
    started: u64,
}

impl ProcessIdentity {
    pub fn read(pid: u32) -> Option<Self> {
        let directory = PathBuf::from(format!("/proc/{pid}"));
        let exe = fs::read_link(directory.join("exe")).ok()?;
        let bytes = exe.as_os_str().as_bytes();
        let executable = Path::new(OsStr::from_bytes(
            bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
        ))
        .to_path_buf();
        let stat = fs::read(directory.join("stat")).ok()?;
        let started = start_time(&stat)?;
        Some(Self {
            executable,
            started,
        })
    }
}

fn start_time(stat: &[u8]) -> Option<u64> {
    // /proc/<pid>/stat field 2 is a command name framed by parentheses. Its content can
    // contain spaces and ')' itself. Fields after its closing ')' begin at field 3.
    let tail = stat.rsplitn(2, |byte| *byte == b')').next()?;
    if tail.len() == stat.len() {
        return None;
    }
    let field = tail
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .nth(19)?;
    std::str::from_utf8(field).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_start_time_does_not_split_the_command_name() {
        let stat =
            b"42 (a process) name) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 2468 23";
        assert_eq!(start_time(stat), Some(2468));
        assert_eq!(start_time(b"no process stat), S"), None);
        assert_eq!(
            ProcessIdentity::read(std::process::id())
                .unwrap()
                .executable,
            std::env::current_exe().unwrap()
        );
    }
}
