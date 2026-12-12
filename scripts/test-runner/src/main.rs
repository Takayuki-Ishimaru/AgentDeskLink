//! The regression test entry point. It needs Rust and nothing else.
//!
//! Runs `cargo test --locked` for every Rust crate in `native/*` and `scripts/*` in a fixed order,
//! then the type check of the shim and the formatting check, optionally followed by the
//! Chromium-bound (`#[ignore]`d) browser tests and the test in a real VS Code, and exits non-zero
//! when any step fails. Run it from the repository root:
//!
//!   cargo adl-test [OPTIONS]
//!   cargo run --locked --manifest-path scripts/test-runner/Cargo.toml -- [OPTIONS]
//!
//! There are no JavaScript tests. The extension's logic is the sidecar
//! (`native/agentdesklink/src/extension_host`), whose tests are part of the
//! `native/agentdesklink` steps; the panel script runs in a real Chromium (`panel_webview`), and
//! the shim runs in a real VS Code (`vscode_host`, with `--vscode-archive`).
//!
//! With `--deny-node` the run proves that nothing reaches for Node.js: the programs `node`, `npm`
//! and `npx` are replaced, first on `PATH`, by stand-ins that record the call and fail, and the
//! checkout is searched for what would bring Node.js back (see [`node_free_violations`]).

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

const USAGE: &str = "Usage: test-runner [--project ROOT] [--chromium EXECUTABLE] [--public-origin URL] [--display]
                   [--test-threads N] [--only NAME]... [--skip NAME]... [--fail-fast] [--chromium-only] [--list]
                   [--deny-node] [--offline] [--vscode-archive VSIX]
                   [--live [--live-filter NAME]]

  --project ROOT         repository root (default: the checkout containing this tool)
  --chromium EXECUTABLE  run the Chromium-bound tests too; sets ADL_TEST_CHROMIUM and
                         ADL_NATIVE_TEST_CHROMIUM (already exported values are used when omitted)
  --public-origin URL    also run the tests that need a public HTTPS origin (ADL_NATIVE_TEST_PUBLIC_ORIGIN)
  --display              also run the visible-window tests (needs an isolated X display, e.g. xvfb-run)
  --test-threads N       test threads for every step (default: cargo's for plain steps; 1 for the
                         Chromium steps on Windows and macOS, 4 on Linux)
  --only / --skip NAME   select steps by name: a crate directory name (engine-core, agentdesklink,
                         native-vsix, ...) or one of typecheck-shim, format-check, vscode-host
  --fail-fast            stop at the first failing step
  --deny-node            fail if anything starts node, npm or npx, or if the checkout holds what
                         would need them (a lock file, npm scripts, other JavaScript, setup-node)
  --offline              skip the two steps that download a pinned tool on first use
                         (typecheck-shim, format-check)
  --vscode-archive VSIX  also run the packaged extension in a real VS Code (downloads the pinned
                         VS Code on first use; on Linux without a display it uses xvfb-run)
  --live                 only run the public-site acceptance tests (needs network and a Chromium;
                         sets ADL_LIVE_SITES=1); --live-filter narrows them (e.g. github, python_docs)
  --chromium-only        skip the plain steps and run only the Chromium-bound ones
  --list                 print the plan and exit";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Host {
    Windows,
    Macos,
    Linux,
    Other,
}

impl Host {
    fn current() -> Self {
        match env::consts::OS {
            "windows" => Self::Windows,
            "macos" => Self::Macos,
            "linux" => Self::Linux,
            _ => Self::Other,
        }
    }

    /// Desktop runners cannot keep several Chromium-heavy test files within the same action
    /// deadlines, so Windows and macOS serialize them; Linux keeps four workers.
    fn chromium_threads(self) -> u32 {
        match self {
            Self::Windows | Self::Macos => 1,
            _ => 4,
        }
    }
}

/// One crate and the hosts on which its plain tests run.
struct Krate {
    dir: &'static str,
    hosts: &'static [Host],
}

const ALL: &[Host] = &[Host::Windows, Host::Macos, Host::Linux, Host::Other];

/// Fixed order: tooling first, then the protocol and pure crates, then the browser stack and the
/// server (with the sidecar), then the platform helpers that only build on their own operating
/// system.
const CRATES: &[Krate] = &[
    Krate { dir: "scripts/test-runner", hosts: ALL },
    Krate { dir: "scripts/typecheck", hosts: ALL },
    Krate { dir: "scripts/format", hosts: ALL },
    Krate { dir: "scripts/startup-benchmark", hosts: ALL },
    Krate { dir: "scripts/acceptance", hosts: ALL },
    Krate { dir: "scripts/native-vsix", hosts: ALL },
    Krate { dir: "native/mcp-protocol", hosts: ALL },
    Krate { dir: "native/visual-codec", hosts: ALL },
    Krate { dir: "native/engine-core", hosts: ALL },
    Krate { dir: "native/browser-runtime", hosts: ALL },
    Krate { dir: "native/chromium-driver", hosts: ALL },
    Krate { dir: "native/extension-core", hosts: ALL },
    Krate { dir: "native/agentdesklink", hosts: ALL },
    Krate { dir: "native/windows-uia-cpp/rust", hosts: &[Host::Windows] },
    Krate { dir: "native/macos-ax/rust", hosts: &[Host::Macos] },
    Krate { dir: "native/linux-atspi-rs", hosts: &[Host::Linux] },
];

