use crate::{Reply, request_string};
use serde_json::{Value, json};

const TEMPLATE: &str = include_str!("panel_markup/template.html");

/// Whether `source` is a list of CSP source expressions that can be written
/// into the two fetch directives of the panel's policy without changing its
/// structure. VS Code's `webview.cspSource` is such a list, for example
/// `'self' https://*.vscode-cdn.net`: sources separated by one space. The only
/// keyword accepted is `'self'`; every other source is a host or scheme
/// source without quotes, and nothing may end the directive (`;`), the
/// attribute (`"`) or the element.
fn csp_sources(source: &str) -> bool {
    !source.is_empty()
        && source.len() <= 2048
        && source.split(' ').all(|token| {
            token == "'self'"
                || (!token.is_empty()
                    && token.bytes().all(|byte| {
                        byte.is_ascii_graphic()
                            && !matches!(
                                byte,
                                b'\'' | b'"' | b';' | b',' | b'<' | b'>' | b'\\' | b'&'
                            )
                    }))
        })
}

pub fn render(input: &Value) -> Reply {
    let language = request_string(input, "language")?.as_bytes();
    let native = input["native"].as_bool().ok_or("invalid runtime profile")?;
    let window_images = input["platform"]
        .as_str()
        .is_some_and(crate::panel_permission::supports_window_images);
    let nonce = request_string(input, "nonce")?;
    let source = request_string(input, "cspSource")?;
    if !nonce.as_bytes().strip_suffix(b"==").is_some_and(|value| {
        value.len() == 22
            && value
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    }) || !csp_sources(source)
    {
        return Err("invalid WebView policy".into());
    }
    let asset = |key| -> Result<String, String> {
        let value = request_string(input, key)?;
        if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
            return Err("invalid WebView asset URI".into());
        }
        let mut escaped = String::with_capacity(value.len());
        for character in value.chars() {
            escaped.push_str(match character {
                '&' => "&amp;",
                '<' => "&lt;",
                '>' => "&gt;",
                '"' => "&quot;",
                '\'' => "&#39;",
                other => {
                    escaped.push(other);
                    continue;
                }
            });
        }
        Ok(escaped)
    };
    let (stylesheet, script, brand) = (asset("stylesheet")?, asset("script")?, asset("brand")?);
    let mut output = String::with_capacity(TEMPLATE.len() + 2048);
    for (index, part) in TEMPLATE.split("@@").enumerate() {
        if index % 2 == 0 {
            output.push_str(part);
            continue;
        }
        let value = match part {
            "language"
                if language.eq_ignore_ascii_case(b"ja")
                    || language
                        .get(..3)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ja-")) =>
            {
                "ja"
            }
            "language" => "en",
            "profile" if native => " data-runtime-profile=\"native\"",
            "window-images-hidden" if native && !window_images => " hidden",
            "profile" | "legacy-hidden" | "window-images-hidden" => "",
            "csp-source" => source,
            "nonce" => nonce,
            "stylesheet" => &stylesheet,
            "script" => &script,
            "brand" => &brand,
            "loopback-name" if native => "127.0.0.1 or [::1]",
            "loopback-name" => "localhost",
            // Both runtimes honour the same grants, so only the browser
            // description differs between them.
            fragment => fragment_markup(fragment, native && fragment == "browser-hint")
                .ok_or("invalid WebView template")?,
        };
        output.push_str(value);
    }
    if input["localized"] == true {
        let localized = localized(&output);
        return Ok(json!({ "html": output, "localized": localized }));
    }
    Ok(json!(output))
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let length = tag[start..].find('"')?;
    Some(&tag[start..start + length])
}

