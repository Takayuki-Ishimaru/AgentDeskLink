mod assets;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    thread,
    time::{Duration, Instant},
};

const SOURCE_DIRECTORIES: &[&str] = &["src"];
const COMPILER_TIMEOUT: Duration = Duration::from_secs(120);

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

struct Options {
    project: PathBuf,
    reference: bool,
}

fn options(args: impl IntoIterator<Item = OsString>) -> io::Result<Options> {
    let mut project = None;
    let mut reference = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--project" && project.is_none() {
            project = Some(PathBuf::from(
                args.next()
                    .ok_or_else(|| invalid("missing --project value"))?,
            ));
        } else if arg == "--reference" && !reference {
            reference = true;
        } else {
            return Err(invalid("usage: adl-typecheck --project ROOT [--reference]"));
        }
    }
    Ok(Options {
        project: project.ok_or_else(|| invalid("missing --project ROOT"))?,
        reference,
    })
}

fn real(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        !metadata.file_type().is_symlink() && metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

fn copy_regular(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !real(&metadata) || !metadata.is_file() {
        return Err(invalid(format!(
            "typecheck input is not a regular file: {}",
            source.display()
        )));
    }
    fs::copy(source, destination)?;
    Ok(())
}

fn copy_source_directory(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !real(&metadata) || !metadata.is_dir() {
        return Err(invalid(format!(
            "typecheck input is not a regular directory: {}",
            source.display()
        )));
    }
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let original = entry.path();
        let name = entry.file_name();
        let target = destination.join(&name);
        let metadata = fs::symlink_metadata(&original)?;
        if metadata.is_dir() {
            if !["node_modules", "dist", "target"]
                .iter()
                .any(|ignored| name == *ignored)
            {
                copy_source_directory(&original, &target)?;
            }
        } else if original
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                matches!(
                    extension,
                    "ts" | "cts" | "mts" | "js" | "cjs" | "mjs" | "json" | "jsonc"
                )
            })
        {
            copy_regular(&original, &target)?;
        }
    }
    Ok(())
}

fn stage_project(project: &Path, staged: &Path) -> io::Result<()> {
    fs::create_dir(staged)?;
    for entry in ["package.json", "tsconfig.json"] {
        copy_regular(&project.join(entry), &staged.join(entry))?;
    }
    for entry in SOURCE_DIRECTORIES {
        copy_source_directory(&project.join(entry), &staged.join(entry))?;
    }
    Ok(())
}

fn check(compiler: &Path, project: &Path, label: &str) -> io::Result<()> {
    eprintln!("Type checking with {label}");
    let mut command = Command::new(compiler);
    command
        .current_dir(project)
        .args([
            "--noEmit",
            "--pretty",
            "false",
            "--project",
            "tsconfig.json",
        ])
        .env("PATH", "");
    for (key, _) in env::vars_os() {
        let upper = key.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("TSRS_")
            || upper.starts_with("TS_GO_")
            || matches!(upper.as_str(), "NODE_PATH" | "NODE_OPTIONS")
        {
            command.env_remove(key);
        }
    }
    let mut child = command.spawn()?;
    let until = Instant::now() + COMPILER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(io::Error::other(format!("{label} failed: {status}"))),
            Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(20)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, format!("{label} timed out"))
                }));
            }
        }
    }
}

fn run(options: Options) -> io::Result<()> {
    let project = options.project.canonicalize()?;
    let scratch = tempfile::tempdir()?;
    let staged = scratch.path().join("project");
    stage_project(&project, &staged)?;
    let lock = assets::read_lock()?;
    assets::prepare_declarations(&lock, scratch.path(), &staged)?;

    let (rust, label) = assets::prepare_rust_checker(&lock, scratch.path())?;
    check(&rust, &staged, &label)?;
    if options.reference {
        let (reference, label) = assets::prepare_reference(&lock, scratch.path())?;
        check(&reference, &staged, &label)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match options(env::args_os().skip(1)).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("adl-typecheck: {error}");
            ExitCode::FAILURE
        }
    }
}
