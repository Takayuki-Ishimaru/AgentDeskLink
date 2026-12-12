use crate::invalid;
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha512};
use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REGISTRY: &str = "https://registry.npmjs.org/";
// Every archive this tool downloads is pinned here: the declaration packages,
// the Rust checker and the reference compiler. The project's npm lockfile is
// not read, so the project needs none.
const LOCK: &str = include_str!("../registry.lock.json");
const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;
const MAX_UNPACKED: u64 = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 16_384;

// The checker reads declarations and resolution metadata from these packages.
// Installing this set skips npm scripts, compatibility runtimes and native add-ons.
const DECLARATIONS: &[&str] = &["@types/node", "@types/vscode", "undici-types"];

struct Release {
    url: String,
    integrity: String,
}

pub(crate) fn read_lock() -> io::Result<Value> {
    parse_lock(LOCK)
}

fn parse_lock(text: &str) -> io::Result<Value> {
    let lock: Value = serde_json::from_str(text)?;
    if lock["lockVersion"] != 1 || lock["registry"] != REGISTRY || !lock["packages"].is_object() {
        return Err(invalid(
            "expected a version 1 registry.lock.json with package records",
        ));
    }
    Ok(lock)
}

fn locked_release(lock: &Value, name: &str) -> io::Result<(Release, String)> {
    let record = lock["packages"]
        .get(name)
        .ok_or_else(|| invalid(format!("missing registry.lock.json record for {name}")))?;
    let field = |key: &str| {
        record[key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("missing locked {key} for {name}")))
    };
    let version = field("version")?;
    if !version
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte))
    {
        return Err(invalid(format!("invalid locked version for {name}")));
    }
    let archive = name.rsplit('/').next().unwrap();
    let url = field("resolved")?;
    if url != format!("{REGISTRY}{name}/-/{archive}-{version}.tgz") {
        return Err(invalid(format!("unexpected registry URL for {name}")));
    }
    Ok((
        Release {
            url,
            integrity: field("integrity")?,
        },
        version,
    ))
}

fn checksum(path: &Path, integrity: &str) -> io::Result<()> {
    let expected = integrity
        .strip_prefix("sha512-")
        .and_then(|base64| STANDARD.decode(base64).ok())
        .filter(|bytes| bytes.len() == 64)
        .ok_or_else(|| invalid("invalid SHA-512 archive integrity"))?;
    let mut file = File::open(path)?;
    let mut hasher = Sha512::new();
    let count = io::copy(&mut (&mut file).take(MAX_DOWNLOAD + 1), &mut hasher)?;
    if count > MAX_DOWNLOAD || *hasher.finalize().as_slice() != expected {
        return Err(invalid("typecheck archive integrity mismatch"));
    }
    Ok(())
}

fn download(release: &Release, scratch: &Path) -> io::Result<tempfile::NamedTempFile> {
    let archive = tempfile::NamedTempFile::new_in(scratch)?;
    let status = Command::new("curl")
        // Omit caller curl configuration. Only fetch the exact HTTPS URL already selected.
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "90",
            "--max-filesize",
            "67108864",
            "--output",
        ])
        .arg(archive.path())
        .arg(&release.url)
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "failed downloading {}",
            release.url
        )));
    }
    checksum(archive.path(), &release.integrity)?;
    Ok(archive)
}

fn windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
}

fn archive_path(name: &[u8], expected_root: &str) -> io::Result<PathBuf> {
    let text =
        std::str::from_utf8(name).map_err(|_| invalid("invalid tar member name encoding"))?;
    let text = text.strip_suffix('/').unwrap_or(text);
    let mut names = text.split('/');
    if names.next() != Some(expected_root) {
        return Err(invalid("unexpected npm archive root"));
    }
    let mut relative = PathBuf::new();
    for name in names {
        if name.is_empty()
            || matches!(name, "." | "..")
            || name.ends_with(['.', ' '])
            || windows_device(name)
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-@+".contains(&b))
        {
            return Err(invalid("unsafe npm archive entry"));
        }
        relative.push(name);
    }
    Ok(relative)
}

