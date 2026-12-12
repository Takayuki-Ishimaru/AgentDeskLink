//! P5. Desktop application selection (replaces `desktop-app.ts`).
//!
//! Extraction of plist strings, resolution of `.app` bundles, the id
//! proposal and validation of a selected path. Everything here only reads the
//! file system; nothing is executed. The file dialog itself is
//! `VsCode::ui_open_dialog`.
//!
//! `platform` is the logical platform (`"darwin"`, `"win32"`, `"linux"`, ...)
//! whose rules apply; the file system calls are those of the machine the code
//! runs on (as in the TypeScript original, where `path` and `fs` were the
//! host's).

use std::collections::BTreeMap;
use std::path::Path;

const MAX_PLIST_BYTES: u64 = 1_048_576;

const MANUAL_ID_JA: &str = "アプリ ID は Bundle Identifier を手入力してください（例: defaults read \"<アプリ>/Contents/Info\" CFBundleIdentifier）。";
const MANUAL_ID_EN: &str = "Enter the bundle identifier as the app ID yourself (for example: defaults read \"<app>/Contents/Info\" CFBundleIdentifier).";

/// What the open dialog's selection resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopPick {
    pub app_path: String,
    /// A suggested application id, when one could be derived.
    pub app_id: Option<String>,
    /// Whether the suggestion replaces an id the user already typed.
    pub replace_id: bool,
    /// Bilingual notes (`"ja / en"`) for the user.
    pub notes: Vec<String>,
}

/// A validated `(id, path)` pair as it is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Validated {
    pub app_id: String,
    pub app_path: String,
    pub notes: Vec<String>,
}

fn bi(ja: &str, en: &str) -> String {
    format!("{ja} / {en}")
}

fn manual_id() -> String {
    bi(MANUAL_ID_JA, MANUAL_ID_EN)
}

/// `path.win32.isAbsolute`: drive or rooted form, on every host.
fn win_is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    if matches!(b.first(), Some(b'/' | b'\\')) {
        return true;
    }
    matches!(b.first(), Some(c) if c.is_ascii_alphabetic())
        && b.get(1) == Some(&b':')
        && matches!(b.get(2), Some(b'/' | b'\\'))
}

/// `path.win32.resolve` of an absolute path: lexical, `\` separators.
/// The drive letter keeps its case and `\\server\share` stays a UNC root.
#[cfg_attr(not(windows), allow(dead_code))]
fn win_resolve(p: &str) -> String {
    let unified = p.replace('/', "\\");
    let bytes = unified.as_bytes();
    let (root, rest) = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        (format!("{}\\", &unified[..2]), &unified[2..])
    } else if let Some(unc) = unified
        .strip_prefix("\\\\")
        .filter(|unc| !unc.starts_with('\\'))
    {
        let mut names = unc.splitn(3, '\\');
        match (names.next(), names.next()) {
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty() => (
                format!("\\\\{server}\\{share}\\"),
                names.next().unwrap_or(""),
            ),
            _ => ("\\".to_owned(), unc),
        }
    } else {
        ("\\".to_owned(), unified.as_str())
    };
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop();
        } else {
            stack.push(seg);
        }
    }
    format!("{root}{}", stack.join("\\"))
}

/// Host `path.isAbsolute` / `path.resolve` / `path.join` (the host's rules).
#[cfg(windows)]
mod host {
    use super::win_is_absolute;
    pub fn is_absolute(p: &str) -> bool {
        win_is_absolute(p)
    }
    pub fn resolve(p: &str) -> String {
        super::win_resolve(p)
    }
    pub fn join(dir: &str, name: &str) -> String {
        let trimmed = dir.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            "\\".to_string()
        } else {
            format!("{trimmed}\\{name}")
        }
    }
}

#[cfg(not(windows))]
mod host {
    pub fn is_absolute(p: &str) -> bool {
        p.starts_with('/')
    }
    pub fn resolve(p: &str) -> String {
        let mut stack: Vec<&str> = Vec::new();
        for seg in p.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                stack.pop();
            } else {
                stack.push(seg);
            }
        }
        format!("/{}", stack.join("/"))
    }
    pub fn join(dir: &str, name: &str) -> String {
        let trimmed = dir.trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            format!("{trimmed}/{name}")
        }
    }
}

