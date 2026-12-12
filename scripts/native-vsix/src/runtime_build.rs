use crate::{
    build_from_project, directory, invalid, open_regular, output_path,
    runtime_assembly::prepare_runtime,
    unused_output, Cpu, Platform, Target,
};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const BUILD_TIMEOUT: Duration = Duration::from_secs(600);
const CARGO_BUILD_TIMEOUT: Duration = Duration::from_secs(1_200);

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    version: String,
    source: Option<String>,
    license: Option<String>,
    license_file: Option<PathBuf>,
    manifest_path: PathBuf,
}

pub fn build_runtime(project: &Path, target: Target, output: &Path) -> io::Result<()> {
    if !target_matches_host(target) {
        return Err(invalid(format!(
            "cannot build runtime for {} on this host",
            target.name
        )));
    }
    let project = directory(project, "project root")?;
    let output = unused_output(output)?;
    let scratch = tempfile::tempdir_in(output.parent().unwrap())?;
    let server_crate = Path::new("native/agentdesklink");
    let server_manifest = project.join(server_crate).join("Cargo.toml");
    let server_target = cargo_target(
        &project,
        server_crate,
        project.join(server_crate).join("target"),
    );
    let mut server_build = cargo(&project);
    server_build
        .args([
            "build",
            "--locked",
            "--release",
            "--bin",
            "agentdesklink",
            "--manifest-path",
        ])
        .arg(tool_path(&server_manifest))
        .arg("--target-dir")
        .arg(tool_path(&server_target));
    link_static_crt(&mut server_build, target);
    run_cargo_build(&mut server_build)?;
    let server = server_target.join("release").join(target.executable);
    let helper = build_helper(&project, scratch.path(), target)?;
    prepare_built_runtime(&project, target, &server, &helper, &output)
}

pub fn prepare_built_runtime(
    project: &Path,
    target: Target,
    server: &Path,
    helper: &Path,
    output: &Path,
) -> io::Result<()> {
    if !target_matches_host(target) {
        return Err(invalid(format!(
            "provide server notices for a runtime built for {} on another host",
            target.name
        )));
    }
    let project = directory(project, "project root")?;
    let output = unused_output(output)?;
    let scratch = tempfile::tempdir_in(output.parent().unwrap())?;
    let notes = scratch.path().join("server.NOTICES.txt");
    let mut sections = vec![NoticeSection {
        manifest: project.join("native/agentdesklink/Cargo.toml"),
        platform: None,
        heading: "AgentDeskLink native server dependencies".to_owned(),
    }];
    if let Some((manifest, heading)) = helper_notice_source(target.platform) {
        sections.push(NoticeSection {
            manifest: project.join(manifest),
            platform: None,
            heading: heading.to_owned(),
        });
    }
    write_notice_sections(&project, &sections, &notes)?;
    prepare_runtime(&project, target, server, helper, &notes, &output)
}

pub fn build_native_component(project: &Path, target: Target, output: &Path) -> io::Result<()> {
    let output = output_path(output)?;
    let stage = tempfile::tempdir_in(output.parent().unwrap())?;
    let runtime = stage.path().join("runtime");
    build_runtime(project, target, &runtime)?;
    build_from_project(project, &runtime, target, &output)
}

const STATIC_CRT: &str = "-C target-feature=+crt-static";

/// Windows release binaries must not import the Visual C++ runtime DLLs,
/// which are not guaranteed to exist on user machines. The flag is scoped to
/// the one cargo invocation, so no other build is affected.
fn link_static_crt(command: &mut Command, target: Target) {
    if target.platform != Platform::Windows {
        return;
    }
    let triple = match target.cpu {
        Cpu::Arm64 => "aarch64-pc-windows-msvc",
        _ => "x86_64-pc-windows-msvc",
    };
    // Cargo uses only one rustflags source, in this order, so an inherited
    // one would hide the target-specific variable: extend it instead.
    if let Some(encoded) = std::env::var_os("CARGO_ENCODED_RUSTFLAGS").filter(|v| !v.is_empty()) {
        let mut flags = encoded;
        flags.push("\x1f-C\x1ftarget-feature=+crt-static");
        command.env("CARGO_ENCODED_RUSTFLAGS", flags);
    } else if let Some(plain) = std::env::var_os("RUSTFLAGS").filter(|v| !v.is_empty()) {
        let mut flags = plain;
        flags.push(" ");
        flags.push(STATIC_CRT);
        command.env("RUSTFLAGS", flags);
    } else {
        command.env(
            format!("CARGO_TARGET_{}_RUSTFLAGS", triple.replace('-', "_").to_uppercase()),
            STATIC_CRT,
        );
    }
}

