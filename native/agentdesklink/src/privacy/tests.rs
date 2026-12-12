//! Table-driven ports of the Node redaction tests. Each section names its source test.
use super::{contains_private_text, contains_private_text_with, redact, redact_text, redaction_reasons};

fn check(rows: &[(&str, &str)]) {
    for (input, expected) in rows {
        assert_eq!(redact(input), *expected, "input: {input}");
    }
}

// tests/japanese-privacy.test.ts: 'Japanese personal labels survive masking while instructions,
// product codes and event dates remain readable'
#[test]
fn japanese_labels_mask_values_and_keep_instructions_codes_and_dates() {
    check(&[
        ("氏名：架空 表子", "氏名：[redacted]"),
        ("氏名 | 架空 表子", "氏名 | [redacted]"),
        ("住所：東京都千代田区丸の内1-2-3", "住所：[redacted]"),
        ("郵便番号：123-4567", "郵便番号：[redacted]"),
        ("〒123-4567", "[redacted]"),
        ("氏名：必須項目です。漢字で入力してください。", "氏名：必須項目です。漢字で入力してください。"),
        ("氏名： 必須項目です。", "氏名： 必須項目です。"),
        ("氏名：漢字で入力してください。", "氏名：漢字で入力してください。"),
        ("製品番号：123-4567", "製品番号：123-4567"),
        ("品番: 123-4567", "品番: 123-4567"),
        ("東京都内で2026-11-04開催の勉強会", "東京都内で2026-11-04開催の勉強会"),
    ]);
    assert!(!redact("東京都港区芝公園4-2-8").contains("芝公園"));
}

// Same test, extended with the other guarded labels and instruction words.
#[test]
fn label_instruction_guards_cover_each_word_and_label() {
    for word in ["必須", "任意", "未入力", "入力", "漢字で", "ひらがなで", "カタカナで", "全角で", "半角で", "記入", "選択", "例：山田"] {
        for label in ["氏名", "お名前", "姓名"] {
            let text = format!("{label}：{word}です");
            assert_eq!(redact(&text), text, "{text}");
        }
    }
    for word in ["必須", "任意", "未入力", "入力", "記入", "選択", "例：東京"] {
        for label in ["住所", "所在地"] {
            let text = format!("{label}: {word}です");
            assert_eq!(redact(&text), text, "{text}");
        }
    }
    // Address-only instruction words do not protect a name, and vice versa.
    assert_eq!(redact("住所：漢字で入力"), "住所：[redacted]");
    assert_eq!(redact("氏名：山田太郎、住所：東京"), "氏名：[redacted]");
    check(&[
        ("お名前: 佐藤花子", "お名前: [redacted]"),
        ("姓名=田中", "姓名=[redacted]"),
        ("所在地｜大阪", "所在地｜大阪"),
        ("所在地|大阪府大阪市1-1", "所在地|[redacted]"),
        ("氏名：", "氏名："),
    ]);
}

// 'mask reasons describe a rule without echoing the hidden value' (text-level part)
#[test]
fn reasons_name_the_rule_and_never_the_value() {
    let reasons = redaction_reasons(&["郵便番号：123-4567"], false);
    assert_eq!(reasons, ["postal_code"]);
    assert!(!format!("{reasons:?}").contains("123-4567"));
    assert!(redaction_reasons(&["製品番号：123-4567"], false).is_empty());
    for (text, expected) in [
        ("氏名：架空 表子", vec!["personal_name"]),
        ("住所：東京都千代田区丸の内1-2-3", vec!["personal_address"]),
        ("alice@example.com", vec!["email"]),
        ("employee id: 4711", vec!["personal_identifier"]),
        ("password=CANARY_SECRET", vec!["credential"]),
        ("alice@example.com password=CANARY_SECRET", vec!["credential", "email"]),
        ("東京都港区芝公園4-2-8", vec!["personal_address"]),
        ("普通の文章です", vec![]),
    ] {
        assert_eq!(redaction_reasons(&[text], false), expected, "{text}");
    }
    // The opt-in drops the personal reasons only; credentials are still reported.
    assert!(redaction_reasons(&["alice@example.com"], true).is_empty());
    assert_eq!(redaction_reasons(&["alice@example.com password=CANARY_SECRET"], true), ["credential"]);
    // Several values of one element: unique reasons in first-seen order.
    assert_eq!(redaction_reasons(&["a@b.example", "token=abcdef", "c@d.example"], false), ["email", "credential"]);
}

