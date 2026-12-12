# 更新の設定とファイルの確認

**日本語** | [English](UPDATES_en.md)

対象バージョン: `0.2.0`

## ネイティブ版への切り替え

互換版からネイティブ版に切り替える場合は、共通の `agentdesklink-0.2.0-native.vsix` または OS 別のネイティブ VSIX と `SHA256SUMS` を取得し、ハッシュを確認して手動でインストールします。インストール後は VS Code のウィンドウを再読み込みします。

更新後は[インストールガイド](INSTALL.md)に従い、実効権限を確認してください。信頼済みワークスペースでは全操作・全 URL・全アプリを既定で許可します。必要に応じて権限段階と対象範囲を絞ってください。明示的に保存済みの拒否設定と既存の制限する段階は保持します。

## 更新元（設定は不要）

更新元は GitHub の公式リポジトリ [Takayuki-Ishimaru/AgentDeskLink](https://github.com/Takayuki-Ishimaru/AgentDeskLink/releases) に固定されています。URL を設定する必要はありません。拡張機能は GitHub の Releases API（`https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100`）を読み、直近 100 件のリリースから更新を探します。

- 現在の版より新しい SemVer タグを持つ、公開済みのリリースが対象です。GitHub のプレリリース（ベータ版）も含まれます。ドラフトや版番号として解釈できないタグは使いません。
- ネイティブ版の更新機能は、実行環境に合う `agentdesklink-<OS>-<CPU>-<版>-native.vsix` を選びます。共通のネイティブ VSIX は手動でインストールできます。
- 旧互換版の更新機能は `-native.vsix` を選べないため、ネイティブ版へ切り替えるときは手動インストールが必要です。
- ダウンロードした VSIX の SHA-256 を、GitHub が配布ファイルに付けたダイジェストと必ず照合します。一致しない場合はインストールしません。

以前の `agentdesklink.updateManifestUrl` 設定は使用しません。

## 更新確認と停止

- `agentdesklink.checkForUpdates`: オンの場合、起動 5 秒後と 6 時間ごとに確認します。オフにすると自動・手動の確認を停止します。
- `agentdesklink.autoUpdate`: オフの場合、新しい版の通知だけを行い、インストールしません。
- 自動更新では、ダウンロードした VSIX の SHA-256 を確認してからインストールします。
- 新しい版は自動更新で段階的に配布されることがあり、公開直後は届かない場合がありますが、手動の更新確認（コマンド「AgentDeskLink: 更新を確認」）では公開済みの最新版をすぐに対象にします。
- 反映にはウィンドウの再読み込みが必要です。作業中のウィンドウを自動で再読み込みすることはありません。
- 現在と同じ版や古い版には自動更新しません。対応する配布ファイルがない場合は、その旨を表示し、ダウンロードもインストールも行いません。

認証が必要な配布先からの自動取得には対応していません。自動更新が利用できない場合は、リリースページから共通 VSIX を取得して手動インストールしてください。

## リリースの形式

ネイティブ版のファイル名は次の形式です。

```text
agentdesklink-0.2.0-native.vsix
agentdesklink-darwin-arm64-0.2.0-native.vsix
agentdesklink-linux-x64-0.2.0-native.vsix
agentdesklink-win32-x64-0.2.0-native.vsix
```

拡張機能はこの名前と GitHub が返す `sha256:` ダイジェスト、`https://github.com/Takayuki-Ishimaru/AgentDeskLink/releases/download/<タグ>/<配布ファイル名>` の正規 URL を使って配布ファイルを特定します。独自の更新情報ファイル（`update.json` など）は読みません。

## ダウンロードした VSIX の確認

リリースに添付された `SHA256SUMS` と、ダウンロードしたファイルの SHA-256 を比較してください。次はファイルを保存したフォルダーで実行する例です。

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

一覧と一致しない場合は、そのファイルをインストールせず、公式リポジトリのリリースページから取得し直してください。
