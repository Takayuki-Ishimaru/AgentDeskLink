# インストールとはじめ方

**日本語** | [English](INSTALL_en.md)

対象バージョン: `0.2.0`（ベータ版）

## ネイティブ版

`-native.vsix` は、Rust の `agentdesklink` 実行ファイルを MCP サーバーとして起動します。配布物に Node.js や Playwright SDK は含まれません。VS Code の設定画面は、VS Code 自体の拡張ホストで動きます。

Chrome または Edge を使い、ヘッドレスで許可済みの公開 HTTP(S) サイトを開けます。VS Code の設定でサイトのオリジンを登録してください。JavaScript が別のオリジンからスクリプトやデータを読み込む場合は、リソース用の許可欄にそのオリジンも追加します。ローカルのテストページを使う場合は、`http://127.0.0.1:8080` のような HTTP オリジンを登録し、ループバックを許可してください。

- 都度承認では、許可したサイトへのフォーム送信と、メインフレームのクリックから同期的に始まる同一オリジンへの POST・PUT・PATCH・DELETE を確認できます。承認画面で送信先と値の概要を確認し、リクエストを一度だけ送信します。タイマーなどから後で始まる書き込みは遮断します。同一オリジンの URL エンコード形式の HTML POST は `adl_forms` と `adl_prepare_form` からも指定できます。
- デスクトップ操作は、同梱の Windows UI Automation、macOS Accessibility、Linux AT-SPI ヘルパーを使います。設定でアプリ ID と実行ファイルの絶対パスを指定します。対応するコントロールでのクリック、入力、チェック、選択、スクロールは `adl_prepare_desktop` から一操作ずつ承認します。
- macOS では、アプリのバンドル ID と `.app/Contents/MacOS/` 内の実行ファイルを指定し、ヘルパーにアクセシビリティ権限を許可します。Linux では `at-spi2-core` が動作するデスクトップセッションで、AT-SPI に表示されるアプリケーション名と実行ファイルの絶対パスを指定します。
- ブラウザーは専用の一時プロファイルを使います。普段のブラウザーのログイン状態は共有しません。

VS Code を使わずに MCP クライアントから直接起動する場合は、`agentdesklink --config <設定ファイル>` を使用できます。設定ファイルで `browserOrigins` と `browserJavaScript` を指定します。`allowFormSubmission: true` は、確認 ID によるコミットをクライアントへ許可する設定です。VS Code の確認画面は表示されません。デスクトップを使うには `desktop` に `helper`、`applicationId`、`applicationPath` を指定します。`operationMode: "standard"` は、ヘルパーが通常操作と判断した変更を許可します。

開発環境で VSIX を作る場合は、対象と同じ OS・アーキテクチャのリポジトリ直下で `cargo adl-package`（拡張の入口も作ります。Node.js と npm は不要）を実行し、`cargo adl-verify --require-desktop-helper` で確認します。MCP サーバーだけをビルドする場合は `cargo build --release --locked --manifest-path native/agentdesklink/Cargo.toml` を使います。

単体で起動する場合は、MCP クライアントのコマンドに `agentdesklink` の絶対パスを指定し、引数に `--config` と設定ファイルのパスを渡します。設定例は次のとおりです。

```json
{
  "allowLoopback": true,
  "browserOrigins": ["http://127.0.0.1:8080"]
}
```

標準のインストール先にブラウザーがない場合は、同じ設定ファイルに `browserExecutable` と Chromium 系ブラウザーの絶対パスを追加できます。

## 必要なもの

- VS Code 1.101 以上。
- 共通 VSIX `agentdesklink-0.2.0-native.vsix` または OS 別ネイティブ版。[対応環境と既知の制限](KNOWN_ISSUES.md)を確認してください。
- ブラウザー操作を使う場合は、インストール済みの Chrome、Edge、または Chromium。

共通 VSIX には macOS / Apple silicon、Windows x64、Linux x64 用の Rust ランタイムとデスクトップ用ヘルパーが含まれます。起動時に環境に合うランタイムを選びます。Linux のデスクトップ操作には `at-spi2-core` が必要です。

配布ファイルは各 OS 共通です。macOS x64、Windows arm64、Linux arm64 は今回の共通 VSIX の対象外です。

