//! Port of `tests/extension/desktop-app.test.cjs`; each test names the old
//! test it replaces.

use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory with a canonical path; removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "adl-desktop-app-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&base).unwrap();
        Self(real(&base))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `fs.realpathSync` as the implementation must report it: canonical, and on
/// Windows without the `\\?\` prefix.
fn real(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap();
    let text = canonical.to_string_lossy().into_owned();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => canonical,
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn chmod(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn plist_of(entries: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>{entries}</dict></plist>"
    )
}

struct Bundle {
    app: PathBuf,
    exe: PathBuf,
}

struct BundleSpec<'a> {
    name: &'a str,
    executable: &'a str,
    id: &'a str,
    plist: Option<Vec<u8>>,
    make: bool,
}

impl Default for BundleSpec<'_> {
    fn default() -> Self {
        Self {
            name: "Calc",
            executable: "Calc",
            id: "com.example.calc",
            plist: None,
            make: true,
        }
    }
}

fn make_bundle(dir: &Path, spec: BundleSpec<'_>) -> Bundle {
    let app = dir.join(format!("{}.app", spec.name));
    let macos = app.join("Contents").join("MacOS");
    fs::create_dir_all(&macos).unwrap();
    let exe = macos.join(spec.executable);
    if spec.make {
        fs::write(&exe, "binary").unwrap();
        chmod(&exe, 0o755);
    }
    let plist = spec.plist.unwrap_or_else(|| {
        plist_of(&format!(
            "<key>CFBundleExecutable</key><string>{}</string><key>CFBundleIdentifier</key><string>{}</string>",
            spec.executable, spec.id
        ))
        .into_bytes()
    });
    fs::write(app.join("Contents").join("Info.plist"), plist).unwrap();
    Bundle { app, exe }
}