// 'Japanese phones are masked in full before a postal prefix can match'
#[test]
fn japanese_phones_are_masked_in_full() {
    for phone in ["090-1234-5678", "09012345678", "０９０－１２３４－５６７８", "03‐1234‐5678"] {
        let name = format!("電話番号：{phone}");
        assert_eq!(redact(&name), "電話番号：[redacted]");
        assert_eq!(redact_text(&name, true), name);
        assert_eq!(redaction_reasons(&[&name], false), ["phone"], "{name}");
    }
    check(&[
        ("品番：09012345678 / 製品番号：090-1234-5678", "品番：09012345678 / 製品番号：090-1234-5678"),
        ("電話番号：入力してください。", "電話番号：入力してください。"),
    ]);
}

// The previous Rust test, kept as a regression row; plus shapes the old rules mask or keep.
#[test]
fn phone_labels_and_unicode_separators() {
    check(&[
        (
            "携帯番号: 09012345678\nTEL: 0312345678\n連絡 ０９０‑１２３４–５６７８",
            "携帯番号: [redacted]\nTEL: [redacted]\n連絡 [redacted]",
        ),
        ("phone number: +81 90 1234 5678", "phone number: [redacted]"),
        ("連絡先 03 1234 5678 まで", "連絡先 [redacted] まで"),
        ("(03) 1234-5678", "[redacted]"),
        ("SKU: 090-1234-5678", "SKU: 090-1234-5678"),
        ("sku:090-1234-5678", "sku:090-1234-5678"),
        ("商品コード | 090-1234-5678", "商品コード | 090-1234-5678"),
        // A digit run longer than the phone shape, or glued to a letter or sign, is not a phone.
        ("0901234567890123", "0901234567890123"),
        ("id090-1234-5678", "id090-1234-5678"),
        ("+090-1234-5678", "[redacted]"),
        ("090-1234-56789", "090-1234-56789"),
        ("電話: 09012345678901234", "電話: 09012345678901234"),
        // ISO dates and plain numbers are not phones.
        ("2026-11-04", "2026-11-04"),
        ("123-45-6789", "[redacted]"),
    ]);
}

#[test]
fn postal_codes_keep_product_codes_and_phone_fragments() {
    check(&[
        ("〒123-4567", "[redacted]"),
        ("郵便番号：１２３－４５６７", "郵便番号：[redacted]"),
        ("rev 123-4567 ok", "rev [redacted] ok"),
        ("型番：〒123-4567", "型番：〒[redacted]"),
        ("製品コード: 123-4567", "製品コード: 123-4567"),
        ("商品番号=123-4567", "商品番号=123-4567"),
        ("1123-4567", "1123-4567"),
        ("123-45678", "123-45678"),
        ("123-4567 89", "123-4567 89"),
        ("123-4567 ab", "[redacted] ab"),
        ("123-4567 8901", "[redacted]"),
        ("123-4567-8901", "[redacted]"),
    ]);
}

#[test]
fn addresses_need_a_prefecture_and_a_numbered_block() {
    check(&[
        ("東京都の天気と氏名の入力方法", "東京都の天気と氏名の入力方法"),
        ("東京都千代田区は広い", "東京都千代田区は広い"),
        ("大阪府大阪市北区梅田1丁目", "[redacted]"),
        ("北海道札幌市中央区北1条西2丁目", "北海道札幌市中央区北1条西2丁目"),
        ("北海道札幌市中央区北1丁目", "[redacted]"),
        ("神奈川県横浜市中区山下町5番地", "[redacted]"),
        ("会場は東京都千代田区千代田1-1です", "会場は[redacted]です"),
    ]);
}

// 'personal choice labels ...' and 'personal opt-in does not reveal credentials' (text level)
#[test]
fn personal_opt_in_never_reveals_credentials() {
    assert_eq!(redact_text("氏名 | 架空 表子", true), "氏名 | 架空 表子");
    for allow in [false, true] {
        assert!(!redact_text("password=CANARY_SECRET", allow).contains("CANARY_SECRET"));
        assert!(!redact_text("架空 token: CANARY_SECRET", allow).contains("CANARY_SECRET"));
    }
    // The default entry points mask personal data.
    assert_eq!(redact("alice@example.com"), "[redacted]");
    assert!(contains_private_text("alice@example.com"));
    assert!(!contains_private_text_with("alice@example.com", true));
    assert!(contains_private_text_with("password=abcdef", true));
}

// tests/review-policy.test.ts: 'personal data and credentials have separate disclosure rules'
#[test]
fn personal_data_and_credentials_have_separate_rules() {
    let personal = "alice@example.com 090-1234-5678 employee id: 4711";
    let masked = redact(personal);
    assert!(!masked.contains("4711"));
    assert!(!masked.contains("090-1234"));
    assert!(!masked.contains("alice@"));
    assert_eq!(redact_text(personal, true), personal);
    let with_secret = redact_text(&format!("{personal} password=NEVER_REVEAL"), true);
    assert!(!with_secret.contains("NEVER_REVEAL"));
    assert!(with_secret.starts_with(personal));
}

