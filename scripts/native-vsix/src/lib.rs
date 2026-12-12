mod extension_build;
mod metadata;
mod runtime_assembly;
mod runtime_build;
mod runtime_refresh;
mod universal;

pub use extension_build::{
    build_extension, compile_shim, ShimAudit, SHIM_API, SHIM_COMMANDS, SHIM_MAX_LINES, SHIM_MODULES,
    SHIM_SOURCE,
};
pub use runtime_assembly::prepare_runtime;
pub use runtime_build::{build_native_component, build_runtime, prepare_built_runtime};
pub use runtime_refresh::prepare_project_runtime;
pub use universal::{assemble_universal, verify_component, ComponentVerification};

use extension_build::{read_host_index, HOST_INDEX, MAX_HOST_FILE};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use zip::{write::FileOptions, CompressionMethod, ZipWriter};

const REQUIRED: &[&str] = &[
    "package.json",
    "LICENSE",
    "README.md",
    "dist/extension/extension.cjs",
    "dist/extension/host-assets.json",
    "media/extension-icon.png",
    "media/settings.js",
    "runtime/manifest.json",
    "runtime/agentdesklink.NOTICES.txt",
];
const OPTIONAL: &[&str] = &[
    "config/demo.json",
    "config/deny-all.json",
    "config/desktop-interactive.example.json",
    "config/linux-atspi.example.json",
    "config/macos-calculator.controls.json",
    "config/macos-calculator.example.json",
    "config/macos.example.json",
    "config/python-docs.example.json",
    "config/visual.example.json",
    "config/windows-character-map.controls.json",
    "config/windows-character-map.example.json",
    "media/activitybar.svg",
    "media/brand-mark.png",
    "media/readme-dark.png",
    "media/readme-hero-v2.png",
    "media/readme-light.png",
    "media/settings.css",
    "media/toolbar-dark-16.svg",
    "media/toolbar-light-16.svg",
];
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 128;
const MAX_RUNTIME: u64 = 128 * 1024 * 1024;
const MAX_HELPER: u64 = 64 * 1024 * 1024;
const MAX_METADATA: u64 = 1024 * 1024;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Platform {
    Windows,
    Linux,
    Mac,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Cpu {
    X64,
    Arm64,
}

#[derive(Copy, Clone, Debug)]
pub struct Target {
    name: &'static str,
    platform: Platform,
    cpu: Cpu,
    executable: &'static str,
    helper: &'static str,
    notices: Option<(&'static str, &'static str)>,
}

impl Target {
    pub fn host() -> Option<Self> {
        let platform = match std::env::consts::OS {
            "windows" => "win32",
            "macos" => "darwin",
            "linux" => "linux",
            _ => return None,
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            _ => return None,
        };
        Self::parse(&format!("{platform}-{arch}"))
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn parse(name: &str) -> Option<Self> {
        let (name, platform, cpu) = match name {
            "win32-x64" => ("win32-x64", Platform::Windows, Cpu::X64),
            "win32-arm64" => ("win32-arm64", Platform::Windows, Cpu::Arm64),
            "linux-x64" => ("linux-x64", Platform::Linux, Cpu::X64),
            "linux-arm64" => ("linux-arm64", Platform::Linux, Cpu::Arm64),
            "darwin-x64" => ("darwin-x64", Platform::Mac, Cpu::X64),
            "darwin-arm64" => ("darwin-arm64", Platform::Mac, Cpu::Arm64),
            _ => return None,
        };
        let (executable, helper, notices) = match platform {
            Platform::Windows => (
                "agentdesklink.exe",
                "helper/adl-windows-uia-helper.exe",
                None,
            ),
            Platform::Linux => (
                "agentdesklink",
                "helper/adl-linux-atspi-helper",
                Some((
                    "helper/THIRD_PARTY_NOTICES.txt",
                    "native/linux-atspi-rs/THIRD_PARTY_NOTICES.txt",
                )),
            ),
            Platform::Mac => ("agentdesklink", "helper/adl-macos-ax-helper", None),
        };
        Some(Self {
            name,
            platform,
            cpu,
            executable,
            helper,
            notices,
        })
    }

    fn unix_executables(self) -> bool {
        self.platform != Platform::Windows
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeManifest {
    schema_version: u8,
    target: String,
    executable: String,
    sha256: String,
    helper: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Helper {
    executable: String,
    sha256: String,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn digest_is_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn linked(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Reject Windows junctions and other reparse points as well as symlinks.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

fn open_regular(root: &Path, relative: &str, max: u64) -> io::Result<(File, u64)> {
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path)?;
    let expected = relative
        .split('/')
        .fold(root.to_path_buf(), |path, name| path.join(name));
    if linked(&metadata) || !metadata.is_file() || fs::canonicalize(&path)? != expected {
        return Err(invalid(format!("not a regular staging file: {relative}")));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Nonblocking prevents a last-component replacement with a FIFO from hanging the tool.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    let open_metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (metadata.dev(), metadata.ino()) != (open_metadata.dev(), open_metadata.ino()) {
            return Err(invalid(format!("staging file changed: {relative}")));
        }
    }
    let size = open_metadata.len();
    if linked(&open_metadata)
        || !open_metadata.is_file()
        || size == 0
        || size > max
        || size != metadata.len()
    {
        return Err(invalid(format!("bad file size or type: {relative}")));
    }
    Ok((file, size))
}

fn read_metadata(root: &Path, relative: &str) -> io::Result<Vec<u8>> {
    let (file, size) = open_regular(root, relative, MAX_METADATA)?;
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(invalid(format!("staging metadata changed: {relative}")));
    }
    Ok(bytes)
}

fn collect(
    root: &Path,
    current: &str,
    allowed: &BTreeSet<String>,
    files: &mut BTreeMap<String, u64>,
    count: &mut usize,
) -> io::Result<()> {
    for entry in fs::read_dir(root.join(current))? {
        let entry = entry?;
        *count += 1;
        if *count > MAX_ENTRIES {
            return Err(invalid("too many staging entries"));
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("non-UTF-8 staging path"))?;
        let relative = if current.is_empty() {
            name
        } else {
            format!("{current}/{name}")
        };
        let meta = fs::symlink_metadata(entry.path())?;
        if linked(&meta) {
            return Err(invalid(format!(
                "links are not permitted in staging: {relative}"
            )));
        }
        if meta.is_dir()
            && allowed.iter().any(|path| {
                path.strip_prefix(&relative)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        {
            collect(root, &relative, allowed, files, count)?;
        } else if meta.is_file() && allowed.contains(&relative) {
            if meta.len() == 0 || meta.len() > MAX_RUNTIME {
                return Err(invalid(format!("bad staging file size: {relative}")));
            }
            files.insert(relative, meta.len());
        } else {
            return Err(invalid(format!("unexpected staging path: {relative}")));
        }
    }
    Ok(())
}

fn entry_name(relative: &str) -> String {
    match relative {
        "README.md" => "extension/readme.md".to_owned(),
        "LICENSE" => "extension/LICENSE.txt".to_owned(),
        _ => format!("extension/{relative}"),
    }
}

fn options(executable: bool) -> FileOptions {
    FileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(if executable { 0o755 } else { 0o644 })
}

fn copy_entry(
    root: &Path,
    relative: &str,
    size: u64,
    digest: Option<&str>,
    zip: &mut impl Write,
    buffer: &mut [u8],
) -> io::Result<()> {
    let (file, now) = open_regular(root, relative, size)?;
    if now != size {
        return Err(invalid(format!("staging file changed: {relative}")));
    }
    let hash = copy_exact(file, size, relative, digest.is_some(), zip, buffer)?;
    if hash.as_deref() != digest {
        return Err(invalid(format!("staging checksum mismatch: {relative}")));
    }
    Ok(())
}

fn copy_exact(
    file: impl Read,
    size: u64,
    relative: &str,
    checksum: bool,
    output: &mut impl Write,
    buffer: &mut [u8],
) -> io::Result<Option<String>> {
    let mut reader = file.take(size + 1);
    let mut hash = checksum.then(Sha256::new);
    let mut total = 0;
    loop {
        let count = reader.read(buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > size {
            return Err(invalid(format!("staging file changed: {relative}")));
        }
        if let Some(hash) = &mut hash {
            hash.update(&buffer[..count]);
        }
        output.write_all(&buffer[..count])?;
    }
    if total != size {
        return Err(invalid(format!("staging file changed: {relative}")));
    }
    Ok(hash.map(|hash| format!("{:x}", hash.finalize())))
}

fn output_path(output: &Path) -> io::Result<PathBuf> {
    if output.extension().is_none_or(|ext| ext != "vsix") {
        return Err(invalid("output must be a new .vsix file"));
    }
    unused_output(output)
}

fn unused_output(output: &Path) -> io::Result<PathBuf> {
    let name = output
        .file_name()
        .ok_or_else(|| invalid("output must name a new path"))?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let path = fs::canonicalize(parent)?.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "output already exists",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error),
    }
}

fn directory(path: &Path, label: &str) -> io::Result<PathBuf> {
    let meta = fs::symlink_metadata(path)?;
    if linked(&meta) || !meta.is_dir() {
        return Err(invalid(format!("{label} must be a real directory")));
    }
    fs::canonicalize(path)
}

struct Sources<'a> {
    root: &'a Path,
    runtime: Option<&'a Path>,
}

impl<'a> Sources<'a> {
    fn locate<'name>(&self, name: &'name str) -> (&'a Path, &'name str) {
        match (self.runtime, name.strip_prefix("runtime/")) {
            (Some(runtime), Some(relative)) => (runtime, relative),
            _ => (self.root, name),
        }
    }

    fn files(
        &self,
        allowed: &BTreeSet<String>,
        package: &[u8],
    ) -> io::Result<BTreeMap<String, u64>> {
        let mut files = BTreeMap::new();
        let mut count = 0;
        let Some(runtime) = self.runtime else {
            collect(self.root, "", allowed, &mut files, &mut count)?;
            return Ok(files);
        };
        let runtime_allowed = allowed
            .iter()
            .filter_map(|name| name.strip_prefix("runtime/").map(str::to_owned))
            .collect();
        let mut runtime_files = BTreeMap::new();
        collect(
            runtime,
            "",
            &runtime_allowed,
            &mut runtime_files,
            &mut count,
        )?;
        let runtime_file_count = runtime_files.len();
        files.extend(
            runtime_files
                .into_iter()
                .map(|(name, size)| (format!("runtime/{name}"), size)),
        );
        files.insert("package.json".to_owned(), package.len() as u64);
        files.insert("README.md".to_owned(), metadata::NATIVE_README.len() as u64);

        // Never enumerate or package unrelated project files (which may include build artifacts).
        // Check asset parents too, including a linked config folder without an allowlisted file.
        let directories = ["dist", "dist/extension", "media", "config"];
        for relative in directories {
            let parent = self.root.join(relative);
            match directory(&parent, relative) {
                Ok(resolved) if resolved == parent => {}
                Ok(_) => return Err(invalid(format!("linked project directory: {relative}"))),
                Err(error) if relative == "config" && error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        for relative in REQUIRED.iter().chain(OPTIONAL).copied() {
            if relative == "package.json"
                || relative == "README.md"
                || relative.starts_with("runtime/")
            {
                continue;
            }
            match open_regular(self.root, relative, MAX_RUNTIME) {
                Ok((_, size)) => {
                    files.insert(relative.to_owned(), size);
                }
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound && OPTIONAL.contains(&relative) => {}
                Err(error) => return Err(error),
            }
        }
        // The runtime counter includes files and directories. Add selected project entries.
        if count + (files.len() - runtime_file_count) + directories.len() > MAX_ENTRIES {
            return Err(invalid("too many staging entries"));
        }
        Ok(files)
    }
}

pub fn build(stage: &Path, target: Target, output: &Path) -> io::Result<()> {
    let output = output_path(output)?;
    let root = directory(stage, "staging root")?;
    build_component(
        Sources {
            root: &root,
            runtime: None,
        },
        target,
        output,
    )
}

pub fn build_from_project(
    project: &Path,
    runtime: &Path,
    target: Target,
    output: &Path,
) -> io::Result<()> {
    let output = output_path(output)?;
    let root = directory(project, "project root")?;
    let runtime = directory(runtime, "prepared runtime")?;
    build_component(
        Sources {
            root: &root,
            runtime: Some(&runtime),
        },
        target,
        output,
    )
}

pub fn project_version(project: &Path) -> io::Result<String> {
    let root = directory(project, "project root")?;
    let package = read_metadata(&root, "package.json")?;
    let product: Value = serde_json::from_slice(&package)
        .map_err(|error| invalid(format!("project package.json: {error}")))?;
    let version = metadata::package_version(&product)?;
    if version.contains('+') {
        return Err(invalid("build metadata is not allowed in release versions"));
    }
    Ok(version.to_owned())
}

fn check_native_runtime(
    runtime: RuntimeManifest,
    target: Target,
) -> io::Result<(String, Option<Helper>)> {
    let helper: Option<Helper> = serde_json::from_value(runtime.helper)
        .map_err(|e| invalid(format!("runtime helper: {e}")))?;
    if runtime.schema_version != 4
        || runtime.target != target.name
        || runtime.executable != target.executable
        || !digest_is_valid(&runtime.sha256)
        || helper
            .as_ref()
            .is_some_and(|row| row.executable != target.helper || !digest_is_valid(&row.sha256))
    {
        return Err(invalid(
            "native runtime schema, target, executable or checksum is invalid",
        ));
    }
    Ok((runtime.sha256, helper))
}

fn component_file_sets(target: Target, has_helper: bool) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut required: BTreeSet<String> = REQUIRED.iter().map(|&rel| rel.to_owned()).collect();
    required.insert(format!("runtime/{}", target.executable));
    if has_helper {
        required.insert(format!("runtime/{}", target.helper));
        if let Some((notices, _)) = target.notices {
            required.insert(format!("runtime/{notices}"));
        }
    }
    let mut allowed = required.clone();
    allowed.extend(OPTIONAL.iter().map(|&rel| rel.to_owned()));
    (required, allowed)
}

fn build_component(sources: Sources<'_>, target: Target, output: PathBuf) -> io::Result<()> {
    let root = sources.root;
    let (host_index, host) = read_host_index(root)?;
    let mut package = read_metadata(root, "package.json")?;
    if sources.runtime.is_some() {
        package = metadata::native_package(&package)?;
        if package.len() as u64 > MAX_METADATA {
            return Err(invalid("generated native package.json exceeds size budget"));
        }
    }
    let manifest = metadata::vsix_manifest(&package, target)?;
    let (runtime_dir, runtime_file) = sources.locate("runtime/manifest.json");
    let runtime_index = read_metadata(runtime_dir, runtime_file)?;
    let runtime: RuntimeManifest = serde_json::from_slice(&runtime_index)
        .map_err(|e| invalid(format!("runtime/manifest.json: {e}")))?;
    let (sha256, helper) = check_native_runtime(runtime, target)?;
    let (required, allowed) = component_file_sets(target, helper.is_some());
    let executable = format!("runtime/{}", target.executable);
    let helper_path = format!("runtime/{}", target.helper);
    let files = sources.files(&allowed, &package)?;
    if let Some(missing) = required.iter().find(|rel| !files.contains_key(*rel)) {
        return Err(invalid(format!("missing staging file: {missing}")));
    }
    if files.values().sum::<u64>() > MAX_BYTES
        || files
            .get(&helper_path)
            .is_some_and(|size| *size > MAX_HELPER)
    {
        return Err(invalid("staging size budget exceeded"));
    }
    if files["package.json"] != package.len() as u64
        || files["runtime/manifest.json"] != runtime_index.len() as u64
        || files[HOST_INDEX] != host_index.len() as u64
    {
        return Err(invalid("staging metadata changed during validation"));
    }

    let content_types = metadata::content_types(files.keys().map(|relative| entry_name(relative)));
    let mut temporary = tempfile::NamedTempFile::new_in(output.parent().unwrap())?;
    let mut zip = ZipWriter::new(BufWriter::new(temporary.as_file_mut()));
    for (name, content) in [
        ("[Content_Types].xml", content_types),
        ("extension.vsixmanifest", manifest),
    ] {
        zip.start_file(name, options(false))?;
        zip.write_all(content.as_bytes())?;
    }
    let mut buffer = vec![0; 64 * 1024];
    for (relative, bytes) in files {
        let program = relative == executable || relative == helper_path;
        let digest = if relative == executable {
            Some(sha256.as_str())
        } else if relative == helper_path {
            helper.as_ref().map(|row| row.sha256.as_str())
        } else {
            let asset = host.get(&relative);
            if asset.is_some() && bytes > MAX_HOST_FILE {
                return Err(invalid(format!(
                    "host asset size budget exceeded: {relative}"
                )));
            }
            asset.map(String::as_str)
        };
        zip.start_file(
            entry_name(&relative),
            options(target.unix_executables() && program),
        )?;
        match relative.as_str() {
            "package.json" => zip.write_all(&package)?,
            "runtime/manifest.json" => zip.write_all(&runtime_index)?,
            HOST_INDEX => zip.write_all(&host_index)?,
            "README.md" if sources.runtime.is_some() => {
                zip.write_all(metadata::NATIVE_README.as_bytes())?
            }
            _ => {
                let (root, relative) = sources.locate(&relative);
                copy_entry(root, relative, bytes, digest, &mut zip, &mut buffer)?;
            }
        }
    }
    zip.finish()?.flush()?;
    drop(zip);
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(output)
        .map_err(|failure| failure.error)?;
    Ok(())
}
