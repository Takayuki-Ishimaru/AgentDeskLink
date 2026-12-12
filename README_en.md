<p align="center">
  <img src="media/readme-hero-v2.png" alt="AgentDeskLink — Browser + Desktop, over MCP" width="1200">
</p>

[日本語](README.md) | **English**

# Give AI control of your browser and desktop.

**Browser and desktop alike — from the AI agent you already use.**

AgentDeskLink is an MCP server that connects AI agents to your local browser and desktop. It reads on-screen elements, performs permitted clicks and text entry, and provides images when visual context is needed.

[Get started](release-docs/INSTALL_en.md) · [What you can do](#what-you-can-do) · [Supported environments](#supported-environments) · [Release guide](release-docs/README_en.md) · [MIT License](LICENSE)

> **0.2.0 / Beta**\
> This beta is intended for a limited range of use. Before installing, review [supported environments and known limitations](release-docs/KNOWN_ISSUES_en.md).

Version 0.2.0 moves the MCP server and desktop helpers to native Rust. Browser operations use an installed copy of Chrome, Edge, or Chromium. For help switching from a legacy package, see the [release notes](release-docs/RELEASE_NOTES_en.md) and [update guide](release-docs/UPDATES_en.md).

## What you can do

| Capability | When it helps |
| --- | --- |
| **Read the screen as elements and diffs** | Get the role and value of buttons and fields, then re-read only what changed after an action |
| **Look at the parts that need it** | Capture the browser or target window to check rendering, including Canvas and charts |
| **Drive browsers and apps alike** | Run the typing, clicking, selecting and scrolling you have allowed, all over the same MCP connection |
| **Handle multiple windows separately** | Tell windows of the same app apart, and act on the one you actually observed |

Drag inside the browser, touch swipes and timestamped continuous frame capture are supported as well. Physical desktop input uses the `interactive_desktop` mode.

## Get started in VS Code

1. Download the common `agentdesklink-0.2.0-native.vsix` or the native VSIX for your platform. Install it with "Extensions: Install from VSIX".
2. Open a folder and trust the workspace.
3. Open **AgentDeskLink** in the activity bar.
4. Choose **Open Settings** and review Current permissions. Fresh setups enable all operations, URLs and applications. Existing setups keep their previous permissions. Choose Read only, Standard or Ask and narrow the targets when needed.
5. MCP is on by default in a trusted workspace. If previously disabled, turn on **Enable MCP for this workspace**, then start the server from the MCP management view.

**No separate Node.js installation or helper build is required.** The common VSIX selects the matching Rust runtime and desktop helper at startup. Browser operations use installed Chrome, Edge, or Chromium with a dedicated profile.

AgentDeskLink itself needs no external AI API key. AI connection and authentication happen on the MCP host side.

[See the installation steps →](release-docs/INSTALL_en.md)

### Connect other AI clients together

In the settings panel, choose **AI clients → Enable all** to detect installed Claude Code, Claude Desktop, Codex, Cursor, Windsurf, Devin, Gemini CLI, Cline and Roo Code clients and register MCP. This also enables the VS Code MCP provider. **Disable all** removes managed registrations and stops connected external clients.

Clients share the permissions of the workspace where you last explicitly enabled them. Other MCP settings are preserved; existing manual registrations with the same name are reported individually. Clients may require reconnection, a new conversation or a restart.

## Supported environments

| Environment | What is available |
| --- | --- |
| **macOS 14 or later / Apple silicon** | Browser and desktop. Requires the OS accessibility permission, plus screen recording for image capture |
| **Windows 11 x64** | Browser and desktop. Desktop actions run in the same interactive session as the target app |
| **Linux x64 (Ubuntu 24.04)** | Browser and desktop (semantic control through AT-SPI2). The browser needs the shared libraries for Chrome or Chromium and a working OS sandbox. The desktop needs at-spi2-core |

On macOS and Windows you can also check the state of, launch and normally close the apps you have allowed. Apps launched on Windows are placed on a dedicated Win32 desktop. Launching and closing are available when explicitly permitted in a CLI policy.

Linux desktop control is observation plus click / fill / check / select / scroll through the accessibility API (AT-SPI2) only. Physical input, window images and application launch/quit are unsupported and listed under `platform_unsupported` in `adl_capabilities`. To limit targets with All applications off, use the AT-SPI application name as the application ID and the absolute executable path (`readlink /proc/<pid>/exe`); see [Linux setup](release-docs/INSTALL_en.md#per-operating-system-preparation).

Which actions are available depends on your OS, app and display setup. See [supported environments and known limitations](release-docs/KNOWN_ISSUES_en.md) for details.

## Decide how far it can reach

- **Ready to operate by default.** Trusted workspaces enable MCP, all supported operations, all http(s) URLs and applications, physical input, native images, loopback and private networks. Explicit existing denials are preserved. OS accessibility and screen-recording permissions are still required.
- **No configuration file is required.** The VS Code extension uses its bundled profile. When launching the CLI directly, configure targets and actions in a policy JSON.
- **Keep it apart from your everyday browser.** No human profile or sign-in state is shared.
- **Physical input uses a dedicated mode.** `interactive_desktop` uses your real mouse and keyboard, so do not run it alongside your own input.

Fresh settings use **All operations**. Choose **Read only / Draft (Standard) / Save with approval (Ask)** to restrict operations; the following describes those restricted modes. Standard permits ordinary input, clicks and forms handled within JavaScript. Real GET/POST form submissions require approval, and Ask asks only when a submission actually happens (GET search forms are the exception and are sent without approval). Standard also blocks the write requests a page sends to save data (fetch / XHR POST, PUT, PATCH, DELETE), so most web apps cannot save changes. Ask holds such a write the page sends during an action before it leaves, shows its method, URL and body (secrets masked) and sends only the approved content, once. Consequential actions are recognised by the control's verb (delete, send, pay, unsubscribe, log out…) and by real form submissions; links that only navigate within the same origin and a dialog's Cancel are ordinary. Adjust the classification with `consequentialAllowLabels` / `consequentialDenyLabels`. Ask binds each approval to the exact target, input and form contents. In the main document, unrelated clock updates preserve approval; target, form or document changes, expiry and emergency stop invalidate it. Open Shadow DOM and same-origin iframes are supported. The same tiers apply to native actions in the granted desktop app (macOS, Windows and Linux): Standard operates only non-sensitive, non-consequential controls, and Ask approves consequential controls such as delete or send one at a time, bound to the target, control name and observed revision. Sensitive controls such as password fields are never operated, even with approval. Closed shadow roots and out-of-process iframe proofs remain unsupported. All operations is on by default. Selecting a narrower tier turns it and physical input off. Save with approval also turns off All applications so the AI cannot operate its approval host.

Origin registration is unnecessary while All URLs is on; turn it off to restrict access. `browserOrigins` grants navigation targets; `browserResourceOrigins` separately grants CDN assets for GET/HEAD loading. Localhost is on by default; when origins are restricted it needs an exact origin and `allowLoopback`. Personal data is masked by default; explicitly enable `allowPersonalData` to reveal email addresses and phone numbers. Credentials and explicitly protected regions remain protected.

Use `adl_observe` with `text: {element_id, offset, length}` to read beyond a clipped name. Offsets refer to redacted text. `adl_act` with `include_diff: true` returns immediate changes and switches to a full observation (`reset: true`) after a navigation. `network_blocked` means the action's own traffic was blocked; unrelated subresource blocks are counted in `subresources_blocked`. `write_blocked: true` means a write the page sent was blocked, so what the screen shows was not saved. `ok: true` acknowledges input, not application success or that anything was saved. After an action the server waits until the requests it started have finished and the page has stopped changing (at most 400 ms) before computing the diff. Warnings are reported once, and an action response carries only the blocks that action caused. In Standard mode, writes such as fetch POST remain blocked even for search.

Unknown secrets in images or text cannot be detected completely. Use Emergency Stop in the settings panel or Command Palette to stop extension-managed operations, and Resume Operations to resume. Processing already dispatched to an application cannot be undone.

The panel also configures a visible browser, idle timeout and an HTTP(S) proxy without authentication. Use `adl_handoff` for a manual login in the visible browser. Ask mode requires a separate approval allowing same-origin website scripts and forms to send requests for at most 120 seconds while automation is paused. Website scripts may send, change or delete before a human click during this interval. Resume and observe again after the manual step. Resume and expiry cannot undo requests already dispatched.

Network permissions apply to connections through a proxy. See [supported environments and known limitations](release-docs/KNOWN_ISSUES_en.md).

`adl_observe` returns JSON without default values (such as `enabled: true` or empty values) and `format: "lines"` for escaped rows; diffs, scope and cursors work in all formats. `scope` searches the page: quote with `text:"v1.0: fixed"`, or use `role:` / `name:` / `id:` (see [operation settings](release-docs/OPERATIONS.md)). Links include `href`, images and canvas with a text alternative appear as `img`, and concealed prose is omitted and marked with `hidden_text: true`. Default full observations expose body `landmarks`; DOM acquisition reaches depth 64. Coordinate clicks use `adl_act` with `point: {frame_id,x,y}` in source CSS pixels from the latest retained capture. Capture again when geometry or the target changes.

Browser regions marked `data-adl-sensitive` or `data-adl-classification="SECRET"` / `"UNKNOWN"` protect their descendants as well. Neither a child marked `PUBLIC` nor `allowAllOperations` removes that protection. Semantic observations redact protected content, and actions within these regions are denied. Browser captures and retained crops mask them. These explicit markers complement automatic detection.

Select observations report `options_total` and `options_truncation` (`source_limit`, `field_limit`, `response_budget`). Use `options: {element_id, query, offset, limit}` in `adl_observe` to search and page live choices beyond the initial 100. `byte_budget` caps serialized UTF-8 JSON bytes; the legacy `token_budget` is one quarter of that byte cap, not an actual tokenizer limit. They are mutually exclusive.

## Build the Rust MCP server from source

Build the standalone MCP server with Rust and Cargo.

```sh
cargo build --locked --release --manifest-path native/agentdesklink/Cargo.toml
```

Set your MCP host's `command` to the absolute path to `native/agentdesklink/target/release/agentdesklink`. On Windows, the executable is `agentdesklink.exe`. To use the browser, install a Chromium-based browser and pass `--config` and the absolute path to a JSON configuration in `args`. For example, `{"browserOrigins":["https://example.com"],"browserJavaScript":true}` grants read-only access to that public site.

Open a permitted site with `adl_open`, then use `view: "semantic"` with `adl_observe` to get IDs for visible links and form controls. When the reply includes `next_cursor`, pass it as `cursor` with the same `session_id` to read the next page of that snapshot. Use `adl_act` with `action: "follow_link"`, the `element_id`, and the `expected_revision` to follow links that advertise this action within the current origin. Omit `view` for document text.

Narrow the observation with `scope`, for example `role:button, text:"Search"` or `within:element-id`. Browser semantic observations also accept `depth`. Pass `since_revision` to compare a retained observation. A replacement document returns a full observation with `reset: true`. To continue reading document text or an element name, pass its published ID in `text: {element_id, offset, length}`. Offsets count UTF-16 units in the redacted text the runtime has acquired.

In semantic view, set `locator` to `{"by":"role","role":"button","name":"Update"}` or `{"by":"label","label":"Memo"}` to select one visible element. Matching is exact and case-sensitive after whitespace normalization. Names can come from supported visible text, HTML labels, `aria-label`, or an `aria-labelledby` reference to a single visible text region. Multiple matches or a capture limit return an error.

Use `{"by":"placeholder","placeholder":"Write memo"}` for an input placeholder. Use `{"by":"test_id","test_id":"memo-input"}` to match the exact `data-testid` attribute on a visible element, preserving case and whitespace.

Set `"browserJavaScript": true` and `"allowBrowserDomActions": true` in the standalone JSON configuration to click observed visible buttons with `type="button"` and fill editable text fields. These actions use DOM `click` and `input` events. Call `adl_act` with `action: "click"` or `"fill"`, the observed `element_id`, and the `expected_revision`. Pass the text as `value` when filling a field. From the first dispatched attempt, the session blocks page-initiated resource requests. Form submission requires its own prepare and commit flow.

Add `"allowBrowserTrustedClick": true` to use Chromium's trusted pointer input for the same `click` action on explicitly granted numeric loopback HTTP origins. This mode restricts the clipboard, file pickers, and document rewrites through APIs such as `document.open()`. If the target changes after input begins, the action returns `E_ACTION_UNCERTAIN`.

The same setting enables `hover` on visible buttons and same-origin links, and `press` on an already focused text control. Pass `ArrowLeft`, `ArrowRight`, `ArrowUp`, `ArrowDown`, `Home`, `End`, `PageUp`, `PageDown`, or `Escape` as `value` for `press`.

Set `browserHeadless: false` to open a Chromium window in a dedicated profile. Trusted pointer and keyboard input and HTML5 drag require headless mode.

In a managed visible browser configured for per-action approval, call `adl_handoff` with `pause` to request approval for a manual step. After the local approval, repeat the same call to permit network requests to the current origin for up to 120 seconds. MCP automation stays paused, and site scripts can send requests during that interval. Call `resume` to revoke the grant, then observe the new revision before acting.

Set `browserProxyServer` to an HTTP(S) origin without credentials. HTTP uses the vetted destination IP. `browserProxyConnectByHostname` applies to HTTPS CONNECT requests, with certificate verification against the original site.

With `allowBrowserDomActions` enabled, semantic observations show `check` and `checked` on supported checkable controls and `select` with permitted choices on single-select controls. Pass `checked` to `adl_act` for `check`. For `select`, pass the observed choice's value or label as `value`. The standalone configuration accepts `consequentialAllowLabels` and `consequentialDenyLabels` for operation labels.

Add `"allowBrowserHtml5Drag": true` to enable Chromium HTML5 drag in explicitly granted numeric loopback HTTP origins. Use visible regions such as `div` elements. Mark the source with `draggable="true"` and the destination with `data-adl-drop-target`. Use the semantic observation to find the source with the `drag` action and the destination marked `drop_target`, then pass `action: "drag"`, `source_element_id`, `target_element_id`, and `expected_revision` to `adl_act`.

For standalone browser capture, list the permitted origins in `browserVisualOrigins`. `adl_capture` returns the visible viewport in CSS pixels. It masks password fields, marked private regions, and detected secrets. If the document or viewport changes during capture, it returns an error.

To mask additional elements by structure or attribute, set `browserMaskSelectors` to entries such as `[{"origin":"https://example.com","selectors":[".private"]}]` for permitted capture origins.

Set `desktop.visual.enabled` in the standalone JSON configuration to enable `adl_capture` and `adl_record` for the permitted window on Windows and macOS. Set `desktop.helper` and `desktop.applicationPath` to the absolute helper and app paths, and set `desktop.applicationId` to the app ID. macOS also requires the `desktop.visual.allowUnredacted` grant. Add rectangles in source window pixels to `maskRegions` to cover those areas. Windows capture is available for windows on the interactive desktop.

For physical input in the standalone server, set `desktop.operationMode` to `standard` and `desktop.interactive.enabled` to `true`, and set `desktop.controlsPath` to the absolute path of the trusted controls file. Open the target in `interactive_desktop` mode and pass the latest capture's `frame_id` and revision to `adl_prepare_input`. `adl_commit_input` consumes the issued confirmation once. Configure the permitted regions and gesture kinds in `desktop.interactive.surfaces` to use `adl_gesture`.

`adl_record` returns 2–16 timestamped PNGs. The sampling interval is 50–2,000 milliseconds, with up to 6 seconds between the first and last scheduled starts. Pass a retained `frame_id` and `region` to `adl_capture` in the same session to crop a saved frame.

### Build a platform VSIX with the Rust packager

Run these commands from the checkout root. `build-extension` compiles the VS Code host assets with the Rust toolchain. `build-component` compiles the MCP server and desktop helper for the current OS and CPU and includes them in the VSIX. This example builds for Linux x64.

```sh
cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- build-extension --project .
cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- build-component --project . --target linux-x64 --output agentdesklink-linux-x64-native.vsix
```

Use `win32-x64` for Windows x64 and `darwin-arm64` for Apple silicon. Give each new VSIX a fresh output filename. Windows builds use MSVC, and macOS builds use Xcode Command Line Tools. CMake and Swift are not needed. To build the VSIX for this OS into `artifacts/`, `cargo adl-package` alone is enough.

Use `cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- verify --project . --require-desktop-helper` to verify the component in `artifacts/` for the current host and project version.

Use `cargo adl-prepare-runtime` to prepare `runtime/` for development. It builds the Rust server and helper before replacing a managed runtime. To launch the Rust server during development, use `cargo run --locked --manifest-path native/agentdesklink/Cargo.toml -- --config "path to config.json"`. Configure your MCP host to launch the compiled executable directly.

## Use a legacy configuration file

The Rust server loads legacy policy files with `--config`. Use `--compat-config` to select the legacy format explicitly. A target can grant button `click` or `fill`, `check`, and `select` on supported inputs that uniquely match a selector in the current page when `operationMode` is absent. `follow_link` is also available for same-origin navigation. Screenshot permission and masks apply to the named target, including when multiple targets share an origin. Desktop helpers use the `controlsPath` allowlist when the mode permits mutations. `auditPath` records session opens, image captures, action starts and completions, and application lifecycle operations as JSON Lines. Unsupported settings produce a startup error.

```sh
cargo run --locked --manifest-path native/agentdesklink/Cargo.toml -- --config path/to/config.json
```

The screenshot policy belongs to the target that opened the session and follows it during same-origin navigation. A link `click` authorized by `controls` dispatches a synthetic DOM event and honors `preventDefault`. Per-control `hover` and `press` are available for numeric loopback HTTP targets using headless Chromium. A focused text field accepts the nine keys listed above.

The legacy `startupTimeoutMs` limits session opening, and `actionTimeoutMs` limits supported synchronous tool calls. Both accept 100 to 120000 milliseconds. Native operations also retain their individual deadlines.

Run strict type checks through the Rust launcher. `--reference` also checks the project with the official native TypeScript compiler. Both checks run without a Node.js installation.

```sh
cargo run --locked --manifest-path scripts/typecheck/Cargo.toml -- --project . --reference
```

Both the product server and the VS Code extension logic are written in Rust (`native/agentdesklink`; the extension logic runs in the `agentdesklink --host-extension` sidecar). Developing, building, formatting and regression-testing need neither Node.js nor npm. Only the thin shim (`src/extension/shim.cts`) and the generic webview script (`media/settings.js`) are JavaScript, and VS Code itself runs them.

Clone this repository and run the following commands in its folder with Rust 1.89 or later. On Windows, install the MSVC C++ Build Tools. On macOS, install Xcode Command Line Tools. The main commands are defined as `cargo adl-*` aliases in `.cargo/config.toml` at the repository root; arguments after an alias are passed on.

```sh
# Regression tests (every Rust crate, the shim type check and the format check). --chromium adds the
# browser-bound tests; --deny-node fails the run if anything starts node, npm or npx or needs them
cargo adl-test --chromium /path/to/chrome --deny-node
# Check formatting, or rewrite it (Biome; the pinned binary is downloaded and its SHA-256 verified)
cargo adl-fmt-check
cargo adl-fmt
# Build the extension and the VSIX for this OS (written to artifacts/), then verify it
cargo adl-package
cargo adl-verify
```

Run the public-site acceptance tests with `cargo adl-test --chromium /path/to/chrome --live` (network required). Pass a built VSIX with `--vscode-archive` to have the test runner run it in a real VS Code (`cargo adl-test --vscode-archive <VSIX>`). To run the harness alone, set `ADL_VSIX_SMOKE_ARCHIVE` to the VSIX and run `cargo test --manifest-path scripts/native-vsix/Cargo.toml --test vscode_host -- --ignored`. On Windows, VS Code runs on a separate desktop, so it never appears on screen or takes the focus. The default level `full` checks that the panel opens; `ADL_VSCODE_HOST_LEVEL=wire` limits the run to the connection.

In another terminal, start the local demo.

```sh
cargo run --locked --manifest-path scripts/acceptance/Cargo.toml -- demo-server
```

Start the server from your MCP host, pointing it at the demo policy. Replace the paths with your real absolute paths. The settings file format differs by host. Build the executable with `cargo build --locked --release --manifest-path native/agentdesklink/Cargo.toml`.

```json
{
  "mcpServers": {
    "agentdesklink": {
      "command": "/absolute/path/AgentDeskLink/native/agentdesklink/target/release/agentdesklink",
      "args": ["--config", "/absolute/path/AgentDeskLink/config/demo.json"]
    }
  }
}
```

The server connects over stdio. Using the desktop from source also requires building and configuring the OS helper. On Linux, install `at-spi2-core` and run `cargo build --locked --release --manifest-path native/linux-atspi-rs/Cargo.toml`.

Relative CLI `auditPath` values resolve from the policy JSON's directory. An unwritable log stops startup with a cause code on stderr before the MCP connection starts.

See [operation settings and approvals](release-docs/OPERATIONS.md) for the settings and supported scope.

### Example configurations

| What you want to try | Configuration file |
| --- | --- |
| Local browser demo | [demo.json](config/demo.json) |
| Browser image capture | [visual.example.json](config/visual.example.json) |
| Driving the macOS Calculator | [macos-calculator.example.json](config/macos-calculator.example.json) |
| Driving the Windows Character Map | [windows-character-map.example.json](config/windows-character-map.example.json) |
| Driving a Linux app (AT-SPI2) in the standard tier | [linux-atspi.example.json](config/linux-atspi.example.json) |

## Guides

- [Installation and first steps](release-docs/INSTALL_en.md)
- [What changed in this version](release-docs/RELEASE_NOTES_en.md)
- [Supported environments and known limitations](release-docs/KNOWN_ISSUES_en.md)
- [Update settings](release-docs/UPDATES_en.md)

## License

[MIT License](LICENSE). The third-party software we ship is covered by its own licenses.