/// The static text that a style sheet cannot switch between the two
/// languages: `aria-label`, `title` and `placeholder` attributes and option
/// labels written as "日本語 / English". Each entry is
/// `[element id, attribute name or "text", bilingual text]`; the host sends
/// them back as render instructions in the language on display.
fn localized(html: &str) -> Vec<Value> {
    let mut found = Vec::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        let Some(length) = rest[open..].find('>') else {
            break;
        };
        let tag = &rest[open + 1..open + length];
        rest = &rest[open + length + 1..];
        let Some(id) = attribute(tag, "id") else {
            continue;
        };
        for name in ["aria-label", "title", "placeholder"] {
            if let Some(text) = attribute(tag, name).filter(|text| text.contains(" / ")) {
                found.push(json!([id, name, text]));
            }
        }
        if tag.starts_with("option ") {
            let text = &rest[..rest.find('<').unwrap_or(rest.len())];
            if text.contains(" / ") {
                found.push(json!([id, "text", text]));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(native: bool) -> Value {
        json!({"language":"JA-JP", "native":native,"nonce":"XtmNlwCS3CbDYJKryD41aQ==",
            "cspSource":"https://*.vscode-cdn.net", "stylesheet":"styles.css","script":"settings.js",
            "brand":"logo\\&\"<@@nonce@@>"})
    }

    #[test]
    fn renders_both_profiles_and_escapes_dynamic_assets_without_reinterpolation() {
        let native = render(&request(true)).unwrap();
        let native = native.as_str().unwrap();
        assert!(
            native.starts_with("<!DOCTYPE html><html lang=\"ja\" data-runtime-profile=\"native\">")
        );
        assert!(native.contains("logo\\&amp;&quot;&lt;@@nonce@@&gt;"));
        assert!(native.contains("<select id=\"ui-language\""));
        assert!(native.contains("<option value=\"ja\">日本語</option>"));
        assert!(native.contains(
            "<option id=\"operation-mode-standard\" value=\"standard\">標準 / Standard</option>"
        ));
        assert!(native.contains("<option id=\"operation-mode-all\" value=\"all\">"));
        for control in [
            "allow-all-browser-origins",
            "allow-private-network",
            "allow-personal-data",
            "allow-all-applications",
            "allow-physical-input",
        ] {
            let row = native
                .split("<div class=\"row\"")
                .find(|row| row.contains(&format!("id=\"{control}\"")))
                .unwrap();
            assert!(!row.starts_with(" hidden"), "{control}");
        }
        assert!(native.contains("nonce-XtmNlwCS3CbDYJKryD41aQ=="));
        let mut compatibility = request(false);
        compatibility["language"] = json!("jaz");
        let compatibility = render(&compatibility).unwrap();
        let compatibility = compatibility.as_str().unwrap();
        assert!(compatibility.starts_with("<!DOCTYPE html><html lang=\"en\">"));
        assert!(compatibility.contains(
            "<option id=\"operation-mode-standard\" value=\"standard\">標準 / Standard</option>"
        ));
        assert!(compatibility.contains(
            "<option id=\"operation-mode-all\" value=\"all\">全操作 / All operations</option>"
        ));
    }

    /// What VS Code really passes (`webview.cspSource` of 1.101): a keyword
    /// and a host source. The real VS Code test (`vscode_host`) found that a
    /// check written against a made-up value refused it.
    #[test]
    fn accepts_the_source_list_vs_code_provides() {
        for source in [
            "'self' https://*.vscode-cdn.net",
            "https://*.vscode-cdn.net",
            "vscode-resource: https://file+.vscode-resource.vscode-cdn.net 'self'",
        ] {
            let mut current = request(true);
            current["cspSource"] = json!(source);
            let html = render(&current).unwrap().as_str().unwrap().to_owned();
            assert!(
                html.contains(&format!("style-src {source}; script-src 'nonce-")),
                "{source}"
            );
            assert!(html.contains(&format!("img-src {source};\">")), "{source}");
        }
        for source in [
            "",
            " https://example.test",
            "https://example.test ",
            "https://a.test  https://b.test",
            "'unsafe-inline'",
            "'self' 'unsafe-eval'",
            "'self' https://example.test; script-src *",
            "https://example.test\" onload=\"x",
            "'self'\thttps://example.test",
            "https://a.test, https://b.test",
            "'nonce-abc'",
        ] {
            let mut current = request(true);
            current["cspSource"] = json!(source);
            assert!(render(&current).is_err(), "{source:?}");
        }
    }

    #[test]
    fn rejects_invalid_policy_values_and_control_characters() {
        for (name, value) in [
            (
                "cspSource",
                "https://example.test; script-src 'unsafe-inline'",
            ),
            ("nonce", "\" onload=\""),
            ("script", "settings.js\n"),
        ] {
            let mut current = request(true);
            current[name] = json!(value);
            assert!(render(&current).is_err());
        }
    }

    #[test]
    fn native_markup_only_exposes_window_images_on_supported_platforms() {
        let hidden = r#"<div class="row" hidden><label class="check"><input type="checkbox" id="allow-unredacted-images""#;
        let visible = r#"<div class="row"><label class="check"><input type="checkbox" id="allow-unredacted-images""#;
        for (native, platform, expected) in [
            (true, "win32", visible),
            (true, "darwin", visible),
            (true, "linux", hidden),
            (false, "linux", visible),
        ] {
            let mut input = request(native);
            input["platform"] = json!(platform);
            assert!(render(&input).unwrap().as_str().unwrap().contains(expected));
        }
    }
}

fn fragment_markup(name: &str, native: bool) -> Option<&'static str> {
    Some(match (name, native) {
        ("origins-hint", true) => {
            r##"<span data-i18n-ja>利用する HTTP(S) オリジンを登録してください。</span><span data-i18n-en>Add each HTTP(S) origin the AI may open.</span>"##
        }
        ("origins-hint", false) => {
            r##"<span data-i18n-ja>初期設定ではすべての http(s) URL を利用できます。対象を限定する場合は「すべてのURL」をオフにして origin を登録します。</span><span data-i18n-en>All http(s) URLs are available by default. Turn off All URLs and add origins to limit access.</span>"##
        }
        ("grants-hint", true) => {
            r##"<span data-i18n-ja>権限はワークスペースごとに適用されます。</span><span data-i18n-en>Grants apply to this workspace.</span>"##
        }
        ("grants-hint", false) => {
            r##"<span data-i18n-ja>権限はワークスペース単位です。対象を限定した場合、空の許可リストはアクセスを許可しません。</span><span data-i18n-en>Grants apply to this workspace. With All URLs off, an empty list grants no access.</span>"##
        }
        ("operation-hints", true) => {
            r##"<p class="hint"><span data-i18n-ja>標準では通常操作ができ、フォーム送信はブロックされます。都度承認では、フォーム送信と指定したデスクトップアプリを変更する操作の前に確認します。</span><span data-i18n-en>Standard allows ordinary actions and blocks form submissions. Approve each form submission and each action that changes the configured desktop app in Ask mode.</span></p>"##
        }
        ("operation-hints", false) => {
            r##"
  <p class="hint"><span data-i18n-ja>新しい信頼済みワークスペースは全操作で開始します。ブラウザーでは、標準は通常操作を許可し、保存用通信をブロックします。都度承認では送信や保存用通信を確認してから実行します。デスクトップでは通常操作を行え、都度承認は削除・送信などの重要なネイティブ操作の前に確認します。デスクトップの通常操作に伴う保存や自動保存は発生することがあります。都度承認を選ぶと全アプリ許可を解除し、ネイティブ操作は個別指定したアプリに限定します。</span><span data-i18n-en>New trusted workspaces start with all operations. In the browser, Standard allows ordinary actions and blocks save requests; Ask for approval checks submissions and save requests before they run. On desktop, ordinary actions remain available, and Ask checks before consequential native actions such as delete or send. Saving or autosaving may happen as part of ordinary desktop actions. Ask turns off All apps and limits native control to an individually configured application.</span></p>
  <p class="hint"><span data-i18n-ja>「全操作」はフォーム送信・削除・購入や支払い・認証情報の入力を確認なしで許可します。制限したモードから手動で「全操作」に切り替えるときは、内容を確認する画面が表示されます。機密ネイティブコントロールは都度承認できません。</span><span data-i18n-en>All operations lets the AI submit forms, delete, buy or pay, and enter credentials without asking. A confirmation dialog appears when you manually switch from a limited mode to All operations. Sensitive native controls cannot be approved.</span></p>"##
        }
        ("browser-hint", true) => {
            r##"<span data-i18n-ja>インストール済みの Chromium 系ブラウザーをヘッドレスで起動します。</span><span data-i18n-en>Uses an installed Chromium-based browser in headless mode.</span>"##
        }
        ("browser-hint", false) => {
            r##"<span data-i18n-ja>Node と helper を同梱しています。Chrome を検出し、必要な場合は専用 Chromium を取得します。</span><span data-i18n-en>Node and helpers are bundled. Chrome is detected, with dedicated Chromium downloaded when needed.</span>"##
        }
        ("all-option", true) => r##""##,
        ("all-option", false) => {
            r##"<option id="operation-mode-all" value="all">全操作 / All operations</option>"##
        }
        _ => return None,
    })
}
