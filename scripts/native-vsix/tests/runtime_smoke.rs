use native_vsix::{verify_component, Target};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{sync_channel, Receiver},
    thread,
    time::{Duration, Instant},
};
use zip::ZipArchive;

const LIMIT: Duration = Duration::from_secs(15);
const TOOLS: &[&str] = &[
    "adl_act",
    "adl_capabilities",
    "adl_close",
    "adl_execute",
    "adl_observe",
    "adl_open",
    "adl_sessions",
    "adl_targets",
    "adl_task",
    "adl_wait",
];
const TARGETS: &[&str] = &["win32-x64", "linux-x64", "darwin-arm64"];

struct Runtime {
    server: PathBuf,
    helper: PathBuf,
    version: String,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn metadata(zip: &mut ZipArchive<File>, path: &str) -> io::Result<Value> {
    let entry = zip.by_name(path)?;
    if entry.is_dir() || entry.size() > 1024 * 1024 {
        return Err(invalid("invalid VSIX metadata entry"));
    }
    Ok(serde_json::from_reader(entry.take(1024 * 1024 + 1))?)
}

fn copy_program(
    zip: &mut ZipArchive<File>,
    entry_path: &str,
    file: &Path,
    sha256: &Value,
    limit: u64,
) -> io::Result<()> {
    let entry = zip.by_name(entry_path)?;
    let mode = entry.unix_mode().unwrap_or_default();
    let kind = mode & 0o170000;
    if entry.is_dir()
        || entry.size() == 0
        || entry.size() > limit
        || !matches!(kind, 0 | 0o100000)
        || (cfg!(unix) && mode & 0o100 == 0)
    {
        return Err(invalid("invalid executable in VSIX"));
    }
    let size = entry.size();
    let mut input = entry.take(size + 1);
    let mut output = File::create_new(file)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut copied = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        copied += count as u64;
    }
    let digest = format!("{:x}", hash.finalize());
    if copied != size || sha256.as_str() != Some(digest.as_str()) {
        return Err(invalid("VSIX executable checksum mismatch"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        output.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn select_runtime(path: &Path, scratch: &Path) -> io::Result<Runtime> {
    let platform = match env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "linux" => "linux",
        _ => return Err(invalid("unsupported smoke test operating system")),
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return Err(invalid("unsupported smoke test architecture")),
    };
    let host = format!("{platform}-{arch}");
    let (server_name, helper_name) = match platform {
        "win32" => ("agentdesklink.exe", "adl-windows-uia-helper.exe"),
        "darwin" => ("agentdesklink", "adl-macos-ax-helper"),
        _ => ("agentdesklink", "adl-linux-atspi-helper"),
    };
    let mut zip = ZipArchive::new(File::open(path)?)?;
    let mut names = BTreeSet::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        let name = entry.name().to_ascii_lowercase();
        if entry.enclosed_name().is_none()
            || name.contains('\\')
            || !names.insert(name.clone())
            || name
                .split('/')
                .any(|part| matches!(part, "node" | "node.exe" | "node_modules"))
            || name.ends_with("/dist/src/server.js")
        {
            return Err(invalid("unexpected native archive path"));
        }
    }
    let package = metadata(&mut zip, "extension/package.json")?;
    let version = package["version"]
        .as_str()
        .ok_or_else(|| invalid("missing VSIX package version"))?;
    if package["agentdesklinkProfile"] != "native"
        || package
            .get("dependencies")
            .is_some_and(|v| v.as_object().is_none_or(|m| !m.is_empty()))
    {
        return Err(invalid("VSIX is not a standalone native package"));
    }
    let root = metadata(&mut zip, "extension/runtime/manifest.json")?;
    let (directory, manifest) = if root["schemaVersion"] == 3 {
        let targets: BTreeSet<_> = TARGETS.iter().map(|target| *target).collect();
        let declared: Vec<_> = root["targets"]
            .as_array()
            .ok_or_else(|| invalid("missing universal targets"))?
            .iter()
            .map(|target| {
                target
                    .as_str()
                    .ok_or_else(|| invalid("invalid universal target"))
            })
            .collect::<io::Result<_>>()?;
        if root.as_object().is_none_or(|map| map.len() != 2)
            || declared.len() != targets.len()
            || declared.iter().copied().collect::<BTreeSet<_>>() != targets
            || !declared.contains(&host.as_str())
        {
            return Err(invalid("invalid universal runtime index"));
        }
        let directory = format!("extension/runtime/{host}");
        let manifest = metadata(&mut zip, &format!("{directory}/manifest.json"))?;
        (directory, manifest)
    } else {
        verify_component(path, Target::host(), Some(version), true)?;
        ("extension/runtime".to_owned(), root)
    };
    if manifest.as_object().is_none_or(|map| map.len() != 5)
        || manifest["helper"]
            .as_object()
            .is_none_or(|map| map.len() != 2)
        || manifest["schemaVersion"] != 4
        || manifest["target"] != host
        || manifest["executable"] != server_name
        || manifest["helper"]["executable"] != format!("helper/{helper_name}")
    {
        return Err(invalid("invalid selected native runtime manifest"));
    }
    let server = scratch.join(server_name);
    let helper = scratch.join(helper_name);
    copy_program(
        &mut zip,
        &format!("{directory}/{server_name}"),
        &server,
        &manifest["sha256"],
        128 << 20,
    )?;
    copy_program(
        &mut zip,
        &format!("{directory}/helper/{helper_name}"),
        &helper,
        &manifest["helper"]["sha256"],
        64 << 20,
    )?;
    Ok(Runtime {
        server,
        helper,
        version: version.to_owned(),
    })
}

fn clean_command(executable: &Path, directory: &Path) -> Command {
    let mut command = Command::new(executable);
    command.current_dir(directory).env("PATH", "");
    for (key, _) in env::vars_os() {
        let upper = key.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("ADL_")
            || upper.starts_with("PLAYWRIGHT_")
            || matches!(upper.as_str(), "NODE_PATH" | "NODE_OPTIONS")
        {
            command.env_remove(key);
        }
    }
    command
}

struct Running(Child);

impl Running {
    fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let until = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bundled executable did not exit",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn probe(command: &mut Command, expected: i32) -> String {
    let mut child = Running(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let output = child.0.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut text = String::new();
        output.take(65536).read_to_string(&mut text).unwrap();
        text
    });
    assert_eq!(child.wait().unwrap().code(), Some(expected));
    reader.join().unwrap()
}

struct Client {
    child: Running,
    output: Receiver<io::Result<String>>,
    id: u64,
}

impl Client {
    fn start(command: &mut Command) -> Self {
        let mut child = Running(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.take().unwrap();
        let (sender, output) = sync_channel(8);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match (&mut reader).take(1024 * 1024).read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) if line.ends_with('\n') => {
                        if sender.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    _ => {
                        let _ = sender.send(Err(invalid("invalid MCP line")));
                        break;
                    }
                }
            }
        });
        let mut client = Self {
            child,
            output,
            id: 0,
        };
        assert_eq!(
            client.request(
                "initialize",
                json!({
                    "protocolVersion":"2025-11-25",
                    "clientInfo":{"name":"native-vsix-smoke","version":"1"},
                    "capabilities":{}
                })
            )["protocolVersion"],
            "2025-11-25"
        );
        client
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.child.0.stdin.as_mut().unwrap(),
            "{}",
            json!({
                "jsonrpc":"2.0", "id":self.id, "method":method, "params":params
            })
        )
        .unwrap();
        let response: Value =
            serde_json::from_str(&self.output.recv_timeout(LIMIT).unwrap().unwrap()).unwrap();
        assert_eq!(response["id"], self.id, "{response}");
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }

    fn assert_tools(&mut self) {
        let result = self.request("tools/list", json!({}));
        let tools: Vec<_> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(tools, TOOLS);
    }
}

