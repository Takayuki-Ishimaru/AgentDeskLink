//! P6. The managed runtime and its launch descriptor (replaces
//! `client-launcher.ts`; uses `adl_extension_core::install_managed_runtime`).
//!
//! The descriptor `<globalStorage>/ai-clients/launch.json` is what the managed
//! native runtime (`agentdesklink --managed <descriptor>`) reads. Every read
//! and write goes through `adl_extension_core::{read,write}_config_descriptor`,
//! which refuse links, broad permissions and anything above 256 KiB, and make
//! the write a compare-and-swap against the bytes that were read. A descriptor
//! that cannot be read or does not validate is never treated as empty: the
//! caller gets an error, the file stays untouched and nothing is published.
//!
//! Schema 1 is the descriptor an earlier release wrote for its Node launcher.
//! It is still read so that its owner can be recognised and its launcher
//! revoked or replaced (design 8.3), but it is never written again.

use adl_extension_core::{
    MANAGED_DESCRIPTOR_LIMIT, client_config::Registration, install_managed_runtime,
    read_config_descriptor, write_config_descriptor,
};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process,
};

/// What `write_config_descriptor` says when the replacement itself failed.
const REPLACE_BUSY: &str = "cannot replace the config file";
const REPLACE_RETRIES: usize = 10;
const MAX_ARG_BYTES: usize = 32 * 1024;
const MAX_ENV_VALUE_BYTES: usize = 64 * 1024;
const LEGACY_KEYS: [&str; 8] = [
    "schemaVersion",
    "owner",
    "generation",
    "enabled",
    "command",
    "args",
    "env",
    "cwd",
];
const KEYS: [&str; 6] = ["schemaVersion", "owner", "generation", "enabled", "env", "cwd"];

/// The Node launcher an earlier release registered (schema 1 only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Legacy {
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub owner: String,
    pub generation: String,
    pub enabled: bool,
    pub env: BTreeMap<String, String>,
    pub cwd: String,
    /// `Some` for a schema 1 descriptor.
    pub legacy: Option<Legacy>,
}

impl Descriptor {
    /// A schema 2 descriptor.
    pub fn new(
        owner: &str,
        generation: &str,
        enabled: bool,
        env: BTreeMap<String, String>,
        cwd: &str,
    ) -> Self {
        Self {
            owner: owner.to_owned(),
            generation: generation.to_owned(),
            enabled,
            env,
            cwd: cwd.to_owned(),
            legacy: None,
        }
    }
}