/// `fs.realpath`: canonical, on Windows without the `\\?\` prefix.
fn real_path(path: &Path) -> Option<String> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let text = canonical.to_string_lossy().into_owned();
    #[cfg(windows)]
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return Some(match rest.strip_prefix("UNC\\") {
            Some(unc) => format!("\\\\{unc}"),
            None => rest.to_string(),
        });
    }
    Some(text)
}

fn is_bundle(file: &str) -> bool {
    file.to_lowercase().ends_with(".app")
}

fn ends_exe(file: &str) -> bool {
    file.to_lowercase().ends_with(".exe")
}

#[derive(PartialEq, Eq)]
enum Kind {
    File,
    Directory,
    Missing,
    Other,
}

fn kind(file: &str) -> Kind {
    match std::fs::metadata(file) {
        Ok(st) if st.is_file() => Kind::File,
        Ok(st) if st.is_dir() => Kind::Directory,
        Ok(_) => Kind::Other,
        Err(_) => Kind::Missing,
    }
}

/// A regular file; on a non-win32 logical platform also executable per the
/// host (an execute bit on Unix, any regular file on a Windows host).
fn executable(file: &str, platform: &str) -> bool {
    if kind(file) != Kind::File {
        return false;
    }
    if platform == "win32" {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(file).is_ok_and(|st| st.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `path.basename` of the host.
fn basename(file: &str) -> String {
    Path::new(file)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `decodeEntities`: named and numeric entities, case-insensitive; an invalid
/// numeric code or an unknown name stays as written.
fn decode_entities(value: &str) -> String {
    let b = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'&' {
            let start = i;
            while i < b.len() && b[i] != b'&' {
                i += 1;
            }
            out.push_str(&value[start..i]);
            continue;
        }
        let start = i;
        let mut j = i + 1;
        let mut entity = String::new();
        let mut hex = false;
        if b.get(j) == Some(&b'#') {
            j += 1;
            hex = b.get(j) == Some(&b'x') || b.get(j) == Some(&b'X');
            if hex {
                j += 1;
            }
            let ds = j;
            while matches!(b.get(j), Some(c) if (hex && c.is_ascii_hexdigit()) || (!hex && c.is_ascii_digit()))
            {
                j += 1;
            }
            if j > ds && b.get(j) == Some(&b';') {
                entity = value[ds..j].to_lowercase();
                j += 1;
            } else {
                out.push('&');
                i = start + 1;
                continue;
            }
        } else {
            for name in ["quot", "apos", "amp", "lt", "gt"] {
                let end = i + 1 + name.len();
                if value
                    .get(i + 1..end)
                    .is_some_and(|s| s.eq_ignore_ascii_case(name))
                    && b.get(end) == Some(&b';')
                {
                    entity = name.to_string();
                    j = end + 1;
                    break;
                }
            }
            if entity.is_empty() {
                out.push('&');
                i = start + 1;
                continue;
            }
        }
        i = j;
        match entity.as_str() {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let radix = if hex { 16 } else { 10 };
                let code = u32::from_str_radix(&entity, radix)
                    .ok()
                    .filter(|code| *code > 0)
                    .and_then(char::from_u32);
                match code {
                    Some(c) => out.push(c),
                    None => out.push_str(&value[start..i]),
                }
            }
        }
    }
    out
}

/// `<plist` followed by whitespace or `>`.
fn has_plist_tag(text: &str) -> bool {
    let b = text.as_bytes();
    let mut from = 0;
    while let Some(p) = b[from..].windows(6).position(|w| w == b"<plist") {
        let at = from + p;
        if b
            .get(at + 6)
            .is_some_and(|c| matches!(c, b'>' | b' ' | 0x09..=0x0d))
        {
            return true;
        }
        from = at + 6;
    }
    false
}

/// Removes comments, processing instructions and DOCTYPE declarations.
fn strip_markup(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            let start = i;
            while i < b.len() && b[i] != b'<' {
                i += 1;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        if b[i..].starts_with(b"<!--") {
            i = match find_bytes(&b[i + 4..], b"-->") {
                Some(end) => i + 4 + end + 3,
                None => b.len(),
            };
            continue;
        }
        if b[i..].starts_with(b"<?") {
            i = match find_bytes(&b[i + 2..], b"?>") {
                Some(end) => i + 2 + end + 2,
                None => b.len(),
            };
            continue;
        }
        // Compared as bytes: the text after `<!` may be anything.
        if b.len() - i >= 9 && b[i..i + 9].eq_ignore_ascii_case(b"<!doctype") {
            i = match find_bytes(&b[i..], b">") {
                Some(end) => i + end + 1,
                None => b.len(),
            };
            continue;
        }
        out.push('<');
        i += 1;
    }
    out
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

enum Token<'a> {
    Text(&'a str),
    Tag {
        closing: bool,
        name: &'a str,
        self_closing: bool,
    },
}

/// The original tokenizer: `<(\/?)([A-Za-z]+)[^>]*?(\/?)>|([^<]+)`.
fn tokenize(body: &str) -> Vec<Token<'_>> {
    let b = body.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            let start = i;
            while i < b.len() && b[i] != b'<' {
                i += 1;
            }
            tokens.push(Token::Text(&body[start..i]));
            continue;
        }
        i += 1;
        let closing = b.get(i) == Some(&b'/');
        if closing {
            i += 1;
        }
        let ns = i;
        while matches!(b.get(i), Some(c) if c.is_ascii_alphabetic()) {
            i += 1;
        }
        if i == ns {
            // Not a tag: the original expression skips the character.
            continue;
        }
        let name = &body[ns..i];
        let gt = match find_bytes(&b[i..], b">") {
            Some(off) => i + off,
            None => break,
        };
        let self_closing = b[i..gt].ends_with(b"/");
        i = gt + 1;
        tokens.push(Token::Tag {
            closing,
            name,
            self_closing,
        });
    }
    tokens
}

