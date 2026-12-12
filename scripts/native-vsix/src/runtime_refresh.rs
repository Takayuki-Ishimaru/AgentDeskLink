use crate::{
    build_runtime, collect, directory, invalid, linked, read_metadata, runtime_assembly::publish,
    Target,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

/// Files that `prepare-project-runtime` of earlier versions put into
/// `runtime/` (the WebAssembly modules of the retired JavaScript host and
/// their notices). They are named only so that such a directory is still
/// recognised as a managed runtime and replaced; nothing writes them.
const LEGACY_RUNTIME_FILES: &[&str] = &[
    "visual-codec.wasm",
    "visual-codec.NOTICES.txt",
    "mcp-protocol.wasm",
    "mcp-protocol.NOTICES.txt",
    "browser-runtime.wasm",
    "browser-runtime.NOTICES.txt",
    "extension-core.wasm",
    "extension-core.NOTICES.txt",
    "engine-core.wasm",
    "engine-core.NOTICES.txt",
];
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const LOCK_RETRY: Duration = Duration::from_millis(50);

struct RuntimeLock(PathBuf);

impl RuntimeLock {
    fn acquire(project: &Path, timeout: Duration, cancelled: &AtomicBool) -> io::Result<Self> {
        let path = project.join("runtime.lock");
        let deadline = Instant::now() + timeout;
        loop {
            check_cancelled(cancelled)?;
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let lock = Self(path);
                    let result = write!(file, "{}", std::process::id());
                    drop(file);
                    result?;
                    return Ok(lock);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("runtime preparation is locked: {}", path.display()),
                        ));
                    }
                    thread::sleep(remaining.min(LOCK_RETRY));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for RuntimeLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "runtime preparation was cancelled",
        ))
    } else {
        Ok(())
    }
}

