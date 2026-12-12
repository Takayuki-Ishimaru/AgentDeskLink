//! Pinned Biome launcher. The binary is fetched from the release recorded in
//! `tools.lock.json`, its SHA-256 is verified before every use, and it runs with an empty `PATH`.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

pub const LOCK: &str = include_str!("../tools.lock.json");

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub asset: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    pub version: String,
    pub release: String,
    pub max_bytes: u64,
    pub platforms: BTreeMap<String, Entry>,
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && !name.starts_with('.')
}

pub fn parse_lock(text: &str) -> io::Result<Lock> {
    let root: Value = serde_json::from_str(text).map_err(|e| invalid(format!("tools.lock.json: {e}")))?;
    if root["schema"] != 1 || root["tool"] != "biome" {
        return Err(invalid("tools.lock.json: unsupported schema or tool"));
    }
    let version = root["version"].as_str().filter(|v| safe_name(v)).ok_or_else(|| invalid("invalid version"))?;
    let release = root["release"]
        .as_str()
        .filter(|r| r.starts_with("https://github.com/") && r.ends_with('/'))
        .ok_or_else(|| invalid("release must be an https://github.com/ URL ending in /"))?;
    let max_bytes = root["max_bytes"].as_u64().filter(|n| *n > 0).ok_or_else(|| invalid("invalid max_bytes"))?;
    let mut platforms = BTreeMap::new();
    for (key, value) in root["platforms"].as_object().ok_or_else(|| invalid("missing platforms"))? {
        let asset = value["asset"].as_str().filter(|a| safe_name(a)).ok_or_else(|| invalid("invalid asset name"))?;
        let sha256 = value["sha256"]
            .as_str()
            .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
            .ok_or_else(|| invalid("sha256 must be 64 lowercase hex digits"))?;
        let size = value["size"].as_u64().filter(|n| *n > 0 && *n <= max_bytes).ok_or_else(|| invalid("invalid size"))?;
        platforms.insert(key.clone(), Entry { asset: asset.into(), sha256: sha256.into(), size });
    }
    if platforms.is_empty() {
        return Err(invalid("no platforms"));
    }
    Ok(Lock { version: version.into(), release: release.into(), max_bytes, platforms })
}

pub fn embedded_lock() -> Lock {
    parse_lock(LOCK).expect("tools.lock.json is valid")
}

/// Platform key used in `tools.lock.json`; `None` for hosts Biome does not ship.
pub fn platform_key(os: &str, arch: &str, musl: bool) -> Option<String> {
    let arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    match os {
        "windows" => Some(format!("win32-{arch}")),
        "macos" => Some(format!("darwin-{arch}")),
        "linux" => Some(format!("linux-{arch}{}", if musl { "-musl" } else { "" })),
        _ => None,
    }
}

pub fn host_platform() -> Option<String> {
    platform_key(std::env::consts::OS, std::env::consts::ARCH, cfg!(target_env = "musl"))
}

pub fn sha256_file(path: &Path, max: u64) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut file = File::open(path)?.take(max + 1);
    let count = io::copy(&mut file, &mut hasher)?;
    if count > max {
        return Err(invalid("binary exceeds the size limit"));
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Refuses anything whose digest differs from the pinned one.
pub fn verify_file(path: &Path, entry: &Entry, max: u64) -> io::Result<()> {
    let digest = sha256_file(path, max)?;
    if digest != entry.sha256 {
        return Err(invalid(format!(
            "SHA-256 mismatch for {}: expected {}, got {digest}",
            entry.asset, entry.sha256
        )));
    }
    Ok(())
}

pub fn cache_root(var: impl Fn(&str) -> Option<OsString>, os: &str) -> io::Result<PathBuf> {
    let absolute = |value: OsString| Some(PathBuf::from(value)).filter(|p| p.is_absolute());
    if let Some(path) = var("ADL_TOOL_CACHE").and_then(absolute) {
        return Ok(path);
    }
    let base = match os {
        "windows" => var("LOCALAPPDATA").and_then(absolute),
        "macos" => var("HOME").and_then(absolute).map(|h| h.join("Library").join("Caches")),
        _ => var("XDG_CACHE_HOME")
            .and_then(absolute)
            .or_else(|| var("HOME").and_then(absolute).map(|h| h.join(".cache"))),
    };
    base.map(|b| b.join("AgentDeskLink").join("tools"))
        .ok_or_else(|| io::Error::other("cannot locate a cache directory; set ADL_TOOL_CACHE to an absolute path"))
}

pub fn cached_path(root: &Path, lock: &Lock, entry: &Entry) -> PathBuf {
    root.join(format!("biome-{}", lock.version)).join(&entry.asset)
}

pub type Download<'a> = &'a mut dyn FnMut(&str, &Path) -> io::Result<()>;

/// Returns a verified binary, downloading it first when the cache has none (or a corrupt one).
/// A download whose digest differs is deleted and never becomes the cached binary.
pub fn ensure_binary(lock: &Lock, key: &str, root: &Path, download: Download) -> io::Result<PathBuf> {
    let entry = lock.platforms.get(key).ok_or_else(|| io::Error::other(format!("Biome is not pinned for {key}")))?;
    let target = cached_path(root, lock, entry);
    if target.is_file() {
        if verify_file(&target, entry, lock.max_bytes).is_ok() {
            return Ok(target);
        }
        fs::remove_file(&target)?;
    }
    let directory = target.parent().expect("cached path has a parent");
    fs::create_dir_all(directory)?;
    let partial = directory.join(format!("{}.partial-{}", entry.asset, std::process::id()));
    let url = format!("{}{}", lock.release, entry.asset);
    let result = download(&url, &partial).and_then(|()| verify_file(&partial, entry, lock.max_bytes));
    if let Err(error) = result {
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755))?;
    }
    if let Err(error) = fs::rename(&partial, &target) {
        let _ = fs::remove_file(&partial);
        // A concurrent run may have installed the same verified file.
        if !(target.is_file() && verify_file(&target, entry, lock.max_bytes).is_ok()) {
            return Err(error);
        }
    }
    Ok(target)
}