/// Top-level string entries of an XML property list. Binary (`bplist`) or
/// non-plist input returns `None`.
pub fn parse_xml_plist_strings(text: &str) -> Option<BTreeMap<String, String>> {
    if text.starts_with("bplist") || !has_plist_tag(text) {
        return None;
    }
    let body = strip_markup(text);
    let mut entries = BTreeMap::new();
    let mut depth = 0usize;
    let mut key: Option<String> = None;
    let mut reading: Option<&str> = None;
    let mut buffer = String::new();
    for token in tokenize(&body) {
        match token {
            Token::Text(t) => {
                if reading.is_some() {
                    buffer.push_str(t);
                }
            }
            Token::Tag {
                closing,
                name,
                self_closing,
            } => {
                if name == "plist" {
                    continue;
                }
                if name == "dict" || name == "array" {
                    if closing {
                        depth = depth.saturating_sub(1);
                        if depth <= 1 {
                            key = None;
                        }
                    } else if self_closing {
                        if depth == 1 {
                            key = None;
                        }
                    } else {
                        depth += 1;
                        if depth == 2 {
                            key = None;
                        }
                    }
                    continue;
                }
                if depth != 1 {
                    continue;
                }
                if name == "key" || name == "string" {
                    if !closing && !self_closing {
                        reading = Some(name);
                        buffer.clear();
                    } else if self_closing && name == "string" {
                        if let Some(k) = key.take() {
                            entries.insert(k, String::new());
                        }
                    } else if closing && reading == Some(name) {
                        if name == "key" {
                            key = Some(decode_entities(&buffer));
                        } else if let Some(k) = key.take() {
                            entries.insert(k, decode_entities(&buffer));
                        }
                        reading = None;
                    }
                    continue;
                }
                if !closing {
                    key = None;
                }
            }
        }
    }
    Some(entries)
}

