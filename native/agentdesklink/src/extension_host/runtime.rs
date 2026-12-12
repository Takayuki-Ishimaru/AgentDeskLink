//! P3. Self-verification of the bundled runtime (replaces `runtime.ts`).
//!
//! Reads `runtime/manifest.json` (schema 3 index, schema 4 child) below
//! `Init::extension_path`, checks that the target equals the one this binary
//! was built for, that the SHA-256 of the bundled executable, of this running
//! executable and of the desktop helper match the manifest, and that every
//! path stays inside the runtime directory; repairs execute permissions.
//! The hash (up to 128 MiB) runs on its own thread started by [`start`];
//! only `provider` waits for it ([`wait`]). On failure no MCP definition is
//! published and the reason is shown in the panel and the log. The
//! `startup runtime_resolution_ms` log line is kept.
//!
//! The manifest rules themselves are `adl_extension_core::parse_manifest`;
//! this file adds the filesystem checks.

use super::host::{Cancel, Context};
use adl_extension_core::{ManifestSelection, NativeManifest, host_target, parse_manifest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const MAX_EXECUTABLE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_HELPER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// VS Code's name of the platform this binary was built for.
pub fn platform() -> &'static str {
    match env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// VS Code's name of the architecture this binary was built for.
pub fn arch() -> &'static str {
    match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// The verified desktop helper of a bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Helper {
    pub path: PathBuf,
    pub sha256: String,
}

/// A bundle that passed every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The directory of the component (`runtime` or `runtime/<target>`).
    pub runtime_dir: PathBuf,
    /// The bundled `agentdesklink` executable: the command of the MCP
    /// definition, and the file this process was started from.
    pub executable: PathBuf,
    pub helper: Option<Helper>,
    pub manifest: NativeManifest,
}

impl Resolved {
    /// What a launch needs to find the helper; empty without one.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        self.helper.as_ref().map_or_else(Vec::new, |helper| {
            vec![
                (
                    "ADL_BUNDLED_HELPER_PATH",
                    helper.path.to_string_lossy().into_owned(),
                ),
                ("ADL_BUNDLED_HELPER_SHA256", helper.sha256.clone()),
            ]
        })
    }
}

fn fail<T>(message: impl AsRef<str>) -> Result<T, String> {
    Err(failure(message))
}

fn failure(message: impl AsRef<str>) -> String {
    format!(
        "AgentDeskLink 同梱ランタイムを確認できません / Bundled runtime is missing or incomplete: {}",
        message.as_ref()
    )
}

/// The metadata of a regular file. A symbolic link is not followed here; the
/// anchor check below decides about links.
fn regular_file(file: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(file)
        .ok()
        .filter(|metadata| metadata.is_file())
}

/// The resolved path must live inside the real runtime directory.
fn assert_inside_runtime(runtime_dir: &Path, file: &Path, what: &str) -> Result<(), String> {
    let (Ok(root), Ok(real)) = (runtime_dir.canonicalize(), file.canonicalize()) else {
        return fail(format!(
            "{what} を解決できません / cannot resolve path: {}",
            file.display()
        ));
    };
    if real != root && !real.starts_with(&root) {
        return fail(format!(
            "{what} がランタイム外を指します / path escapes the runtime directory: {}",
            file.display()
        ));
    }
    Ok(())
}

fn require_executable(
    runtime_dir: &Path,
    relative: &str,
    what: &str,
    restore_mode: bool,
) -> Result<PathBuf, String> {
    let file = relative
        .split('/')
        .fold(runtime_dir.to_path_buf(), |path, part| path.join(part));
    let Some(metadata) = regular_file(&file) else {
        return fail(format!(
            "{what} が見つかりません / required file is missing or not a regular file: {relative}"
        ));
    };
    if metadata.len() == 0 {
        return fail(format!(
            "{what} が空です / required file is empty: {relative}"
        ));
    }
    assert_inside_runtime(runtime_dir, &file, what)?;
    if restore_mode {
        restore_execute_bits(&file, &metadata, what, relative)?;
    }
    Ok(file)
}

