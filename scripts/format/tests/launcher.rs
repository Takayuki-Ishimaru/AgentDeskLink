use adl_format::*;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn lock_for(bytes: &[u8]) -> Lock {
    let mut lock = embedded_lock();
    let entry = Entry { asset: "biome-test".into(), sha256: hex(bytes), size: bytes.len() as u64 };
    lock.platforms.insert("test-x64".into(), entry);
    lock
}

#[test]
fn embedded_lock_is_complete_and_pinned() {
    let lock = embedded_lock();
    assert_eq!(lock.version, "2.6.8");
    for key in [
        "darwin-arm64", "darwin-x64", "linux-arm64", "linux-arm64-musl", "linux-x64", "linux-x64-musl",
        "win32-arm64", "win32-x64",
    ] {
        let entry = lock.platforms.get(key).unwrap_or_else(|| panic!("missing {key}"));
        assert_eq!(entry.sha256.len(), 64);
        assert!(lock.release.contains("biome%402.6.8"));
    }
}

#[test]
fn lock_parser_rejects_unsafe_entries() {
    let good = LOCK.to_owned();
    assert!(parse_lock(&good).is_ok());
    for (from, to) in [
        ("https://github.com/", "http://github.com/"),
        ("\"biome-win32-x64.exe\"", "\"../evil\""),
        ("4328e7468693a259474b8d6810899fafa4af3ef7ceec446d1b98553c8f7b3ace", "NOTHEX"),
        ("\"schema\": 1", "\"schema\": 2"),
    ] {
        assert!(parse_lock(&good.replacen(from, to, 1)).is_err(), "{from}");
    }
}

#[test]
fn platform_selection() {
    assert_eq!(platform_key("windows", "x86_64", false).as_deref(), Some("win32-x64"));
    assert_eq!(platform_key("windows", "aarch64", false).as_deref(), Some("win32-arm64"));
    assert_eq!(platform_key("macos", "aarch64", false).as_deref(), Some("darwin-arm64"));
    assert_eq!(platform_key("macos", "x86_64", false).as_deref(), Some("darwin-x64"));
    assert_eq!(platform_key("linux", "x86_64", false).as_deref(), Some("linux-x64"));
    assert_eq!(platform_key("linux", "x86_64", true).as_deref(), Some("linux-x64-musl"));
    assert_eq!(platform_key("linux", "aarch64", true).as_deref(), Some("linux-arm64-musl"));
    assert_eq!(platform_key("freebsd", "x86_64", false), None);
    assert_eq!(platform_key("linux", "riscv64", false), None);
    // Every selectable key is pinned.
    let lock = embedded_lock();
    for (os, arch, musl) in [("windows", "x86_64", false), ("windows", "aarch64", false), ("macos", "x86_64", false),
        ("macos", "aarch64", false), ("linux", "x86_64", false), ("linux", "aarch64", false),
        ("linux", "x86_64", true), ("linux", "aarch64", true)]
    {
        assert!(lock.platforms.contains_key(&platform_key(os, arch, musl).unwrap()));
    }
}

#[test]
fn digest_mismatch_is_refused_and_nothing_is_cached() {
    let root = tempfile::tempdir().unwrap();
    let lock = lock_for(b"expected binary");
    let mut downloads = 0;
    let error = ensure_binary(&lock, "test-x64", root.path(), &mut |url, dest| {
        downloads += 1;
        assert!(url.ends_with("/biome-test"));
        fs::write(dest, b"tampered binary")
    })
    .unwrap_err();
    assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
    assert_eq!(downloads, 1);
    let leftovers: Vec<_> = walk(root.path()).into_iter().filter(|p| p.is_file()).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn verified_download_is_cached_and_reused() {
    let root = tempfile::tempdir().unwrap();
    let lock = lock_for(b"expected binary");
    let path = ensure_binary(&lock, "test-x64", root.path(), &mut |_, dest| fs::write(dest, b"expected binary")).unwrap();
    assert!(path.starts_with(root.path()));
    assert_eq!(fs::read(&path).unwrap(), b"expected binary");
    let again = ensure_binary(&lock, "test-x64", root.path(), &mut |_, _| panic!("must not download again")).unwrap();
    assert_eq!(again, path);
}

#[test]
fn corrupt_cached_binary_is_replaced_not_run() {
    let root = tempfile::tempdir().unwrap();
    let lock = lock_for(b"expected binary");
    let path = ensure_binary(&lock, "test-x64", root.path(), &mut |_, dest| fs::write(dest, b"expected binary")).unwrap();
    fs::write(&path, b"swapped in the cache").unwrap();
    let fresh = ensure_binary(&lock, "test-x64", root.path(), &mut |_, dest| fs::write(dest, b"expected binary")).unwrap();
    assert_eq!(fs::read(fresh).unwrap(), b"expected binary");
    // A failing download over a corrupt cache entry leaves no usable binary behind.
    fs::write(&path, b"swapped again").unwrap();
    let error = ensure_binary(&lock, "test-x64", root.path(), &mut |_, _| Err(io::Error::other("offline"))).unwrap_err();
    assert!(error.to_string().contains("offline"));
    assert!(!path.exists());
}

#[test]
fn oversized_download_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let mut lock = lock_for(b"x");
    lock.max_bytes = 4;
    let error = ensure_binary(&lock, "test-x64", root.path(), &mut |_, dest| fs::write(dest, b"way too large")).unwrap_err();
    assert!(error.to_string().contains("size limit"));
}

