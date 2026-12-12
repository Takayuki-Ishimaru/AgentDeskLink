use adl_engine_core::observation_query::{QueryError, delta, text_slice};
use serde_json::{Value, json};

#[test]
fn delta_orders_and_omits_unchanged() {
    let before = vec![
        json!({"id": "keep", "name": "保持"}),
        json!({"id": "edit", "name": "旧"}),
        json!({"id": "gone", "name": "x"}),
    ];
    let after = vec![
        json!({"id": "keep", "name": "保持"}),
        json!({"id": "edit", "name": "新"}),
        json!({"id": "zeta", "name": "ζ"}),
        json!({"id": "alpha", "name": "😀"}),
    ];
    let changes = delta(&before, &after).expect("stable identity");
    assert_eq!(
        changes,
        vec![
            json!({"op": "added", "id": "alpha", "element": {"id": "alpha", "name": "😀"}}),
            json!({"op": "added", "id": "zeta", "element": {"id": "zeta", "name": "ζ"}}),
            json!({"op": "changed", "id": "edit", "element": {"id": "edit", "name": "新"}}),
            json!({"op": "removed", "id": "gone"}),
        ]
    );
    assert!(delta(&[], &[]).unwrap().is_empty());
    assert!(delta(&after, &after).unwrap().is_empty());
}

#[test]
fn delta_rejects_unstable_identity() {
    let ok = json!({"id": "a"});
    let dup_before = vec![ok.clone(), ok.clone()];
    assert_eq!(delta(&dup_before, &[ok.clone()]), Err(QueryError::Invalid));
    let dup_after = vec![ok.clone(), json!({"id": "a", "name": "second"})];
    assert_eq!(delta(&[ok.clone()], &dup_after), Err(QueryError::Invalid));
    let malformed: [Value; 4] = [
        json!("not-an-object"),
        json!({"name": "no id"}),
        json!({"id": 7}),
        json!({"id": ""}),
    ];
    for row in malformed {
        assert_eq!(
            delta(&[row.clone()], &[ok.clone()]),
            Err(QueryError::Invalid)
        );
        assert_eq!(delta(&[ok.clone()], &[row]), Err(QueryError::Invalid));
    }
}

#[test]
fn text_uses_utf16_offsets_and_whole_scalars() {
    let text = "a😀b🇯🇵c";
    let first = text_slice(text, 1, 2).expect("one scalar fits");
    assert_eq!(first.content, "😀");
    assert_eq!(first.total_length, 9);
    assert_eq!(first.next_offset, Some(3));
    // Requesting 4 units from offset 1 fits 😀 and b (3) but not the flag,
    // so the end is capped down to a whole scalar.
    let capped = text_slice(text, 1, 4).expect("capped slice");
    assert_eq!(capped.content, "😀b");
    assert_eq!(capped.next_offset, Some(4));
    let flag = text_slice(text, 4, 4).expect("flag fits exactly");
    assert_eq!(flag.content, "🇯🇵");
    assert_eq!(flag.next_offset, Some(8));
    let tail = text_slice(text, 8, 10).expect("tail");
    assert_eq!(tail.content, "c");
    assert_eq!(tail.next_offset, None);
    let end = text_slice(text, 9, 1).expect("exact end");
    assert_eq!(end.content, "");
    assert_eq!(end.total_length, 9);
    assert_eq!(end.next_offset, None);
}

#[test]
fn rejects_invalid_text_ranges() {
    let text = "a😀b";
    // Offset strictly inside the astral scalar.
    assert!(matches!(text_slice(text, 2, 1), Err(QueryError::Invalid)));
    assert!(matches!(text_slice(text, 5, 1), Err(QueryError::Invalid)));
    assert!(matches!(text_slice(text, 0, 0), Err(QueryError::Invalid)));
    assert!(matches!(
        text_slice(text, 0, 16385),
        Err(QueryError::Invalid)
    ));
    // One unit cannot fit the leading astral scalar while text remains.
    assert!(matches!(text_slice("😀b", 0, 1), Err(QueryError::Invalid)));
    let ok = text_slice(text, 0, 16384).expect("max length");
    assert_eq!(ok.content, text);
    assert_eq!(ok.next_offset, None);
}