/// A short, label-safe application id derived from a file name.
pub fn suggest_app_id(file: &str) -> String {
    let base = file
        .split(['/', '\\'])
        .rfind(|s| !s.is_empty())
        .unwrap_or("");
    let dot = base.rfind('.');
    let base = match dot {
        Some(i) if base[i..].to_lowercase() == ".exe" || base[i..].to_lowercase() == ".app" => {
            &base[..i]
        }
        _ => base,
    };
    let mut out = String::new();
    let mut dash = false;
    for ch in base.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
            if dash {
                out.push('-');
                dash = false;
            }
            out.push(ch);
        } else {
            dash = true;
        }
    }
    if dash && !out.is_empty() {
        out.push('-');
    }
    out.trim_matches('-').chars().take(128).collect()
}

/// The `<bundle>.app` that contains `file`, when file sits under Contents/MacOS.
fn enclosing_bundle(file: &str) -> Option<String> {
    let resolved = host::resolve(file);
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let parts: Vec<&str> = resolved.split(sep).collect();
    // As in the original, the first part (the root) is never a candidate.
    (1..parts.len().saturating_sub(2)).rev().find_map(|i| {
        (is_bundle(parts[i]) && parts[i + 1] == "Contents" && parts[i + 2] == "MacOS")
            .then(|| parts[..=i].join(&sep.to_string()))
    })
}

enum Plist {
    Missing,
    Binary,
    Unreadable,
    Xml(BTreeMap<String, String>),
}

fn read_plist(bundle: &str) -> Plist {
    let file = host::join(&host::join(bundle, "Contents"), "Info.plist");
    let st = match std::fs::metadata(&file) {
        Ok(st) => st,
        Err(e) => {
            return if e.kind() == std::io::ErrorKind::NotFound {
                Plist::Missing
            } else {
                Plist::Unreadable
            };
        }
    };
    if !st.is_file() || st.len() > MAX_PLIST_BYTES {
        return Plist::Unreadable;
    }
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(_) => return Plist::Unreadable,
    };
    if bytes.starts_with(b"bplist") {
        return Plist::Binary;
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    match parse_xml_plist_strings(&text) {
        Some(entries) => Plist::Xml(entries),
        None => Plist::Binary,
    }
}

/// At most the first 8 entries of `<bundle>/Contents/MacOS`, sorted, ", ".
fn macos_names(bundle: &str) -> String {
    let dir = host::join(&host::join(bundle, "Contents"), "MacOS");
    let Ok(read) = std::fs::read_dir(&dir) else {
        return String::new();
    };
    let mut names: Vec<String> = read
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.truncate(8);
    names.join(", ")
}