// tests/v019-observation-report.test.ts: 'Japanese postal addresses and labeled personal names
// follow the trusted personal-data opt-in'
#[test]
fn japanese_samples_follow_the_opt_in() {
    for sample in [
        "〒100-0001 東京都千代田区千代田1-1",
        "郵便番号：１００－０００１",
        "住所：東京都千代田区千代田1-1",
        "氏名：山田 太郎",
        "お名前: 佐藤花子",
    ] {
        let masked = redact(sample);
        assert!(masked.contains("[redacted]"), "{sample}");
        for leaked in ["山田", "100-0001", "千代田1-1", "佐藤"] {
            assert!(!masked.contains(leaked), "{sample}");
        }
        assert_eq!(redact_text(sample, true), sample);
    }
    check(&[("東京都の天気と氏名の入力方法", "東京都の天気と氏名の入力方法")]);
}

// tests/policy.test.ts: 'redaction covers secret fields, emails, token query strings and API keys'
#[test]
fn secrets_emails_tokens_and_api_keys_are_masked() {
    for value in [
        "alice@example.com",
        "sk-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
        "https://example.com/?access_token=CANARY_SECRET",
        "Bearer abcdefghijklmnopqrstuvwxyz123456",
        "employee_id=EMP-123456",
    ] {
        let safe = redact(value);
        assert_ne!(safe, value);
        assert!(!safe.contains("CANARY_SECRET") && !safe.contains("alice@"), "{value}");
    }
}

