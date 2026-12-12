# Update Settings and File Verification

[日本語](UPDATES.md) | **English**

Target version: `0.2.0`

## Switching to the native edition

To switch from the compatibility edition, download `agentdesklink-0.2.0-native.vsix` or the native VSIX for your platform, together with `SHA256SUMS`. Verify the hash, install the VSIX manually, then reload the VS Code window.

After updating, follow the [installation guide](INSTALL_en.md) to review effective permissions. Trusted workspaces allow all operations, all URLs and all applications by default. Select a restricted tier and narrow the targets when needed. Explicit saved denials and existing restricted tiers are preserved.

## Update source (no configuration needed)

Updates use the official GitHub repository [Takayuki-Ishimaru/AgentDeskLink](https://github.com/Takayuki-Ishimaru/AgentDeskLink/releases). No URL setting is required. The extension reads the GitHub Releases API (`https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100`) and checks the most recent 100 releases.

- Only published releases with a newer SemVer tag are considered, including GitHub prereleases (betas). Drafts and tags that are not valid version numbers are ignored.
- The native updater selects `agentdesklink-<OS>-<CPU>-<version>-native.vsix` for the host. The common native VSIX is available for manual installation.
- The legacy compatibility updater cannot select `-native.vsix`, so the initial switch to the native edition requires a manual installation.
- The downloaded VSIX must match the SHA-256 digest attached to the GitHub asset. A mismatch prevents installation.

The former `agentdesklink.updateManifestUrl` setting is no longer used.

## Checking and stopping updates

- `agentdesklink.checkForUpdates`: when on, checks 5 seconds after startup and every 6 hours. Turning it off stops both automatic and manual checks.
- `agentdesklink.autoUpdate`: when off, only notifies you of newer versions without installing them.
- Automatic updates verify the downloaded VSIX SHA-256 before installation.
- A new version may be rolled out to automatic updates in stages and may not reach you right after release, but a manual check (the "AgentDeskLink: Check for Updates" command) always considers the newest published version at once.
- Reloading the window is required to apply an update. Your working window is never reloaded automatically.
- The current or an older version is never installed automatically. If no compatible asset is available, the extension reports this and neither downloads nor installs a file.

Authenticated distribution sources are unsupported. If automatic updates are unavailable, download the common VSIX from the release page and install it manually.

## Release format

The native VSIX filenames are:

```text
agentdesklink-0.2.0-native.vsix
agentdesklink-darwin-arm64-0.2.0-native.vsix
agentdesklink-linux-x64-0.2.0-native.vsix
agentdesklink-win32-x64-0.2.0-native.vsix
```

The updater checks the platform-specific filename, GitHub's `sha256:` digest, and the canonical `https://github.com/Takayuki-Ishimaru/AgentDeskLink/releases/download/<tag>/<filename>` URL. It uses GitHub asset metadata for update discovery.

## Verify a downloaded VSIX

Compare the SHA-256 of your downloaded file with the release's `SHA256SUMS`. Run the following in the download folder.

macOS:

```sh
shasum -a 256 agentdesklink-0.2.0-native.vsix
```

Windows PowerShell:

```powershell
Get-FileHash -Algorithm SHA256 .\agentdesklink-0.2.0-native.vsix | Format-List Hash
```

Linux:

```sh
sha256sum agentdesklink-0.2.0-native.vsix
```

If the hashes differ, do not install the file. Download it again from the official repository's release page.