fn private_file(path: &Path, value: &Value) {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    serde_json::to_writer(options.open(path).unwrap(), value).unwrap();
}

#[test]
#[ignore = "requires ADL_VSIX_SMOKE_ARCHIVE pointing at a trusted host component or universal VSIX"]
fn packaged_runtime_without_node() {
    let archive =
        PathBuf::from(env::var_os("ADL_VSIX_SMOKE_ARCHIVE").expect("set ADL_VSIX_SMOKE_ARCHIVE"));
    let scratch = tempfile::tempdir().unwrap();
    let directory = scratch.path().canonicalize().unwrap();
    let Runtime {
        server,
        helper,
        version,
    } = select_runtime(&archive, &directory).unwrap();
    assert_eq!(
        probe(clean_command(&server, &directory).arg("--version"), 0).trim(),
        format!("agentdesklink {version} (native)")
    );
    probe(&mut clean_command(&helper, &directory), 2);
    let mut client = Client::start(&mut clean_command(&server, &directory));
    client.assert_tools();
    let reply = client.request(
        "tools/call",
        json!({"name":"adl_capabilities","arguments":{}}),
    );
    let capabilities: Value =
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(capabilities["runtime"], "native");
    assert_eq!(capabilities["operation_mode"], "read_only");
    client.child.0.stdin.take();
    assert!(client.child.wait().unwrap().success());

    let descriptor = directory.join("launch.json");
    let control = directory.join("operations.json");
    let epoch = "12345678-1234-4123-8123-123456789abc";
    private_file(&control, &json!({"epoch":epoch,"stopped":false}));
    let mut lease = json!({
        "schemaVersion":2,"owner":"native-vsix-smoke","generation":"initial",
        "enabled":true,"cwd":directory,
        "env":{"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":epoch}
    });
    private_file(&descriptor, &lease);
    let mut managed = Client::start(
        clean_command(&server, &directory)
            .arg("--managed")
            .arg(&descriptor),
    );
    managed.assert_tools();
    lease["generation"] = json!("revoked");
    lease["enabled"] = json!(false);
    let replacement = directory.join("revoked.json");
    private_file(&replacement, &lease);
    fs::rename(replacement, descriptor).unwrap();
    assert!(
        managed.child.wait().unwrap().success(),
        "managed lease must revoke while stdin is open"
    );
}