// tests/policy.test.ts: 'ordinary labels, long links and prose remain readable while structured
// secrets are hidden'
#[test]
fn prose_and_ordinary_assignments_stay_readable() {
    for text in [
        "Opinion",
        "Shipping",
        "Author",
        "Session length",
        "Cookie settings",
        "https://example.com/this-is-a-long-readable-documentation-path?category=shipping",
        "A long paragraph about documentation with https://example.com/a-long-public-path-for-reading and other ordinary words.",
        "opinion=positive shipping=express author=Alice",
        "The token budget and token lifetime are documented here.",
        "This session explains cookie storage and credential handling.",
        // Words the generic assignment must not treat as secret labels.
        "status code: 404",
        "signature: unsigned",
        "sig=ok",
        "key: A",
        "http://x.test/?code",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    for text in [
        "Database db_password=PRIVATE_CANARY",
        "https://example.com/?access_token=PRIVATE_CANARY",
        "password=PRIVATE_CANARY",
        "cookie=PRIVATE_CANARY",
        "session_id=PRIVATE_CANARY",
        "oauth_access_token=PRIVATE_CANARY",
        "db_password=PRIVATE_CANARY",
        "database.connection.password=PRIVATE_CANARY",
        "Authorization: Bearer PRIVATE_CANARY",
        "Authorization: Token PRIVATE_CANARY",
        "Authorization: Basic PRIVATE_CANARY",
        "https://example.com/?oauth_access_token=PRIVATE_CANARY&category=shipping",
        "Bearer PRIVATE_CANARY_1234",
        "pin: 123456",
        "api-key=PRIVATE_CANARY",
        "パスワード：PRIVATE_CANARY",
        "ghp_PRIVATE_CANARY_0123456789",
    ] {
        assert!(!redact(text).contains("PRIVATE_CANARY"), "{text}");
    }
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.signature123";
    assert_eq!(redact(jwt), "[redacted]");
}

#[test]
fn assignments_keep_their_label_and_mask_the_value() {
    check(&[
        ("password=hunter2", "password=[redacted]"),
        ("token: abcdef, next", "token: [redacted], next"),
        ("oauth_access_token=PRIVATE_CANARY", "oauth_access_token=[redacted]"),
        ("https://x.test/?q=1&access_token=abc&page=2", "https://x.test/?q=1&access_token=[redacted]&page=2"),
        ("https://x.test/?sig=abc&lang=en", "https://x.test/?sig=[redacted]&lang=en"),
        ("https://x.test/?code=&x=1", "https://x.test/?code=[redacted]&x=1"),
        ("Authorization: Bearer abcdef123456", "Authorization: [redacted] [redacted]"),
        // Stricter than the Node rule (4+ token characters): a short scheme value is masked too.
        ("authorization=token ab", "authorization=[redacted] [redacted]"),
        ("Bearer abcdef123456", "Bearer [redacted]"),
        ("パスワード: abc123", "[redacted]"),
        ("aws_secret_access_key=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", "aws_secret_access_key=[redacted]"),
    ]);
}

// tests/policy.test.ts / observation-usability: scope matching sees the masked form only.
#[test]
fn masking_is_idempotent() {
    let once = redact("password=CANARY alice@example.com 090-1234-5678");
    assert_eq!(redact(&once), once);
    assert_eq!(once, "password=[redacted] [redacted] [redacted]");
}

// tests/privacy-cloud-keys.test.ts: 'AWS access key IDs and secret access keys are redacted in
// text and approval summaries' (approval text uses the credential rules only: opt-in mode)
#[test]
fn aws_keys_are_masked_in_text_and_approval_text() {
    // AWS documentation example credentials; not real keys.
    let access = "AKIAIOSFODNN7EXAMPLE";
    let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    let rows = [
        (format!("Access key {access}"), "Access key [redacted]"),
        ("ASIAY34FZKBOKMUTVV7A is temporary".to_owned(), "[redacted] is temporary"),
        (format!("Secret access key {secret}"), "Secret access key [redacted]"),
        (format!("aws_secret_access_key={secret}"), "aws_secret_access_key=[redacted]"),
        (secret.to_owned(), "[redacted]"),
        ("k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6n".to_owned(), "[redacted]"),
    ];
    for (input, expected) in &rows {
        for allow in [false, true] {
            assert_eq!(redact_text(input, allow), *expected, "{input} (allow_personal={allow})");
        }
    }
}

// 'ordinary 40-character values stay readable' plus negatives the Rust code lacked.
#[test]
fn ordinary_forty_character_values_stay_readable() {
    let sha = "3f7bc39a1b2c3d4e5f60718293a4b5c6d7e8f901";
    let blob = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5eg==";
    for text in [
        format!("commit {sha}"),
        sha.to_owned(),
        "pneumonoultramicroscopicsilicovolcanoconi".to_owned(),
        "AKIA is the prefix of access key IDs".to_owned(),
        blob.to_owned(),
        // One character too short or too long for an access key id or a secret key.
        "AKIAIOSFODNN7EXAMPL".to_owned(),
        "AKIAIOSFODNN7EXAMPLEX".to_owned(),
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKE".to_owned(),
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEYY".to_owned(),
        // 40 letters without a digit; 40 digits without a letter after f.
        "abcdefghijklmnopqrstuvwxyzabcdefghijklmn".to_owned(),
        "1234567890123456789012345678901234567890".to_owned(),
        // A 40-character run glued to base64 padding, a slash or a longer run is not a key.
        "k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6n=".to_owned(),
        "k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6nA".to_owned(),
        "=k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6n".to_owned(),
        "https://shop.example/files/k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6nA/x".to_owned(),
    ] {
        assert_eq!(redact(&text), text, "{text}");
    }
    // A key delimited by punctuation or spaces is still caught.
    assert_eq!(redact("key (k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6n)."), "key ([redacted]).");
    assert_eq!(redact("a k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6n b"), "a [redacted] b");
    // Unlabeled secret next to an unrelated hash: only the secret goes.
    assert_eq!(
        redact(&format!("{sha} k9Xq2LmN8pR4sT6vW1yZ3aB5cD7eF0gH2jK4lM6n")),
        format!("{sha} [redacted]")
    );
}

// tests/observation-usability.test.ts: 'scope matching runs on redacted text'
#[test]
fn masked_form_is_what_remains_searchable() {
    assert_eq!(redact("password=hunter2"), "password=[redacted]");
    assert!(!contains_private_text("password=[redacted]") || redact("password=[redacted]") == "password=[redacted]");
}

#[test]
fn non_ascii_text_around_matches_is_preserved() {
    check(&[
        ("日本語🙂 token=abcdef 末尾", "日本語🙂 token=[redacted] 末尾"),
        ("メール alice@example.com です", "メール [redacted] です"),
        ("電話TEL: 0312345678", "電話TEL: [redacted]"),
    ]);
    assert_eq!(redact(""), "");
}

// Kept from the earlier Rust runtime (stricter than the old Node rules): English personal labels.
#[test]
fn english_personal_labels_keep_the_label_and_mask_the_value() {
    check(&[
        ("Full name: Taro Yamada", "Full name: [redacted]"),
        ("address: 1-2-3 Chiyoda Tokyo", "address: [redacted]"),
        ("Postal code: 100-0001", "Postal code: [redacted]"),
        ("phone: call me later", "phone: [redacted]"),
    ]);
    assert_eq!(redact_text("Full name: Taro Yamada", true), "Full name: Taro Yamada");
    assert_eq!(
        redaction_reasons(&["Full name: Taro Yamada"], false),
        vec!["personal_name"]
    );
}
