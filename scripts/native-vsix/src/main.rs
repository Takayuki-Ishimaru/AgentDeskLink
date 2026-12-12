use native_vsix::{
    Target, assemble_universal, build, build_extension, build_from_project, build_native_component,
    build_runtime, prepare_built_runtime, prepare_project_runtime, prepare_runtime,
    project_version, verify_component,
};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const USAGE: &str = concat!(
    "Usage: native-vsix --stage STAGING_ROOT --target TARGET --output NEW_FILE.vsix\n",
    "       native-vsix --project ROOT --runtime PREPARED_RUNTIME --target TARGET --output NEW_FILE.vsix\n",
    "       native-vsix prepare-runtime --project ROOT --target TARGET --server FILE --helper FILE [--server-notices FILE] --output NEW_RUNTIME_DIR\n",
    "       native-vsix build-runtime --project ROOT --target TARGET --output NEW_RUNTIME_DIR\n",
    "       native-vsix prepare-project-runtime --project ROOT\n",
    "       native-vsix build-component --project ROOT --target TARGET --output NEW_FILE.vsix\n",
    "       native-vsix build-host-component --project ROOT   (host target; builds the host entry, then writes artifacts/agentdesklink-TARGET-VERSION-native.vsix)\n",
    "       native-vsix build-extension --project ROOT\n",
    "       native-vsix project-version --project ROOT\n",
    "       native-vsix assemble-universal --version VERSION --component VSIX --component VSIX --component VSIX --output NEW_FILE.vsix\n",
    "       native-vsix verify FILE.vsix [--target TARGET] [--version VERSION] [--require-desktop-helper]\n",
    "       native-vsix verify [FILE.vsix] --project ROOT [--target TARGET] [--version VERSION] [--require-desktop-helper]\n",
    "Supported targets: win32-x64, win32-arm64, linux-x64, linux-arm64, darwin-x64, darwin-arm64",
);

enum Input {
    Targeted(Target, TargetInput),
    Universal {
        components: Vec<PathBuf>,
        version: String,
    },
}

enum TargetInput {
    Stage(PathBuf),
    Project {
        root: PathBuf,
        runtime: PathBuf,
    },
    Prepare {
        root: PathBuf,
        server: PathBuf,
        helper: PathBuf,
        server_notices: Option<PathBuf>,
    },
    BuildRuntime(PathBuf),
    BuildComponent(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Package,
    Prepare,
    Build,
    BuildComponent,
    Universal,
}

fn arguments(args: impl Iterator<Item = OsString>) -> Result<(Input, PathBuf), &'static str> {
    let mut args = args.peekable();
    let mode = if args.next_if(|arg| arg == "prepare-runtime").is_some() {
        Mode::Prepare
    } else if args.next_if(|arg| arg == "build-runtime").is_some() {
        Mode::Build
    } else if args.next_if(|arg| arg == "build-component").is_some() {
        Mode::BuildComponent
    } else if args.next_if(|arg| arg == "assemble-universal").is_some() {
        Mode::Universal
    } else {
        Mode::Package
    };
    let (mut stage, mut project, mut runtime, mut target, mut output) =
        (None, None, None, None, None);
    let (mut server, mut helper, mut server_notices) = (None, None, None);
    let mut components = Vec::new();
    let mut version = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(USAGE)?;
        if value.is_empty() {
            return Err(USAGE);
        }
        if mode == Mode::Universal && flag == "--component" {
            if components.len() == 3 {
                return Err(USAGE);
            }
            components.push(PathBuf::from(value));
            continue;
        }
        let slot = match flag.to_str() {
            Some("--stage") => &mut stage,
            Some("--project") => &mut project,
            Some("--runtime") => &mut runtime,
            Some("--server") if mode == Mode::Prepare => &mut server,
            Some("--helper") if mode == Mode::Prepare => &mut helper,
            Some("--server-notices") if mode == Mode::Prepare => &mut server_notices,
            Some("--target") => &mut target,
            Some("--output") => &mut output,
            Some("--version") if mode == Mode::Universal => &mut version,
            _ => return Err(USAGE),
        };
        if slot.replace(value).is_some() {
            return Err(USAGE);
        }
    }
    let output = PathBuf::from(output.ok_or(USAGE)?);
    if mode == Mode::Universal {
        if stage.is_some()
            || project.is_some()
            || runtime.is_some()
            || target.is_some()
            || components.len() != 3
        {
            return Err(USAGE);
        }
        let version = version.ok_or(USAGE)?.into_string().map_err(|_| USAGE)?;
        return Ok((
            Input::Universal {
                components,
                version,
            },
            output,
        ));
    }
    let target = target
        .and_then(|value| Target::parse(value.to_str()?))
        .ok_or(USAGE)?;
    let input = match (mode, stage, project, runtime) {
        (Mode::Prepare, None, Some(project), None) => TargetInput::Prepare {
            root: project.into(),
            server: server.ok_or(USAGE)?.into(),
            helper: helper.ok_or(USAGE)?.into(),
            server_notices: server_notices.map(Into::into),
        },
        (Mode::Build, None, Some(project), None) => TargetInput::BuildRuntime(project.into()),
        (Mode::BuildComponent, None, Some(project), None) => {
            TargetInput::BuildComponent(project.into())
        }
        (Mode::Package, Some(stage), None, None) => TargetInput::Stage(stage.into()),
        (Mode::Package, None, Some(project), Some(runtime)) => TargetInput::Project {
            root: project.into(),
            runtime: runtime.into(),
        },
        _ => return Err(USAGE),
    };
    Ok((Input::Targeted(target, input), output))
}