fn target_matches_host(target: Target) -> bool {
    Target::host().is_some_and(|host| target.name == host.name)
}

fn cargo(project: &Path) -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(tool_path(project));
    command
}

#[cfg(windows)]
fn tool_path(path: &Path) -> &Path {
    // Keep filesystem checks on canonical paths. MSBuild's generated command
    // scripts require DOS paths when those paths can express the same file.
    dunce::simplified(path)
}

#[cfg(not(windows))]
fn tool_path(path: &Path) -> &Path {
    path
}

fn cargo_target(project: &Path, member: &Path, default: PathBuf) -> PathBuf {
    member_target(
        project,
        member,
        default,
        std::env::var_os("CARGO_TARGET_DIR").as_deref(),
    )
}

fn member_target(
    project: &Path,
    member: &Path,
    default: PathBuf,
    shared: Option<&OsStr>,
) -> PathBuf {
    // Independent manifests can resolve different feature sets. Keep their
    // fingerprints and binaries separate even under a common cache root.
    shared
        .filter(|path| !path.is_empty())
        .map_or(default, |path| project.join(path).join(member))
}

fn run(command: &mut Command) -> io::Result<()> {
    run_with_timeout(command, BUILD_TIMEOUT)
}

fn run_cargo_build(command: &mut Command) -> io::Result<()> {
    // A release build from an empty cache takes longer than metadata and setup.
    run_with_timeout(command, CARGO_BUILD_TIMEOUT)
}

fn run_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<()> {
    let mut child = command.spawn()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} timed out", command.get_program().to_string_lossy()),
            ));
        }
        thread::sleep(Duration::from_millis(50));
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "{} exited with {status}",
            command.get_program().to_string_lossy()
        )));
    }
    Ok(())
}

fn build_helper(project: &Path, scratch: &Path, target: Target) -> io::Result<PathBuf> {
    let build = scratch.join("helper-build");
    match target.platform {
        Platform::Windows => {
            let helper_crate = Path::new("native/windows-uia-cpp/rust");
            let build = cargo_target(project, helper_crate, build);
            let mut command = cargo(project);
            command
                .args(["build", "--locked", "--release", "--bin", "adl-windows-uia-helper", "--manifest-path"])
                .arg(project.join(helper_crate).join("Cargo.toml"))
                .arg("--target-dir")
                .arg(&build);
            link_static_crt(&mut command, target);
            let triple = (target.cpu == Cpu::Arm64).then_some("aarch64-pc-windows-msvc");
            if let Some(triple) = triple {
                command.args(["--target", triple]);
            }
            run_cargo_build(&mut command)?;
            let release = triple.map_or_else(|| build.join("release"), |triple| build.join(triple).join("release"));
            Ok(release.join("adl-windows-uia-helper.exe"))
        }
        Platform::Linux => {
            let helper_crate = Path::new("native/linux-atspi-rs");
            let build = cargo_target(project, helper_crate, build);
            run_cargo_build(
                cargo(project)
                    .args(["build", "--locked", "--release", "--manifest-path"])
                    .arg(project.join(helper_crate).join("Cargo.toml"))
                    .arg("--target-dir")
                    .arg(&build),
            )?;
            Ok(build.join("release/adl-linux-atspi-helper"))
        }
        Platform::Mac => {
            let helper = scratch.join("adl-macos-ax-helper");
            run(Command::new("bash")
                .current_dir(project)
                .arg(project.join("native/macos-ax/build-helper.sh"))
                .arg(if target.cpu == Cpu::Arm64 {
                    "arm64"
                } else {
                    "x86_64"
                })
                .arg(&helper)
                .arg(&build))?;
            run(Command::new("codesign")
                .current_dir(project)
                .args(["--force", "--sign", "-"])
                .arg(&helper))?;
            Ok(helper)
        }
    }
}