fn managed_runtime(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !linked(&meta) && meta.is_dir() => {}
        Ok(_) => return Err(invalid("runtime must be a real directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let contents = read_metadata(path, "manifest.json")?;
    let manifest: Value = serde_json::from_slice(&contents)
        .map_err(|error| invalid(format!("runtime/manifest.json: {error}")))?;
    let target = manifest["target"]
        .as_str()
        .and_then(Target::parse)
        .ok_or_else(|| invalid("runtime has an unsupported manifest target"))?;
    let legacy = if target.unix_executables() {
        "node"
    } else {
        "node.exe"
    };
    let (executable, notices) = match manifest["schemaVersion"].as_u64() {
        Some(2) if manifest["node"] == legacy => (legacy, "LICENSE"),
        Some(4) if manifest["executable"] == target.executable => {
            (target.executable, "agentdesklink.NOTICES.txt")
        }
        _ => {
            return Err(invalid(
                "runtime does not contain a prepared component manifest",
            ))
        }
    };
    let mut allowed: BTreeSet<_> = ["manifest.json", executable, notices, target.helper]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if let Some((notice, _)) = target.notices {
        allowed.insert(notice.to_owned());
    }
    // A runtime that an earlier version prepared may be replaced too.
    allowed.extend(LEGACY_RUNTIME_FILES.iter().map(|&name| name.to_owned()));
    collect(path, "", &allowed, &mut BTreeMap::new(), &mut 0)?;
    Ok(true)
}

fn publish_refresh(
    scratch: TempDir,
    runtime: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let prepared = scratch.path().join("prepared");
    let previous = scratch.path().join("previous");
    rename(runtime, &previous)?;
    let installed = managed_runtime(&previous).and_then(|managed| {
        if !managed {
            return Err(invalid(
                "the previous runtime disappeared during publication",
            ));
        }
        rename(&prepared, runtime)
    });
    if let Err(error) = installed {
        if let Err(rollback) = rename(&previous, runtime) {
            let saved = scratch.keep().join("previous");
            return Err(io::Error::other(format!(
                "cannot publish runtime ({error}) or restore it ({rollback}); previous runtime saved at {}",
                saved.display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn refresh(
    project: &Path,
    cancelled: &AtomicBool,
    build: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let project = directory(project, "project root")?;
    let runtime = project.join("runtime");
    {
        // Compatibility preparation uses the same marker. Leave it unheld during private builds.
        let _lock = RuntimeLock::acquire(&project, LOCK_TIMEOUT, cancelled)?;
        managed_runtime(&runtime)?;
    }
    let scratch = Builder::new().prefix(".runtime-").tempdir_in(&project)?;
    let prepared = scratch.path().join("prepared");
    build(&project, &prepared)?;
    let _lock = RuntimeLock::acquire(&project, LOCK_TIMEOUT, cancelled)?;
    let replacing = managed_runtime(&runtime)?;
    check_cancelled(cancelled)?;
    if replacing {
        publish_refresh(scratch, &runtime, publish)
    } else {
        publish(&prepared, &runtime)
    }
}

pub fn prepare_project_runtime(project: &Path, cancelled: &AtomicBool) -> io::Result<()> {
    let target = Target::host().ok_or_else(|| invalid("unsupported native runtime host"))?;
    refresh(project, cancelled, |project, output| {
        check_cancelled(cancelled)?;
        build_runtime(project, target, output)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    static RUNNING: AtomicBool = AtomicBool::new(false);

    fn component(path: &Path, legacy: bool, contents: &str) {
        let target = Target::host().unwrap();
        fs::create_dir(path).unwrap();
        let (field, executable, schema) = if legacy && target.unix_executables() {
            ("node", "node", 2)
        } else if legacy {
            ("node", "node.exe", 2)
        } else {
            ("executable", target.executable, 4)
        };
        fs::write(path.join(executable), contents).unwrap();
        let manifest = json!({"schemaVersion": schema, "target": target.name, (field): executable});
        fs::write(path.join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn installed(project: &Path) -> String {
        fs::read_to_string(
            project
                .join("runtime")
                .join(Target::host().unwrap().executable),
        )
        .unwrap()
    }

    #[test]
    fn creates_runtime_and_replaces_both_managed_profiles() {
        for previous in [None, Some(false), Some(true)] {
            let project = tempfile::tempdir().unwrap();
            if let Some(legacy) = previous {
                component(&project.path().join("runtime"), legacy, "previous");
            }
            fs::write(project.path().join("keep"), b"outside runtime").unwrap();
            refresh(project.path(), &RUNNING, |_, output| {
                component(output, false, "new runtime");
                Ok(())
            })
            .unwrap();
            assert_eq!(installed(project.path()), "new runtime");
            assert_eq!(
                fs::read(project.path().join("keep")).unwrap(),
                b"outside runtime"
            );
            assert_eq!(fs::read_dir(project.path()).unwrap().count(), 2);
        }
    }

    /// A checkout that an earlier version prepared still holds the
    /// WebAssembly modules and their notices. It is replaced like any other
    /// managed runtime, and what replaces it has none of them.
    #[test]
    fn replaces_a_runtime_that_still_holds_the_retired_webassembly_files() {
        let project = tempfile::tempdir().unwrap();
        // The resolved path, as `refresh` uses it.
        let runtime = directory(project.path(), "project root")
            .unwrap()
            .join("runtime");
        component(&runtime, false, "previous");
        for name in LEGACY_RUNTIME_FILES {
            fs::write(runtime.join(name), b"old").unwrap();
        }
        assert_eq!(LEGACY_RUNTIME_FILES.len(), 10);
        assert!(managed_runtime(&runtime).unwrap());
        refresh(project.path(), &RUNNING, |_, output| {
            component(output, false, "new runtime");
            Ok(())
        })
        .unwrap();
        assert_eq!(installed(project.path()), "new runtime");
        for name in LEGACY_RUNTIME_FILES {
            assert!(!runtime.join(name).exists(), "{name}");
        }
        // Anything else is still not ours to replace.
        fs::write(runtime.join("another.wasm"), b"unknown").unwrap();
        assert!(managed_runtime(&runtime).is_err());
    }

    #[test]
    fn build_error_releases_lock_and_preserves_existing_runtime() {
        let project = tempfile::tempdir().unwrap();
        component(&project.path().join("runtime"), false, "previous");
        let error = refresh(project.path(), &RUNNING, |_, output| {
            component(output, false, "partial build");
            assert_eq!(installed(project.path()), "previous");
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "build cancelled",
            ))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(installed(project.path()), "previous");
        assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_unmanaged_content_before_building() {
        let project = tempfile::tempdir().unwrap();
        let runtime = project.path().join("runtime");
        component(&runtime, false, "previous");
        let extra = runtime.join("local settings.txt");
        fs::write(&extra, b"owned by user").unwrap();
        let error = refresh(project.path(), &RUNNING, |_, _| {
            panic!("must reject unmanaged files")
        })
        .unwrap_err();
        assert!(error.to_string().contains("local settings.txt"));
        assert_eq!(fs::read(extra).unwrap(), b"owned by user");
        assert!(!project.path().join("runtime.lock").exists());
    }

    #[test]
    fn handles_lock_contention_without_stealing_markers() {
        let project = tempfile::tempdir().unwrap();
        let lock = RuntimeLock::acquire(project.path(), Duration::ZERO, &RUNNING).unwrap();
        let error = RuntimeLock::acquire(project.path(), Duration::ZERO, &RUNNING)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(project.path().join("runtime.lock").exists());
        drop(lock);
        let legacy_marker = project.path().join("runtime.lock");
        fs::write(&legacy_marker, b"1234").unwrap();
        assert!(RuntimeLock::acquire(project.path(), Duration::ZERO, &RUNNING).is_err());
        assert_eq!(fs::read(legacy_marker).unwrap(), b"1234");
    }

    #[test]
    fn restores_failed_publication_and_keeps_backup_if_a_racer_blocks_it() {
        for racer in [false, true] {
            let project = tempfile::tempdir().unwrap();
            let runtime = project.path().join("runtime");
            component(&runtime, false, "previous");
            let scratch =
                tempfile::tempdir_in(directory(project.path(), "test project").unwrap()).unwrap();
            let saved = scratch.path().join("previous");
            component(&scratch.path().join("prepared"), false, "next");
            let error = publish_refresh(scratch, &runtime, |from, to| {
                if from.ends_with("prepared") {
                    if racer {
                        component(to, false, "racer won");
                    }
                    return Err(io::Error::other("forced publication failure"));
                }
                publish(from, to)
            })
            .unwrap_err();
            if racer {
                assert!(error.to_string().contains("previous runtime saved"));
                let file = saved.join(Target::host().unwrap().executable);
                assert_eq!(fs::read_to_string(file).unwrap(), "previous");
                assert_eq!(installed(project.path()), "racer won");
            } else {
                assert_eq!(error.to_string(), "forced publication failure");
                assert!(!saved.exists());
                assert_eq!(installed(project.path()), "previous");
            }
        }
    }

    #[test]
    fn interrupted_build_cannot_publish_or_leave_a_lock() {
        let project = tempfile::tempdir().unwrap();
        component(&project.path().join("runtime"), false, "previous");
        let cancelled = AtomicBool::new(false);
        let error = refresh(project.path(), &cancelled, |project, output| {
            assert!(!project.join("runtime.lock").exists());
            component(output, false, "cancelled runtime");
            cancelled.store(true, Ordering::Release);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(installed(project.path()), "previous");
        assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);
    }

    #[test]
    fn rechecks_moved_runtime_and_preserves_racing_unmanaged_file() {
        let project = tempfile::tempdir().unwrap();
        let canonical = directory(project.path(), "test project").unwrap();
        let runtime = canonical.join("runtime");
        component(&runtime, false, "previous");
        let scratch = tempfile::tempdir_in(&canonical).unwrap();
        component(&scratch.path().join("prepared"), false, "replacement");
        let error = publish_refresh(scratch, &runtime, |from, to| {
            if from == runtime {
                fs::write(from.join("during publication.txt"), b"preserve")?;
            }
            publish(from, to)
        })
        .unwrap_err();
        assert!(error.to_string().contains("during publication.txt"));
        assert_eq!(installed(project.path()), "previous");
        assert_eq!(
            fs::read(runtime.join("during publication.txt")).unwrap(),
            b"preserve"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_runtime_even_when_target_is_managed() {
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("runtime");
        component(&target, false, "do not replace");
        std::os::unix::fs::symlink(&target, project.path().join("runtime")).unwrap();
        assert!(refresh(project.path(), &RUNNING, |_, _| panic!(
            "must reject a link"
        ))
        .is_err());
        assert_eq!(installed(other.path()), "do not replace");
    }
}
