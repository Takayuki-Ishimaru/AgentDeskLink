use serde_json::{Value, json};

const FAILED: &str = "ブラウザを自動で準備できませんでした。下の接続先に届くか確認して再試行するか、インストール済みのブラウザを使ってください。 / The browser could not be prepared automatically. Check that the hosts below are reachable and retry, or use an installed browser.";
const PREPARING: &str = "ブラウザを準備しています… / Preparing the browser…";
const USING: &str = "インストール済みのブラウザを使用中: / Using the installed browser:";
const CHOOSE: &str = "このブラウザを使う / Use this browser";

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn major(version: &str) -> Option<&str> {
    let (digits, _) = version.split_once('.')?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits)
}

fn host_note(host: &str) -> &'static str {
    match host {
        "cdn.playwright.dev" => "Chromium 本体と補助ファイル / Chromium and helpers",
        "playwright.download.prss.microsoft.com" => {
            "補助ファイルのミラー / mirror for helper files"
        }
        _ => "カスタム取得先 / custom download host",
    }
}

fn compatibility(expected: &Value) -> String {
    let playwright = text(expected, "playwright");
    let chromium = text(expected, "chromium");
    let revision = text(expected, "revision");
    let (playwright_ja, playwright_en) = if playwright.is_empty() {
        (String::new(), String::new())
    } else {
        (
            format!("（Playwright {playwright}）"),
            format!(" (Playwright {playwright})"),
        )
    };
    let (tested_ja, tested_en) = match (chromium.is_empty(), revision.is_empty()) {
        (true, _) => (
            "同梱の Chromium".to_owned(),
            "the bundled Chromium".to_owned(),
        ),
        (false, true) => (
            format!("Chromium {chromium}"),
            format!("Chromium {chromium}"),
        ),
        (false, false) => (
            format!("Chromium {chromium}（リビジョン {revision}）"),
            format!("Chromium {chromium} (revision {revision})"),
        ),
    };
    format!(
        "互換性の注意: AgentDeskLink{playwright_ja}は {tested_ja} で検証しています。インストール済みブラウザは別のバージョンでも動くことが多いものの、保証はなく、メジャーバージョンが大きく違うと起動や操作に失敗することがあります。 / Compatibility: AgentDeskLink{playwright_en} is tested with {tested_en}. An installed browser of another version often works but is not guaranteed; a very different major version may fail to start or behave differently."
    )
}

fn installed_row(
    browser: &Value,
    expected_major: Option<&str>,
    using: Option<&Value>,
) -> Option<Value> {
    let id = browser["id"].as_str()?;
    let version = text(browser, "version");
    let usable = super::is_true(browser, "usable");
    let notice = if usable {
        expected_major.zip(major(version))
            .filter(|(expected, actual)| expected != actual)
            .map(|(expected, _)| format!("メジャーバージョンが検証版（{expected}）と異なります。 / Its major version differs from the tested {expected}."))
    } else {
        browser["note"]
            .as_str()
            .filter(|note| !note.is_empty())
            .map(str::to_owned)
    };
    let choice = usable.then(|| {
        json!({
            "id": id,
            "text": CHOOSE,
            "selected": using.and_then(|browser| browser["id"].as_str()) == Some(id),
        })
    });
    let name = [browser["label"].as_str(), browser["version"].as_str()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    Some(json!({ "name": name, "path": text(browser, "path"), "notice": notice, "choice": choice }))
}

pub(super) fn project(input: &Value) -> Option<Value> {
    let browser = super::object(input, "browser")?;
    let using = super::object(browser, "using");
    if !super::is_true(browser, "failed") && using.is_none() {
        return Some(json!({ "visible": false }));
    }
    let preparing = super::is_true(browser, "preparing");
    let status = if let Some(using) = using {
        [
            USING,
            text(using, "label"),
            text(using, "version"),
            text(using, "path"),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
    } else {
        vec![if preparing { PREPARING } else { FAILED }]
    };
    let expected = &browser["expected"];
    let expected_major = major(text(expected, "chromium"));
    let installed = browser["installed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| installed_row(row, expected_major, using))
        .collect::<Vec<_>>();
    let hosts = browser["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|host| json!({ "name": host, "note": host_note(host) }))
        .collect::<Vec<_>>();
    Some(json!({
        "visible": true,
        "preparing": preparing,
        "status": status,
        "hosts": hosts,
        "showAutomatic": using.is_some(),
        "showInstalledEmpty": using.is_none() && installed.is_empty(),
        "installed": installed,
        "compatibility": compatibility(expected),
    }))
}

#[cfg(test)]
mod tests;