/// The sidecar's integration suites. They are part of the plain `native/agentdesklink` step; this
/// list exists so that a suite cannot be dropped from the crate without the runner's own test
/// noticing (`the_sidecar_suites_exist`).
#[cfg(test)]
const SIDECAR_SUITES: &[&str] = &[
    "extension_host_wire",
    "extension_host_provider",
    "extension_host_approval",
    "extension_host_clients",
    "extension_host_updates",
    "approval_host",
    "panel_webview",
];

/// Chromium-bound steps: the crate, its test targets (empty means every target), the tests that
/// need a display and the tests that need a public origin.
struct ChromiumStep {
    dir: &'static str,
    targets: &'static [&'static str],
    display: &'static [&'static str],
    public: &'static [&'static str],
}

const CHROMIUM: &[ChromiumStep] = &[
    ChromiumStep {
        dir: "native/chromium-driver",
        targets: &[],
        display: &["visible_xvfb", "manual_visible_handoff"],
        public: &[],
    },
    ChromiumStep {
        dir: "native/agentdesklink",
        targets: &[
            "stdio",
            "act_schema_stdio",
            "browser_gesture",
            "held_write_stdio",
            "warnings_stdio",
            "cross_origin_stdio",
            "frames_stdio",
            "no_content_forms_stdio",
            "guarded_input_stdio",
            // The settings panel: its markup and `media/settings.js` in a real page.
            "panel_webview",
        ],
        display: &["visible_native_browser_opens_scoped_window_from_config", "native_visible_handoff_needs_approval"],
        public: &[
            "native_public_https",
            "default_grants_open_an_unregistered_public_https_page",
            "standard_hover_works_on_a_public_https_page",
        ],
    },
];

/// The programs `--deny-node` replaces.
const DENIED: [&str; 3] = ["node", "npm", "npx"];
const DENY_LOG: &str = "ADL_DENY_NODE_LOG";
/// Exit code of a stand-in: unusual enough to be recognised in a failing step's output.
const DENIED_EXIT: u8 = 97;

#[derive(Default)]
struct Options {
    project: Option<PathBuf>,
    chromium: Option<PathBuf>,
    public_origin: Option<String>,
    display: bool,
    threads: Option<u32>,
    only: Vec<String>,
    skip: Vec<String>,
    fail_fast: bool,
    list: bool,
    chromium_only: bool,
    live: bool,
    live_filter: Option<String>,
    deny_node: bool,
    offline: bool,
    vscode_archive: Option<PathBuf>,
}