#[test]
fn unknown_platform_is_refused() {
    let root = tempfile::tempdir().unwrap();
    assert!(ensure_binary(&embedded_lock(), "plan9-x64", root.path(), &mut |_, _| panic!()).is_err());
}

#[test]
fn cache_root_prefers_override_and_never_uses_relative_paths() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
    };
    let abs = if cfg!(windows) { "C:\\cache" } else { "/cache" };
    assert_eq!(cache_root(|n| (n == "ADL_TOOL_CACHE").then(|| OsString::from(abs)), "linux").unwrap(), PathBuf::from(abs));
    assert!(cache_root(env(&[("ADL_TOOL_CACHE", "relative"), ("HOME", "relative")]), "linux").is_err());
    let linux = cache_root(|n| (n == "HOME").then(|| OsString::from(abs)), "linux").unwrap();
    assert!(linux.ends_with(Path::new(".cache").join("AgentDeskLink").join("tools")));
    let mac = cache_root(|n| (n == "HOME").then(|| OsString::from(abs)), "macos").unwrap();
    assert!(mac.ends_with(Path::new("Library").join("Caches").join("AgentDeskLink").join("tools")));
    let win = cache_root(|n| (n == "LOCALAPPDATA").then(|| OsString::from(abs)), "windows").unwrap();
    assert!(win.ends_with(Path::new("AgentDeskLink").join("tools")));
}

#[test]
fn generated_config_keeps_the_project_style_and_matches_the_checked_in_file() {
    let config = config();
    assert_eq!(config["formatter"]["lineWidth"], 120);
    assert_eq!(config["formatter"]["lineEnding"], "lf");
    assert_eq!(config["formatter"]["indentStyle"], "space");
    assert_eq!(config["javascript"]["formatter"]["quoteStyle"], "single");
    assert_eq!(config["javascript"]["formatter"]["arrowParentheses"], "asNeeded");
    assert_eq!(config["linter"]["enabled"], false);
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_eq!(fs::read_to_string(repo.join("biome.json")).unwrap(), config_text(), "run: adl-format print-config > biome.json");
    // The two function-body fragments are the only sources left out by name, and both exist.
    let includes: Vec<&str> =
        config["files"]["includes"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    let by_name: Vec<&str> = includes.iter().copied().filter(|entry| entry.starts_with("!native/") && entry.ends_with(".js")).collect();
    assert_eq!(by_name, ["!native/chromium-driver/src/scroll.js", "!native/chromium-driver/src/scroll_region.js"]);
    for entry in by_name {
        let source = fs::read_to_string(repo.join(&entry[1..])).unwrap();
        assert!(source.starts_with("function ("), "{entry} is no longer a function-body fragment: format it with Biome");
    }
}

#[test]
fn biome_arguments() {
    let extra = [OsString::from("src")];
    assert_eq!(biome_args(Mode::Format, &extra), ["format", "--write", "src"].map(OsString::from));
    let check = biome_args(Mode::Check, &[]);
    assert_eq!(check[0], "check");
    assert!(check.contains(&OsString::from("--formatter-enabled=true")));
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        out.push(path.clone());
        if path.is_dir() {
            out.extend(walk(&path));
        }
    }
    out
}