fn pick_mac(selected: &str) -> Result<DesktopPick, String> {
    let kind_ = kind(selected);
    if kind_ == Kind::Missing || kind_ == Kind::Other {
        return Err(
            "選択した項目が見つかりません。 / The selected item was not found.".to_string(),
        );
    }
    let bundle = if kind_ == Kind::Directory {
        if is_bundle(selected) {
            Some(host::resolve(selected))
        } else {
            None
        }
    } else {
        enclosing_bundle(selected)
    };
    if kind_ == Kind::Directory && bundle.is_none() {
        return Err(
            "フォルダーではなく .app（またはその Contents/MacOS 内の実行ファイル）を選んでください。 / Choose an .app bundle, or the executable inside its Contents/MacOS folder, not a plain folder."
                .to_string(),
        );
    }
    let bundle = match bundle {
        None => {
            if !executable(selected, "darwin") {
                return Err(
                    "実行可能なファイルを選んでください。 / Choose an executable file.".to_string(),
                );
            }
            let app_path = real_path(Path::new(selected)).ok_or_else(|| {
                "選択した項目が見つかりません。 / The selected item was not found.".to_string()
            })?;
            return Ok(DesktopPick {
                app_path,
                app_id: None,
                replace_id: false,
                notes: vec![
                    ".app の外の実行ファイルです。 / This executable is not inside an .app bundle."
                        .to_string(),
                    manual_id(),
                ],
            });
        }
        Some(bundle) => bundle,
    };
    let plist = read_plist(&bundle);
    if kind_ == Kind::File {
        if !executable(selected, "darwin") {
            return Err(
                "実行可能なファイルを選んでください。 / Choose an executable file.".to_string(),
            );
        }
        let app_path = real_path(Path::new(selected)).ok_or_else(|| {
            "実行ファイルが見つかりません。 / The executable was not found.".to_string()
        })?;
        if let Plist::Xml(entries) = &plist
            && entries.get("CFBundleExecutable").map(String::as_str)
                == Some(basename(selected).as_str())
        {
            let app_id = entries.get("CFBundleIdentifier").cloned();
            let notes = if app_id.is_some() {
                Vec::new()
            } else {
                vec![manual_id()]
            };
            return Ok(DesktopPick {
                app_path,
                app_id,
                replace_id: true,
                notes,
            });
        }
        return Ok(DesktopPick {
            app_path,
            app_id: None,
            replace_id: false,
            notes: vec![manual_id()],
        });
    }
    let entries = match plist {
        Plist::Xml(entries) => entries,
        state => {
            let names = macos_names(&bundle);
            let binary = matches!(state, Plist::Binary);
            let ja = format!(
                "{}「Contents/MacOS」内の実行ファイル{}を選び直してください。{}",
                if binary {
                    "Info.plist がバイナリ形式のため自動で読めません。"
                } else {
                    "Info.plist を読めません。"
                },
                if names.is_empty() {
                    String::new()
                } else {
                    format!("（{names}）")
                },
                MANUAL_ID_JA
            );
            let en = format!(
                "{} Select the executable in Contents/MacOS{} instead. {}",
                if binary {
                    "Info.plist is in binary format and cannot be read automatically."
                } else {
                    "Info.plist cannot be read."
                },
                if names.is_empty() {
                    String::new()
                } else {
                    format!(" ({names})")
                },
                MANUAL_ID_EN
            );
            return Err(bi(&ja, &en));
        }
    };
    let name = match entries.get("CFBundleExecutable") {
        Some(name) if !name.is_empty() && basename(name) == *name && !name.contains('\0') => {
            name.clone()
        }
        _ => {
            return Err(
                "Info.plist に CFBundleExecutable がありません。Contents/MacOS 内の実行ファイルを直接選んでください。 / Info.plist has no CFBundleExecutable. Select the executable in Contents/MacOS directly."
                    .to_string(),
            );
        }
    };
    let macos = host::join(&host::join(&bundle, "Contents"), "MacOS");
    let exe = host::join(&macos, &name);
    if !executable(&exe, "darwin") {
        return Err(format!(
            "実行ファイルが見つかりません: Contents/MacOS/{name} / Executable not found: Contents/MacOS/{name}"
        ));
    }
    let app_path = real_path(Path::new(&exe))
        .ok_or_else(|| format!("実行ファイルが見つかりません: Contents/MacOS/{name} / Executable not found: Contents/MacOS/{name}"))?;
    let app_id = entries.get("CFBundleIdentifier").cloned();
    let notes = if app_id.is_some() {
        Vec::new()
    } else {
        vec![manual_id()]
    };
    Ok(DesktopPick {
        app_path,
        app_id,
        replace_id: true,
        notes,
    })
}

/// Turns what the user picked in the open dialog into an application path and
/// an id suggestion. `Err` holds the bilingual message for the user.
pub fn resolve_selection(selected: &str, platform: &str) -> Result<DesktopPick, String> {
    if selected.is_empty() || selected.contains('\0') || !host::is_absolute(selected) {
        return Err("絶対パスを選んでください。 / Choose an absolute path.".to_string());
    }
    if platform == "darwin" {
        return pick_mac(selected);
    }
    if platform == "win32" {
        if !ends_exe(selected) || kind(selected) != Kind::File {
            return Err(
                ".exe ファイルを選んでください（ショートカット .lnk やフォルダーは使えません）。 / Choose an .exe file; shortcuts (.lnk) and folders cannot be used."
                    .to_string(),
            );
        }
        let suggested = suggest_app_id(selected);
        return Ok(DesktopPick {
            app_path: host::resolve(selected),
            app_id: if suggested.is_empty() { None } else { Some(suggested) },
            replace_id: false,
            notes: vec![
                "アプリ ID は AI に見せる名前です。必要なら変更できます。 / The app ID is only the name shown to the AI; change it if you like."
                    .to_string(),
            ],
        });
    }
    if !executable(selected, platform) {
        return Err(
            "実行可能なファイルを選んでください。 / Choose an executable file.".to_string(),
        );
    }
    let suggested = suggest_app_id(selected);
    Ok(DesktopPick {
        app_path: host::resolve(selected),
        app_id: if suggested.is_empty() { None } else { Some(suggested) },
        replace_id: false,
        notes: vec![
            "アプリ ID は AT-SPI のアプリケーション名に合わせてください（提案はファイル名です）。 / Set the app ID to the AT-SPI application name; the suggestion is the file name."
                .to_string(),
        ],
    })
}