## インストール

1. リリースページから共通版または環境に合う OS 別ネイティブ版の VSIX と `SHA256SUMS` をダウンロードします。
2. [更新ガイドの方法](UPDATES.md)で VSIX の SHA-256 を計算し、一覧と一致することを確認します。
3. VS Code のコマンドパレットで「拡張機能: VSIXからのインストール」を選び、VSIX を指定します。
4. 利用するフォルダーを開き、内容を確認してワークスペースを信頼します。
5. 左のアクティビティバーの **AgentDeskLink** を開きます。
6. 設定パネルで実効権限を確認します。新規設定では全操作・全 URL・全アプリが有効です。旧設定を引き継いだ場合は、以前の権限が適用されます。必要なら読み取り専用・通常操作・個別承認へ切り替えます。
7. MCP は信頼済みワークスペースで既定オンです。以前オフにした場合は「このワークスペースで MCP を有効にする」をオンにします。
8. VS Code の MCP 管理画面でサーバーの起動を承認します。

## Claude Codeなど他のAIクライアントで使う

AgentDeskLink の **AIクライアント** に検出結果が表示されます。**すべて有効** で、検出したクライアントと VS Code の MCP を一括で有効にします。Claude Code は VS Code 本体とは別の MCP 設定を使うため、この登録が必要です。登録後に新しい会話を開くか再接続してください。

Claude Code、Claude Desktop、Codex、Cursor、Windsurf、Devin、Gemini CLI、Cline、Roo Code の標準設定を検出します。**再検出** で新しく導入したクライアントも反映できます。`agentdesklink.syncClients` がオンの間は、次回起動時や権限変更時にも同期します。クライアントごとに登録済み・未検出・同名設定・エラーを表示します。

外部クライアントには、最後に **すべて有効** を押したワークスペースの権限が適用されます。別のワークスペースを開いただけでは切り替わりません。**すべて無効** で管理対象の登録を削除し、既存の外部接続も停止します。権限変更や緊急停止でも古い接続を失効させるため、必要に応じて各クライアントで再接続してください。手動登録の同名エントリーは上書き・削除しません。

各クライアントのユーザー設定へ登録するため、他のプロジェクトからもこのワークスペースの許可範囲を利用できます。接続に利用する VS Code を終了しても登録は保持されます。Codex の TOML は管理対象の節を更新し、それ以外のコメントと書式を保持します。変更前の設定は同じフォルダーに `.agentdesklink.bak-…` として保存します。`CODEX_HOME`・`CLAUDE_CONFIG_DIR`・`CLINE_MCP_SETTINGS_PATH` による保存先と Cline の新旧の設定保存先にも対応します。拡張が参照できない環境変数や、それ以外の保存先・未対応クライアントは手動設定が必要です。バックアップにも設定内容が含まれるため、取り扱いに注意してください。

## 初期設定と操作範囲

以下は VS Code 拡張のワークスペース設定です。

信頼済みワークスペースでは、MCP・全操作・すべての http(s) URL とアプリ・物理入力・ネイティブ画像・ループバック・プライベートネットワークを既定で有効にします。origin やアプリの個別登録とポリシー JSON は不要です。明示的に保存済みの拒否設定は保持し、閲覧専用など既存の段階指定を新しい全操作の既定値で上書きしません。OS のアクセシビリティ・画面収録権限は必要です。Linux は AT-SPI の意味操作に対応し、画像・物理入力は未対応です。

