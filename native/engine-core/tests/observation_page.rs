use adl_engine_core::observation_page::{PageError, page};
use serde_json::{Map, Value, json};

#[test]
fn unicode_budget_and_order() {
    let rows = (0..12)
        .map(|index| json!({"id":index,"name":"\"🧪日本語[redacted]"}))
        .collect::<Vec<_>>();
    let meta = Map::from_iter([("truncated".into(), json!(false))]);
    let mut offset = 0;
    let mut published = Vec::new();
    let budget = 165;
    while offset < rows.len() {
        let (rendered, next) = page(&meta, &rows, offset, budget, "cursor").unwrap();
        assert!(next > offset);
        assert!(rendered.to_string().len() <= budget);
        assert_eq!(rendered.get("next_cursor").is_some(), next < rows.len());
        published.extend(rendered["elements"].as_array().unwrap().iter().cloned());
        offset = next;
    }
    assert_eq!(published, rows);
}

#[test]
fn exact_boundary_and_final_page() {
    let meta = Map::from_iter([("truncated".into(), json!(true))]);
    let rows = [json!(1), json!(2)];
    let budget = json!({"elements":[1,2],"truncated":true}).to_string().len();
    let (full, offset) = page(&meta, &rows, 0, budget, &"c".repeat(64)).unwrap();
    assert_eq!(full, json!({"elements":[1,2],"truncated":true}));
    assert_eq!(offset, 2);
    let (empty, offset) = page(&meta, &rows, 2, budget, "").unwrap();
    assert_eq!(empty, json!({"elements":[],"truncated":true}));
    assert_eq!(offset, 2);
}

#[test]
fn invalid_or_nonadvancing_pages() {
    let meta = Map::new();
    let rows = [json!("a".repeat(100)), json!("second")];
    for field in ["elements", "next_cursor", "truncated"] {
        let invalid = Map::from_iter([(field.into(), Value::Null)]);
        assert_eq!(page(&invalid, &rows, 0, 1000, "c"), Err(PageError::Invalid));
    }
    assert_eq!(page(&meta, &rows, 3, 1000, "c"), Err(PageError::Invalid));
    assert_eq!(page(&meta, &rows, 0, 1, "c"), Err(PageError::Invalid));
    assert_eq!(page(&meta, &rows, 0, 80, ""), Err(PageError::Invalid));
    assert_eq!(page(&meta, &rows, 0, 80, "c"), Err(PageError::RowTooLarge));
}