pub fn curl_download(url: &str, destination: &Path, max_bytes: u64) -> io::Result<()> {
    let status = Command::new("curl")
        .args(["--disable", "--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--proto-redir", "=https"])
        .args(["--connect-timeout", "15", "--max-time", "300", "--max-filesize"])
        .arg(max_bytes.to_string())
        .arg("--output")
        .arg(destination)
        .arg(url)
        .stdin(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("failed downloading {url}")))
    }
}

/// Two page-injected scripts are function bodies, not programs: each file is one anonymous
/// `function (...) { ... }` that the driver hands to Chromium as the declaration of
/// `Runtime.callFunctionOn`. A parser of whole programs rejects that, so Biome cannot format
/// them and they are left out, by name (the last two entries of `files.includes`). They keep
/// the same style by hand.
const FRAGMENTS: [&str; 2] =
    ["!native/chromium-driver/src/scroll.js", "!native/chromium-driver/src/scroll_region.js"];

/// The Biome configuration: width 120, single quotes, arrow parentheses only when needed, LF
/// (the style the project has always used). Only script sources are formatted; Markdown, JSON,
/// YAML, HTML and CSS keep their hand layout.
pub fn config() -> Value {
    json!({
        "$schema": "https://biomejs.dev/schemas/2.6.8/schema.json",
        "root": true,
        "vcs": {"enabled": false},
        "files": {
            "ignoreUnknown": true,
            "includes": [
                "**/*.ts", "**/*.cts", "**/*.mts", "**/*.js", "**/*.cjs", "**/*.mjs",
                "!**/node_modules", "!**/dist", "!**/artifacts", "!**/runtime", "!**/runtime.*",
                "!**/.runtime-*", "!**/coverage", "!**/.claude", "!native/**/build", "!native/**/build-*",
                "!media/**", "media/settings.js",
                FRAGMENTS[0], FRAGMENTS[1]
            ]
        },
        "formatter": {
            "enabled": true, "indentStyle": "space", "indentWidth": 2, "lineEnding": "lf",
            "lineWidth": 120, "formatWithErrors": false
        },
        "linter": {"enabled": false},
        "assist": {"enabled": false},
        "javascript": {"formatter": {
            "quoteStyle": "single", "jsxQuoteStyle": "double", "semicolons": "always",
            "trailingCommas": "all", "arrowParentheses": "asNeeded", "bracketSpacing": true,
            "bracketSameLine": false, "quoteProperties": "asNeeded"
        }},
        "json": {"formatter": {"enabled": false}},
        "css": {"formatter": {"enabled": false}},
        "html": {"formatter": {"enabled": false}}
    })
}

/// `biome.json` as it is checked in. The file is plain JSON (Biome 2.6 refuses comments in
/// it), so the reason for the two excluded files is written here, at [`FRAGMENTS`], and
/// `check-config` keeps the file equal to this text.
pub fn config_text() -> String {
    let mut text = serde_json::to_string_pretty(&config()).expect("config serializes");
    text.push('\n');
    text
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Format,
    Check,
}

pub fn biome_args(mode: Mode, extra: &[OsString]) -> Vec<OsString> {
    let fixed: &[&str] = match mode {
        Mode::Format => &["format", "--write"],
        Mode::Check => &["check", "--formatter-enabled=true", "--linter-enabled=false", "--assist-enabled=false"],
    };
    fixed.iter().map(OsString::from).chain(extra.iter().cloned()).collect()
}

const KEPT_ENV: &[&str] = &["SystemRoot", "SYSTEMDRIVE", "WINDIR", "TEMP", "TMP", "TMPDIR", "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA"];

pub fn run_biome(binary: &Path, root: &Path, args: &[OsString]) -> io::Result<ExitStatus> {
    let mut command = Command::new(binary);
    command.env_clear().env("PATH", "").current_dir(root).args(args);
    for name in KEPT_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.status()
}

/// Nearest ancestor of `start` that holds a `biome.json`.
pub fn find_root(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|dir| dir.join("biome.json").is_file()).map(Path::to_path_buf)
}