struct VerifyInput {
    archive: Option<PathBuf>,
    project: Option<PathBuf>,
    universal: bool,
    target: Option<Target>,
    version: Option<String>,
    require_desktop_helper: bool,
}

fn verify_arguments(args: impl Iterator<Item = OsString>) -> Result<VerifyInput, &'static str> {
    let mut args = args.peekable();
    let archive = match args.peek() {
        Some(path) if !path.is_empty() && !path.to_string_lossy().starts_with('-') => {
            Some(PathBuf::from(args.next().unwrap()))
        }
        _ => None,
    };
    let mut input = VerifyInput {
        archive,
        project: None,
        universal: false,
        target: None,
        version: None,
        require_desktop_helper: false,
    };
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--universal") if !input.universal => {
                input.universal = true;
            }
            Some("--project") if input.project.is_none() => {
                input.project = Some(
                    args.next()
                        .filter(|path| !path.is_empty())
                        .ok_or(USAGE)?
                        .into(),
                );
            }
            Some("--target") if input.target.is_none() => {
                input.target = Some(
                    args.next()
                        .and_then(|target| Target::parse(target.to_str()?))
                        .ok_or(USAGE)?,
                );
            }
            Some("--version") if input.version.is_none() => {
                input.version = Some(
                    args.next()
                        .and_then(|version| version.into_string().ok())
                        .filter(|version| {
                            version.len() <= 128 && semver::Version::parse(version).is_ok()
                        })
                        .ok_or(USAGE)?,
                );
            }
            Some("--require-desktop-helper") if !input.require_desktop_helper => {
                input.require_desktop_helper = true;
            }
            _ => return Err(USAGE),
        }
    }
    if input.archive.is_none() && input.project.is_none() {
        return Err(USAGE);
    }
    Ok(input)
}

fn verify(input: VerifyInput) -> io::Result<()> {
    let VerifyInput {
        archive,
        project,
        universal,
        mut target,
        mut version,
        require_desktop_helper,
    } = input;
    if universal {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "universal archive verification is not implemented; verify the platform component archives",
        ));
    }
    let archive = match archive {
        Some(archive) => archive,
        None => {
            let project =
                project.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?;
            let platform = target.or_else(Target::host).ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "specify --target for this host")
            })?;
            let release = match version {
                Some(release) => release,
                None => project_version(&project)?,
            };
            if release.len() > 128
                || release.contains('+')
                || semver::Version::parse(&release).is_err()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid release version",
                ));
            }
            let path = project.join("artifacts").join(format!(
                "agentdesklink-{}-{release}-native.vsix",
                platform.name()
            ));
            target = Some(platform);
            version = Some(release);
            path
        }
    };
    let verified = verify_component(&archive, target, version.as_deref(), require_desktop_helper)
        .map_err(|error| {
        io::Error::new(error.kind(), format!("{}: {error}", archive.display()))
    })?;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &verified)?;
    writeln!(output)
}

fn write_package(input: Input, output: PathBuf) -> io::Result<()> {
    match input {
        Input::Universal {
            components,
            version,
        } => assemble_universal(&components, &version, &output),
        Input::Targeted(target, input) => match input {
            TargetInput::Stage(stage) => build(&stage, target, &output),
            TargetInput::Project { root, runtime } => {
                build_from_project(&root, &runtime, target, &output)
            }
            TargetInput::Prepare {
                root,
                server,
                helper,
                server_notices,
            } => match server_notices {
                Some(notices) => {
                    prepare_runtime(&root, target, &server, &helper, &notices, &output)
                }
                None => prepare_built_runtime(&root, target, &server, &helper, &output),
            },
            TargetInput::BuildRuntime(root) => build_runtime(&root, target, &output),
            TargetInput::BuildComponent(root) => build_native_component(&root, target, &output),
        },
    }
}

fn project_argument(mut args: impl Iterator<Item = OsString>) -> Result<PathBuf, &'static str> {
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--project" && !path.is_empty() => {
            Ok(path.into())
        }
        _ => Err(USAGE),
    }
}

fn main() -> std::process::ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    let result = if args.next_if(|arg| arg == "verify").is_some() {
        verify_arguments(args).map(verify)
    } else if args.next_if(|arg| arg == "project-version").is_some() {
        project_argument(args).map(|project| {
            project_version(&project).and_then(|version| writeln!(io::stdout().lock(), "{version}"))
        })
    } else if args.next_if(|arg| arg == "build-host-component").is_some() {
        project_argument(args).map(|project| -> io::Result<()> {
            let target = Target::host().ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "no native component for this host")
            })?;
            let version = project_version(&project)?;
            let output = project
                .join("artifacts")
                .join(format!("agentdesklink-{}-{version}-native.vsix", target.name()));
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // The component is built from the tree as it is now: the host
            // entry is compiled from the shim first.
            build_extension(&project)?;
            build_native_component(&project, target, &output)
        })
    } else if args.next_if(|arg| arg == "build-extension").is_some() {
        project_argument(args).map(|project| build_extension(&project))
    } else if args
        .next_if(|arg| arg == "prepare-project-runtime")
        .is_some()
    {
        project_argument(args).map(|project| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&cancelled);
            ctrlc::set_handler(move || signal.store(true, Ordering::Release))
                .map_err(io::Error::other)?;
            prepare_project_runtime(&project, &cancelled)
        })
    } else {
        arguments(args).map(|(input, output)| write_package(input, output))
    };
    let result = match result {
        Ok(result) => result,
        Err(message) => {
            eprintln!("{message}");
            return std::process::ExitCode::from(2);
        }
    };
    if let Err(error) = result {
        eprintln!("native-vsix: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
