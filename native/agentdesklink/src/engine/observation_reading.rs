//! Rows of the `structured` observation view: the read-only structure of a page (headings,
//! paragraphs, tables with header association, lists, images, editors, range widgets) and the
//! range facts of controls.
//!
//! Every text is masked here, before it can reach an output format, a cursor or the history:
//! credentials always, personal data by default, and the cells of a table whose header or
//! neighbouring label names a person's data (the legacy `redactElements` relation, kept for row,
//! column and definition-list layouts). A reading row has `actions: []`, never joins the ids an
//! action may use, and never changes a control's id.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use adl_chromium_driver::{RangeFacts, ReadingRole, ReadingRow, Step};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::{approval_text, is_secret_hint};
use crate::privacy::{redact_text, redaction_reasons};

const REDACTED: &str = "[redacted]";
/// References of reading rows start with this; they are listed but never accepted by an action.
pub(super) const REFERENCE_PREFIX: &str = "rd-";

static PERSONAL_CONTEXT_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:氏名|お名前|姓名|姓|名|住所|所在地|郵便番号|メール(?:アドレス)?|電話(?:番号)?|full[ _-]?name|given[ _-]?name|family[ _-]?name|name|postal[ _-]?code|zip[ _-]?code|street[ _-]?address|address|e-?mail|phone(?:[ _-]?number)?)[ \t]*[:：]?[ \t]*$",
    )
    .expect("static label pattern")
});

/// Width folding as far as the label pattern needs it (the legacy rule normalizes with NFKC).
fn fold(text: &str) -> String {
    text.trim()
        .chars()
        .map(|ch| match ch {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
            '\u{3000}' => ' ',
            _ => ch,
        })
        .collect()
}

fn is_personal_label(text: &str) -> bool {
    !text.is_empty() && text.len() <= 256 && PERSONAL_CONTEXT_LABEL.is_match(fold(text).trim())
}

pub(super) struct Rendered {
    /// `(document position, row)`, in the order of the page.
    pub rows: Vec<(u64, Value)>,
    pub redactions: usize,
}

fn cell(role: ReadingRole) -> bool {
    matches!(role, ReadingRole::Cell | ReadingRole::ColumnHeader | ReadingRole::RowHeader)
}

