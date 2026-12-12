# AgentDeskLink 0.2.0 (beta)

[日本語](RELEASE_NOTES_ja.md) | **English**

AgentDeskLink is a VS Code extension that lets AI agents operate a local browser and desktop through MCP.

## Changes since 0.1.12

- **AgentDeskLink now uses the native Rust runtime.** The MCP server, main VS Code extension logic and platform-specific desktop helpers run in Rust. No separate Node.js or npm installation is required. Browser operations use an installed copy of Chrome, Edge or Chromium.
- **Read structured browser content.** Observations can include headings, paragraphs, tables and lists. You can also search a choice list. When an action is refused or a save is blocked, AgentDeskLink returns the reason and available next steps.
- **Review browser writes before sending them.** In Ask for approval mode, review the destination and value summary of a held write before allowing it once. AgentDeskLink can hold one same-origin write initiated by a supported action.
- **Regular browser sessions do not retain cookies.** Use manual login in a visible browser for sign-in or SSO.

## Installation and updates

On VS Code 1.101 or newer, use “Extensions: Install from VSIX” with `agentdesklink-0.2.0-native.vsix` or the native VSIX for your platform. The common VSIX supports macOS on Apple silicon, Windows x64 and Linux x64. Verify the file against `SHA256SUMS` and reload the VS Code window after installing.

If you use a legacy compatibility package such as `agentdesklink-0.1.12.vsix`, install the native VSIX manually. Check your effective permissions and allowed targets in the settings panel after updating.

[Installation guide](INSTALL_en.md) | [Update guide](UPDATES_en.md) | [Operation settings and approvals](OPERATIONS.md) | [Supported environments and known limitations](KNOWN_ISSUES_en.md)