/// Replaces: 'XML property lists give top-level strings only; binary and
/// non-plist input is refused'.
#[test]
fn xml_property_lists_give_top_level_strings_only() {
    let entries = parse_xml_plist_strings(&plist_of(
        "<!-- note --><key>CFBundleExecutable</key><string>My &amp; App</string><key>CFBundleURLTypes</key><array><dict><key>CFBundleExecutable</key><string>nested</string></dict></array><key>LSUIElement</key><true/><key>CFBundleIdentifier</key><string>com.example.app</string><key>Empty</key><string/><key>Version</key><integer>3</integer><key>Name</key><string>&#x41;&#66;</string>",
    ))
    .unwrap();
    let expected: BTreeMap<String, String> = [
        ("CFBundleExecutable", "My & App"),
        ("CFBundleIdentifier", "com.example.app"),
        ("Empty", ""),
        ("Name", "AB"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    assert_eq!(entries, expected);
    assert_eq!(parse_xml_plist_strings("bplist00\u{1}\u{2}"), None);
    assert_eq!(parse_xml_plist_strings("not a property list"), None);
    let nested = parse_xml_plist_strings(&plist_of(
        "<key>A</key><dict><key>B</key><string>x</string></dict><key>C</key><string>y</string>",
    ))
    .unwrap();
    assert_eq!(nested.get("C").map(String::as_str), Some("y"));
    assert!(!nested.contains_key("B"));
    // Entities that are not valid stay as written; an unknown one is not an entity.
    let odd = parse_xml_plist_strings(&plist_of(
        "<key>K</key><string>&#0;&#x110000;&bogus;&LT;&#X42;</string>",
    ))
    .unwrap();
    assert_eq!(
        odd.get("K").map(String::as_str),
        Some("&#0;&#x110000;&bogus;<B")
    );
}

/// Replaces: 'macOS: choosing an .app resolves
/// Contents/MacOS/<CFBundleExecutable> and suggests the bundle identifier'.
#[test]
fn macos_choosing_an_app_resolves_the_executable_and_suggests_the_bundle_identifier() {
    let dir = Dir::new();
    let Bundle { app, exe } = make_bundle(
        dir.path(),
        BundleSpec {
            name: "My Calc",
            executable: "CalcEngine",
            id: "com.example.mycalc",
            ..BundleSpec::default()
        },
    );
    let picked = resolve_selection(&text(&app), "darwin").unwrap();
    assert_eq!(picked.app_path, text(&real(&exe)));
    assert_eq!(picked.app_id.as_deref(), Some("com.example.mycalc"));
    assert!(picked.replace_id);
    assert!(picked.notes.is_empty());
    let direct = resolve_selection(&text(&exe), "darwin").unwrap();
    assert_eq!(direct.app_id.as_deref(), Some("com.example.mycalc"));
    assert_eq!(direct.app_path, text(&real(&exe)));
    assert!(direct.replace_id);
    let other = exe.parent().unwrap().join("Helper");
    fs::write(&other, "x").unwrap();
    chmod(&other, 0o755);
    let helper = resolve_selection(&text(&other), "darwin").unwrap();
    assert_eq!(helper.app_id, None);
    assert!(!helper.replace_id);
    assert!(!helper.notes.is_empty());
}

/// Replaces: 'macOS: binary or missing plists and bad bundles are explained
/// instead of guessed'.
#[test]
fn macos_binary_or_missing_plists_and_bad_bundles_are_explained() {
    let dir = Dir::new();
    let binary = make_bundle(
        dir.path(),
        BundleSpec {
            name: "Binary",
            executable: "BinApp",
            plist: Some(b"bplist00\x00\x01".to_vec()),
            ..BundleSpec::default()
        },
    );
    let refused = resolve_selection(&text(&binary.app), "darwin").unwrap_err();
    assert!(refused.contains("binary format"), "{refused}");
    assert!(refused.contains("バイナリ形式"), "{refused}");
    assert!(
        refused.contains("BinApp"),
        "lists what is in Contents/MacOS: {refused}"
    );
    assert!(refused.contains("CFBundleIdentifier"), "{refused}");
    assert!(refused.contains(" / "), "bilingual: {refused}");
    let none = make_bundle(
        dir.path(),
        BundleSpec {
            name: "None",
            executable: "NoPlist",
            ..BundleSpec::default()
        },
    );
    fs::remove_file(none.app.join("Contents").join("Info.plist")).unwrap();
    let missing = resolve_selection(&text(&none.app), "darwin").unwrap_err();
    assert!(missing.contains("Info.plist cannot be read."), "{missing}");
    assert!(missing.contains("(NoPlist)"), "{missing}");
    let gone = make_bundle(
        dir.path(),
        BundleSpec {
            name: "Gone",
            executable: "Gone",
            make: false,
            ..BundleSpec::default()
        },
    );
    let gone = resolve_selection(&text(&gone.app), "darwin").unwrap_err();
    assert_eq!(
        gone,
        "実行ファイルが見つかりません: Contents/MacOS/Gone / Executable not found: Contents/MacOS/Gone"
    );
    let no_key = make_bundle(
        dir.path(),
        BundleSpec {
            name: "NoKey",
            plist: Some(plist_of("<key>CFBundleIdentifier</key><string>x.y</string>").into_bytes()),
            ..BundleSpec::default()
        },
    );
    assert!(
        resolve_selection(&text(&no_key.app), "darwin")
            .unwrap_err()
            .contains("CFBundleExecutable")
    );
    let traversal = make_bundle(
        dir.path(),
        BundleSpec {
            name: "Trav",
            plist: Some(
                plist_of("<key>CFBundleExecutable</key><string>../../escape</string>").into_bytes(),
            ),
            ..BundleSpec::default()
        },
    );
    assert!(
        resolve_selection(&text(&traversal.app), "darwin").is_err(),
        "an executable name cannot leave Contents/MacOS"
    );
    let folder = dir.path().join("plain-folder");
    fs::create_dir(&folder).unwrap();
    assert!(
        resolve_selection(&text(&folder), "darwin")
            .unwrap_err()
            .contains("not a plain folder")
    );
    assert_eq!(
        resolve_selection(&text(&dir.path().join("missing.app")), "darwin").unwrap_err(),
        "選択した項目が見つかりません。 / The selected item was not found."
    );
    let bare = dir.path().join("bare");
    fs::write(&bare, "x").unwrap();
    chmod(&bare, 0o755);
    let bare_result = resolve_selection(&text(&bare), "darwin").unwrap();
    assert_eq!(bare_result.app_id, None);
    assert!(!bare_result.replace_id);
    assert_eq!(bare_result.app_path, text(&real(&bare)));
    assert!(
        bare_result
            .notes
            .iter()
            .any(|note| note.contains("Bundle Identifier") || note.contains("bundle identifier"))
    );
    assert_eq!(
        resolve_selection("relative/path", "darwin").unwrap_err(),
        "絶対パスを選んでください。 / Choose an absolute path."
    );
    assert!(resolve_selection("", "darwin").is_err());
    assert!(resolve_selection(&format!("{}\0", text(&bare)), "darwin").is_err());
}

/// Replaces: 'macOS: non-executable files outside bundles are rejected
/// without changing permissions'.
#[cfg(unix)]
#[test]
fn macos_non_executable_files_outside_bundles_are_rejected_without_changing_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let file = dir.path().join("notes.txt");
    fs::write(&file, "ordinary text").unwrap();
    chmod(&file, 0o644);
    let refused = resolve_selection(&text(&file), "darwin").unwrap_err();
    assert!(refused.to_lowercase().contains("executable"), "{refused}");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o644
    );
    chmod(&file, 0o755);
    let executable = resolve_selection(&text(&file), "darwin").unwrap();
    assert_eq!(executable.app_path, text(&real(&file)));
    assert!(!executable.replace_id);
}

