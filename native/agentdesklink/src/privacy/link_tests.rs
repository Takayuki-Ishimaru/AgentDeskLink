//! Ports of the Node link and element cases (`src/policy.ts` `redactLink`, `redactUrl`).
use super::link::redact_url;
use super::{is_personal_field_label, mask_opaque_path, redact_link};

// tests/privacy-cloud-keys.test.ts: 'link destinations mask opaque path tokens but keep ordinary
// paths readable' and 'link path segments made of words and numbers joined by underscores stay
// readable, mixed tokens stay masked'.
#[test]
fn link_destinations_mask_opaque_path_tokens_but_keep_ordinary_paths_readable() {
    let page = Some("https://shop.example/account");
    for (link, expected) in [
        ("https://shop.example/reset/Zx81kQp2LmN4vR7tW0yB3cD5eF", "/reset/[redacted]"),
        (
            "https://other.example/invite/k9Xq2LmN8pR4sT6vW1yZ3aB5/accept",
            "https://other.example/invite/[redacted]/accept",
        ),
        (
            "https://shop.example/blog/getting-started-with-agentdesklink-2026",
            "/blog/getting-started-with-agentdesklink-2026",
        ),
        ("https://shop.example/downloads/agentdesklink-0.1.6.vsix", "/downloads/agentdesklink-0.1.6.vsix"),
        (
            "https://code.example/commit/3f7bc39a1b2c3d4e5f60718293a4b5c6d7e8f901",
            "https://code.example/commit/3f7bc39a1b2c3d4e5f60718293a4b5c6d7e8f901",
        ),
        ("https://shop.example/products/12345", "/products/12345"),
        // Three or more parts of only letters or only digits: a readable name, not a token.
        (
            "https://shop.example/files/annual_report_2025_final_version",
            "/files/annual_report_2025_final_version",
        ),
        (
            "https://shop.example/files/Quarterly_Sales_Summary_2026_March",
            "/files/Quarterly_Sales_Summary_2026_March",
        ),
        (
            "https://shop.example/notes/meeting-notes_2026_march-summary_final",
            "/notes/meeting-notes_2026_march-summary_final",
        ),
        (
            "https://other.example/files/annual_report_2025_final_version/download",
            "https://other.example/files/annual_report_2025_final_version/download",
        ),
        // Random tokens: mixed parts, with or without separators.
        ("https://shop.example/reset/Zk3pQ9vL2mX8rT5wY1nB7cD4", "/reset/[redacted]"),
        ("https://shop.example/reset/a8F_k2LmQ9-zXc4Vb7Nn1Qw3", "/reset/[redacted]"),
        ("https://shop.example/reset/dGhpc19_pc19hX3Rva2Vu-XzEyMzQ1Njc4OQ", "/reset/[redacted]"),
        ("https://shop.example/reset/AbCd_Ef12Gh34_IjKlMnOpQr56", "/reset/[redacted]"),
        // One mixed part, two parts only, or an empty part: not a readable name.
        ("https://shop.example/files/annual_report_2025_final_v2_version", "/files/[redacted]"),
        ("https://shop.example/reset/abcdefghijklmnopqrstuvwx_1234567890", "/reset/[redacted]"),
        ("https://shop.example/files/annual__report_2025_final_version", "/files/[redacted]"),
    ] {
        assert_eq!(redact_link(link, page, false), expected, "{link}");
    }
}

// src/policy.ts redactLink / redactUrl: query values, fragments, credentials in the authority,
// other schemes and the length bound; tests/review-policy.test.ts 'known public query
// parameters remain readable while opaque and secret values stay masked'.
#[test]
fn link_queries_fragments_schemes_and_authority_follow_the_old_rules() {
    let page = Some("https://shop.example/account?tab=1");
    assert_eq!(
        redact_link("https://shop.example/search?q=cats&page=2&access_token=NEVER_REVEAL&session=abc", page, false),
        "/search?q=cats&page=2&access_token=[redacted]&session=[redacted]"
    );
    assert_eq!(redact_link("https://user:pw@shop.example/a#section-2", page, false), "/a#section-2");
    assert_eq!(redact_link("https://shop.example/a#token=abc&x=1", page, false), "/a");
    // A same-document anchor keeps its fragment as the whole destination.
    assert_eq!(redact_link("https://shop.example/account?tab=1#details", page, false), "#details");
    assert_eq!(
        redact_link("https://shop.example/account?tab=2#details", page, false),
        "/account?tab=[redacted]#details"
    );
    assert_eq!(redact_link("https://shop.example", page, false), "/");
    assert_eq!(redact_link("https://shop.example/x", None, false), "https://shop.example/x");
    assert_eq!(redact_link("mailto:alice@example.com", page, false), "mailto:[redacted]");
    assert_eq!(redact_link("mailto:alice@example.com", page, true), "mailto:alice@example.com");
    assert_eq!(redact_link("tel:090-1234-5678", page, false), "tel:[redacted]");
    assert_eq!(redact_link("javascript:alert(1)", page, false), "javascript:");
    assert_eq!(redact_link("not a url", page, false), "");
    assert_eq!(redact_link("", page, false), "");
    assert_eq!(redact_link("https://shop.example/u/alice@example.com", page, false), "/u/[redacted]");
    let long = format!("https://shop.example/{}", "a-b-c-d/".repeat(60));
    let clipped = redact_link(&long, page, false);
    assert_eq!(clipped.chars().count(), 256);
    assert!(clipped.ends_with("..."));

    let text = redact_url("https://app.test/?q=cats&page=2&access_token=NEVER_REVEAL#secret", false);
    assert!(text.contains("q=cats") && text.contains("page=2"), "{text}");
    assert!(!text.contains("NEVER_REVEAL") && !text.contains("#secret"), "{text}");
    assert_eq!(redact_url("opaque text token=abc123", false), "opaque text token=[redacted]");
}

#[test]
fn opaque_path_masking_reports_whether_it_changed_anything() {
    assert_eq!(mask_opaque_path("/reset/Zx81kQp2LmN4vR7tW0yB3cD5eF"), ("/reset/[redacted]".to_owned(), true));
    assert_eq!(mask_opaque_path("/products/12345"), ("/products/12345".to_owned(), false));
    assert_eq!(mask_opaque_path("/"), ("/".to_owned(), false));
}

// tests/japanese-privacy.test.ts: 'personal choice labels and identifiers stay hidden' (the
// PERSONAL_LABEL_PATTERN half that names a field).
#[test]
fn personal_field_labels_name_a_persons_data() {
    for label in [
        "氏名",
        "お名前",
        "住所",
        "郵便番号",
        "Full name",
        "full_name",
        "Postal code",
        "ZIP code",
        "Street address",
        "Address line 1",
        "姓",
        "名",
        "ＺＩＰ　ｃｏｄｅ",
    ] {
        assert!(is_personal_field_label(label), "{label}");
    }
    for label in ["Prefecture", "Colour", "Address book", "Name tag colour", "Size", "名前順"] {
        assert!(!is_personal_field_label(label), "{label}");
    }
}
