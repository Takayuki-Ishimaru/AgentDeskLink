#[path = "../src/jsonc_utf16.rs"]
mod jsonc_utf16;

use jsonc_utf16::{parser_source, string_units};
use std::borrow::Cow;

#[test]
fn preserves_offsets_and_leaves_comments_and_literal_backslashes_untouched() {
    let source = r#"{ /* "\uDEAD" */ "literal":"\\uD800","pair":"\ud83d\uDE00","lone":"\uDFFF" }"#;
    let scratch = parser_source(source);
    assert_eq!(scratch.len(), source.len());
    assert_eq!(
        scratch,
        r#"{ /* "\uDEAD" */ "literal":"\\uD800","pair":"\uFFFD\uFFFD","lone":"\uFFFD" }"#
    );
    assert!(matches!(
        parser_source(r#"{"x":"日本語","z":"\u1234"}"#),
        Cow::Borrowed(_)
    ));
}

#[test]
fn only_real_well_formed_utf16_escape_tokens_are_masked() {
    let source = r#""invalid\uDX80" "\uD8x3" "\uDFFF" "\uD731" "\UDEAD""#;
    assert_eq!(
        parser_source(source),
        r#""invalid\uDX80" "\uD8x3" "\uFFFD" "\uD731" "\UDEAD""#
    );
}

#[test]
fn returns_exact_code_units_for_utf8_and_isolated_or_paired_escapes() {
    let units = string_units(r#""\uD800\uABCD\ud83d\uDe00👩\uDEAD""#).unwrap();
    assert_eq!(
        units,
        [0xd800, 0xabcd, 0xd83d, 0xde00, 0xd83d, 0xdc69, 0xdead]
    );
    assert_ne!(string_units(r#""\uD800""#), string_units(r#""\uFFFD""#));
    assert_eq!(string_units(r#""\ud83d\uDE00""#), string_units(r#""😀""#));
    assert_eq!(
        string_units(r#""\"\\\/\b\f\n\r\t\u0000""#).unwrap(),
        [34, 92, 47, 8, 12, 10, 13, 9, 0]
    );
}

#[test]
fn rejects_malformed_tokens_on_the_defensive_decoder_boundary() {
    for text in [
        "not quoted",
        r#""unterminated"#,
        r#""bad\u12""#,
        r#""bad\z""#,
        r#""a" "b""#,
        "\"has literal\nnewline\"",
        r#""bad\""#,
    ] {
        assert_eq!(string_units(text), None, "{text:?}");
    }
}
