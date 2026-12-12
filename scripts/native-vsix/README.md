# Verify a native VSIX component

Run the verifier from the repository root.

```sh
cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- verify agentdesklink-linux-x64-native.vsix --target linux-x64 --version 0.1.12 --require-desktop-helper
```

`verify` reads a single native component with a schema-4 runtime manifest in place. It checks the ZIP entry names, file types, size limits, product metadata, required files, and the declared SHA-256 digests of the runtime executable and any desktop helper. The JSON report includes the target, version, file count, and both verified runtime digests. `--target`, `--version`, and `--require-desktop-helper` add release expectations. The command exits nonzero on a failed check.

Linux and macOS program entries must grant their owner execute permission in the archive.

When building components with `CARGO_TARGET_DIR`, the packager places each Cargo manifest's outputs under its project-relative crate path in that cache. For example, the server builds under `$CARGO_TARGET_DIR/native/agentdesklink` and the Linux helper builds under `$CARGO_TARGET_DIR/native/linux-atspi-rs`.

`build-host-component --project .` builds the component for the current host target and writes it to `artifacts/agentdesklink-<target>-<version>-native.vsix`. It builds the host entry (`build-extension`) first. `cargo adl-package` runs it from the repository root.

`build-extension --project .` builds the VS Code host entry with Rust from one file, the shim `src/extension/shim.cts`. It strips the types and writes `dist/extension/extension.cjs` and `dist/extension/host-assets.json`, which holds the SHA-256 digest of that file. No other TypeScript is compiled and nothing is bundled. The component packager requires the index and verifies the shim against it. A component contains no other extension-host JavaScript.

The build refuses a shim that breaks its limits, and `tests/shim_limits.rs` checks the same limits on every test run:

| Limit | Value |
|---|---|
| Size | at most 400 lines |
| Modules | `vscode`, `node:child_process` and `node:path`, each loaded once by name |
| Code loading | no `eval`, `Function`, dynamic `import` or ECMAScript module syntax |
| VS Code API | exactly the members in `SHIM_API` (`src/extension_build.rs`), reached only as `vscode.<member>` |
| Commands | `executeCommand` only with the four literal commands in `SHIM_COMMANDS` |

To let the shim use another VS Code API member, add it to `SHIM_API` after checking it against the method table in `docs/EXTENSION_HOST_PROTOCOL.md`. The check reads names, so it supports review and is not a sandbox.

`assemble-universal` applies the same component checks to its inputs and compares their shared files. To exercise the native runtime from a built component or universal VSIX, pass the archive for the current host to the Rust integration test.

```sh
ADL_VSIX_SMOKE_ARCHIVE=agentdesklink-linux-x64-native.vsix \
  cargo test --locked --manifest-path scripts/native-vsix/Cargo.toml --test runtime_smoke -- --ignored --exact packaged_runtime_without_node
```

To run the packaged extension in a real VS Code, pass the same archive to the VS Code host test. It downloads VS Code 1.101.2 for the host (SHA-256 checked, cached in the temporary directory), starts it with an empty `PATH` and a private home directory, and judges the result from the sidecar trace.

```sh
ADL_VSIX_SMOKE_ARCHIVE=agentdesklink-linux-x64-native.vsix \
  cargo test --locked --manifest-path scripts/native-vsix/Cargo.toml --test vscode_host -- --ignored
```

On Windows, VS Code runs on a private desktop, so no window appears and the focus stays where it is. `ADL_VSCODE_VISIBLE=1` shows the window. Linux without a display uses `xvfb-run`. `ADL_VSCODE_DIR` names an unpacked VS Code to use instead of the download. The test asserts the wire, the MCP definition, the emergency stop and the settings panel; `ADL_VSCODE_HOST_LEVEL=wire` stops after the wire, to narrow down a failure.

`project-version --project .` prints the release version from `package.json`. CI uses it to name the platform-specific and common native VSIX files. CI builds the shared VS Code assets once, then rebuilds each platform's Rust server and helper on that platform before assembling the common VSIX.

`prepare-project-runtime --project .` builds a native runtime for the current host under `runtime/`. It uses the shared runtime preparation lock and accepts existing native and compatibility component layouts. It preserves the previous runtime when a build fails and refuses to replace a directory containing unrecognized files. A runtime directory that an earlier version prepared, with the WebAssembly modules of the retired JavaScript host, is recognised and replaced; the new one contains no such file.