/// Checks a typed id/path pair before it is written as a trusted workspace
/// setting. Both empty is valid and means "clear". `Err` holds the bilingual
/// message for the user.
pub fn validate(app_id: &str, app_path: &str, platform: &str) -> Result<Validated, String> {
    let app_id = app_id.trim();
    let app_path = app_path.trim();
    if app_id.is_empty() && app_path.is_empty() {
        return Ok(Validated {
            app_id: String::new(),
            app_path: String::new(),
            notes: Vec::new(),
        });
    }
    if app_id.is_empty() || app_path.is_empty() {
        return Err(
            "アプリ ID と実行ファイルのパスは両方入力してください。 / Enter both the app ID and the executable path."
                .to_string(),
        );
    }
    if app_id.encode_utf16().count() > 128
        || app_id.chars().any(|c| (c as u32) <= 0x1f || c == '\u{7f}')
    {
        return Err(
            "アプリ ID は 128 文字以内の 1 行にしてください。 / The app ID must be one line of at most 128 characters."
                .to_string(),
        );
    }
    if app_id.contains('*') {
        return Err(
            "ワイルドカードは使えません。アプリを 1 つだけ指定してください。 / Wildcards are not allowed; name exactly one application."
                .to_string(),
        );
    }
    let absolute = if platform == "win32" {
        win_is_absolute(app_path)
    } else {
        host::is_absolute(app_path)
    };
    if !absolute || app_path.contains('\0') {
        return Err(
            "実行ファイルは絶対パスで指定してください。 / The executable must be an absolute path."
                .to_string(),
        );
    }
    let mut notes: Vec<String> = Vec::new();
    if platform == "darwin" {
        if kind(app_path) == Kind::Directory {
            let suggestion = if is_bundle(app_path) {
                match pick_mac(app_path) {
                    Ok(pick) => pick.app_path,
                    Err(_) => String::new(),
                }
            } else {
                String::new()
            };
            let ja = format!(
                ".app ではなく、その中の Contents/MacOS/<実行ファイル> を指定してください。「参照…」で .app を選ぶと自動で解決します。{}",
                if suggestion.is_empty() {
                    String::new()
                } else {
                    format!("候補: {suggestion}")
                }
            );
            let en = format!(
                "Specify the executable inside Contents/MacOS/<executable>, not the .app. Browse… resolves a selected .app for you.{}",
                if suggestion.is_empty() {
                    String::new()
                } else {
                    format!(" Suggested: {suggestion}")
                }
            );
            return Err(bi(&ja, &en));
        }
        if !executable(app_path, "darwin") {
            return Err(
                "実行ファイルが見つかりません。 / The executable was not found.".to_string(),
            );
        }
        let real = real_path(Path::new(app_path)).ok_or_else(|| {
            "実行ファイルが見つかりません。 / The executable was not found.".to_string()
        })?;
        if real != app_path {
            notes.push(format!(
                "シンボリックリンクを解決して保存します: {real} / Saved with symbolic links resolved: {real}"
            ));
        }
        return Ok(Validated {
            app_id: app_id.to_string(),
            app_path: real,
            notes,
        });
    }
    if platform == "win32" && !ends_exe(app_path) {
        return Err(".exe ファイルを指定してください。 / Specify an .exe file.".to_string());
    }
    if !executable(app_path, platform) {
        return Err(
            "ファイルが見つからないか、実行できません。 / The file was not found or is not executable.".to_string(),
        );
    }
    Ok(Validated {
        app_id: app_id.to_string(),
        app_path: app_path.to_string(),
        notes,
    })
}

#[cfg(test)]
mod tests;