| 設定 | 指定する内容 |
| --- | --- |
| `agentdesklink.allowAllBrowserOrigins` / `agentdesklink.allowAllApplications` | 既定オン。全 http(s) URL／全アプリを対象にします。オフにした側だけ個別の許可リストを使います |
| `agentdesklink.browserOrigins` | 全URL許可がオフのときに許可する完全な `http(s)` origin。例: `https://example.com`。パスやワイルドカードは指定しません |
| `agentdesklink.browserResourceOrigins` | CDN など、GET/HEAD のサブリソース読み込みだけを許可する origin。移動先の許可とは別です |
| `agentdesklink.allowPersonalData` | メール・電話番号などの個人情報の表示を許可します。既定はオフ。認証情報と明示保護領域は保護を維持します |
| `agentdesklink.desktopAppId` / `agentdesklink.desktopAppPath` | 許可するアプリ 1 件の ID と実行ファイルの絶対パス |
| `agentdesklink.operationMode` | `read_only`、`standard`（通常操作）、`ask`（個別承認）。保存通信の制御はブラウザに適用されます |
| `agentdesklink.consequentialAllowLabels` / `agentdesklink.consequentialDenyLabels` | 重要操作とみなさない／みなすボタン・リンクのラベル（各最大 64 件、1〜64 文字）。完全一致または単語単位で一致し、日本語は部分一致です。拒否側が優先します。認証情報・実際のフォーム送信・ファイル・ダウンロード・保護領域の判定は変わりません。settings.json で指定します |
| `agentdesklink.allowAllOperations` | 全操作許可。既定オンで、保存通信も利用できます。制限する段階を選ぶとオフになります。後からオンに戻す操作には確認画面があります |
| `agentdesklink.browserHeadless` | 既定は `true`。手動ログインには `false` で可視ブラウザを使います |
| `agentdesklink.sessionIdleMinutes` | 操作がないセッションの終了期限。1〜60 分、既定は 15 分です |
| `agentdesklink.browserProxyServer` | 認証情報・パス・クエリのない HTTP(S) プロキシ origin。既定は空です |
| `agentdesklink.browserProxyConnectByHostname` | 既定はオフ。ホスト名で許可を判定するプロキシ向けに HTTPS の CONNECT をホスト名で送ります。ローカル DNS/IP 検査と TLS 検証は維持します |
| `agentdesklink.allowUnredactedImages` | 無加工のネイティブ画像の取得を許可します。既定オンです（対応OSのみ） |
| `agentdesklink.allowPhysicalInput` | 物理入力を許可します。既定オンで、`allowUnredactedImages` と対応OSが必要です。全アプリ許可がオンなら個別アプリの登録は不要です |
| `agentdesklink.allowLoopback` / `agentdesklink.allowPrivateNetwork` | ループバック／プライベートネットワークへの接続を許可します。既定オンです |

設定パネルの「現在の権限」で、適用されている許可を確認できます。観測だけを行う場合は、広い操作権限や物理入力を有効にする必要はありません。

### 用途から選ぶ設定

- **そのまま業務を実行**: 初期設定の「全操作」。URL・アプリの登録と保存ごとの承認は不要です。
- **閲覧のみ**: 「読み取り専用」を選択。設定済みの閲覧専用はセットアップ完了として扱います。
- **ブラウザでフォームの下書き**。「通常操作」を選び、書き込みが止まったら `save.state: draft_unsaved` を確認します。
- **ブラウザで承認付き保存**。「個別承認」を選びます。デスクトップ操作も使う場合は、全アプリ許可を解除し、承認ホスト以外のアプリを個別指定します。fetch/XHR の承認後は観測に進み、フォームは承認済みの同一操作だけを再試行します。

### 権限段階と個別承認

- **読み取り専用**: 観測・移動・スクロールを利用します。ブラウザの操作は `read_only_mode` で拒否されます。許可したデスクトップアプリは観測のみで、操作は `desktop_operation_not_granted` で拒否されます。
- **標準**: 通常のブラウザ入力・クリックと JavaScript 内で処理するフォームに加え、許可したデスクトップアプリ（macOS・Windows・Linux）の通常操作（クリック・入力・チェック・選択・スクロール）を許可します。購入・削除・認証情報の入力などの重要操作は拒否します。ブラウザの重要操作は、ボタンの動詞（削除・送信・支払・購読解除・ログアウトなど）と実際のフォーム送信で判定します。同一 origin へ移動するだけのリンク、ダイアログの「キャンセル」、「注文履歴」のような名詞は通常操作です。ページが保存のために送る書き込み通信（fetch / XHR の POST・PUT・PATCH・DELETE）は遮断するため、多くの Web アプリはデータを保存できません（操作応答に `write_blocked: true` が付きます）。
- **都度承認**: 標準の操作に加え、検査可能な重要操作を VS Code の確認画面で一度ずつ承認します。送信ボタンや Enter は標準と同じく実行し、実際にフォームが送信されるときだけ、送信を取り消してから確認します。操作中にページが送る書き込み通信は、送信前にブラウザ内で保留し、メソッド・URL・本文の項目（秘密は伏せます）を確認画面に表示します。承認した内容だけが 1 回送信され、AI は `adl_approvals` で結果（`sent`）を確認します。「Delete」「Remove」「削除」のボタンはクリックの確認なしで実行し、送られる書き込みを 1 回の確認で承認します。確認画面で「このサイトへの書き込みを続けて許可」を選ぶと、同じサイトへの書き込みを最長 30 分間確認なしで許可します（認証情報や購入などは毎回確認、パネルで取り消し可能）。デスクトップアプリの確認画面にはアプリ ID・ウィンドウタイトル・ロール・コントロール名が表示されます。対象と内容を確認して承認または拒否してください。AI が承認を決めることはできません。承認後、AI は結果を観測します（フォーム送信やクリックの承認では同じ操作を再要求します）。