/// Checks a parsed descriptor the way `validateManagedDescriptor` did.
pub fn validate(value: &Value) -> Option<Descriptor> {
    let object = value.as_object()?;
    let schema = object.get("schemaVersion")?.as_u64().filter(|v| matches!(v, 1 | 2))?;
    let keys: &[&str] = if schema == 1 { &LEGACY_KEYS } else { &KEYS };
    if object.keys().any(|key| !keys.contains(&key.as_str())) {
        return None;
    }
    let owner = object.get("owner")?.as_str().filter(|v| !v.is_empty() && v.len() <= 8192)?;
    let generation = object
        .get("generation")?
        .as_str()
        .filter(|v| !v.is_empty() && v.len() <= 256)?;
    let enabled = object.get("enabled")?.as_bool()?;
    let cwd = object.get("cwd")?.as_str().filter(|v| Path::new(v).is_absolute())?;
    let mut env = BTreeMap::new();
    for (key, value) in object.get("env")?.as_object()? {
        let value = value.as_str().filter(|v| v.len() <= MAX_ENV_VALUE_BYTES)?;
        if key.is_empty() {
            return None;
        }
        env.insert(key.clone(), value.to_owned());
    }
    let legacy = if schema == 1 {
        let command = object
            .get("command")?
            .as_str()
            .filter(|v| Path::new(v).is_absolute())?;
        let args = object.get("args")?.as_array().filter(|v| v.len() <= 256)?;
        let args = args
            .iter()
            .map(|arg| arg.as_str().filter(|v| v.len() <= MAX_ARG_BYTES).map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        Some(Legacy {
            command: command.to_owned(),
            args,
        })
    } else {
        None
    };
    Some(Descriptor {
        owner: owner.to_owned(),
        generation: generation.to_owned(),
        enabled,
        env,
        cwd: cwd.to_owned(),
        legacy,
    })
}

fn decode(bytes: &[u8]) -> Option<Descriptor> {
    validate(&serde_json::from_slice(bytes).ok()?)
}

/// Serialises only the explicit descriptor fields, never any caller
/// environment.
pub fn encode(descriptor: &Descriptor) -> Result<Vec<u8>, String> {
    let mut object = Map::new();
    object.insert(
        "schemaVersion".into(),
        json!(if descriptor.legacy.is_some() { 1 } else { 2 }),
    );
    object.insert("owner".into(), json!(descriptor.owner));
    object.insert("generation".into(), json!(descriptor.generation));
    object.insert("enabled".into(), json!(descriptor.enabled));
    if let Some(legacy) = &descriptor.legacy {
        object.insert("command".into(), json!(legacy.command));
        object.insert("args".into(), json!(legacy.args));
    }
    object.insert("env".into(), json!(descriptor.env));
    object.insert("cwd".into(), json!(descriptor.cwd));
    let value = Value::Object(object);
    if validate(&value).is_none() {
        return Err("invalid managed launch descriptor".to_owned());
    }
    let bytes = serde_json::to_vec(&value).map_err(|_| "invalid managed launch descriptor".to_owned())?;
    if bytes.len() > MANAGED_DESCRIPTOR_LIMIT {
        return Err("managed launch descriptor is too large".to_owned());
    }
    Ok(bytes)
}

/// Reads and compare-and-swap writes of the descriptor file. The host
/// implementation is [`HostDescriptorFiles`]; tests wrap it to interleave
/// another writer.
pub trait DescriptorFiles: Send + Sync {
    /// The bytes and mode, or `(None, 0o600)` for an absent file.
    fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String>;
    /// Publishes `updated` only while the file still holds exactly `snapshot`
    /// (`None`: only while it is absent).
    fn write(
        &self,
        path: &Path,
        snapshot: Option<&[u8]>,
        updated: &[u8],
        mode: u32,
    ) -> Result<(), String>;
}

pub struct HostDescriptorFiles;

impl DescriptorFiles for HostDescriptorFiles {
    fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String> {
        match read_config_descriptor(path) {
            Ok(Some((bytes, mode))) => Ok((Some(bytes), mode)),
            Ok(None) => Ok((None, 0o600)),
            Err(error) => Err(error.to_owned()),
        }
    }

    fn write(
        &self,
        path: &Path,
        snapshot: Option<&[u8]>,
        updated: &[u8],
        mode: u32,
    ) -> Result<(), String> {
        write_config_descriptor(path, snapshot, updated, mode, process::id()).map_err(str::to_owned)
    }
}

/// The descriptor as it was read, with the snapshot its replacement must
/// match.
pub struct Loaded {
    pub value: Option<Descriptor>,
    snapshot: Option<Vec<u8>>,
    mode: u32,
}

/// A failed read cannot be used as an empty snapshot.
pub fn load(files: &dyn DescriptorFiles, path: &Path) -> Result<Loaded, String> {
    let (snapshot, mode) = files.read(path)?;
    if snapshot.as_ref().is_some_and(|bytes| bytes.len() > MANAGED_DESCRIPTOR_LIMIT) {
        return Err("managed launch descriptor is too large".to_owned());
    }
    let value = snapshot.as_deref().map(decode);
    if matches!(value, Some(None)) {
        return Err("invalid managed launch descriptor".to_owned());
    }
    Ok(Loaded {
        value: value.flatten(),
        snapshot,
        mode,
    })
}

impl Loaded {
    /// Replaces exactly the bytes that were read; fails if anyone changed
    /// the file since.
    pub fn write(
        &self,
        files: &dyn DescriptorFiles,
        path: &Path,
        descriptor: &Descriptor,
    ) -> Result<(), String> {
        let updated = encode(descriptor)?;
        // On Windows a reader that has the descriptor open (the running
        // managed runtime polls it, so does a test) makes the replacement
        // fail for a moment. The write is a compare-and-swap, so trying
        // again with the same snapshot is safe.
        let mut attempt = 0;
        loop {
            match files.write(path, self.snapshot.as_deref(), &updated, self.mode) {
                Err(error) if error == REPLACE_BUSY && attempt < REPLACE_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result,
            }
        }
    }
}

/// Where the registrations point: the copy of the native runtime and the
/// descriptor below `<globalStorage>/ai-clients`, plus the paths of the Node
/// launcher an earlier release registered.
#[derive(Clone, Debug)]
pub struct Paths {
    pub descriptor: PathBuf,
    pub native: PathBuf,
    legacy_command: PathBuf,
    legacy_launcher: PathBuf,
}

impl Paths {
    pub fn new(storage_dir: &Path) -> Self {
        let dir = storage_dir.join("ai-clients");
        let windows = cfg!(windows);
        Self {
            descriptor: dir.join("launch.json"),
            native: dir.join(if windows { "agentdesklink.exe" } else { "agentdesklink" }),
            legacy_command: dir.join(if windows { "node.exe" } else { "node" }),
            legacy_launcher: dir.join("launcher.cjs"),
        }
    }

    /// What the managed registration looks like in a client's config.
    pub fn registration(&self) -> Registration {
        Registration {
            command: self.native.to_string_lossy().into_owned(),
            args: vec![
                "--managed".to_owned(),
                self.descriptor.to_string_lossy().into_owned(),
            ],
        }
    }

    /// The registration of earlier versions (node + `launcher.cjs`). It is
    /// only recognised and replaced, never written again.
    pub fn legacy_registration(&self) -> Registration {
        Registration {
            command: self.legacy_command.to_string_lossy().into_owned(),
            args: vec![
                self.legacy_launcher.to_string_lossy().into_owned(),
                self.descriptor.to_string_lossy().into_owned(),
            ],
        }
    }
}


/// Copies the native runtime next to the descriptor reserved by this host
/// (`generation`). Only this sidecar's own executable is accepted: a launch
/// command that is anything else (Node, a script, another build) is never
/// installed or registered.
pub fn install_runtime(source: &Path, descriptor: &Path, generation: &str) -> Result<(), String> {
    let current = std::env::current_exe().and_then(fs::canonicalize);
    let given = fs::canonicalize(source);
    match (current, given) {
        (Ok(current), Ok(given)) if current == given => {}
        _ => {
            return Err(
                "起動コマンドがこの拡張のネイティブランタイムではありません / The launch command is not this extension's native runtime"
                    .to_owned(),
            );
        }
    }
    #[cfg(debug_assertions)]
    super::seams::gate("ADL_CLIENTS_TEST_INSTALL_GATE");
    // Test seam: a placeholder instead of a copy of the (large) executable,
    // so that many parallel tests do not copy and scan hundreds of MB.
    // `install_managed_runtime` itself is covered by `extension-core`'s
    // `config_native` tests and by the one test that runs the installed copy.
    #[cfg(debug_assertions)]
    if std::env::var_os("ADL_CLIENTS_TEST_FAKE_RUNTIME").is_some_and(|value| value == "1")
        && let Some(directory) = descriptor.parent()
    {
        let name = if cfg!(windows) { "agentdesklink.exe" } else { "agentdesklink" };
        fs::write(directory.join(name), generation).map_err(|error| error.to_string())?;
    } else {
        install_managed_runtime(source, descriptor, generation).map_err(str::to_owned)?;
    }
    #[cfg(not(debug_assertions))]
    install_managed_runtime(source, descriptor, generation).map_err(str::to_owned)?;
    // The runtime is installed; the enabled descriptor is not published yet.
    #[cfg(debug_assertions)]
    super::seams::gate("ADL_CLIENTS_TEST_PUBLISH_GATE");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// The descriptor must be owner-only on Unix, or reading it is refused.
    fn write_private(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    }

    fn v2() -> Descriptor {
        Descriptor::new(
            "owner",
            "gen",
            true,
            BTreeMap::from([("A".to_owned(), "b".to_owned())]),
            &std::env::temp_dir().to_string_lossy(),
        )
    }

    // native-client-descriptor.test.cjs: the reservation's shape (schema 2, no command).
    #[test]
    fn a_schema_2_descriptor_round_trips_without_a_command() {
        let descriptor = v2();
        let bytes = encode(&descriptor).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["schemaVersion"], 2);
        assert!(value.get("command").is_none() && value.get("args").is_none());
        assert_eq!(decode(&bytes), Some(descriptor));
    }

    #[test]
    fn validation_rejects_unknown_keys_relative_cwd_and_oversized_values() {
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let base = json!({"schemaVersion": 2, "owner": "o", "generation": "g", "enabled": false, "env": {}, "cwd": cwd});
        assert!(validate(&base).is_some());
        for (key, value) in [
            ("extra", json!(1)),
            ("command", json!("/x")),
            ("cwd", json!("relative")),
            ("enabled", json!("yes")),
            ("owner", json!("")),
            ("schemaVersion", json!(3)),
            ("env", json!({"": "x"})),
            ("env", json!({"K": 1})),
            ("env", json!({"K": "x".repeat(MAX_ENV_VALUE_BYTES + 1)})),
        ] {
            let mut bad = base.clone();
            bad[key] = value;
            assert!(validate(&bad).is_none(), "{key}");
        }
        assert!(validate(&json!([])).is_none());
    }

    #[test]
    fn a_schema_1_descriptor_is_read_with_its_launcher_but_needs_an_absolute_command() {
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let command = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let legacy = json!({"schemaVersion": 1, "owner": "o", "generation": "g", "enabled": true,
            "command": command, "args": ["a"], "env": {}, "cwd": cwd});
        let parsed = validate(&legacy).unwrap();
        assert_eq!(parsed.legacy.as_ref().unwrap().args, ["a"]);
        assert_eq!(serde_json::from_slice::<Value>(&encode(&parsed).unwrap()).unwrap(), legacy);
        let mut relative = legacy.clone();
        relative["command"] = json!("node");
        assert!(validate(&relative).is_none());
    }

    // native-client-descriptor.test.cjs: "invalid, oversized, linked, or nonprivate descriptors are preserved".
    #[test]
    fn an_unreadable_descriptor_is_an_error_and_never_an_empty_snapshot() {
        let dir = temp();
        let path = dir.path().join("ai-clients").join("launch.json");
        assert!(load(&HostDescriptorFiles, &path).unwrap().value.is_none());
        fs::create_dir(path.parent().unwrap()).unwrap();
        write_private(&path, b"{");
        assert_eq!(
            load(&HostDescriptorFiles, &path).err().as_deref(),
            Some("invalid managed launch descriptor")
        );
        write_private(&path, &vec![b' '; MANAGED_DESCRIPTOR_LIMIT + 1]);
        assert!(load(&HostDescriptorFiles, &path).err().unwrap().contains("256 KiB"));
    }

    // native-client-descriptor.test.cjs: "native publication cannot overwrite a competing descriptor owner".
    #[test]
    fn a_write_against_a_changed_snapshot_is_refused() {
        let dir = temp();
        let path = dir.path().join("ai-clients").join("launch.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let first = load(&HostDescriptorFiles, &path).unwrap();
        first.write(&HostDescriptorFiles, &path, &v2()).unwrap();
        let stale = first;
        let mut other = v2();
        other.owner = "someone-else".into();
        let current = load(&HostDescriptorFiles, &path).unwrap();
        current.write(&HostDescriptorFiles, &path, &other).unwrap();
        let error = stale.write(&HostDescriptorFiles, &path, &v2()).unwrap_err();
        assert!(error.contains("changed"), "{error}");
        assert_eq!(load(&HostDescriptorFiles, &path).unwrap().value.unwrap().owner, "someone-else");
    }

    struct Recording(Mutex<Vec<String>>);

    impl DescriptorFiles for Recording {
        fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String> {
            self.0.lock().unwrap().push("read".into());
            HostDescriptorFiles.read(path)
        }
        fn write(&self, path: &Path, s: Option<&[u8]>, u: &[u8], m: u32) -> Result<(), String> {
            self.0.lock().unwrap().push("write".into());
            HostDescriptorFiles.write(path, s, u, m)
        }
    }

    #[test]
    fn the_descriptor_files_trait_is_the_only_way_to_the_disk() {
        let dir = temp();
        let path = dir.path().join("ai-clients").join("launch.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let files = Recording(Mutex::new(Vec::new()));
        let loaded = load(&files, &path).unwrap();
        loaded.write(&files, &path, &v2()).unwrap();
        assert_eq!(*files.0.lock().unwrap(), ["read", "write"]);
    }

    #[test]
    fn registrations_use_absolute_stable_paths_below_ai_clients() {
        let dir = temp();
        let paths = Paths::new(dir.path());
        let registration = paths.registration();
        assert_eq!(Path::new(&registration.command), paths.native);
        assert_eq!(registration.args, ["--managed", &paths.descriptor.to_string_lossy()]);
        let legacy = paths.legacy_registration();
        assert!(legacy.args[0].ends_with("launcher.cjs"));
        assert!(Path::new(&legacy.command).starts_with(paths.descriptor.parent().unwrap()));
    }

    // native-client-descriptor.test.cjs: "a launch that is not the native runtime is never installed or registered".
    #[test]
    fn a_foreign_executable_is_never_installed() {
        let dir = temp();
        let descriptor = dir.path().join("ai-clients").join("launch.json");
        fs::create_dir(descriptor.parent().unwrap()).unwrap();
        let foreign = dir.path().join("node");
        fs::write(&foreign, b"not the runtime").unwrap();
        let error = install_runtime(&foreign, &descriptor, "g").unwrap_err();
        assert!(error.contains("native runtime"), "{error}");
        assert!(install_runtime(&dir.path().join("missing"), &descriptor, "g").is_err());
        assert_eq!(fs::read_dir(descriptor.parent().unwrap()).unwrap().count(), 0);
    }
}
