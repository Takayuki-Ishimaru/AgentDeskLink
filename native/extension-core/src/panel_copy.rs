use serde_json::{Value, json};

pub fn summary(mode: &str, all_origins: bool, sites: &[String], more_sites: usize) -> Value {
    let (ja, en) = match mode {
        "stopped" => (
            r###"緊急停止中です。操作を再開するまで、AI は何も実行できません。"###,
            r###"Emergency stop is active. The AI cannot do anything until you resume operations."###,
        ),
        "unavailable" => (
            r###"信頼済みのフォルダーを開くまで MCP は使えません。AI は何もできません。"###,
            r###"MCP is unavailable until a trusted folder is open, so the AI can do nothing."###,
        ),
        "disabled" => (
            r###"このワークスペースでは MCP が無効です。AI は何もできません。"###,
            r###"MCP is off in this workspace, so the AI can do nothing."###,
        ),
        "error" => (
            r###"MCP の設定に問題があります。下のメッセージを解消するまで、AI の権限は確定しません。"###,
            r###"There is a problem with the MCP configuration. The AI's access is not settled until the message below is resolved."###,
        ),
        "noOrigins" => (
            r###"MCP は有効ですが、許可された Web サイトがないため、AI はブラウザーを操作できません。"###,
            r###"MCP is on, but no websites are allowed, so the AI cannot use the browser."###,
        ),
        "all" => (
            r###"AI は {sites} で、確認なしにあらゆる操作（送信・削除・購入・認証情報の入力を含む）を実行できます（全操作）。"###,
            r###"The AI can perform any action on {sites} without asking, including submitting forms, deleting, buying and entering credentials (all operations)."###,
        ),
        "ask" => (
            r###"ブラウザーでは {sites} を閲覧し、通常のクリックや入力ができます。送信などの重要な操作と、ページが保存のために送る通信は、VS Code の確認画面で内容を承認した場合のみ実行されます。デスクトップでは通常操作を実行でき、削除や送信などの重要なネイティブ操作の前に確認します。通常操作に伴う保存や自動保存は発生することがあります（都度承認）。"###,
            r###"In the browser, the AI can view {sites} and use ordinary controls. Consequential actions such as submitting, and requests the page sends to save data, run only after you approve them in VS Code. On desktop, ordinary actions remain available; approval is requested before consequential native actions such as delete or send. Ordinary desktop actions may save or autosave data (ask each time)."###,
        ),
        "standard" => (
            r###"ブラウザーでは {sites} を閲覧し、通常のクリックや入力ができます。送信などの重要な操作と、ページが保存のために送る通信はブロックされるため、変更を保存できない場合があります。デスクトップでは通常操作を実行でき、保存や自動保存が発生することがあります（標準）。"###,
            r###"In the browser, the AI can view {sites} and use ordinary controls. Consequential actions such as submitting and requests the page sends to save data are blocked, so changes may not be saved. On desktop, ordinary actions remain available and may save or autosave data (standard)."###,
        ),
        _ => (
            r###"AI は {sites} を閲覧できます。クリックや入力はできません（読み取り専用）。"###,
            r###"The AI can view {sites}. It cannot click or type (read only)."###,
        ),
    };
    let (sites_ja, sites_en) = if all_origins {
        ("すべてのWebサイト".to_owned(), "all websites".to_owned())
    } else {
        let mut ja = sites.join("、");
        let mut en = sites.join(", ");
        if more_sites > 0 {
            ja.push_str(&format!(" ほか {more_sites} 件"));
            en.push_str(&format!(" and {more_sites} more"));
        }
        (ja, en)
    };
    json!({"ja": ja.replace("{sites}", &sites_ja), "en": en.replace("{sites}", &sites_en)})
}

pub fn standing_grant_text() -> Value {
    let ja = " いま {count} 件のサイトで、書き込み通信を確認なしに送る継続許可が有効です（最長 30 分。認証情報を含む通信と購入・支払いに関わる操作は毎回確認）。";
    json!({
        "one": {"ja": ja, "en": " Standing write permission is active for {count} site (up to 30 minutes; credential and payment-like requests still ask)."},
        "many": {"ja": ja, "en": " Standing write permission is active for {count} sites (up to 30 minutes; credential and payment-like requests still ask)."},
    })
}

pub fn extra(grants: &[&str], application: &str) -> Option<Value> {
    if grants.is_empty() {
        return None;
    }
    let mut ja = Vec::with_capacity(grants.len());
    let mut en = Vec::with_capacity(grants.len());
    for grant in grants {
        let (label_ja, label_en) = match *grant {
            "allowAllApplications" => (
                r###"すべてのデスクトップアプリ"###,
                r###"all desktop applications"###,
            ),
            "app" => (
                r###"デスクトップアプリ {app}"###,
                r###"desktop app {app}"###,
            ),
            "allowPhysicalInput" => (r###"物理入力"###, r###"physical input"###),
            "allowUnredactedImages" => (
                r###"無加工のネイティブ画像"###,
                r###"unredacted native images"###,
            ),
            "allowLoopback" => (r###"ループバック"###, r###"loopback"###),
            "allowPrivateNetwork" => (r###"プライベートネットワーク"###, r###"private network"###),
            "allowPersonalData" => (r###"個人データの表示"###, r###"revealing personal data"###),
            _ => continue,
        };
        ja.push(label_ja.replace("{app}", application));
        en.push(label_en.replace("{app}", application));
    }
    Some(json!({
        "ja": format!("ほかに有効な設定: {}。", ja.join("、")),
        "en": format!("Also on: {}.", en.join(", ")),
    }))
}