/// Which rows hold personal data because of where they sit: the cells under a personal column
/// header, the cells after a personal label in the same row, and the definition after a term.
fn personal_rows(rows: &[ReadingRow]) -> BTreeSet<usize> {
    let by_reference: BTreeMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(position, row)| (row.reference.as_str(), position))
        .collect();
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (position, row) in rows.iter().enumerate() {
        if let Some(parent) = row
            .parent_reference
            .as_deref()
            .and_then(|reference| by_reference.get(reference))
        {
            children.entry(*parent).or_default().push(position);
        }
    }
    let kids = |position: usize| children.get(&position).map(Vec::as_slice).unwrap_or_default();
    let mut personal = BTreeSet::new();
    let mut columns: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    let table_of = |position: usize| {
        rows[position]
            .parent_reference
            .as_deref()
            .and_then(|reference| by_reference.get(reference).copied())
    };
    for (position, row) in rows.iter().enumerate() {
        if row.role != ReadingRole::Row {
            continue;
        }
        let mut label_seen = false;
        for (index, &child) in kids(position).iter().filter(|child| cell(rows[**child].role)).enumerate() {
            let child_row = &rows[child];
            if label_seen && child_row.role == ReadingRole::Cell {
                personal.insert(child);
            }
            if is_personal_label(&child_row.text) {
                label_seen = true;
                if child_row.role == ReadingRole::ColumnHeader
                    && let Some(table) = table_of(position)
                {
                    columns.entry(table).or_default().insert(index);
                }
            }
        }
    }
    for (position, row) in rows.iter().enumerate() {
        if row.role != ReadingRole::Row {
            continue;
        }
        let Some(indices) = table_of(position).and_then(|table| columns.get(&table)) else {
            continue;
        };
        for (index, &child) in kids(position).iter().filter(|child| cell(rows[**child].role)).enumerate() {
            if rows[child].role == ReadingRole::Cell && indices.contains(&index) {
                personal.insert(child);
            }
        }
    }
    // A definition names its term; consecutive definitions belong to the term before them.
    let mut previous_term: BTreeMap<Option<usize>, Option<usize>> = BTreeMap::new();
    for (position, row) in rows.iter().enumerate() {
        let parent = row
            .parent_reference
            .as_deref()
            .and_then(|reference| by_reference.get(reference).copied());
        match row.role {
            ReadingRole::Term => {
                previous_term.insert(parent, Some(position));
            }
            ReadingRole::Definition => {
                if let Some(Some(term)) = previous_term.get(&parent)
                    && is_personal_label(&rows[*term].text)
                {
                    personal.insert(position);
                }
            }
            ReadingRole::Table | ReadingRole::Row | ReadingRole::List => {}
            _ => {}
        }
    }
    // Whatever sits inside a personal row is personal as well.
    let snapshot: Vec<usize> = personal.iter().copied().collect();
    for start in snapshot {
        let mut stack = vec![start];
        let mut guard = 0;
        while let Some(at) = stack.pop() {
            guard += 1;
            if guard > 4096 {
                break;
            }
            for &child in kids(at) {
                if personal.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    personal
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `min`, `max`, `step` and `value` of a range widget, onto a row.
pub(super) fn range_fields(row: &mut Value, facts: &RangeFacts) {
    if let Some(min) = facts.min {
        row["min"] = number(min);
    }
    if let Some(max) = facts.max {
        row["max"] = number(max);
    }
    match facts.step {
        Some(Step::Any) => row["step"] = json!("any"),
        Some(Step::Number(step)) => row["step"] = number(step),
        None => {}
    }
}

/// `allow_personal` (`allowPersonalData`) shows personal data; credentials stay masked.
pub(super) fn rows(reading: &[ReadingRow], allow_personal: bool) -> Rendered {
    let personal = if allow_personal { BTreeSet::new() } else { personal_rows(reading) };
    let by_reference: BTreeMap<&str, usize> = reading
        .iter()
        .enumerate()
        .map(|(position, row)| (row.reference.as_str(), position))
        .collect();
    let mut cells_of: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (position, row) in reading.iter().enumerate() {
        if cell(row.role)
            && let Some(parent) = row
                .parent_reference
                .as_deref()
                .and_then(|reference| by_reference.get(reference))
        {
            cells_of.entry(*parent).or_default().push(position);
        }
    }
    let mut redactions = 0;
    let mut rendered = Vec::with_capacity(reading.len());
    for (position, row) in reading.iter().enumerate() {
        let mut reasons: Vec<&'static str> = Vec::new();
        let add = |reason: &'static str, reasons: &mut Vec<&'static str>| {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        };
        let secret = row.hints.iter().any(|hint| is_secret_hint(hint))
            || is_secret_hint(&row.label)
            || (matches!(row.role, ReadingRole::Editor | ReadingRole::Slider | ReadingRole::Spinbutton)
                && is_secret_hint(&row.text));
        let mut text = row.text.clone();
        if row.role == ReadingRole::Row {
            // The flattened row repeats its cells: a personal cell must not survive in it.
            for &cell_position in cells_of.get(&position).map(Vec::as_slice).unwrap_or_default() {
                let part = &reading[cell_position];
                if personal.contains(&cell_position) && !part.text.is_empty() {
                    text = if text.contains(&part.text) && !part.text_clipped {
                        text.replace(&part.text, REDACTED)
                    } else {
                        REDACTED.to_owned()
                    };
                }
            }
            if text != row.text {
                add("personal_field", &mut reasons);
            }
        }
        let personal_here = personal.contains(&position);
        let hide = secret || personal_here;
        let shown = |raw: &str| -> String {
            if raw.is_empty() {
                String::new()
            } else if hide {
                REDACTED.to_owned()
            } else {
                approval_text(raw, allow_personal)
            }
        };
        let (name_source, value_source): (&str, Option<&str>) = match row.role {
            ReadingRole::Editor => (row.label.as_str(), Some(text.as_str())),
            ReadingRole::Image => (row.label.as_str(), None),
            ReadingRole::Slider | ReadingRole::Spinbutton => (
                if row.label.is_empty() { text.as_str() } else { row.label.as_str() },
                row.range.as_ref().and_then(|facts| facts.value.as_deref()),
            ),
            _ => (text.as_str(), None),
        };
        let name = shown(name_source);
        let value = value_source.map(&shown).filter(|value| !value.is_empty());
        // One count per masked field; a row that only repeats masked cells counts once.
        let field_masked = |raw: &str, shown: &str| {
            !raw.is_empty() && (shown == REDACTED && raw != REDACTED || redact_text(raw, allow_personal) != raw)
        };
        redactions += usize::from(field_masked(name_source, &name) || (row.role == ReadingRole::Row && text != row.text))
            + usize::from(value.as_deref().zip(value_source).is_some_and(|(shown, raw)| field_masked(raw, shown)));
        if secret {
            add("credential", &mut reasons);
        }
        if personal_here {
            add("personal_field", &mut reasons);
        }
        let probes: Vec<&str> = [Some(name_source), value_source].into_iter().flatten().collect();
        for reason in redaction_reasons(&probes, allow_personal) {
            add(reason, &mut reasons);
        }
        let mut item = Map::new();
        item.insert("id".into(), json!(row.reference));
        item.insert("role".into(), json!(row.role.name()));
        item.insert("name".into(), json!(name));
        item.insert("actions".into(), json!([]));
        item.insert("depth".into(), json!(row.depth));
        let mut item = Value::Object(item);
        if let Some(parent) = &row.parent_reference {
            item["parent_id"] = json!(parent);
        }
        if let Some(value) = value {
            item["value"] = json!(value);
        }
        if let Some(level) = row.level {
            item["level"] = json!(level);
        }
        if let Some(column) = row.column {
            item["column"] = json!(column);
        }
        if let Some(header) = &row.header
            && !header.is_empty()
        {
            item["header"] = json!(approval_text(header, allow_personal));
        }
        if row.role == ReadingRole::Editor {
            item["editable"] = json!(true);
        }
        if secret {
            item["sensitive"] = json!(true);
        } else if let Some(range) = &row.range {
            range_fields(&mut item, range);
        }
        if row.hidden_text && !secret {
            item["hidden_text"] = json!(true);
        }
        if !reasons.is_empty() {
            item["redaction_reasons"] = json!(reasons);
        }
        rendered.push((row.order, item));
    }
    Rendered { rows: rendered, redactions }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(reference: &str, role: ReadingRole, text: &str, parent: Option<&str>) -> ReadingRow {
        ReadingRow {
            reference: reference.into(),
            node: 0,
            parent_node: None,
            parent_reference: parent.map(str::to_owned),
            order: 0,
            depth: 1,
            role,
            text: text.into(),
            label: String::new(),
            text_clipped: false,
            level: None,
            column: None,
            header: None,
            hidden_text: false,
            range: None,
            hints: Vec::new(),
        }
    }

    #[test]
    fn a_personal_column_header_masks_its_cells_and_the_flattened_row() {
        // The legacy `japanese-privacy` structured-row case.
        let reading = [
            row("rd-t", ReadingRole::Table, "", None),
            row("rd-h", ReadingRole::Row, "氏名 | 状態", Some("rd-t")),
            row("rd-hn", ReadingRole::ColumnHeader, "氏名", Some("rd-h")),
            row("rd-hs", ReadingRole::ColumnHeader, "状態", Some("rd-h")),
            row("rd-r", ReadingRole::Row, "架空 表子 | 完了", Some("rd-t")),
            row("rd-n", ReadingRole::Cell, "架空 表子", Some("rd-r")),
            row("rd-s", ReadingRole::Cell, "完了", Some("rd-r")),
        ];
        let result = rows(&reading, false);
        let by_id = |id: &str| result.rows.iter().find(|(_, row)| row["id"] == id).unwrap().1.clone();
        assert_eq!(by_id("rd-n")["name"], REDACTED);
        assert_eq!(by_id("rd-n")["redaction_reasons"], json!(["personal_field"]));
        assert_eq!(by_id("rd-hn")["name"], "氏名");
        assert_eq!(by_id("rd-s")["name"], "完了");
        assert_eq!(by_id("rd-r")["name"], "[redacted] | 完了");
        assert!(!serde_json::to_string(&result.rows).unwrap().contains("架空"));
        for (_, row) in &result.rows {
            assert_eq!(row["actions"], json!([]));
        }
    }

    #[test]
    fn a_label_cell_masks_the_value_after_it_and_a_clipped_value_masks_the_whole_row() {
        // The legacy `flattened row and its synthetic child cell` case.
        let mut reading = [
            row("rd-r", ReadingRole::Row, "氏名 | 架空 表子", None),
            row("rd-h", ReadingRole::RowHeader, "氏名", Some("rd-r")),
            row("rd-v", ReadingRole::Cell, "架空 表子", Some("rd-r")),
        ];
        let json = serde_json::to_string(&rows(&reading, false).rows).unwrap();
        assert!(!json.contains("架空"));
        reading[2].text_clipped = true;
        reading[0].text = "氏名 | 架空 表子 (long)".into();
        let json = serde_json::to_string(&rows(&reading, false).rows).unwrap();
        assert!(!json.contains("架空"));
        assert!(json.contains("\"name\":\"[redacted]\""));
    }

    #[test]
    fn a_definition_after_a_personal_term_is_masked_and_others_stay_readable() {
        let reading = [
            row("rd-l", ReadingRole::List, "", None),
            row("rd-t1", ReadingRole::Term, "住所", Some("rd-l")),
            row("rd-d1", ReadingRole::Definition, "東京都千代田区1-1-1", Some("rd-l")),
            row("rd-t2", ReadingRole::Term, "趣味", Some("rd-l")),
            row("rd-d2", ReadingRole::Definition, "読書", Some("rd-l")),
        ];
        let result = rows(&reading, false);
        let name = |id: &str| result.rows.iter().find(|(_, row)| row["id"] == id).unwrap().1["name"].clone();
        assert_eq!(name("rd-d1"), REDACTED);
        assert_eq!(name("rd-t1"), "住所");
        assert_eq!(name("rd-d2"), "読書");
    }

    #[test]
    fn credentials_and_secret_labelled_editors_are_masked_and_counted() {
        let mut editor = row("rd-e", ReadingRole::Editor, "Bearer abcdefghijklmnopqrstuvwxyz0123456789", None);
        editor.label = "Notes".into();
        let mut secret = row("rd-s", ReadingRole::Editor, "hunter2", None);
        secret.label = "Password".into();
        let mut paragraph = row("rd-p", ReadingRole::Paragraph, "Mail me: person@example.test", None);
        paragraph.level = None;
        let result = rows(&[editor, secret, paragraph], false);
        let rows_json = serde_json::to_string(&result.rows).unwrap();
        assert!(!rows_json.contains("abcdefghijklmnop") && !rows_json.contains("hunter2"));
        assert!(!rows_json.contains("person@example.test"));
        assert_eq!(result.rows[0].1["value"], "[redacted]");
        assert_eq!(result.rows[1].1["value"], "[redacted]");
        assert_eq!(result.rows[1].1["sensitive"], true);
        assert_eq!(result.rows[2].1["name"], "Mail me: [redacted]");
        assert!(result.redactions >= 3);
    }
}