fn extract(
    archive: &Path,
    root: &str,
    destination: &Path,
    keep: impl Fn(&Path) -> bool,
) -> io::Result<()> {
    let decoder = GzDecoder::new(File::open(archive)?).take(MAX_UNPACKED + 1);
    let mut tar = tar::Archive::new(decoder);
    for (index, entry) in tar.entries()?.enumerate() {
        if index == MAX_ENTRIES {
            return Err(invalid("too many npm archive entries"));
        }
        let mut entry = entry?;
        let relative = archive_path(&entry.path_bytes(), root)?;
        if relative.as_os_str().is_empty() || !keep(&relative) {
            continue;
        }
        if !entry.header().entry_type().is_file() || entry.header().size()? > MAX_UNPACKED {
            return Err(invalid("invalid typecheck archive file"));
        }
        let path = destination.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        let mut output = File::create_new(path)?;
        let written = io::copy(&mut entry, &mut output)?;
        if written != entry.header().size()? {
            return Err(invalid("truncated npm archive file"));
        }
    }
    // `tar` stops at the end marker. Drain the decoder to validate the gzip stream
    // and reject trailing data that exceeds the decoded byte limit.
    let mut decoder = tar.into_inner();
    io::copy(&mut decoder, &mut io::sink())?;
    if decoder.limit() == 0 {
        return Err(invalid("typecheck archive exceeds the decoded byte limit"));
    }
    Ok(())
}

fn declaration(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|part| part.to_str()) else {
        return false;
    };
    name == "package.json"
        || name.ends_with(".d.ts")
        || name.ends_with(".d.mts")
        || name.ends_with(".d.cts")
}

pub(crate) fn prepare_declarations(lock: &Value, scratch: &Path, project: &Path) -> io::Result<()> {
    for &name in DECLARATIONS {
        let (release, _) = locked_release(lock, name)?;
        let archive = download(&release, scratch)?;
        let root = name.strip_prefix("@types/").unwrap_or("package");
        let destination = project.join("node_modules").join(name);
        extract(archive.path(), root, &destination, declaration)
            .map_err(|error| io::Error::new(error.kind(), format!("extracting {name}: {error}")))?;
        if !destination.join("package.json").is_file() {
            return Err(invalid(format!("missing package.json in {name}")));
        }
    }
    Ok(())
}

fn platform() -> io::Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => Ok("win32-x64"),
        ("windows", "aarch64") => Ok("win32-arm64"),
        ("linux", "x86_64") => Ok("linux-x64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("macos", "x86_64") => Ok("darwin-x64"),
        ("macos", "aarch64") => Ok("darwin-arm64"),
        _ => Err(invalid("no type checker packaged for this host")),
    }
}

/// The `@tsrs` package for a host, or `None` where no checker is published.
fn rust_package(platform: &str, musl: bool) -> Option<String> {
    let name = match platform {
        "linux-x64" | "linux-arm64" if musl => return None,
        "linux-x64" | "linux-arm64" => format!("{platform}-gnu"),
        "win32-x64" | "win32-arm64" | "darwin-x64" | "darwin-arm64" => platform.to_owned(),
        _ => return None,
    };
    Some(format!("@tsrs/{name}"))
}