/// Replaces: 'macOS: direct bundle files require executable permission for
/// both main and helper binaries'.
#[cfg(unix)]
#[test]
fn macos_direct_bundle_files_require_executable_permission() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let Bundle { app, exe } = make_bundle(dir.path(), BundleSpec::default());
    let helper = exe.parent().unwrap().join("Helper");
    fs::write(&helper, "helper").unwrap();
    for file in [&exe, &helper] {
        chmod(file, 0o644);
        let refused = resolve_selection(&text(file), "darwin").unwrap_err();
        assert!(refused.to_lowercase().contains("executable"), "{refused}");
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o644
        );
        chmod(file, 0o755);
        assert!(resolve_selection(&text(file), "darwin").is_ok());
    }
    assert!(
        resolve_selection(&text(&app), "darwin").is_ok(),
        "bundle selection still resolves its executable"
    );
}

/// Replaces: 'Windows and Linux: pick an executable file and suggest a
/// label-safe ID'.
#[test]
fn windows_and_linux_pick_an_executable_file_and_suggest_a_label_safe_id() {
    let dir = Dir::new();
    assert_eq!(
        suggest_app_id("C:\\Windows\\System32\\Char Map.exe"),
        "char-map"
    );
    assert_eq!(
        suggest_app_id("/usr/bin/gnome-calculator"),
        "gnome-calculator"
    );
    assert_eq!(suggest_app_id("/opt/???"), "");
    assert_eq!(suggest_app_id("/Applications/Über Tool.APP/"), "ber-tool");
    assert_eq!(
        suggest_app_id(&format!("/x/{}", "a".repeat(200))).len(),
        128
    );
    let exe = dir.path().join("Notepad Plus.exe");
    fs::write(&exe, "x").unwrap();
    let win = resolve_selection(&text(&exe), "win32").unwrap();
    assert_eq!(win.app_path, text(&exe));
    assert_eq!(win.app_id.as_deref(), Some("notepad-plus"));
    assert!(!win.replace_id);
    assert_eq!(win.notes.len(), 1);
    let lnk = dir.path().join("Notepad.lnk");
    fs::write(&lnk, "x").unwrap();
    assert!(
        resolve_selection(&text(&lnk), "win32")
            .unwrap_err()
            .contains(".lnk")
    );
    assert!(resolve_selection(&text(dir.path()), "win32").is_err());
    let tool = dir.path().join("calc-tool");
    fs::write(&tool, "x").unwrap();
    chmod(&tool, 0o755);
    let linux = resolve_selection(&text(&tool), "linux").unwrap();
    assert_eq!(linux.app_path, text(&tool));
    assert_eq!(linux.app_id.as_deref(), Some("calc-tool"));
    assert!(linux.notes.join(" ").contains("AT-SPI"));
    #[cfg(unix)]
    {
        let plain = dir.path().join("data.txt");
        fs::write(&plain, "x").unwrap();
        chmod(&plain, 0o644);
        assert!(
            resolve_selection(&text(&plain), "linux").is_err(),
            "a non-executable file is refused"
        );
    }
}