fn parse(args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let mut args = args;
    let mut options = Options::default();
    while let Some(flag) = args.next() {
        let flag = flag.into_string().map_err(|_| USAGE.to_owned())?;
        let mut value = |name: &str| {
            args.next()
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "--project" => options.project = Some(value("--project")?.into()),
            "--chromium" => options.chromium = Some(value("--chromium")?.into()),
            "--public-origin" => options.public_origin = Some(value("--public-origin")?),
            "--test-threads" => {
                options.threads = Some(
                    value("--test-threads")?
                        .parse()
                        .ok()
                        .filter(|threads| *threads > 0)
                        .ok_or_else(|| format!("--test-threads needs a positive number\n{USAGE}"))?,
                )
            }
            "--only" => options.only.push(value("--only")?),
            "--skip" => options.skip.push(value("--skip")?),
            "--vscode-archive" => options.vscode_archive = Some(value("--vscode-archive")?.into()),
            "--display" => options.display = true,
            "--fail-fast" => options.fail_fast = true,
            "--list" => options.list = true,
            "--chromium-only" => options.chromium_only = true,
            "--deny-node" => options.deny_node = true,
            "--offline" => options.offline = true,
            "--live" => options.live = true,
            "--live-filter" => options.live_filter = Some(value("--live-filter")?),
            "-h" | "--help" => return Err(USAGE.to_owned()),
            _ => return Err(format!("unknown argument {flag}\n{USAGE}")),
        }
    }
    Ok(options)
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Kind {
    /// `cargo test --locked --no-fail-fast --manifest-path <dir>/Cargo.toml <args>`
    Test,
    /// `cargo run --locked --manifest-path <dir>/Cargo.toml -- <args>`
    Run,
}

#[derive(Debug, PartialEq, Eq)]
struct Step {
    label: String,
    dir: &'static str,
    kind: Kind,
    args: Vec<String>,
    /// Extra environment of this step only.
    env: Vec<(&'static str, String)>,
}

impl Step {
    fn test(label: String, dir: &'static str, args: Vec<String>) -> Self {
        Self { label, dir, kind: Kind::Test, args, env: Vec::new() }
    }

    fn command_line(&self) -> String {
        let head = match self.kind {
            Kind::Test => format!("cargo test --locked --no-fail-fast --manifest-path {}/Cargo.toml", self.dir),
            Kind::Run => format!("cargo run --locked --manifest-path {}/Cargo.toml --", self.dir),
        };
        format!("{head} {}", self.args.join(" ")).trim_end().to_owned()
    }
}

/// `name` is a crate directory (or its last meaningful part) or the name of a tool step.
fn selected(name: &str, options: &Options) -> bool {
    let short = name.rsplit('/').find(|part| *part != "rust").unwrap_or(name);
    let matches = |names: &[String]| names.iter().any(|candidate| candidate == short || candidate == name);
    (options.only.is_empty() || matches(&options.only)) && !matches(&options.skip)
}

fn libtest(threads: Option<u32>, extra: &[String]) -> Vec<String> {
    let mut tail: Vec<String> = Vec::new();
    if let Some(threads) = threads {
        tail.push(format!("--test-threads={threads}"));
    }
    tail.extend(extra.iter().cloned());
    let mut args = Vec::new();
    if !tail.is_empty() {
        args.push("--".to_owned());
        args.extend(tail);
    }
    args
}

fn plan(host: Host, options: &Options, with_chromium: bool, root: &Path) -> Vec<Step> {
    let mut steps = Vec::new();
    if options.live {
        let filter: Vec<String> = options.live_filter.iter().cloned().collect();
        steps.push(Step::test(
            "native/agentdesklink (public-site acceptance)".to_owned(),
            "native/agentdesklink",
            [vec!["--test".to_owned(), "live_sites".to_owned()], libtest(Some(1), &["--ignored".to_owned()])]
                .concat()
                .into_iter()
                .chain(filter)
                .collect(),
        ));
        return steps;
    }
    for krate in CRATES.iter().filter(|_| !options.chromium_only) {
        if krate.hosts.contains(&host) && selected(krate.dir, options) {
            steps.push(Step::test(format!("{} (cargo test)", krate.dir), krate.dir, libtest(options.threads, &[])));
        }
    }
    if !options.chromium_only {
        // The two checks that are not `cargo test`. Each downloads one pinned, digest-checked
        // tool on first use (type declarations and the compiler; Biome) and caches it.
        if !options.offline && selected("typecheck-shim", options) {
            steps.push(Step {
                label: "typecheck-shim (type check of src/extension/shim.cts)".to_owned(),
                dir: "scripts/typecheck",
                kind: Kind::Run,
                args: vec!["--project".to_owned(), root.display().to_string(), "--reference".to_owned()],
                env: Vec::new(),
            });
        }
        if selected("format-check", options) {
            steps.push(Step {
                label: "format-check (biome.json is the expected one)".to_owned(),
                dir: "scripts/format",
                kind: Kind::Run,
                args: vec!["check-config".to_owned()],
                env: Vec::new(),
            });
            if !options.offline {
                steps.push(Step {
                    label: "format-check (the remaining JavaScript and TypeScript)".to_owned(),
                    dir: "scripts/format",
                    kind: Kind::Run,
                    args: vec!["check".to_owned()],
                    env: Vec::new(),
                });
            }
        }
    }
    if with_chromium {
        let threads = options.threads.unwrap_or(host.chromium_threads());
        for step in CHROMIUM {
            if !selected(step.dir, options) {
                continue;
            }
            let mut args: Vec<String> = Vec::new();
            if step.targets.is_empty() {
                args.push("--tests".to_owned());
            } else {
                for target in step.targets {
                    args.extend(["--test".to_owned(), (*target).to_owned()]);
                }
            }
            let mut extra = vec!["--include-ignored".to_owned()];
            if !options.display {
                extra.extend(step.display.iter().flat_map(|name| ["--skip".to_owned(), (*name).to_owned()]));
            }
            if options.public_origin.is_none() {
                extra.extend(step.public.iter().flat_map(|name| ["--skip".to_owned(), (*name).to_owned()]));
            }
            args.extend(libtest(Some(threads), &extra));
            steps.push(Step::test(format!("{} (Chromium tests, {threads} thread(s))", step.dir), step.dir, args));
        }
    }
    if let Some(archive) = options.vscode_archive.as_ref().filter(|_| selected("vscode-host", options)) {
        steps.push(Step {
            label: "vscode-host (the packaged extension in a real VS Code)".to_owned(),
            dir: "scripts/native-vsix",
            kind: Kind::Test,
            args: [vec!["--test".to_owned(), "vscode_host".to_owned()], libtest(Some(1), &["--ignored".to_owned()])]
                .concat(),
            env: vec![("ADL_VSIX_SMOKE_ARCHIVE", archive.display().to_string())],
        });
    }
    steps
}

fn root_of(options: &Options) -> Result<PathBuf, String> {
    let root = match &options.project {
        Some(path) => path.clone(),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
    };
    let root = root.canonicalize().map_err(|error| format!("{}: {error}", root.display()))?;
    let root = plain_path(root);
    if !root.join("package.json").is_file() || !root.join("native").is_dir() {
        return Err(format!("{} is not the AgentDeskLink checkout", root.display()));
    }
    Ok(root)
}

/// `canonicalize` yields a verbatim `\\?\C:\...` path on Windows. Cargo exports it as
/// `CARGO_MANIFEST_DIR`, where tests that append `/../..` to it then fail with an invalid file name.
fn plain_path(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

fn chromium_path(options: &Options) -> Option<PathBuf> {
    options
        .chromium
        .clone()
        .or_else(|| env::var_os("ADL_TEST_CHROMIUM").map(PathBuf::from))
        .or_else(|| env::var_os("ADL_NATIVE_TEST_CHROMIUM").map(PathBuf::from))
        .filter(|path| !path.as_os_str().is_empty())
}

// ---------------------------------------------------------------------------------------------
// --deny-node
// ---------------------------------------------------------------------------------------------

/// When this executable runs under the name of a denied program it is one of the stand-ins that
/// `--deny-node` put on `PATH`: it records the call and fails.
fn denied_program() -> Option<String> {
    let name = env::args_os().next()?;
    let stem = Path::new(&name).file_stem()?.to_str()?.to_ascii_lowercase();
    DENIED.contains(&stem.as_str()).then_some(stem)
}

fn record_denied(program: &str) -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let line = format!("{program} {}", arguments.join(" "));
    eprintln!(
        "test-runner --deny-node: `{}` was started. Node.js and npm are not part of this project.",
        line.trim_end()
    );
    if let Some(log) = env::var_os(DENY_LOG) {
        use std::io::Write;
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(file, "{}", line.trim_end());
        }
    }
    ExitCode::from(DENIED_EXIT)
}

/// A directory with stand-ins for `node`, `npm` and `npx`, to be put first on `PATH`.
struct DenyNode {
    dir: PathBuf,
    log: PathBuf,
}

impl DenyNode {
    fn install() -> Result<Self, String> {
        let dir = env::temp_dir().join(format!("adl-deny-node-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let this = env::current_exe().map_err(|error| format!("cannot locate the test runner: {error}"))?;
        for program in DENIED {
            let stand_in = dir.join(format!("{program}{}", env::consts::EXE_SUFFIX));
            fs::copy(&this, &stand_in).map_err(|error| format!("{}: {error}", stand_in.display()))?;
            if cfg!(windows) {
                // What a shell runs for `npm` on Windows is `npm.cmd`.
                let script = format!(
                    "@echo off\r\necho test-runner --deny-node: {program} %* was started. 1>&2\r\nif defined {DENY_LOG} echo {program} %*>>\"%{DENY_LOG}%\"\r\nexit /b {DENIED_EXIT}\r\n"
                );
                let path = dir.join(format!("{program}.cmd"));
                fs::write(&path, script).map_err(|error| format!("{}: {error}", path.display()))?;
            }
        }
        let log = dir.join("invocations.log");
        Ok(Self { dir, log })
    }

    /// `PATH` with the stand-ins first.
    fn path(&self) -> Result<OsString, String> {
        let existing = env::var_os("PATH").unwrap_or_default();
        env::join_paths(std::iter::once(self.dir.clone()).chain(env::split_paths(&existing)))
            .map_err(|error| format!("cannot extend PATH: {error}"))
    }

    fn invocations(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }
}

impl Drop for DenyNode {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The script files that remain, each for a reason no Rust code can take over:
/// VS Code loads the shim into its own extension host, the webview runs the panel script, the
/// page-injected scripts run inside the pages Chromium shows, and the test entry runs inside the
/// VS Code under test. None of them is run by a Node.js that the project installs.
const SCRIPT_FILES: &[&str] = &[
    "src/extension/shim.cts",
    "media/settings.js",
    "tests/vscode/host-entry.cjs",
    "native/chromium-driver/src/control_facts.js",
    "native/chromium-driver/src/dom_interaction.js",
    "native/chromium-driver/src/dom_reveal.js",
    "native/chromium-driver/src/drag_guard.js",
    "native/chromium-driver/src/gesture_probe.js",
    "native/chromium-driver/src/scroll.js",
    "native/chromium-driver/src/scroll_region.js",
];

const SCRIPT_EXTENSIONS: &[&str] = &["js", "cjs", "mjs", "ts", "cts", "mts", "jsx", "tsx"];

/// Files of the npm tooling. `node_modules` itself is ignored by Git and not searched: a leftover
/// directory is not used by anything once these are gone.
const NPM_FILES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    ".npmrc",
    ".nvmrc",
    ".node-version",
    ".prettierrc",
    ".prettierrc.json",
    ".prettierignore",
];

/// Generated, vendored or local-only directories (the same ones `.gitignore` names).
fn skipped_directory(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | "artifacts" | "dist" | "runtime" | "coverage" | ".claude" | ".tokenlighten"
            | "build" | "bin" | "obj" | "__pycache__"
    ) || name.starts_with("build-")
        || name.starts_with(".runtime-")
        || name.starts_with("runtime.")
}

fn walk(root: &Path, relative: &Path, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(root.join(relative)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = relative.join(name);
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if !skipped_directory(name) {
                walk(root, &path, found);
            }
        } else {
            found.push(path.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// What in the checkout would need Node.js or npm, one line per finding. Empty when the project
/// is free of them: no npm tooling file, no script file beyond [`SCRIPT_FILES`], a `package.json`
/// that is only the extension manifest, and no workflow that installs or runs Node.js.
fn node_free_violations(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    walk(root, Path::new(""), &mut files);
    files.sort();
    let mut found = Vec::new();
    for file in &files {
        let name = file.rsplit('/').next().unwrap_or(file);
        let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
        if NPM_FILES.contains(&name) || name.starts_with("esbuild.") {
            found.push(format!("{file}: a file of the npm tooling"));
        } else if SCRIPT_EXTENSIONS.contains(&extension) && !SCRIPT_FILES.contains(&file.as_str()) {
            found.push(format!("{file}: a script file that is not one of the {} that remain", SCRIPT_FILES.len()));
        }
    }
    for wanted in SCRIPT_FILES {
        if !files.iter().any(|file| file == wanted) {
            found.push(format!("{wanted}: listed as a remaining script file but missing"));
        }
    }
    match fs::read_to_string(root.join("package.json")) {
        Ok(text) => {
            // The manifest is not parsed (this tool has no dependency): its top-level keys
            // are the only ones indented by two spaces.
            for key in ["scripts", "dependencies", "devDependencies", "optionalDependencies", "overrides", "type", "bin"] {
                if text.lines().any(|line| line.starts_with(&format!("  \"{key}\":"))) {
                    found.push(format!("package.json: has \"{key}\"; it is only the extension manifest"));
                }
            }
            if text.contains("\"node\":") {
                found.push("package.json: names a Node.js engine".to_owned());
            }
        }
        Err(error) => found.push(format!("package.json: {error}")),
    }
    for file in files.iter().filter(|file| file.starts_with(".github/")) {
        let Ok(text) = fs::read_to_string(root.join(file)) else { continue };
        for (number, line) in text.lines().enumerate() {
            if ["npm ", "npx ", "node ", "setup-node"].iter().any(|needle| line.contains(needle)) {
                found.push(format!("{file}:{}: {}", number + 1, line.trim()));
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------------------------

struct Run<'a> {
    root: &'a Path,
    chromium: Option<&'a Path>,
    options: &'a Options,
    deny: Option<&'a DenyNode>,
}

fn run(step: &Step, context: &Run<'_>) -> bool {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.current_dir(context.root);
    let manifest = context.root.join(step.dir).join("Cargo.toml");
    match step.kind {
        Kind::Test => {
            command.args(["test", "--locked", "--no-fail-fast", "--manifest-path"]).arg(manifest).args(&step.args);
        }
        Kind::Run => {
            command.args(["run", "--locked", "--manifest-path"]).arg(manifest).arg("--").args(&step.args);
        }
    }
    command.envs(step.env.iter().map(|(key, value)| (*key, value)));
    if let Some(chromium) = context.chromium {
        command.env("ADL_TEST_CHROMIUM", chromium).env("ADL_NATIVE_TEST_CHROMIUM", chromium);
    }
    if context.options.live {
        command.env("ADL_LIVE_SITES", "1");
    }
    if let Some(origin) = &context.options.public_origin {
        command.env("ADL_NATIVE_TEST_PUBLIC_ORIGIN", origin);
    }
    if let Some(deny) = context.deny {
        match deny.path() {
            Ok(path) => {
                command.env("PATH", path).env(DENY_LOG, &deny.log);
            }
            Err(message) => {
                eprintln!("{message}");
                return false;
            }
        }
    }
    match command.status() {
        Ok(status) => status.success(),
        Err(error) => {
            eprintln!("could not start cargo: {error}");
            false
        }
    }
}

fn main() -> ExitCode {
    if let Some(program) = denied_program() {
        return record_denied(&program);
    }
    let options = match parse(env::args_os().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let root = match root_of(&options) {
        Ok(root) => root,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let host = Host::current();
    let chromium = chromium_path(&options);
    if let Some(path) = &chromium {
        if !path.is_file() {
            eprintln!("Chromium executable not found: {}", path.display());
            return ExitCode::from(2);
        }
    }
    if options.live && chromium.is_none() {
        eprintln!("--live needs --chromium (or ADL_NATIVE_TEST_CHROMIUM)");
        return ExitCode::from(2);
    }
    if let Some(archive) = &options.vscode_archive {
        if !archive.is_file() {
            eprintln!("VSIX not found: {}", archive.display());
            return ExitCode::from(2);
        }
    }
    let steps = plan(host, &options, chromium.is_some(), &root);
    if steps.is_empty() {
        eprintln!("No test steps selected");
        return ExitCode::from(2);
    }
    eprintln!(
        "Test runner: {:?}, {} step(s), Chromium {}{}",
        host,
        steps.len(),
        chromium
            .as_ref()
            .map_or("not configured (browser tests skipped)".to_owned(), |path| path.display().to_string()),
        if options.deny_node { ", node/npm/npx denied" } else { "" }
    );
    if options.list {
        for step in &steps {
            println!("{}: {}", step.label, step.command_line());
        }
        return ExitCode::SUCCESS;
    }
    let mut failed = Vec::new();
    let deny = if options.deny_node {
        let violations = node_free_violations(&root);
        eprintln!("\n=== deny-node (the checkout needs no Node.js) ===");
        for line in &violations {
            eprintln!("  {line}");
        }
        eprintln!("--- deny-node (checkout): {}", if violations.is_empty() { "ok" } else { "FAILED" });
        if !violations.is_empty() {
            failed.push("deny-node (the checkout needs no Node.js)".to_owned());
        }
        match DenyNode::install() {
            Ok(deny) => Some(deny),
            Err(message) => {
                eprintln!("{message}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let context = Run { root: &root, chromium: chromium.as_deref(), options: &options, deny: deny.as_ref() };
    let total = steps.len() + usize::from(options.deny_node) * 2;
    for step in &steps {
        if options.fail_fast && !failed.is_empty() {
            break;
        }
        eprintln!("\n=== {} ===", step.label);
        let started = Instant::now();
        let ok = run(step, &context);
        eprintln!("--- {}: {} in {:.1}s", step.label, if ok { "ok" } else { "FAILED" }, started.elapsed().as_secs_f64());
        if !ok {
            failed.push(step.label.clone());
        }
    }
    if let Some(deny) = &deny {
        let invocations = deny.invocations();
        eprintln!("\n=== deny-node (nothing started node, npm or npx) ===");
        for line in &invocations {
            eprintln!("  started: {line}");
        }
        eprintln!("--- deny-node (invocations): {}", if invocations.is_empty() { "ok" } else { "FAILED" });
        if !invocations.is_empty() {
            failed.push(format!("deny-node ({} invocation(s) of node, npm or npx)", invocations.len()));
        }
    }
    if failed.is_empty() {
        eprintln!("\nAll {total} step(s) passed");
        ExitCode::SUCCESS
    } else {
        eprintln!("\n{} of {total} step(s) failed:", failed.len());
        for label in &failed {
            eprintln!("  {label}");
        }
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Options {
        parse(args.iter().map(OsString::from)).unwrap()
    }

    fn repository() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn plan_for(host: Host, args: &[&str], with_chromium: bool) -> Vec<Step> {
        plan(host, &options(args), with_chromium, Path::new("/repo"))
    }

    fn tests_of(steps: &[Step]) -> Vec<&'static str> {
        steps.iter().filter(|step| step.label.ends_with("(cargo test)")).map(|step| step.dir).collect()
    }

    #[test]
    fn plain_plan_is_fixed_and_platform_filtered() {
        let linux = plan_for(Host::Linux, &[], false);
        let names = tests_of(&linux);
        assert_eq!(names.first(), Some(&"scripts/test-runner"));
        assert_eq!(names.last(), Some(&"native/linux-atspi-rs"));
        assert!(!names.contains(&"native/windows-uia-cpp/rust") && !names.contains(&"native/macos-ax/rust"));
        assert!(tests_of(&plan_for(Host::Windows, &[], false)).contains(&"native/windows-uia-cpp/rust"));
        assert!(tests_of(&plan_for(Host::Macos, &[], false)).contains(&"native/macos-ax/rust"));
        assert!(linux.iter().filter(|step| step.kind == Kind::Test).all(|step| step.args.is_empty()));
        // Every tooling crate is tested, and the retired packager is gone.
        for dir in ["scripts/typecheck", "scripts/format", "scripts/acceptance", "scripts/native-vsix", "scripts/startup-benchmark"] {
            assert!(names.contains(&dir), "{dir}");
        }
        assert!(!names.iter().any(|dir| dir.contains("beta-archive")));
    }

    #[test]
    fn every_listed_crate_exists_and_every_crate_is_listed() {
        let root = repository();
        for krate in CRATES {
            assert!(root.join(krate.dir).join("Cargo.toml").is_file(), "{} has no Cargo.toml", krate.dir);
        }
        // A new crate under scripts/ or native/ must be added to the plan (or it is never tested).
        for parent in ["scripts", "native"] {
            for entry in fs::read_dir(root.join(parent)).unwrap().flatten() {
                let name = entry.file_name().into_string().unwrap();
                let dir = format!("{parent}/{name}");
                let nested = format!("{dir}/rust");
                for candidate in [dir, nested] {
                    if root.join(&candidate).join("Cargo.toml").is_file() {
                        assert!(CRATES.iter().any(|krate| krate.dir == candidate), "{candidate} is not in the plan");
                    }
                }
            }
        }
    }

    #[test]
    fn the_sidecar_suites_exist() {
        let tests = repository().join("native/agentdesklink/tests");
        for suite in SIDECAR_SUITES {
            assert!(tests.join(format!("{suite}.rs")).is_file(), "{suite}");
        }
        let chromium = CHROMIUM.iter().find(|step| step.dir == "native/agentdesklink").unwrap();
        for target in chromium.targets {
            assert!(tests.join(format!("{target}.rs")).is_file(), "{target}");
        }
        assert!(chromium.targets.contains(&"panel_webview"));
        assert!(repository().join("scripts/native-vsix/tests/vscode_host.rs").is_file());
    }

    #[test]
    fn the_tool_steps_follow_the_tests_and_can_be_skipped() {
        let steps = plan_for(Host::Linux, &[], false);
        let labels: Vec<&str> = steps.iter().map(|step| step.label.as_str()).collect();
        let position = |prefix: &str| labels.iter().position(|label| label.starts_with(prefix)).unwrap();
        assert!(position("typecheck-shim") > position("native/linux-atspi-rs"));
        let typecheck = &steps[position("typecheck-shim")];
        assert_eq!(typecheck.command_line(), "cargo run --locked --manifest-path scripts/typecheck/Cargo.toml -- --project /repo --reference");
        let format: Vec<String> =
            steps.iter().filter(|step| step.label.starts_with("format-check")).map(Step::command_line).collect();
        assert_eq!(
            format,
            [
                "cargo run --locked --manifest-path scripts/format/Cargo.toml -- check-config",
                "cargo run --locked --manifest-path scripts/format/Cargo.toml -- check",
            ]
        );
        let offline = plan_for(Host::Linux, &["--offline"], false);
        let runs: Vec<String> = offline.iter().filter(|step| step.kind == Kind::Run).map(Step::command_line).collect();
        assert_eq!(runs, ["cargo run --locked --manifest-path scripts/format/Cargo.toml -- check-config"]);
        let skipped = plan_for(Host::Linux, &["--skip", "typecheck-shim", "--skip", "format-check"], false);
        assert!(skipped.iter().all(|step| step.kind == Kind::Test));
        let only = plan_for(Host::Linux, &["--only", "format-check"], false);
        assert!(only.iter().all(|step| step.label.starts_with("format-check")) && only.len() == 2);
        assert!(plan_for(Host::Linux, &["--chromium-only"], true).iter().all(|step| step.label.contains("Chromium")));
    }

    #[test]
    fn chromium_steps_follow_the_host_thread_policy_and_skip_special_tests() {
        let windows = plan_for(Host::Windows, &[], true);
        let step = windows
            .iter()
            .find(|step| step.label.contains("Chromium") && step.dir == "native/agentdesklink")
            .unwrap();
        assert!(step.args.contains(&"--test-threads=1".to_owned()));
        assert!(step.args.contains(&"--include-ignored".to_owned()));
        assert!(step.args.windows(2).any(|pair| pair == ["--skip", "native_public_https"]));
        assert!(step.args.windows(2).any(|pair| pair == ["--skip", "standard_hover_works_on_a_public_https_page"]));
        assert!(step.args.windows(2).any(|pair| pair == ["--test", "panel_webview"]));
        let linux = plan_for(
            Host::Linux,
            &["--test-threads", "2", "--display", "--public-origin", "https://example.com"],
            true,
        );
        let step = linux
            .iter()
            .find(|step| step.label.contains("Chromium") && step.dir == "native/chromium-driver")
            .unwrap();
        assert!(step.args.contains(&"--test-threads=2".to_owned()));
        assert!(!step.args.contains(&"--skip".to_owned()));
        let public = linux
            .iter()
            .find(|step| step.label.contains("Chromium") && step.dir == "native/agentdesklink")
            .unwrap();
        assert!(!public.args.windows(2).any(|pair| pair == ["--skip", "standard_hover_works_on_a_public_https_page"]));
        let default_linux = plan_for(Host::Linux, &[], true);
        assert!(default_linux.iter().any(|step| step.args.contains(&"--test-threads=4".to_owned())));
    }

    #[test]
    fn the_vscode_step_runs_only_when_an_archive_is_given() {
        assert!(!plan_for(Host::Linux, &[], true).iter().any(|step| step.label.starts_with("vscode-host")));
        let steps = plan_for(Host::Windows, &["--vscode-archive", "component.vsix"], false);
        let step = steps.last().unwrap();
        assert!(step.label.starts_with("vscode-host"));
        assert_eq!(
            step.command_line(),
            "cargo test --locked --no-fail-fast --manifest-path scripts/native-vsix/Cargo.toml --test vscode_host -- --test-threads=1 --ignored"
        );
        assert_eq!(step.env, [("ADL_VSIX_SMOKE_ARCHIVE", "component.vsix".to_owned())]);
        let skipped = plan_for(Host::Windows, &["--vscode-archive", "component.vsix", "--skip", "vscode-host"], false);
        assert!(!skipped.iter().any(|step| step.label.starts_with("vscode-host")));
    }

    #[test]
    fn only_and_skip_select_by_crate_name() {
        let selected_plan = plan_for(
            Host::Linux,
            &["--only", "engine-core", "--only", "agentdesklink", "--skip", "agentdesklink"],
            false,
        );
        assert_eq!(selected_plan.iter().map(|step| step.dir).collect::<Vec<_>>(), ["native/engine-core"]);
        let macos = plan_for(Host::Macos, &["--only", "macos-ax"], false);
        assert_eq!(macos.len(), 1);
    }

    #[test]
    fn live_mode_runs_only_the_public_site_tests() {
        let live = plan_for(Host::Linux, &["--live", "--live-filter", "github"], true);
        assert_eq!(live.len(), 1);
        assert_eq!(
            live[0].args,
            ["--test", "live_sites", "--", "--test-threads=1", "--ignored", "github"]
        );
    }

    #[test]
    fn verbatim_windows_prefixes_are_removed() {
        assert_eq!(plain_path(PathBuf::from(r"\\?\C:\work\repo")), PathBuf::from(r"C:\work\repo"));
        assert_eq!(plain_path(PathBuf::from(r"\\?\UNC\host\share")), PathBuf::from(r"\\?\UNC\host\share"));
        assert_eq!(plain_path(PathBuf::from("/home/me/repo")), PathBuf::from("/home/me/repo"));
    }

    #[test]
    fn rejects_bad_arguments() {
        for args in [&["--test-threads", "0"][..], &["--bogus"], &["--chromium"], &["--only", ""], &["--vscode-archive"]] {
            assert!(parse(args.iter().map(OsString::from)).is_err(), "{args:?}");
        }
        let parsed = options(&["--deny-node", "--offline"]);
        assert!(parsed.deny_node && parsed.offline);
    }

    /// The repository itself: nothing in it needs Node.js or npm.
    #[test]
    fn the_checkout_needs_no_node() {
        let found = node_free_violations(&repository());
        assert!(found.is_empty(), "{}", found.join("\n"));
    }

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("adl-test-runner-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_checkout_search_names_each_way_node_could_come_back() {
        let root = scratch("violations");
        write(&root, "package.json", "{\n  \"name\": \"agentdesklink\",\n  \"engines\": {\n    \"vscode\": \"^1.101.0\"\n  }\n}\n");
        for file in SCRIPT_FILES {
            write(&root, file, "");
        }
        // Ignored directories are not searched.
        write(&root, "node_modules/left/index.js", "");
        write(&root, "native/agentdesklink/target/debug/build/out/generated.js", "");
        write(&root, "dist/extension/extension.cjs", "");
        write(&root, ".github/workflows/ci.yml", "steps:\n  - run: cargo test --locked\n");
        assert_eq!(node_free_violations(&root), Vec::<String>::new());

        write(&root, "package-lock.json", "{}");
        write(&root, "tools/build.mjs", "");
        write(&root, "src/extension/panel.ts", "");
        write(&root, "tests/extension/contract.test.cjs", "");
        write(&root, "esbuild.extension.mjs", "");
        write(&root, ".prettierrc.json", "{}");
        write(
            &root,
            "package.json",
            "{\n  \"name\": \"agentdesklink\",\n  \"type\": \"module\",\n  \"engines\": {\n    \"node\": \">=24\"\n  },\n  \"scripts\": {\n    \"test\": \"x\"\n  },\n  \"devDependencies\": {}\n}\n",
        );
        write(
            &root,
            ".github/workflows/ci.yml",
            "steps:\n  - uses: actions/setup-node@v4\n  - run: npm ci\n  - run: npx prettier --check .\n  - run: node --test tests\n",
        );
        fs::remove_file(root.join("media/settings.js")).unwrap();
        let found = node_free_violations(&root).join("\n");
        for expected in [
            "package-lock.json: a file of the npm tooling",
            "esbuild.extension.mjs: a file of the npm tooling",
            ".prettierrc.json: a file of the npm tooling",
            "tools/build.mjs: a script file",
            "src/extension/panel.ts: a script file",
            "tests/extension/contract.test.cjs: a script file",
            "media/settings.js: listed as a remaining script file but missing",
            "package.json: has \"scripts\"",
            "package.json: has \"devDependencies\"",
            "package.json: has \"type\"",
            "package.json: names a Node.js engine",
            ".github/workflows/ci.yml:2: - uses: actions/setup-node@v4",
            ".github/workflows/ci.yml:3: - run: npm ci",
            ".github/workflows/ci.yml:4: - run: npx prettier --check .",
            ".github/workflows/ci.yml:5: - run: node --test tests",
        ] {
            assert!(found.contains(expected), "missing {expected:?} in:\n{found}");
        }
        fs::remove_dir_all(root).unwrap();
    }
}