fn compiler(
    scratch: &Path,
    kind: &str,
    executable: &Path,
    release: &Release,
) -> io::Result<PathBuf> {
    let archive = download(release, scratch)?;
    let directory = scratch.join(kind);
    let parent = executable.parent().unwrap();
    extract(archive.path(), "package", &directory, |entry| {
        entry == executable
            || (entry.parent() == Some(parent)
                && entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("lib.") && name.ends_with(".d.ts")))
    })?;
    let binary = directory.join(executable);
    if !binary.is_file() || !directory.join(parent).join("lib.es2023.d.ts").is_file() {
        return Err(invalid("incomplete native TypeScript compiler archive"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
    }
    Ok(binary)
}

pub(crate) fn prepare_rust_checker(lock: &Value, scratch: &Path) -> io::Result<(PathBuf, String)> {
    let package = rust_package(platform()?, cfg!(target_env = "musl"))
        .ok_or_else(|| invalid("no pinned Rust type checker for this host"))?;
    let (release, version) = locked_release(lock, &package)?;
    let program = if cfg!(windows) { "tsrs.exe" } else { "tsrs" };
    let binary = compiler(scratch, "tsrs", Path::new(program), &release)?;
    Ok((binary, format!("Rust tsrs {version}")))
}

pub(crate) fn prepare_reference(lock: &Value, scratch: &Path) -> io::Result<(PathBuf, String)> {
    let native = format!("@typescript/typescript-{}", platform()?);
    let (_, expected) = locked_release(lock, "typescript")?;
    let (release, version) = locked_release(lock, &native)?;
    if expected != version {
        return Err(invalid(
            "TypeScript compiler version does not match the registry lock",
        ));
    }
    let program = if cfg!(windows) {
        "lib/tsc.exe"
    } else {
        "lib/tsc"
    };
    let binary = compiler(scratch, "tsc", Path::new(program), &release)?;
    Ok((binary, format!("reference native tsc {version}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_entries_must_stay_under_the_expected_package_root() {
        assert_eq!(
            archive_path(b"package/v4/index.d.cts", "package").unwrap(),
            Path::new("v4/index.d.cts")
        );
        for entry in [
            b"node/../index.d.ts".as_slice(),
            b"node/v4//index.d.ts",
            b"node/v4\\index.d.ts",
            b"node/C:/index.d.ts",
            b"/node/index.d.ts",
            b"package/index.d.ts",
            b"node/Con.d.ts",
            b"node/lpt1/index.d.ts",
        ] {
            assert!(archive_path(entry, "node").is_err(), "{entry:?}");
        }
    }

    #[test]
    fn only_the_exact_locked_public_archive_is_admitted() {
        let mut lock = serde_json::json!({
            "packages":{"@types/node":{
                "version":"1.0.0",
                "resolved":"https://registry.npmjs.org/@types/node/-/node-1.0.0.tgz",
                "integrity":"sha512-test"
            }}
        });
        assert!(locked_release(&lock, "@types/node").is_ok());
        for wrong in [
            "http://registry.npmjs.org/@types/node/-/node-1.0.0.tgz",
            "https://registry.npmjs.org.test/@types/node/-/node-1.0.0.tgz",
            "https://registry.npmjs.org/@types/node/-/node-2.0.0.tgz",
        ] {
            lock["packages"]["@types/node"]["resolved"] = Value::from(wrong);
            assert!(locked_release(&lock, "@types/node").is_err(), "{wrong}");
        }
        let record = &mut lock["packages"]["@types/node"];
        record["version"] = Value::from("1.0.0/../archive");
        record["resolved"] =
            Value::from("https://registry.npmjs.org/@types/node/-/node-1.0.0/../archive.tgz");
        assert!(locked_release(&lock, "@types/node").is_err());
    }

    #[test]
    fn the_dedicated_lock_pins_every_archive_for_every_host() {
        let lock = read_lock().unwrap();
        let mut names: Vec<String> = DECLARATIONS.iter().map(|&name| name.to_owned()).collect();
        names.push("typescript".to_owned());
        for host in [
            "win32-x64",
            "win32-arm64",
            "linux-x64",
            "linux-arm64",
            "darwin-x64",
            "darwin-arm64",
        ] {
            names.push(format!("@typescript/typescript-{host}"));
            names.push(rust_package(host, false).unwrap());
        }
        let mut tsrs = std::collections::BTreeSet::new();
        for name in &names {
            let (release, version) = locked_release(&lock, name).unwrap();
            let sum = release.integrity.strip_prefix("sha512-").unwrap();
            assert_eq!(STANDARD.decode(sum).unwrap().len(), 64, "{name}");
            if name.starts_with("@typescript/") {
                assert_eq!(version, locked_release(&lock, "typescript").unwrap().1);
            }
            if name.starts_with("@tsrs/") {
                tsrs.insert(version);
            }
        }
        assert_eq!(tsrs.len(), 1, "one checker version for all hosts");
        // Nothing is pinned that the tool would not fetch.
        assert_eq!(lock["packages"].as_object().unwrap().len(), names.len());
        assert!(rust_package("linux-x64", true).is_none());
        assert!(rust_package("freebsd-x64", false).is_none());
    }

    #[test]
    fn the_lock_format_and_registry_are_fixed() {
        for wrong in [
            r#"{"lockVersion":2,"registry":"https://registry.npmjs.org/","packages":{}}"#,
            r#"{"lockVersion":1,"registry":"https://example.test/","packages":{}}"#,
            r#"{"lockVersion":1,"registry":"https://registry.npmjs.org/","packages":[]}"#,
            r#"{"lockfileVersion":3,"packages":{}}"#,
        ] {
            assert!(parse_lock(wrong).is_err(), "{wrong}");
        }
        // The npm lockfile of the project is no longer an input of this tool.
        for source in [include_str!("main.rs"), include_str!("assets.rs")] {
            assert!(!source.contains(concat!("package-", "lock")));
        }
    }

    #[test]
    fn tampering_or_a_malformed_sri_prevents_use() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"archive").unwrap();
        let integrity = format!("sha512-{}", STANDARD.encode(Sha512::digest(b"archive")));
        checksum(file.path(), &integrity).unwrap();
        fs::write(file.path(), b"changed").unwrap();
        assert!(checksum(file.path(), &integrity).is_err());
        assert!(checksum(file.path(), "sha256-bogus").is_err());
    }
}