ブラウザの承認は main document、open Shadow DOM、同一 origin の iframe の検査可能な対象で利用できます。デスクトップアプリの承認は、削除・送信などの重要コントロールへの 1 回の操作だけに有効で、観測した revision でのみ使えます。パスワード欄などの機密コントロールは、承認があっても常に拒否します。閉じた Shadow DOM、別プロセスの iframe には対応しません。保留できる書き込みは、メインフレームの fetch / XHR で、本文なしまたは 64 KiB 以下の JSON・URL encoded・text/plain のものです。ファイル送信（multipart）、バイナリ、iframe からの送信、操作の外（タイマー・自動保存）で始まる書き込み、1 回の操作で 5 件目以降の書き込みは遮断します。内容変更・失効・緊急停止後の承認は使えません。確認画面へ接続できない場合も重要操作は許可されません。秘密値は確認画面へ渡しません。

以前から `allowAllOperations: true` を使っている場合、更新後も全操作許可が優先されます。段階的な権限へ切り替えるにはパネルで読み取り専用・標準・都度承認を選び直してください。設定変更後は必要に応じて外部クライアントを再接続します。

### 可視ブラウザでの手動ログイン

`browserHeadless` をオフにし、`adl_handoff` の `pause` で自動操作を停止します。都度承認では、現在の origin のサイト処理・フォーム通信を最大 120 秒許す専用の確認画面が表示されます。この間は人間のクリック前にもサイトが送信・変更・削除を行えます。手動操作後は `resume` し、再観測してください。再開・期限終了でも送信済み処理は取り消せません。読み取り専用・標準ではこの通信許可を取得できません。

詳しい設定と対応範囲は[操作設定と承認](OPERATIONS.md)を参照してください。

拡張機能は同梱の Rust サーバーとヘルパーを起動します。標準の場所にインストールした Chromium 系ブラウザーは自動で検出します。

CLI を別の MCP ホストから起動する場合は、`--config` でポリシー JSON を指定します。この設定は VS Code 拡張とは別です。

## OS ごとの準備

