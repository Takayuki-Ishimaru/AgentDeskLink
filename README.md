<p align="center">
  <img src="media/readme-hero-v2.png" alt="AgentDeskLink — Browser + Desktop, over MCP" width="1200">
</p>

**日本語** | [English](README_en.md)

# AI に、ブラウザとデスクトップの操作を。

**ブラウザも、デスクトップも。使い慣れた AI エージェントから。**

AgentDeskLink は、AI エージェントとローカルのブラウザ・デスクトップをつなぐ MCP サーバーです。画面の要素を読み取り、許可されたクリックや文字入力を実行。必要な場面では画像も確認しながら操作できます。

[はじめる](release-docs/INSTALL.md) · [できること](#できること) · [対応環境](#対応環境) · [リリースガイド](release-docs/README.md) · [MIT License](LICENSE)

> **0.2.0 / ベータ版**\
> 利用範囲を限定して提供しています。導入前に[対応環境と既知の制限](release-docs/KNOWN_ISSUES.md)を確認してください。

0.2.0 では、MCP サーバーとデスクトップ用ヘルパーを Rust のネイティブ版に統一しました。ブラウザー操作には、インストール済みの Chrome、Edge、または Chromium を使用します。旧互換版からの切り替え手順は[変更点](release-docs/RELEASE_NOTES_ja.md)と[更新ガイド](release-docs/UPDATES.md)を確認してください。

## できること

| 機能 | 使いどころ |
| --- | --- |
| **画面を要素と差分で読む** | ボタンや入力欄の役割・値を取得し、操作後に変わった部分を読み返す |
| **必要なところを画像で見る** | ブラウザや対象ウィンドウを撮影し、Canvas や図表を含む描画を確認する |
| **ブラウザもアプリも操作する** | 許可した文字入力・クリック・選択・スクロールを、同じ MCP 接続から実行する |
| **複数ウィンドウを個別に扱う** | 同じアプリのウィンドウを区別し、観測した対象へ操作を行う |

ブラウザのドラッグやタッチスワイプ、時刻付きの連続フレーム取得にも対応します。デスクトップの物理入力は `interactive_desktop` モードで利用します。

## VS Code ではじめる

1. 共通パッケージ `agentdesklink-0.2.0-native.vsix` または環境に合う OS 別ネイティブ版を取得し、「拡張機能: VSIXからのインストール」で導入します。
2. フォルダーを開き、ワークスペースを信頼します。
3. アクティビティバーの **AgentDeskLink** を開きます。
4. **設定を開く**から「現在の権限」を確認します。新規設定では全操作・全 URL・全アプリが有効です。旧設定がある場合は以前の権限を引き継ぎます。必要なら読み取り専用・通常操作・個別承認へ切り替え、対象を限定します。
5. MCP は信頼済みワークスペースで既定オンです。以前オフにした場合は **このワークスペースで MCP を有効にする**をオンにし、MCP 管理画面でサーバーを起動します。

**Node.js の別途インストールや helper のビルドは不要です。** 共通 VSIX は起動時に環境に合う Rust ランタイムとデスクトップ用ヘルパーを選びます。ブラウザー操作には、インストール済みの Chrome、Edge、または Chromium を専用プロファイルで使います。

AgentDeskLink 自体に外部 AI の API キーは不要です。AI の接続・認証は利用する MCP ホスト側で行います。

[インストール手順を見る →](release-docs/INSTALL.md)

### 他のAIクライアントにも一括接続

設定パネルの **AIクライアント → すべて有効** で、インストール済みの Claude Code、Claude Desktop、Codex、Cursor、Windsurf、Devin、Gemini CLI、Cline、Roo Code を自動検出して MCP を登録します。VS Code の MCP も同時に有効になります。**すべて無効** で登録を解除し、接続中の外部クライアントも停止します。

一括有効にしたワークスペースの操作権限を共有します。他のMCP設定は保持し、同名の手動登録があれば個別に表示します。各クライアントで再接続・新しい会話・再起動が必要な場合があります。

## 対応環境

| 環境 | 利用できる範囲 |
| --- | --- |
| **macOS 14 以上 / Apple silicon** | ブラウザ・デスクトップ。OS のアクセシビリティ権限、画像取得には画面収録権限が必要 |
| **Windows 11 x64** | ブラウザ・デスクトップ。デスクトップ操作は対象アプリと同じ対話セッションで実行 |
| **Linux x64（Ubuntu 24.04）** | ブラウザ・デスクトップ（AT-SPI2 による意味的操作）。ブラウザには Chrome または Chromium の実行に必要な共有ライブラリと OS sandbox、デスクトップには at-spi2-core が必要 |

macOS と Windows では、CLI のポリシーで明示的に許可したアプリの状態確認・起動・通常終了も利用できます。Windows で起動するアプリは専用の Win32 デスクトップに配置します。

Linux のデスクトップ操作はアクセシビリティ API（AT-SPI2）による観測と click / fill / check / select / scroll だけです。物理入力・ウィンドウ画像・アプリの起動／終了は未対応で、`adl_capabilities` の `platform_unsupported` に明示します。全アプリ許可をオフにして対象を限定する場合は、アプリ ID に AT-SPI のアプリケーション名、パスに実行ファイルの絶対パス（`readlink /proc/<pid>/exe` の値）を指定します。準備方法と制限は[インストールガイド](release-docs/INSTALL.md#os-ごとの準備)を参照してください。

OS・アプリ・表示構成によって利用できる操作は異なります。詳しくは[対応環境と既知の制限](release-docs/KNOWN_ISSUES.md)を参照してください。

## 操作する範囲を、自分で決める

- **初期状態ですぐ操作できます。** 信頼済みワークスペースでは MCP、全操作、すべての http(s) URL・アプリ、物理入力、ネイティブ画像、localhost・プライベート網を有効にします。既存の明示的な拒否設定は保持します。OS のアクセシビリティ・画面収録権限は引き続き必要です。
- **設定ファイルの指定は不要。** VS Code 拡張は同梱設定で動作します。CLI を直接起動する場合は、ポリシー JSON で対象と操作を設定します。
- **普段のブラウザと分けて使う。** 人間のプロファイルやログイン状態を共有しません。
- **物理入力は専用モード。** `interactive_desktop` は実際のマウス・キーボードを使うため、人間の操作と並行して利用しないでください。

初期状態は **全操作** です。必要に応じて **読み取り専用 / 下書き（通常操作） / 承認付き保存（個別承認）** へ切り替えられます。以下は制限する段階を選んだ場合の動作です。通常操作では通常の入力・クリックと JavaScript 内で処理するフォームを利用できます。実際の GET/POST フォーム送信には個別承認が必要で、個別承認モードでも送信が起きるときだけ確認します（GET の検索フォームは例外で、承認なしで送信できます）。通常操作では、ページが保存のために送る書き込み通信（fetch / XHR の POST・PUT・PATCH・DELETE）を遮断するため、多くの Web アプリはデータを保存できません。個別承認では、操作中にページが送るその通信を送信前に保留し、メソッド・URL・本文（秘密は伏せます）を確認して、承認した内容だけを 1 回送信します。重要操作は、ボタンの動詞（削除・送信・支払・購読解除・ログアウトなど）と実際のフォーム送信で判定し、同一 origin へ移動するだけのリンクやダイアログの「キャンセル」は通常操作です。判定は `consequentialAllowLabels` / `consequentialDenyLabels` で調整できます。個別承認は対象・入力値・フォーム内容に結び付きます。main document では、無関係な時計の更新だけでは失効せず、対象・フォーム・文書の変更、期限切れ、緊急停止で失効します。open Shadow DOM と同一 origin の iframe にも対応します。許可したデスクトップアプリのネイティブ操作にも同じ段階が適用されます（macOS / Windows / Linux）。通常操作では機密・重要でないコントロールだけを操作し、個別承認では削除・送信などの重要なコントロールを対象・名前・観測リビジョンに結び付けて一度ずつ承認します。パスワードなどの機密コントロールは承認でも操作しません。閉じた Shadow DOM、別プロセス iframe の個別承認は未対応です。「全操作許可」は初期状態でオンです。制限する段階を選ぶと全操作と物理入力をオフにします。承認付き保存では全アプリ許可もオフにし、承認ホストをAIが操作できないよう対象を限定します。

初期状態では許可元の登録は不要です。「すべてのURL」をオフにすると許可元を限定できます。`browserOrigins` は移動先、`browserResourceOrigins` は CDN などの GET/HEAD 読み込み専用です。localhost も既定で利用できます。URL 範囲を限定した場合は正確な origin の許可と `allowLoopback` が必要です。メール・電話番号などは既定でマスクし、必要な場合にだけ `allowPersonalData` で表示を許可できます。パスワード・トークン・明示保護領域はこの設定でも保護します。

`adl_observe` の `text: {element_id, offset, length}` で長文の続きを取得できます。位置はマスク済みのテキストを基準にします。`adl_act` の `include_diff: true` は操作直後の差分を返し、ページ遷移後は全量（`reset: true`）に切り替えます。操作応答の `network_blocked` は操作自体の通信が遮断されたことを示し、無関係なサブリソースの遮断は `subresources_blocked` で示します。`write_blocked: true` は、ページが送った書き込みが遮断され、画面の表示が保存されていないことを示します。`ok: true` だけでサイト上の処理完了や保存とは判断できません。操作の後は、その操作が始めた通信が終わりページの変化が止まるまで（最長 400 ミリ秒）待ってから差分を作ります。警告は 1 回だけ返し、操作の応答にはその操作が起こした遮断だけを含めます。標準モードでは、fetch の POST などの書き込みは検索用途でも許可しません。

画像やテキスト内の未知の秘密情報を完全に検出する保証はありません。設定パネルやコマンドパレットの「緊急停止」で拡張が管理する操作を停止し、「操作を再開」で再開できます。すでにアプリへ渡った処理は取り消せません。

パネルで可視ブラウザ、アイドル期限、認証なしの HTTP(S) プロキシを設定できます。可視ブラウザのログイン引き継ぎには `adl_handoff` を使います。個別承認モードでは、同じ origin のサイト処理・フォーム通信を最大 120 秒許す専用の承認を受け、自動操作を停止します。この間は人間のクリック前にもサイトが送信・変更・削除を行えます。手動操作後に再開して観測し直してください。再開や期限終了でも送信済みの処理は取り消せません。

プロキシ経由の接続には、ネットワークの許可設定が適用されます。[対応環境と既知の制限](release-docs/KNOWN_ISSUES.md)を確認してください。

`adl_observe` は既定値（`enabled: true` や空の値など）を省いた JSON を返し、`format: "lines"` で行形式も返せます。既定の JSON・差分・scope・cursor も利用できます。`scope` はページ内検索で、`text:"v1.0: fixed"` のような引用、`role:` / `name:` / `id:` の指定ができます（詳しくは [操作設定](release-docs/OPERATIONS.md)）。リンクは `href` を、代替テキスト付きの画像・canvas は `img` として返し、隠し本文は除外し、除外があった要素に `hidden_text: true` を付けます。既定の観測は本文へ進む `landmarks` を返し、DOM は最大 64 階層まで取得します。`adl_act` の座標クリックは、最新の保持画像から `point: {frame_id,x,y}` を指定します。画像取得元の CSS ピクセルを使い、位置や対象が変わった場合は再取得が必要です。

ブラウザの `data-adl-sensitive`、`data-adl-classification="SECRET"` / `"UNKNOWN"` は子孫にも適用されます。子の `PUBLIC` 指定や `allowAllOperations` でも解除できません。観測では保護対象の内容をマスクし、領域内の操作を拒否します。画像と保持フレームのcropにもマスクを適用します。これらの明示マーカーは自動検出を補うものです。

select は `options_total` と `options_truncation` で総数と省略理由を返します。`response_budget` は予算を増やすと回復し、`source_limit` は初回100件の取得上限です。`adl_observe` の `options: {element_id, query, offset, limit}` で候補を検索・ページ取得できます。`byte_budget` は UTF-8 JSON の厳密なバイト上限です。互換の `token_budget` はその4分の1の推定値で、実トークン上限ではありません。両方を同時には指定できません。

## Rust 版 MCP サーバーをソースから試す

Rust と Cargo で、VS Code を経由せずに起動できる MCP サーバーをビルドできます。

```sh
cargo build --locked --release --manifest-path native/agentdesklink/Cargo.toml
```

MCP ホストの `command` に `native/agentdesklink/target/release/agentdesklink` の絶対パスを設定します。Windows の実行ファイル名は `agentdesklink.exe` です。ブラウザーを使う場合は、Chromium 系ブラウザーを用意し、`args` に `--config` と設定 JSON の絶対パスを指定してください。たとえば公開サイトを読み取り専用で開く設定は `{"browserOrigins":["https://example.com"],"browserJavaScript":true}` です。

`adl_open` で許可済みサイトを開き、`adl_observe` に `view: "semantic"` を指定すると、表示中のリンクやフォーム要素の ID を取得できます。`next_cursor` が返った場合は、同じ `session_id` で `cursor` に渡すと、観測時点の次ページを取得できます。`follow_link` が利用できるリンクは、`adl_act` に `action: "follow_link"`、`element_id`、`expected_revision` を指定して同じオリジン内で開けます。`view` の省略時は本文テキストを返します。

対象を絞るには、`scope` に `role:button, text:"検索"` や `within:要素ID` を指定します。ブラウザーのセマンティック観測には `depth` も指定できます。`since_revision` は保持中の観測との差分を返し、文書が入れ替わった場合は `reset: true` と全量を返します。本文や要素名の続きは、公開済みの ID と `text: {element_id, offset, length}` で取得できます。オフセットは取得済みのマスク済み本文に対する UTF-16 単位です。

セマンティック表示の `locator` に `{"by":"role","role":"button","name":"更新"}` または `{"by":"label","label":"メモ"}` を指定すると、表示中の対象を一件に絞り込みます。空白を正規化した上で、大文字・小文字を区別して完全一致します。名前には、対応する可視テキスト、HTML のラベル、`aria-label`、単一の可視テキスト領域を指す `aria-labelledby` を利用できます。複数一致や取得上限に達した場合はエラーを返します。

入力欄のプレースホルダーは `{"by":"placeholder","placeholder":"メモを入力"}` で検索できます。`data-testid` 属性を持つ可視要素は `{"by":"test_id","test_id":"memo-input"}` で検索でき、属性値を大文字・小文字や空白を含めて照合します。

単独起動の設定 JSON に `"browserJavaScript": true` と `"allowBrowserDomActions": true` を指定すると、観測済みの可視ボタン（`type="button"`）のクリックと、編集可能なテキスト入力欄への入力が有効になります。操作には DOM の `click` と `input` イベントを使います。`adl_act` に `action: "click"` または `"fill"`、`element_id`、`expected_revision` を指定します。入力時は `value` を渡します。操作を試行した時点から、そのセッションのページが発行するリソース通信を遮断します。フォーム送信には専用の準備とコミットが必要です。

`"allowBrowserTrustedClick": true` を追加すると、明示許可した数値のループバック HTTP オリジンで、同じ `click` 操作が Chromium の信頼済みポインター入力を使います。このモードでは、クリップボード、ファイル選択ダイアログ、`document.open()` などによる文書の書き直しを制限します。入力開始後に対象が変わった場合は `E_ACTION_UNCERTAIN` を返します。

同じ設定で、可視ボタンと同一オリジンのリンクへの `hover`、すでにフォーカスされている入力欄への `press` を使えます。`press` の `value` には `ArrowLeft`、`ArrowRight`、`ArrowUp`、`ArrowDown`、`Home`、`End`、`PageUp`、`PageDown`、`Escape` のいずれかを指定します。

`browserHeadless: false` を設定すると、専用プロファイルで Chromium のウィンドウを開きます。信頼済みポインター・キー入力と HTML5 ドラッグにはヘッドレス起動が必要です。

可視ブラウザーを都度承認モードで管理している場合は、`adl_handoff` の `pause` で手動操作の承認を要求できます。ローカルで承認した後に同じ `pause` を呼ぶと、最大 120 秒間、対象の同一オリジンに限って通信が許可されます。その間は MCP の自動操作が停止し、サイトのスクリプトからも通信が発生し得ます。`resume` で許可を取り消し、新しいリビジョンを観測してから操作を再開します。

`browserProxyServer` には認証情報を含まない HTTP(S) のオリジンを指定できます。HTTP は検査済みの宛先 IP に固定します。`browserProxyConnectByHostname` は HTTPS の CONNECT に適用し、サイトの TLS 証明書を検証します。

`allowBrowserDomActions` を有効にしたセマンティック表示では、チェック可能な要素に `check` と `checked`、単一選択欄に `select` と許可された候補を表示します。`adl_act` の `check` では `checked`、`select` では表示された候補の値かラベルを `value` に指定します。許可・拒否する操作ラベルは、単独起動の設定で `consequentialAllowLabels` と `consequentialDenyLabels` に設定できます。

`"allowBrowserHtml5Drag": true` を追加すると、明示許可した数値のループバック HTTP オリジンで Chromium の HTML5 ドラッグが有効になります。`div` などの可視領域を使い、ドラッグ元に `draggable="true"`、移動先に `data-adl-drop-target` を付けます。`adl_observe` のセマンティック表示で `drag` 操作と `drop_target` が示された要素を選び、`adl_act` に `action: "drag"`、`source_element_id`、`target_element_id`、`expected_revision` を指定します。

許可済みサイトのうち画像取得を認めるオリジンを、単独起動の設定 JSON の `browserVisualOrigins` に指定します。`adl_capture` は画面に表示されている範囲を CSS ピクセル座標で返します。パスワード欄、保護指定の領域、検出した秘密情報をマスクし、撮影中にページや表示の状態が変わった場合はエラーを返します。

`browserMaskSelectors` に `[{"origin":"https://example.com","selectors":[".private"]}]` の形式で、撮影可能なオリジンごとの追加マスクを設定できます。要素の構造や属性で指定します。

単独起動時に `desktop.visual.enabled` を有効にすると、Windows と macOS の許可済みウィンドウで `adl_capture` と `adl_record` を使用できます。`desktop` にはヘルパーと対象アプリの絶対パスを `helper` と `applicationPath` に、アプリ ID を `applicationId` に設定します。macOS では `desktop.visual.allowUnredacted` による許可も必要です。`maskRegions` にウィンドウ画像のピクセル座標で塗りつぶす矩形を指定できます。Windows の専用デスクトップで起動したアプリはキャプチャ対象外です。

単独起動で物理入力を使うには、`desktop.operationMode` を `standard`、`desktop.interactive.enabled` を `true` に設定し、`desktop.controlsPath` に信頼済み操作定義ファイルの絶対パスを指定します。対象を `interactive_desktop` モードで開き、最新の画像の `frame_id` とリビジョンを `adl_prepare_input` に渡します。`adl_commit_input` は発行された確認 ID を一度だけ受け付けます。`adl_gesture` を使う場合は、`desktop.interactive.surfaces` に許可する領域と操作の種類を設定します。

`adl_record` は時刻付きの PNG を 2〜16 枚返します。取得間隔は 50〜2,000 ミリ秒で、予定の開始時刻間の合計は最大 6 秒です。`adl_capture` に同じセッションの `frame_id` と `region` を指定すると、保存済みの画像から切り出せます。

### Rust のパッケージャーでプラットフォーム別 VSIX を作成する

リポジトリのルートから実行します。`build-extension` は VS Code のホストコードを Rust のコンパイラーでビルドします。`build-component` は実行中の OS と CPU に対応する MCP サーバーとデスクトップヘルパーをビルドし、VSIX に同梱します。次は Linux x64 の例です。

```sh
cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- build-extension --project .
cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- build-component --project . --target linux-x64 --output agentdesklink-linux-x64-native.vsix
```

Windows x64 は `win32-x64`、Apple silicon Mac は `darwin-arm64` を指定します。既存の VSIX は上書きせず、新しい出力名を指定します。Windows では MSVC、macOS では Xcode Command Line Tools を使用します。CMake と Swift は不要です。`artifacts/` に実行 OS 用の VSIX を作るだけなら、`cargo adl-package` 1 つで足ります。

ホストとプロジェクトのバージョンに対応する `artifacts/` 内のコンポーネントは、`cargo run --locked --manifest-path scripts/native-vsix/Cargo.toml -- verify --project . --require-desktop-helper` で検証できます。

開発用の `runtime/` は `cargo adl-prepare-runtime` で準備できます。Rust サーバーとヘルパーを組み立て、完成後に管理対象のランタイムを入れ替えます。開発中は `cargo run --locked --manifest-path native/agentdesklink/Cargo.toml -- --config "path to config.json"` で Rust サーバーを起動できます。実際の MCP ホストにはビルド済み実行ファイルを指定してください。

## 旧形式の設定ファイルを使う

従来形式の設定ファイルは Rust サーバーの `--config` で読み込めます。旧形式を明示する場合は `--compat-config` も使えます。`operationMode` を省略したときは、`controls` で現在のページのセレクターに一意に一致するボタンの `click` と、対応する入力欄の `fill`、`check`、`select` を許可できます。同一オリジンのリンクへの移動には `follow_link` も使えます。画面取得の許可とマスクは、同じオリジンでも設定したブラウザー対象ごとに適用します。デスクトップでは、読み取り専用モード以外で `controlsPath` の許可リストを使えます。`auditPath` はセッションの開始、画像の取得、操作の開始・完了、アプリケーションの状態取得・起動・終了を JSON Lines 形式で記録します。対応外の設定は起動時に拒否します。

```sh
cargo run --locked --manifest-path native/agentdesklink/Cargo.toml -- --config path/to/config.json
```

画面取得のポリシーはセッションを開いた対象にひも付き、同一オリジン内の移動でもその対象の設定を使います。`controls` で許可したリンクの `click` は DOM の合成クリックを発火し、ページの `preventDefault` を尊重します。`controls` の `hover` と `press` は、ヘッドレス Chromium と数値ループバック HTTP の対象を指定した場合に使えます。フォーカス済みの入力欄では、上記9種類のキーを指定できます。

旧設定の `startupTimeoutMs` はセッションを開く操作、`actionTimeoutMs` は対応する同期ツール呼び出しの上限です。どちらも100から120000ミリ秒の範囲で指定できます。各ネイティブ操作固有の上限も適用されます。

型検査は Rust のランチャーから実行できます。`--reference` を付けると、同じプロジェクト設定を公式のネイティブ TypeScript コンパイラーでも検査します。どちらも Node.js のインストールは不要です。

```sh
cargo run --locked --manifest-path scripts/typecheck/Cargo.toml -- --project . --reference
```

製品のサーバーも VS Code 拡張の処理も Rust 製です（`native/agentdesklink`。拡張の処理は `agentdesklink --host-extension` のサイドカー）。開発・ビルド・整形・回帰テストのどれにも Node.js と npm は要りません。VS Code が読み込む薄いシム（`src/extension/shim.cts`）と Webview の汎用スクリプト（`media/settings.js`）だけが JavaScript で、VS Code 自身が実行します。

このリポジトリを clone し、そのフォルダーで以下を実行します。Rust 1.89 以上が必要です。Windows では MSVC C++ ビルドツール、macOS では Xcode Command Line Tools も使用します。主なコマンドは、リポジトリ直下の `.cargo/config.toml` に `cargo adl-*` の別名として定義してあります（別名の後ろの引数はそのまま渡ります）。

```sh
# 回帰テスト（全 Rust クレート、シムの型検査、整形の検査）。--chromium でブラウザーを使うテストも実行し、
# --deny-node で node・npm・npx を呼ぶものやそれを要するファイルがあれば失敗にする
cargo adl-test --chromium /path/to/chrome --deny-node
# 整形の検査と整形（Biome。固定版を取得して SHA-256 を検証）
cargo adl-fmt-check
cargo adl-fmt
# 拡張のビルドと実行 OS 用 VSIX の作成（artifacts/ に出力）、その検証
cargo adl-package
cargo adl-verify
```

公開サイトの受入テストは `cargo adl-test --chromium /path/to/chrome --live` で実行します（ネットワークが必要）。VS Code 実機のハーネスは、作成した VSIX を `--vscode-archive` に渡すと試験ランナーが実行します（`cargo adl-test --vscode-archive <VSIX>`）。単独では、VSIX を `ADL_VSIX_SMOKE_ARCHIVE` に指定して `cargo test --manifest-path scripts/native-vsix/Cargo.toml --test vscode_host -- --ignored` で実行します。Windows では VS Code を別のデスクトップで動かすので、画面には現れず、フォーカスも奪いません。既定はパネルの表示まで確かめる `full` で、`ADL_VSCODE_HOST_LEVEL=wire` で通信の確認だけに絞れます。

別のターミナルでローカルデモを起動します。

```sh
cargo run --locked --manifest-path scripts/acceptance/Cargo.toml -- demo-server
```

MCP ホストから、デモ用ポリシーを指定してサーバーを起動します。パスは実際の絶対パスへ置き換えてください。ホストによって設定ファイルの形式は異なります。実行ファイルは `cargo build --locked --release --manifest-path native/agentdesklink/Cargo.toml` で作ります。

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

サーバーは stdio 接続です。ソースからのビルドには Rust と Cargo が必要です。デスクトップを利用する場合は OS 用 helper もビルドします。Linux では `at-spi2-core` を導入し、`cargo build --locked --release --manifest-path native/linux-atspi-rs/Cargo.toml` を実行します。

CLI の相対 `auditPath` はポリシー JSON のあるディレクトリから解決します。書き込めない場合は、接続前に標準エラーへ原因コードを出して停止します。

設定と利用範囲は[操作設定と承認](release-docs/OPERATIONS.md)を参照してください。

### 設定例

| 試したいこと | 設定ファイル |
| --- | --- |
| ローカルのブラウザデモ | [demo.json](config/demo.json) |
| ブラウザの画像取得 | [visual.example.json](config/visual.example.json) |
| macOS 計算機の操作 | [macos-calculator.example.json](config/macos-calculator.example.json) |
| Windows 文字コード表の操作 | [windows-character-map.example.json](config/windows-character-map.example.json) |
| Linux アプリ（AT-SPI2）の標準モード操作 | [linux-atspi.example.json](config/linux-atspi.example.json) |

## ガイド

- [インストールとはじめ方](release-docs/INSTALL.md)
- [このバージョンの変更点](release-docs/RELEASE_NOTES_ja.md)
- [対応環境と既知の制限](release-docs/KNOWN_ISSUES.md)
- [更新の設定](release-docs/UPDATES.md)

## ライセンス

[MIT License](LICENSE)。同梱する第三者ソフトウェアには、それぞれのライセンスが適用されます。