/// Rust dependencies of the desktop helper that ship inside the runtime and
/// therefore need notices next to the server's. The Linux helper keeps its own
/// committed notices file.
fn helper_notice_source(platform: Platform) -> Option<(&'static str, &'static str)> {
    match platform {
        Platform::Windows => Some((
            "native/windows-uia-cpp/rust/Cargo.toml",
            "AgentDeskLink Windows UI Automation helper dependencies",
        )),
        Platform::Mac => Some((
            "native/macos-ax/rust/Cargo.toml",
            "AgentDeskLink macOS Accessibility helper dependencies",
        )),
        Platform::Linux => None,
    }
}

struct NoticeSection {
    manifest: PathBuf,
    platform: Option<String>,
    heading: String,
}

fn write_notice_sections(
    project: &Path,
    sections: &[NoticeSection],
    file: &Path,
) -> io::Result<()> {
    let mut notes = BufWriter::new(File::create(file)?);
    for (index, section) in sections.iter().enumerate() {
        if index > 0 {
            writeln!(notes)?;
        }
        let mut metadata_output = tempfile::tempfile_in(file.parent().unwrap())?;
        let mut command = cargo(project);
        command
            .args([
                "metadata",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
            ])
            .arg(tool_path(&section.manifest))
            .stdout(metadata_output.try_clone()?);
        if let Some(platform) = &section.platform {
            command.args(["--filter-platform", platform]);
        }
        run(&mut command)?;
        if metadata_output.metadata()?.len() > crate::MAX_RUNTIME {
            return Err(invalid("Cargo dependency metadata is too large"));
        }
        metadata_output.seek(SeekFrom::Start(0))?;
        let metadata: Metadata = serde_json::from_reader(BufReader::new(metadata_output))?;
        render_notices(metadata, &section.heading, &mut notes)?;
    }
    notes.flush()
}

fn render_notices(metadata: Metadata, heading: &str, notes: &mut impl Write) -> io::Result<()> {
    writeln!(notes, "{heading}")?;
    for package in metadata
        .packages
        .into_iter()
        .filter(|package| package.source.is_some())
    {
        let root = directory(
            package
                .manifest_path
                .parent()
                .ok_or_else(|| invalid("missing dependency root"))?,
            "dependency root",
        )?;
        writeln!(
            notes,
            "\n=== {} {} ({}) ===",
            package.name,
            package.version,
            package
                .license
                .as_deref()
                .or_else(|| package.license_file.as_deref().and_then(Path::to_str))
                .unwrap_or("unspecified")
        )?;
        let mut files = BTreeSet::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let filename = entry.file_name();
            if let Some(name) = filename.to_str() {
                let stem = name
                    .split(['.', '-'])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(stem.as_str(), "license" | "licence" | "copying" | "notice")
                    && entry.file_type()?.is_file()
                {
                    files.insert(name.to_owned());
                }
            }
        }
        if let Some(path) = &package.license_file {
            files.insert(license_path(path)?);
        }
        for file in files {
            let (license, size) = open_regular(&root, &file, crate::MAX_METADATA)?;
            let mut text = String::new();
            license.take(size + 1).read_to_string(&mut text)?;
            if text.len() as u64 != size {
                return Err(invalid("dependency license changed while reading"));
            }
            writeln!(notes, "\n{file}\n{}", text.trim_end())?;
        }
    }
    Ok(())
}