- **macOS**: デスクトップ操作にはアクセシビリティ権限、画像取得には画面収録権限が必要です。利用者がシステム設定で許可してください。
- **Windows**: 対象アプリとサーバーを同じ対話セッションで実行します。
- **Linux x64（Ubuntu 24.04）**: ブラウザ操作に対応します。Chrome または Chromium の実行に必要な共有ライブラリを OS 側で用意し、OS sandbox が動作する一般ユーザーの環境で実行してください。共有ライブラリが不足する場合は、OS のパッケージ管理機能でブラウザの実行環境を導入してください。
- **Linux のデスクトップ操作（AT-SPI2）**: `sudo apt install at-spi2-core` を実行し、アクセシビリティを有効にします（GNOME: `gsettings set org.gnome.desktop.interface toolkit-accessibility true`。X11 セッションの他のデスクトップでは `at-spi-bus-launcher` が動作していれば十分です）。設定パネルのアプリ ID には AT-SPI のアプリケーション名、パスには実行ファイルの絶対パス（`readlink /proc/<pid>/exe` の値。スクリプトのアプリではインタープリターのパス）を指定します。次の診断コマンドを使う場合は `python3-gi` と `gir1.2-atspi-2.0` も導入してください。

  ```sh
  python3 -c "import gi; gi.require_version('Atspi','2.0'); from gi.repository import Atspi; d=Atspi.get_desktop(0); print(*[(a.get_name(), a.get_process_id()) for a in (d.get_child_at_index(i) for i in range(d.get_child_count())) if a], sep='\n')"
  ```

  対応するのはウィンドウの観測と click / fill / check / select / scroll の意味的操作です。標準モードでは削除・送信・購入・ログインなどの重要操作と、パスワードなどの機密欄を拒否します（「すべて許可」でも機密欄は拒否）。物理入力・ウィンドウ画像・アプリの起動／終了は Linux では未対応で、`adl_capabilities` の `platform_unsupported` に表示されます。Wayland ネイティブのアプリは画面上の位置を取得できず、大きさのみ有効で画面 ID は空です。Wayland セッションでも XWayland アプリには X の画面 ID を返します。GTK 4 のチェックボックスは AT-SPI の操作を持たないため `check` は対応外として報告されます。GTK のページタブを切り替えると、セッションを維持して警告 `focus_moved` を返すので、次の操作の前に観測し直してください。別のウィンドウやアプリがアクティブになると、セッションを閉じて `desktop_focus_changed` を返します。`select` はコンボボックス・リスト・タブリストに `value` を渡して選択肢を名前で選べます。前提パッケージやアクセシビリティバスがない場合、操作は理由 `linux_accessibility_unavailable` で失敗します。

Ubuntu 24.04 では、OS がユーザー名前空間を制限するため、インストール済みの Chromium を起動する際に sandbox の設定が必要になる場合があります。管理者に Chromium の [sandbox 設定](https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md)を確認してもらってください。AgentDeskLink は OS の設定を自動変更せず、Chromium の sandbox を無効にして起動することもありません。

仮想ワークスペースは非対応です。通常のフォルダーでも、信頼されていない間は MCP を有効にできません。

## 動作しない場合

- インストールできない場合は、VS Code の版、OS・CPU、VSIX のハッシュを確認してください。
- 起動しない場合は、ワークスペースの信頼、MCP の有効化、緊急停止の状態を確認してください。
- 対象が表示されない、または `E_POLICY_DENIED` の場合は、許可する origin／アプリと操作権限を確認してください。MCP の有効化だけでは許可を追加しません。
- 同梱ランタイムや helper が見つからない場合は、対応する OS・CPU であることを確認し、共通 VSIX を入れ直してください。
- `E_BACKEND_UNAVAILABLE` の場合は、OS 権限やブラウザの動作条件を確認してください。
- 更新確認に失敗したという表示は、ネットワークまたは GitHub の一時的な障害の可能性があります。[更新ガイド](UPDATES.md)を参照してください。

## 緊急停止と再開

設定パネルまたはコマンドパレットの **AgentDeskLink: 緊急停止** で、拡張が管理するサーバーの操作を停止します。停止状態は拡張が管理する各ワークスペースに適用され、再起動後も保持されます。再開するときは **AgentDeskLink: 操作を再開** を実行し、必要に応じて MCP 管理画面からサーバーを起動し直します。停止前にアプリへ渡った入力や処理は取り消せません。

別の MCP ホストから手動起動したサーバーは、そのホストで停止してください。

## 停止とアンインストール

他の AI クライアントへ一括登録している場合は、先に **AIクライアント → すべて無効** で登録を解除してください。アンインストールだけではクライアント側の登録は削除されません。

1. VS Code の MCP 管理画面で接続中のサーバーを停止します。
2. 「このワークスペースで MCP を有効にする」をオフにします。
3. 更新確認も止める場合は `agentdesklink.checkForUpdates` をオフにします。
4. 拡張機能パネルで AgentDeskLink をアンインストールし、ウィンドウを再読み込みします。

他の MCP ホストへ手動登録した定義は、それぞれのホストで停止・削除してください。macOS の OS 権限はアンインストール後も残るため、不要ならシステム設定で解除します。