/// Zip round trips can drop execute bits; they are restored for the known
/// bundled files only.
#[cfg(unix)]
fn restore_execute_bits(
    file: &Path,
    metadata: &fs::Metadata,
    what: &str,
    relative: &str,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut mode = metadata.permissions().mode();
    if mode & 0o111 != 0o111 {
        // A failure here is reported by the check below.
        let _ = fs::set_permissions(file, fs::Permissions::from_mode(mode | 0o111));
        let Some(repaired) = regular_file(file) else {
            return fail(format!(
                "{what} が不正です / file became invalid: {relative}"
            ));
        };
        mode = repaired.permissions().mode();
    }
    if mode & 0o100 == 0 {
        return fail(format!(
            "{what} に実行権限がありません / cannot restore execute permission: {relative}"
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn restore_execute_bits(
    _file: &Path,
    _metadata: &fs::Metadata,
    _what: &str,
    _relative: &str,
) -> Result<(), String> {
    Ok(())
}

fn read_manifest_file(runtime_dir: &Path) -> Result<String, String> {
    let manifest = runtime_dir.join("manifest.json");
    let unreadable = || {
        failure(format!(
            "manifest.json が読み取れません / cannot read {}",
            manifest.display()
        ))
    };
    let metadata = fs::metadata(&manifest).map_err(|_| unreadable())?;
    if !metadata.is_file() {
        return fail("manifest.json がファイルではありません / manifest.json is not a file");
    }
    // A manifest that is a link must stay inside as well.
    assert_inside_runtime(runtime_dir, &manifest, "manifest.json")?;
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(unreadable());
    }
    fs::read_to_string(&manifest).map_err(|_| unreadable())
}

/// The lowercase hexadecimal SHA-256 of a file of at most `limit` bytes.
fn digest(file: &Path, label: &str, limit: u64) -> Result<String, String> {
    let unreadable = || failure(format!("cannot read {label}"));
    let mut input = fs::File::open(file).map_err(|_| unreadable())?;
    let mut hash = Sha256::new();
    let mut length = 0_u64;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = input.read(&mut buffer).map_err(|_| unreadable())?;
        if count == 0 {
            break;
        }
        length += count as u64;
        if length > limit {
            return fail(format!("{label} exceeds its size limit"));
        }
        hash.update(&buffer[..count]);
    }
    if length == 0 {
        return fail(format!("{label} checksum mismatch"));
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn verify_digest(file: &Path, expected: &str, label: &str, limit: u64) -> Result<(), String> {
    if digest(file, label, limit)? != expected {
        return fail(format!("{label} checksum mismatch"));
    }
    Ok(())
}

/// Applies the component contract to one runtime directory.
fn validate_child(
    runtime_dir: &Path,
    manifest: NativeManifest,
    platform: &str,
) -> Result<Resolved, String> {
    let restore_mode = platform != "win32" && cfg!(unix);
    let executable = require_executable(
        runtime_dir,
        &manifest.executable,
        "agentdesklink",
        restore_mode,
    )?;
    verify_digest(
        &executable,
        &manifest.sha256,
        "native executable",
        MAX_EXECUTABLE_BYTES,
    )?;
    let helper = match &manifest.helper {
        None => None,
        Some(helper) => {
            let path = require_executable(
                runtime_dir,
                &helper.executable,
                "desktop helper",
                restore_mode,
            )?;
            verify_digest(
                &path,
                &helper.sha256,
                "native desktop helper",
                MAX_HELPER_BYTES,
            )?;
            Some(Helper {
                path,
                sha256: helper.sha256.clone(),
            })
        }
    };
    Ok(Resolved {
        runtime_dir: runtime_dir.to_path_buf(),
        executable,
        helper,
        manifest,
    })
}

fn parse(
    text: &str,
    target: &str,
    platform: &str,
    child: bool,
) -> Result<ManifestSelection, String> {
    parse_manifest(text, target, platform, child).map_err(failure)
}

/// Universal index: the child of this host must be a real directory inside
/// the root runtime. Its own anchor cannot see a child directory that is
/// itself a link to somewhere else.
fn validate_universal(
    target: &str,
    runtime_dir: &Path,
    platform: &str,
) -> Result<Resolved, String> {
    let child_dir = runtime_dir.join(target);
    match fs::symlink_metadata(&child_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            if let (Ok(real), Ok(root)) = (child_dir.canonicalize(), runtime_dir.canonicalize())
                && real != root
                && !real.starts_with(&root)
            {
                return fail(format!(
                    "ターゲットディレクトリがランタイム外を指します / {target} escapes the runtime directory"
                ));
            }
            return fail(format!(
                "ターゲットディレクトリが不正です / {target} is not a directory"
            ));
        }
        Err(_) => {
            return fail(format!(
                "ターゲットディレクトリが見つかりません / missing runtime/{target}"
            ));
        }
    }
    assert_inside_runtime(runtime_dir, &child_dir, &format!("runtime/{target}"))?;
    match parse(&read_manifest_file(&child_dir)?, target, platform, true)? {
        ManifestSelection::Native(manifest) => validate_child(&child_dir, manifest, platform),
        ManifestSelection::Child(_) => {
            fail("ネイティブランタイムのマニフェストが不正です / invalid native runtime manifest")
        }
    }
}

/// Resolves the bundle below `extension_root` for a host (`resolveRuntime`).
/// Only the local filesystem is used.
pub fn resolve(extension_root: &Path, platform: &str, arch: &str) -> Result<Resolved, String> {
    let target = host_target(platform, arch).map_err(failure)?;
    let runtime_dir = extension_root.join("runtime");
    match parse(&read_manifest_file(&runtime_dir)?, &target, platform, false)? {
        ManifestSelection::Child(child) => validate_universal(&child, &runtime_dir, platform),
        ManifestSelection::Native(manifest) => validate_child(&runtime_dir, manifest, platform),
    }
}

/// Self-verification: the bundle for the target this binary was built for is
/// complete, and `running` (this process's executable) is the bundled one.
pub fn verify_self(extension_root: &Path, running: &Path) -> Result<Resolved, String> {
    let resolved = resolve(extension_root, platform(), arch())?;
    let same_file = match (resolved.executable.canonicalize(), running.canonicalize()) {
        (Ok(bundled), Ok(running)) => bundled == running,
        _ => false,
    };
    // Started through another path (a link, a development build): the bytes
    // must still be the ones the manifest names.
    if !same_file
        && digest(running, "running executable", MAX_EXECUTABLE_BYTES)? != resolved.manifest.sha256
    {
        return fail(
            "実行中のランタイムが同梱物と一致しません / the running executable is not the bundled runtime",
        );
    }
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// State and hooks
// ---------------------------------------------------------------------------

/// This module's part of `Host`: the verification outcome.
#[derive(Default)]
pub struct State {
    /// A verification thread is running.
    running: bool,
    outcome: Option<Result<Arc<Resolved>, String>>,
}

fn spawn_verification(context: &Arc<Context>) {
    let begin = context.state.with(|host| {
        let begin = !host.runtime.running;
        host.runtime.running = true;
        host.runtime.outcome = None;
        begin
    });
    if !begin {
        return;
    }
    let worker = Arc::clone(context);
    let spawned = thread::Builder::new()
        .name("adl-runtime-verify".into())
        .spawn(move || {
            let started = Instant::now();
            let outcome = env::current_exe()
                .map_err(|_| failure("cannot locate the running executable"))
                .and_then(|running| verify_self(Path::new(&worker.init.extension_path), &running));
            if outcome.is_ok() {
                worker.log.info(format!(
                    "startup runtime_resolution_ms={}",
                    started.elapsed().as_millis()
                ));
            }
            worker.state.with(|host| {
                host.runtime.running = false;
                host.runtime.outcome = Some(outcome.map(Arc::new));
            });
            super::panel::refresh(&worker);
        });
    if spawned.is_err() {
        context.state.with(|host| {
            host.runtime.running = false;
            host.runtime.outcome = Some(Err(failure("cannot start the verification")));
        });
    }
}

/// Starts verification in the background. Must not block.
pub fn start(context: &Arc<Context>) {
    spawn_verification(context);
}

/// Verifies again after a failure, for a new setup attempt. A bundle that
/// passed stays verified for the life of the process.
pub fn retry(context: &Arc<Context>) {
    let failed = context
        .state
        .with(|host| matches!(host.runtime.outcome, Some(Err(_))));
    if failed {
        spawn_verification(context);
    }
}

/// The `runtime` member of the `initialize` result. It returns at once:
/// `{"state":"pending"}` while verifying, later `{"state":"ready"}` or
/// `{"state":"failed","message":…}`.
pub fn describe(context: &Arc<Context>) -> Value {
    context.state.with(|host| match &host.runtime.outcome {
        None => json!({"state": "pending"}),
        Some(Ok(_)) => json!({"state": "ready"}),
        Some(Err(message)) => json!({"state": "failed", "message": message}),
    })
}

/// Why [`wait`] returned no bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
    Cancelled,
    Failed(String),
}

/// Waits for the verification to finish. Gives up when `cancel` or
/// `Context::stopping` fires.
pub fn wait(context: &Arc<Context>, cancel: &Cancel) -> Result<Arc<Resolved>, Unavailable> {
    loop {
        if let Some(outcome) = context.state.with(|host| host.runtime.outcome.clone()) {
            return outcome.map_err(Unavailable::Failed);
        }
        if context.stopping.is_cancelled() || cancel.wait(Duration::from_millis(5)) {
            return Err(Unavailable::Cancelled);
        }
    }
}

/// Sets the outcome without touching the filesystem.
#[cfg(test)]
pub fn set_for_test(context: &Context, outcome: Option<Result<Resolved, String>>) {
    context.state.with(|host| {
        host.runtime.running = false;
        host.runtime.outcome = outcome.map(|outcome| outcome.map(Arc::new));
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    pub fn sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn layout(target: &str) -> (&'static str, &'static str) {
        if target.starts_with("win32") {
            ("agentdesklink.exe", "helper/adl-windows-uia-helper.exe")
        } else if target.starts_with("darwin") {
            ("agentdesklink", "helper/adl-macos-ax-helper")
        } else {
            ("agentdesklink", "helper/adl-linux-atspi-helper")
        }
    }

    fn write_executable(file: &Path, bytes: &[u8]) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
        set_mode(file, 0o755);
    }

    fn set_mode(_file: &Path, _mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(_file, fs::Permissions::from_mode(_mode)).unwrap();
        }
    }

    pub struct Child {
        pub manifest: Value,
        pub executable: PathBuf,
        pub helper: Option<PathBuf>,
    }

    /// Writes one native component into `dir` (`writeNativeChild` of the old
    /// fixture): the executable, the optional helper and the manifest.
    pub fn write_native_child(dir: &Path, target: &str, helper: bool) -> Child {
        let (program, helper_name) = layout(target);
        let executable = dir.join(program);
        write_executable(&executable, format!("{target} program").as_bytes());
        let helper_path = helper.then(|| {
            let path = helper_name
                .split('/')
                .fold(dir.to_path_buf(), |path, part| path.join(part));
            write_executable(&path, format!("{target} helper").as_bytes());
            path
        });
        let manifest = json!({
            "schemaVersion": 4,
            "target": target,
            "executable": program,
            "sha256": sha256(format!("{target} program").as_bytes()),
            "helper": if helper {
                json!({"executable": helper_name, "sha256": sha256(format!("{target} helper").as_bytes())})
            } else {
                Value::Null
            },
        });
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
        Child {
            manifest,
            executable,
            helper: helper_path,
        }
    }

    struct Fixture {
        root: TempDir,
        runtime: PathBuf,
        child: Child,
        platform: &'static str,
        arch: &'static str,
    }

    fn host(target: &'static str) -> (&'static str, &'static str) {
        target.split_once('-').unwrap()
    }

    fn fixture(target: &'static str, helper: bool) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        let child = write_native_child(&runtime, target, helper);
        let (platform, arch) = host(target);
        Fixture {
            root,
            runtime,
            child,
            platform,
            arch,
        }
    }

    impl Fixture {
        fn resolve(&self) -> Result<Resolved, String> {
            resolve(self.root.path(), self.platform, self.arch)
        }

        fn write_manifest(&self, manifest: &Value) {
            fs::write(self.runtime.join("manifest.json"), manifest.to_string()).unwrap();
        }

        fn patched(&self, patch: Value) -> Value {
            let mut manifest = self.child.manifest.clone();
            for (key, value) in patch.as_object().unwrap() {
                manifest[key] = value.clone();
            }
            manifest
        }
    }

    fn rejects(result: Result<Resolved, String>, patterns: &[&str], case: &str) {
        let error = result.expect_err(case);
        assert!(
            patterns.iter().any(|pattern| error.contains(pattern)),
            "{case}: {error:?} matches none of {patterns:?}"
        );
        assert!(error.contains("Bundled runtime"), "{case}: {error}");
    }

    const TARGETS: [&str; 3] = ["darwin-arm64", "win32-x64", "linux-x64"];

    fn compatibility() -> Value {
        json!({
            "schemaVersion": 2, "target": "linux-x64", "nodeVersion": "v24.22.1",
            "playwrightVersion": "1.64.1", "node": "node", "browserMode": "auto",
            "helper": "helper/adl-linux-atspi-helper",
        })
    }

    // Replaces runtime.test.cjs: "schema-4 runtime for <target> resolves its
    // executable and desktop helper by digest" (six targets).
    #[test]
    fn a_schema_4_runtime_resolves_its_executable_and_helper_by_digest() {
        for target in [
            "darwin-arm64",
            "linux-x64",
            "win32-x64",
            "linux-arm64",
            "win32-arm64",
            "darwin-x64",
        ] {
            let f = fixture(target, true);
            let resolved = f.resolve().unwrap();
            assert_eq!(resolved.executable, f.child.executable);
            assert_eq!(
                resolved.helper.as_ref().map(|helper| &helper.path),
                f.child.helper.as_ref()
            );
            assert_eq!(resolved.runtime_dir, f.runtime);
            assert_eq!(
                resolved.env(),
                [
                    (
                        "ADL_BUNDLED_HELPER_PATH",
                        f.child
                            .helper
                            .as_ref()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                    ),
                    (
                        "ADL_BUNDLED_HELPER_SHA256",
                        f.child.manifest["helper"]["sha256"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    ),
                ]
            );
            fs::write(f.child.helper.as_ref().unwrap(), "wrong bytes").unwrap();
            rejects(
                f.resolve(),
                &["native desktop helper checksum mismatch"],
                target,
            );
            fs::write(&f.child.executable, "changed bytes").unwrap();
            fs::write(f.child.helper.as_ref().unwrap(), format!("{target} helper")).unwrap();
            rejects(
                f.resolve(),
                &["native executable checksum mismatch"],
                target,
            );
        }
    }

    // Replaces runtime.test.cjs: "a runtime without a desktop helper resolves
    // with an empty environment" and "resolution uses only the local
    // filesystem" (nothing is created next to the bundle).
    #[test]
    fn a_runtime_without_a_helper_has_an_empty_environment_and_adds_no_files() {
        let f = fixture("linux-x64", false);
        let before: Vec<_> = fs::read_dir(&f.runtime)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        let resolved = f.resolve().unwrap();
        assert_eq!(resolved.helper, None);
        assert!(resolved.env().is_empty());
        let after: Vec<_> = fs::read_dir(&f.runtime)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(before, after);
    }

    // Replaces runtime.test.cjs: "helper paths must match the platform and the
    // digest".
    #[test]
    fn helper_paths_must_match_the_platform_and_the_digest() {
        let f = fixture("linux-x64", true);
        let helper = f.child.manifest["helper"].clone();
        for (name, sha) in [
            (json!("other.exe"), helper["sha256"].clone()),
            (
                json!("helper/adl-macos-ax-helper"),
                helper["sha256"].clone(),
            ),
            (helper["executable"].clone(), json!("x")),
        ] {
            f.write_manifest(&f.patched(json!({"helper": {"executable": name, "sha256": sha}})));
            rejects(f.resolve(), &["invalid native runtime manifest"], "helper");
        }
        fs::remove_file(f.child.helper.as_ref().unwrap()).unwrap();
        f.write_manifest(&f.child.manifest);
        rejects(f.resolve(), &["missing"], "missing helper");
    }

    // Replaces runtime.test.cjs: "manifest rejects unsupported hosts, schemas,
    // extra keys and mismatched targets".
    #[test]
    fn the_manifest_rejects_unsupported_hosts_schemas_extra_keys_and_other_targets() {
        let f = fixture("linux-x64", true);
        for manifest in [
            compatibility(),
            f.patched(json!({"schemaVersion": 1})),
            f.patched(json!({"target": "freebsd-x64"})),
            f.patched(json!({"target": "linux-ia32"})),
            f.patched(json!({"extra": true})),
            f.patched(json!({"executable": "node"})),
        ] {
            f.write_manifest(&manifest);
            rejects(f.resolve(), &["Bundled runtime"], &manifest.to_string());
        }
        f.write_manifest(&f.child.manifest);
        rejects(
            resolve(f.root.path(), "darwin", f.arch),
            &["invalid native runtime manifest", "target mismatch"],
            "another platform",
        );
        rejects(
            resolve(f.root.path(), "freebsd", f.arch),
            &["Bundled runtime"],
            "freebsd",
        );
        fs::write(f.runtime.join("manifest.json"), "{").unwrap();
        rejects(f.resolve(), &["valid JSON"], "truncated manifest");
    }

    // Replaces runtime.test.cjs: "empty files, directories and a missing
    // manifest fail closed".
    #[test]
    fn empty_files_directories_and_a_missing_manifest_fail_closed() {
        let f = fixture("linux-x64", true);
        fs::write(&f.child.executable, "").unwrap();
        rejects(f.resolve(), &["empty"], "empty executable");
        fs::remove_file(&f.child.executable).unwrap();
        fs::create_dir(&f.child.executable).unwrap();
        rejects(f.resolve(), &["regular file"], "directory");
        fs::remove_file(f.runtime.join("manifest.json")).unwrap();
        rejects(f.resolve(), &["manifest.json"], "no manifest");
        // No bundle at all.
        let empty = tempfile::tempdir().unwrap();
        rejects(
            resolve(empty.path(), "linux", "x64"),
            &["manifest.json"],
            "no runtime",
        );
    }

    #[cfg(unix)]
    fn link(original: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(original, link).is_ok()
    }

    #[cfg(windows)]
    fn link(original: &Path, link: &Path) -> bool {
        // Needs developer mode or elevation; the test is skipped without it.
        if original.is_dir() {
            std::os::windows::fs::symlink_dir(original, link).is_ok()
        } else {
            std::os::windows::fs::symlink_file(original, link).is_ok()
        }
    }

    // Replaces runtime.test.cjs: "symlink escapes are rejected".
    #[test]
    fn symlink_escapes_are_rejected() {
        let f = fixture("linux-x64", true);
        let outside = fixture("linux-x64", true);
        fs::remove_file(&f.child.executable).unwrap();
        if !link(&outside.child.executable, &f.child.executable) {
            eprintln!("skipped: file symbolic links are not available");
            return;
        }
        rejects(f.resolve(), &["missing", "escapes"], "linked executable");
        fs::remove_file(f.runtime.join("manifest.json")).unwrap();
        assert!(link(
            &outside.runtime.join("manifest.json"),
            &f.runtime.join("manifest.json")
        ));
        rejects(f.resolve(), &["escapes"], "linked manifest");
    }

    // Replaces runtime.test.cjs: "mode repair, concurrent resolutions, and
    // retry after repair" (the mode repair and the retry; joining concurrent
    // callers is `wait` below).
    #[test]
    fn execute_bits_are_repaired_and_a_repaired_bundle_resolves_again() {
        let f = fixture(
            if cfg!(windows) {
                "win32-x64"
            } else {
                "linux-x64"
            },
            true,
        );
        set_mode(&f.child.executable, 0o644);
        set_mode(f.child.helper.as_ref().unwrap(), 0o644);
        let resolved = f.resolve().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [
                &resolved.executable,
                &resolved.helper.as_ref().unwrap().path,
            ] {
                assert_ne!(fs::metadata(file).unwrap().permissions().mode() & 0o100, 0);
            }
        }
        fs::remove_file(&resolved.executable).unwrap();
        rejects(f.resolve(), &["missing"], "removed executable");
        write_executable(
            &resolved.executable,
            format!("{} program", f.child.manifest["target"].as_str().unwrap()).as_bytes(),
        );
        f.resolve().unwrap();
    }

    fn universal(targets: &Value, children: bool) -> (TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("manifest.json"), targets.to_string()).unwrap();
        if children {
            for target in TARGETS {
                write_native_child(&runtime.join(target), target, true);
            }
        }
        (root, runtime)
    }

    fn index(targets: &[&str]) -> Value {
        json!({"schemaVersion": 3, "targets": targets})
    }

    // Replaces universal-runtime.test.cjs: "universal bundle selects the exact
    // child per host and never falls back to another OS",
    // universal-runtime-contract.test.cjs: "same universal bundle selects the
    // exact local runtime on macOS, Windows and Linux", and rust-core.test.cjs:
    // "the Rust VS Code core resolves a component with the VSIX runtime
    // layout" / "the host-specific Rust core resolves universal runtime and
    // corrupt bytes fail closed" (the resolution; the WASM module is gone).
    #[test]
    fn a_universal_bundle_selects_the_exact_child_and_never_another_os() {
        let (root, runtime) = universal(&index(&TARGETS), true);
        for target in TARGETS {
            let (platform, arch) = host(target);
            let resolved = resolve(root.path(), platform, arch).unwrap();
            assert_eq!(resolved.runtime_dir, runtime.join(target));
            assert_eq!(resolved.manifest.target, target);
            assert_eq!(
                fs::read_to_string(&resolved.executable).unwrap(),
                format!("{target} program")
            );
            let helper = resolved.helper.as_ref().unwrap();
            assert_eq!(
                fs::read_to_string(&helper.path).unwrap(),
                format!("{target} helper")
            );
            assert_eq!(resolved.env()[0].1, helper.path.to_string_lossy());
        }
        // A host the universal package does not carry is unavailable.
        for (platform, arch) in [("linux", "arm64"), ("win32", "arm64"), ("darwin", "x64")] {
            rejects(
                resolve(root.path(), platform, arch),
                &["not bundled", "unsupported", "対応", "missing"],
                platform,
            );
        }
        fs::remove_dir_all(runtime.join("linux-x64")).unwrap();
        rejects(
            resolve(root.path(), "linux", "x64"),
            &["missing", "not bundled"],
            "removed child",
        );
        assert_eq!(
            fs::read_to_string(runtime.join("win32-x64").join("agentdesklink.exe")).unwrap(),
            "win32-x64 program"
        );
    }

    // Replaces universal-runtime.test.cjs: "index rejects malformed schema,
    // extra keys, duplicate, empty and unknown target names" and
    // universal-runtime-contract.test.cjs: "missing target, malformed index,
    // traversal names and escaping runtime directories fail closed" (the index).
    #[test]
    fn a_malformed_index_fails_closed() {
        for bad in [
            json!({"schemaVersion": 3, "targets": ["linux-x64"], "extra": 1}),
            json!({"schemaVersion": 3, "targets": "linux-x64"}),
            json!({"schemaVersion": 3, "targets": [1]}),
            json!({"schemaVersion": 3, "targets": [""]}),
            json!({"schemaVersion": 3, "targets": ["LINUX-X64"]}),
            json!({"schemaVersion": 3, "targets": ["linux-x64 "]}),
            json!({"schemaVersion": 3, "targets": ["linux-x64", "linux-x64"]}),
            json!({"schemaVersion": 3, "targets": ["linux-x64/"]}),
            json!({"schemaVersion": 3, "targets": ["./linux-x64"]}),
            json!({"schemaVersion": 3, "targets": ["../linux-x64"]}),
            json!({"schemaVersion": 3, "targets": ["linux", "x64"]}),
            json!({"schemaVersion": 3, "targets": ["darwin-x64"]}),
            json!({"schemaVersion": 3, "targets": ["darwin-arm64"]}),
            json!({"schemaVersion": 3, "targets": []}),
            json!({"schemaVersion": 3, "targets": null}),
            json!({"schemaVersion": 3}),
            json!({"schemaVersion": 2, "targets": ["linux-x64"]}),
            json!({"targets": ["linux-x64"]}),
            json!(["linux-x64"]),
        ] {
            let (root, _) = universal(&bad, true);
            rejects(
                resolve(root.path(), "linux", "x64"),
                &["Bundled runtime"],
                &bad.to_string(),
            );
        }
        let (root, runtime) = universal(&index(&TARGETS), true);
        fs::write(
            runtime.join("manifest.json"),
            r#"{"schemaVersion":3,targets:["linux-x64"]"#,
        )
        .unwrap();
        rejects(
            resolve(root.path(), "linux", "x64"),
            &["Bundled runtime"],
            "not JSON",
        );
    }

    // Replaces universal-runtime.test.cjs: "child manifests must stay schema
    // 4, match their directory and keep paths inside the bundle".
    #[test]
    fn child_manifests_stay_schema_4_match_their_directory_and_stay_inside() {
        let (root, runtime) = universal(&index(&TARGETS), true);
        let dir = runtime.join("linux-x64");
        let good: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        for patch in [
            json!({"target": "darwin-arm64"}),
            json!({"target": "win32-x64"}),
            json!({"schemaVersion": 3}),
            json!({"schemaVersion": 2}),
            json!({"schemaVersion": 1}),
            json!({"executable": "../agentdesklink"}),
            json!({"executable": "agentdesklink.exe"}),
            json!({"helper": {"executable": "helper/x", "sha256": good["helper"]["sha256"]}}),
        ] {
            let mut manifest = good.clone();
            for (key, value) in patch.as_object().unwrap() {
                manifest[key] = value.clone();
            }
            fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
            rejects(
                resolve(root.path(), "linux", "x64"),
                &["Bundled runtime"],
                &patch.to_string(),
            );
        }
        fs::write(dir.join("manifest.json"), good.to_string()).unwrap();
        resolve(root.path(), "linux", "x64").unwrap();
        fs::write(dir.join("manifest.json"), "{").unwrap();
        rejects(
            resolve(root.path(), "linux", "x64"),
            &["valid JSON"],
            "truncated child manifest",
        );
    }

    // Replaces universal-runtime.test.cjs: "universal children cannot symlink
    // out of the root runtime; execute bits repair and resolve retries
    // coalesce" and the escaping directory of universal-runtime-contract.test.cjs:
    // "missing target, malformed index, traversal names and escaping runtime
    // directories fail closed".
    #[test]
    fn universal_children_cannot_link_out_of_the_runtime_and_incomplete_ones_fail() {
        let (root, runtime) = universal(&index(&TARGETS), true);
        let outside = tempfile::tempdir().unwrap();
        write_native_child(&outside.path().join("child"), "linux-x64", true);
        fs::remove_dir_all(runtime.join("linux-x64")).unwrap();
        if link(&outside.path().join("child"), &runtime.join("linux-x64")) {
            rejects(
                resolve(root.path(), "linux", "x64"),
                &["escape", "outside", "ランタイム外"],
                "linked child",
            );
            // A directory link is removed as a directory on Windows.
            if fs::remove_file(runtime.join("linux-x64")).is_err() {
                fs::remove_dir(runtime.join("linux-x64")).unwrap();
            }
        } else {
            eprintln!("skipped the link part: directory symbolic links are not available");
        }
        rejects(
            resolve(root.path(), "linux", "x64"),
            &["missing", "not bundled"],
            "no child",
        );
        let incomplete = write_native_child(&runtime.join("linux-x64"), "linux-x64", true);
        fs::remove_file(incomplete.helper.as_ref().unwrap()).unwrap();
        rejects(
            resolve(root.path(), "linux", "x64"),
            &["missing"],
            "a bundle without its helper",
        );
        write_executable(incomplete.helper.as_ref().unwrap(), b"linux-x64 helper");
        resolve(root.path(), "linux", "x64").unwrap();
    }

    // Replaces universal-runtime.test.cjs: "a schema 2 Node component is
    // refused in a flat runtime and inside a universal bundle".
    #[test]
    fn a_schema_2_node_component_is_refused_flat_and_inside_a_universal_bundle() {
        let write_compatibility = |dir: &Path| {
            fs::create_dir_all(dir.join("helper")).unwrap();
            fs::write(dir.join("manifest.json"), compatibility().to_string()).unwrap();
            write_executable(&dir.join("node"), b"node");
            write_executable(
                &dir.join("helper").join("adl-linux-atspi-helper"),
                b"#!/usr/bin/python3\n",
            );
        };
        let flat = tempfile::tempdir().unwrap();
        write_compatibility(&flat.path().join("runtime"));
        rejects(
            resolve(flat.path(), "linux", "x64"),
            &["Bundled runtime"],
            "flat",
        );
        let (root, runtime) = universal(&index(&TARGETS), false);
        write_compatibility(&runtime.join("linux-x64"));
        rejects(
            resolve(root.path(), "linux", "x64"),
            &["Bundled runtime"],
            "universal",
        );
    }

    /// A bundle for this host whose "executable" is `bytes`.
    fn own_bundle(bytes: &[u8]) -> (TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        let program = if cfg!(windows) {
            "agentdesklink.exe"
        } else {
            "agentdesklink"
        };
        write_executable(&runtime.join(program), bytes);
        let manifest = json!({
            "schemaVersion": 4, "target": format!("{}-{}", platform(), arch()),
            "executable": program, "sha256": sha256(bytes), "helper": null,
        });
        fs::write(runtime.join("manifest.json"), manifest.to_string()).unwrap();
        let executable = runtime.join(program);
        (root, executable)
    }

    // New with the sidecar (design 2.2): the running executable must be the
    // bundled one, by path or by content.
    #[test]
    fn self_verification_requires_the_running_executable_to_be_the_bundled_one() {
        if host_target(platform(), arch()).is_err() {
            return;
        }
        let (root, bundled) = own_bundle(b"sidecar bytes");
        assert_eq!(
            verify_self(root.path(), &bundled).unwrap().executable,
            bundled
        );
        // Another path with the same bytes (a development build, a link).
        let copy = root.path().join("copy");
        fs::write(&copy, b"sidecar bytes").unwrap();
        verify_self(root.path(), &copy).unwrap();
        let other = root.path().join("other");
        fs::write(&other, b"different bytes").unwrap();
        rejects(
            verify_self(root.path(), &other),
            &["not the bundled runtime"],
            "foreign executable",
        );
        rejects(
            verify_self(root.path(), &root.path().join("absent")),
            &["cannot read running executable"],
            "unknown executable",
        );
    }

    // Replaces runtime.test.cjs: "mode repair, concurrent resolutions, and
    // retry after repair" and universal-runtime.test.cjs "... resolve retries
    // coalesce" (callers join one verification; a failure can be retried).
    #[test]
    fn waiters_join_one_verification_and_cancellation_ends_the_wait() {
        use crate::extension_host::testing::FakeVsCode;
        let fake = FakeVsCode::new();
        let context = fake.context();
        context.state.with(|host| host.runtime.running = true);
        assert_eq!(describe(&context)["state"], "pending");
        let cancelled = Cancel::new();
        cancelled.cancel();
        assert_eq!(wait(&context, &cancelled), Err(Unavailable::Cancelled));
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let context = Arc::clone(&context);
                thread::spawn(move || wait(&context, &Cancel::new()))
            })
            .collect();
        thread::sleep(Duration::from_millis(30));
        let (_root, bundled) = own_bundle(b"sidecar bytes");
        let resolved = Resolved {
            runtime_dir: bundled.parent().unwrap().to_path_buf(),
            executable: bundled,
            helper: None,
            manifest: NativeManifest {
                target: "linux-x64".into(),
                executable: "agentdesklink".into(),
                sha256: sha256(b"sidecar bytes"),
                helper: None,
            },
        };
        set_for_test(&context, Some(Ok(resolved.clone())));
        for waiter in waiters {
            assert_eq!(*waiter.join().unwrap().unwrap(), resolved);
        }
        assert_eq!(describe(&context)["state"], "ready");
        // A verified bundle is not verified again.
        retry(&context);
        assert_eq!(*wait(&context, &Cancel::new()).unwrap(), resolved);

        // A failure is reported to every caller and `retry` starts over; the
        // fake's extension directory does not exist, so it fails again.
        set_for_test(&context, Some(Err("broken".into())));
        assert_eq!(
            wait(&context, &Cancel::new()),
            Err(Unavailable::Failed("broken".into()))
        );
        assert_eq!(describe(&context)["state"], "failed");
        retry(&context);
        match wait(&context, &Cancel::new()) {
            Err(Unavailable::Failed(message)) => {
                assert!(message.contains("manifest.json"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }
}