fn license_path(path: &Path) -> io::Result<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            return Err(invalid(
                "dependency license path must stay inside its crate",
            ));
        };
        let part = part
            .to_str()
            .ok_or_else(|| invalid("dependency license path must be UTF-8"))?;
        if part.contains(['\\', ':']) {
            return Err(invalid("invalid dependency license path"));
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return Err(invalid("missing dependency license path"));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_independent_manifest_builds_under_one_cache_root() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("project");
        let members = [
            "agentdesklink",
            "linux-atspi-rs",
            "engine-core",
            "extension-core",
        ];
        let relative = Path::new("build-cache");
        let absolute = workspace.path().join("shared-cache");
        for name in members {
            let member = Path::new("native").join(name);
            let default = project.join(&member).join("target");
            assert_eq!(
                member_target(&project, &member, default.clone(), None),
                default
            );
            assert_eq!(
                member_target(&project, &member, default.clone(), Some(OsStr::new(""))),
                default
            );
            assert_eq!(
                member_target(
                    &project,
                    &member,
                    default.clone(),
                    Some(relative.as_os_str())
                ),
                project.join(relative).join(&member),
            );
            assert_eq!(
                member_target(&project, &member, default, Some(absolute.as_os_str())),
                absolute.join(&member),
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn external_tools_get_dos_paths_when_they_are_equivalent() {
        let project = Path::new(r"\\?\C:\build workspace\AgentDeskLink");
        let scratch = project.join("artifacts").join("helper-build");
        assert_eq!(
            tool_path(&scratch).as_os_str(),
            OsStr::new(r"C:\build workspace\AgentDeskLink\artifacts\helper-build")
        );
        let reserved = Path::new(r"\\?\C:\build workspace\NUL");
        assert_eq!(tool_path(reserved).as_os_str(), reserved.as_os_str());
    }

    #[test]
    fn rejects_cross_host_compilation_before_starting_a_tool() {
        let target = ["linux-x64", "win32-x64", "darwin-arm64"]
            .into_iter()
            .filter_map(Target::parse)
            .find(|target| !target_matches_host(*target))
            .unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let output = scratch.path().join("runtime");
        let error = build_runtime(scratch.path(), target, &output).unwrap_err();
        assert!(error.to_string().contains("cannot build runtime"));
        assert!(!output.exists());
    }

    #[test]
    fn confines_declared_dependency_licenses_to_the_crate() {
        assert_eq!(
            license_path(Path::new("docs/LICENSE-MIT")).unwrap(),
            "docs/LICENSE-MIT"
        );
        for path in [
            "",
            "/LICENSE",
            "../LICENSE",
            "docs/../LICENSE",
            "C:/LICENSE",
        ] {
            assert!(license_path(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn notices_cover_each_helper_and_render_every_section() {
        assert!(helper_notice_source(Platform::Linux).is_none());
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for platform in [Platform::Windows, Platform::Mac] {
            let (manifest, heading) = helper_notice_source(platform).unwrap();
            assert!(root.join(manifest).is_file(), "{manifest}");
            assert!(heading.contains("helper"));
        }
        let dependency = tempfile::tempdir().unwrap();
        fs::write(dependency.path().join("Cargo.toml"), b"").unwrap();
        fs::write(dependency.path().join("LICENSE-MIT"), b"MIT text\n").unwrap();
        let metadata = |name: &str, source: Option<&str>| Metadata {
            packages: vec![Dependency {
                name: name.to_owned(),
                version: "1.2.3".to_owned(),
                source: source.map(str::to_owned),
                license: Some("MIT".to_owned()),
                license_file: None,
                manifest_path: dependency.path().join("Cargo.toml"),
            }],
        };
        let mut out = Vec::new();
        render_notices(metadata("serde_json", Some("registry+x")), "Helper deps", &mut out)
            .unwrap();
        render_notices(metadata("local-crate", None), "Local", &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("Helper deps\n"));
        assert!(out.contains("=== serde_json 1.2.3 (MIT) ==="));
        assert!(out.contains("LICENSE-MIT\nMIT text"));
        assert!(!out.contains("local-crate"));
    }

    #[test]
    fn windows_builds_link_the_crt_statically_only_for_that_command() {
        let var = |command: &Command, name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(name))
                .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
        };
        for (name, variable) in [
            ("win32-x64", "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS"),
            ("win32-arm64", "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS"),
        ] {
            let target = Target::parse(name).unwrap();
            let mut command = Command::new("cargo");
            link_static_crt(&mut command, target);
            let value = var(&command, variable)
                .or_else(|| var(&command, "RUSTFLAGS"))
                .or_else(|| var(&command, "CARGO_ENCODED_RUSTFLAGS"))
                .unwrap();
            assert!(value.contains("+crt-static"), "{name}");
        }
        for name in ["linux-x64", "darwin-arm64"] {
            let mut command = Command::new("cargo");
            link_static_crt(&mut command, Target::parse(name).unwrap());
            assert_eq!(command.get_envs().count(), 0, "{name}");
        }
    }
}