/// Replaces: 'typed ID/path pairs are validated before they become trusted
/// settings'.
#[test]
fn typed_id_and_path_pairs_are_validated_before_they_become_trusted_settings() {
    let dir = Dir::new();
    let Bundle { app, exe } = make_bundle(
        dir.path(),
        BundleSpec {
            name: "Typed",
            executable: "Typed",
            id: "com.example.typed",
            ..BundleSpec::default()
        },
    );
    assert_eq!(
        validate(" ", " ", "darwin"),
        Ok(Validated {
            app_id: String::new(),
            app_path: String::new(),
            notes: Vec::new()
        })
    );
    let mac = validate(
        " com.example.typed ",
        &format!(" {} ", text(&exe)),
        "darwin",
    )
    .unwrap();
    assert_eq!(mac.app_id, "com.example.typed");
    assert_eq!(mac.app_path, text(&real(&exe)));
    assert!(mac.notes.is_empty(), "the path was already canonical");
    let bundle = validate("com.example.typed", &text(&app), "darwin").unwrap_err();
    assert!(
        bundle.contains(&text(&real(&exe))),
        "a typed .app bundle is not silently rewritten, but the exact executable is suggested: {bundle}"
    );
    assert!(bundle.contains("Contents/MacOS"));
    assert!(
        validate(
            "x",
            &text(
                &dir.path()
                    .join("Typed.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("nope")
            ),
            "darwin"
        )
        .is_err()
    );
    let win = dir.path().join("tool.exe");
    fs::write(&win, "x").unwrap();
    // `path.win32.isAbsolute` decides for win32 whatever the host is, so use a
    // drive path where the host has none.
    let win_path = if cfg!(windows) {
        text(&win)
    } else {
        "C:\\tools\\ghost.exe".to_owned()
    };
    if cfg!(windows) {
        let ok = validate("tool", &win_path, "win32").unwrap();
        assert_eq!(
            (ok.app_id.as_str(), ok.app_path.as_str()),
            ("tool", win_path.as_str())
        );
    } else {
        assert!(
            validate("tool", &win_path, "win32")
                .unwrap_err()
                .contains("not found")
        );
    }
    assert!(
        validate("tool", "C:\\tools\\tool.bin", "win32")
            .unwrap_err()
            .contains(".exe")
    );
    assert!(
        validate("*", &win_path, "win32")
            .unwrap_err()
            .contains("Wildcards")
    );
    assert!(
        validate("a*b", &win_path, "win32")
            .unwrap_err()
            .contains("Wildcards")
    );
    assert!(
        validate("x", "tool.exe", "win32")
            .unwrap_err()
            .contains("absolute")
    );
    assert!(validate("x", "", "win32").unwrap_err().contains("both"));
    assert!(
        validate("", "C:\\x.exe", "win32")
            .unwrap_err()
            .contains("both")
    );
    assert!(
        validate(&"x".repeat(129), &win_path, "win32")
            .unwrap_err()
            .contains("128")
    );
    assert!(
        validate(&"x".repeat(128), "C:\\tools\\none.exe", "win32")
            .unwrap_err()
            .contains("not found")
    );
    assert!(
        validate("a\tb", &win_path, "win32")
            .unwrap_err()
            .contains("128")
    );
    assert!(
        validate("x", "C:\\tools\\ghost-2.exe", "win32")
            .unwrap_err()
            .contains("not found")
    );
    // Linux: the path is saved as typed (no symlink resolution).
    let tool = dir.path().join("typed-tool");
    fs::write(&tool, "x").unwrap();
    chmod(&tool, 0o755);
    if cfg!(unix) {
        let ok = validate("tool", &text(&tool), "linux").unwrap();
        assert_eq!(ok.app_path, text(&tool));
        assert!(
            validate("tool", "relative/tool", "linux")
                .unwrap_err()
                .contains("absolute")
        );
    }
}

/// A symbolic link is resolved for macOS and the user is told (the note of
/// `validateDesktopApp`); no old test covered it.
#[cfg(unix)]
#[test]
fn macos_typed_symbolic_links_are_saved_resolved_with_a_note() {
    let dir = Dir::new();
    let exe = dir.path().join("real-tool");
    fs::write(&exe, "x").unwrap();
    chmod(&exe, 0o755);
    let link = dir.path().join("link-tool");
    std::os::unix::fs::symlink(&exe, &link).unwrap();
    let checked = validate("tool", &text(&link), "darwin").unwrap();
    assert_eq!(checked.app_path, text(&exe));
    assert_eq!(checked.notes.len(), 1);
    assert!(checked.notes[0].contains(&text(&exe)));
    assert!(checked.notes[0].contains("Saved with symbolic links resolved"));
}

/// The wording of the original for an unreadable Info.plist, in both
/// languages, with and without names to list. No old test pinned it.
#[test]
fn macos_unreadable_plists_keep_the_original_wording() {
    let dir = Dir::new();
    let binary = make_bundle(
        dir.path(),
        BundleSpec {
            name: "Binary",
            executable: "BinApp",
            plist: Some(b"bplist00\x00\x01".to_vec()),
            ..BundleSpec::default()
        },
    );
    assert_eq!(
        resolve_selection(&text(&binary.app), "darwin").unwrap_err(),
        "Info.plist がバイナリ形式のため自動で読めません。「Contents/MacOS」内の実行ファイル（BinApp）を選び直してください。アプリ ID は Bundle Identifier を手入力してください（例: defaults read \"<アプリ>/Contents/Info\" CFBundleIdentifier）。 / Info.plist is in binary format and cannot be read automatically. Select the executable in Contents/MacOS (BinApp) instead. Enter the bundle identifier as the app ID yourself (for example: defaults read \"<app>/Contents/Info\" CFBundleIdentifier)."
    );
    let empty = make_bundle(
        dir.path(),
        BundleSpec {
            name: "Empty",
            make: false,
            plist: Some(b"not a property list".to_vec()),
            ..BundleSpec::default()
        },
    );
    let refused = resolve_selection(&text(&empty.app), "darwin").unwrap_err();
    assert!(
        refused.starts_with("Info.plist がバイナリ形式のため自動で読めません。「Contents/MacOS」内の実行ファイルを選び直してください。"),
        "{refused}"
    );
    assert!(
        refused.contains("automatically. Select the executable in Contents/MacOS instead. Enter"),
        "{refused}"
    );
}

/// Paths and property lists that are short or odd must be refused or read,
/// never crash the sidecar. No old test covered them.
#[test]
fn short_paths_and_odd_property_lists_do_not_panic() {
    // Three parts: no bundle can enclose the file.
    let short = if cfg!(windows) {
        "C:\\adl-none\\tool"
    } else {
        "/adl-none/tool"
    };
    assert_eq!(
        resolve_selection(short, "darwin").unwrap_err(),
        "選択した項目が見つかりません。 / The selected item was not found."
    );
    assert_eq!(enclosing_bundle(short), None);
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    assert_eq!(enclosing_bundle(root), None);
    assert!(resolve_selection(root, "darwin").is_err());
    let inside = if cfg!(windows) {
        ("C:\\X.app\\Contents\\MacOS\\tool", "C:\\X.app")
    } else {
        ("/X.app/Contents/MacOS/tool", "/X.app")
    };
    assert_eq!(enclosing_bundle(inside.0).as_deref(), Some(inside.1));
    // `<!` followed by multi-byte text is not a DOCTYPE, and a `<` that
    // starts no tag is skipped like the original expression did.
    let odd = parse_xml_plist_strings(&plist_of(
        "<!あいうえお><key>K</key><string>a < b</string><!DocType x><key>L</key><string>ö</string>",
    ))
    .unwrap();
    assert_eq!(odd.get("K").map(String::as_str), Some("a  b"));
    assert_eq!(odd.get("L").map(String::as_str), Some("ö"));
    assert_eq!(parse_xml_plist_strings("<plist"), None);
    assert_eq!(parse_xml_plist_strings("<plistx>"), None);
    assert!(
        parse_xml_plist_strings("<plist\n><dict><key>a")
            .unwrap()
            .is_empty()
    );
}

/// `path.win32.resolve`: the result is what gets saved for a picked `.exe`.
#[test]
fn windows_paths_are_normalised_like_path_resolve() {
    for (input, expected) in [
        ("c:\\Tools\\.\\bin\\..\\app.exe", "c:\\Tools\\app.exe"),
        (
            "C:/Program Files//App/app.exe",
            "C:\\Program Files\\App\\app.exe",
        ),
        ("C:\\", "C:\\"),
        (
            "\\\\server\\share\\dir\\..\\app.exe",
            "\\\\server\\share\\app.exe",
        ),
        ("\\\\server\\share", "\\\\server\\share\\"),
        ("\\rooted\\app.exe", "\\rooted\\app.exe"),
    ] {
        assert_eq!(win_resolve(input), expected, "{input}");
    }
}
