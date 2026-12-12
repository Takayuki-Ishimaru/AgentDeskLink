use adl_engine_core::observation_page::{PageError, page};
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

use super::observation_output::{Output, RenderedRows};
use super::observation_query::{Query, View};
use super::{INTERNAL, LIMIT};

pub(super) struct ObservationCursor {
    meta: Map<String, Value>,
    rows: RenderedRows,
    revision: u64,
    budget: usize,
    next: usize,
    token: String,
    expires: Instant,
    pub(super) view: View,
    pub(super) query: Query,
    pub(super) output: Output,
    changes: bool,
}

impl ObservationCursor {
    pub(super) fn first(
        meta: Map<String, Value>,
        rows: Vec<Value>,
        revision: u64,
        budget: usize,
        view: View,
        query: Query,
        output: Output,
        changes: bool,
    ) -> Result<(Value, Vec<String>, Option<Self>), super::Failure> {
        let mut rows = rows;
        for row in &mut rows {
            shrink_options(row, &output, &meta, budget, changes);
        }
        let rows = output.render_rows(&rows, changes);
        Self {
            meta,
            rows,
            revision,
            budget,
            next: 0,
            token: String::new(),
            expires: Instant::now() + Duration::from_secs(60),
            view,
            query,
            output,
            changes,
        }
        .render()
    }

    pub(super) fn matches(
        &self,
        token: &str,
        revision: u64,
        budget: Option<usize>,
        now: Instant,
    ) -> bool {
        self.expires > now
            && self.revision == revision
            && budget.is_none_or(|budget| budget == self.budget)
            && self.token == token
    }

    pub(super) fn render(mut self) -> Result<(Value, Vec<String>, Option<Self>), super::Failure> {
        self.token = format!("c_{}", Uuid::new_v4());
        let key = self.output.key(self.changes);
        // The shared paginator uses an elements key. The exact UTF-8 difference
        // is the only adjustment before renaming the rendered array.
        let adjusted = self.budget + ("elements".len() - key.len());
        let paged = page(
            &self.meta,
            &self.rows.values,
            self.next,
            adjusted,
            &self.token,
        );
        // `text_clipped` marks the page that carries a clipped name or value. Its bytes are
        // reserved first; a page that shrinks to rows without clipping drops the mark again.
        let paged = match paged {
            Ok((_, next)) if self.rows.clipped[self.next..next].iter().any(|clipped| *clipped) => {
                let mut marked = self.meta.clone();
                marked.insert("text_clipped".into(), json!(true));
                match page(&marked, &self.rows.values, self.next, adjusted, &self.token) {
                    Ok((mut value, next))
                        if !self.rows.clipped[self.next..next].iter().any(|clipped| *clipped) =>
                    {
                        if let Some(object) = value.as_object_mut() {
                            object.remove("text_clipped");
                        }
                        Ok((value, next))
                    }
                    Ok(marked) => Ok(marked),
                    // Too large with the mark: the unmarked page is the best that fits.
                    Err(_) => page(&self.meta, &self.rows.values, self.next, adjusted, &self.token),
                }
            }
            other => other,
        };
        match paged {
            Ok((mut value, next)) => {
                let ids = self.rows.ids[self.next..next]
                    .iter()
                    .flatten()
                    .cloned()
                    .collect();
                self.next = next;
                let more = value.get("next_cursor").is_some();
                if key != "elements"
                    && let Some(object) = value.as_object_mut()
                {
                    let items = object.remove("elements").unwrap_or_else(|| json!([]));
                    object.insert(key.into(), items);
                }
                Ok((value, ids, more.then_some(self)))
            }
            Err(PageError::RowTooLarge) if self.next == 0 && self.output.native_default() => {
                self.meta.insert(key.into(), json!([]));
                self.meta.insert("truncated".into(), json!(true));
                Ok((Value::Object(self.meta), Vec::new(), None))
            }
            Err(PageError::RowTooLarge) => Err(LIMIT),
            Err(PageError::Invalid) if !self.output.native_default() => Err(LIMIT),
            Err(PageError::Invalid) => Err(INTERNAL),
        }
    }
}

/// Candidate lists are optional detail. A row that cannot fit a page alone keeps its identity, state and
/// `options_total`; the omission is explicit and the whole list stays readable with `options`.
fn shrink_options(
    row: &mut Value,
    output: &Output,
    meta: &Map<String, Value>,
    budget: usize,
    changes: bool,
) {
    let alone = |row: &Value| output.complete_size(meta, std::slice::from_ref(row), changes);
    if alone(&*row) + 96 <= budget {
        return;
    }
    let element = if changes {
        row.get_mut("element")
    } else {
        Some(row)
    };
    let Some(element) = element.and_then(Value::as_object_mut) else {
        return;
    };
    if element.remove("options").is_none() {
        return;
    }
    element.insert("options_truncated".into(), json!(true));
    let mut reasons: Vec<Value> = element
        .get("options_truncation")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !reasons.contains(&json!("response_budget")) {
        reasons.push(json!("response_budget"));
    }
    element.insert("options_truncation".into(), Value::Array(reasons));
}

pub(super) fn published_ids(result: &Value) -> impl Iterator<Item = String> {
    result["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|element| element["id"].as_str().map(str::to_owned))
        .chain(
            result["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|change| change["element"]["id"].as_str().map(str::to_owned)),
        )
}

#[cfg(test)]
mod tests {
    use super::super::observation_output::Format;
    use super::*;

    #[test]
    fn cursor_enforces_budget_revision_expiry_and_single_use() {
        let meta = Map::from_iter([("truncated".into(), json!(false))]);
        let rows = (0..3)
            .map(|index| json!({"id":index.to_string(),"name":"日".repeat(250)}))
            .collect();
        let (first, first_ids, cursor) = ObservationCursor::first(
            meta,
            rows,
            1,
            1024,
            View::Semantic,
            Query::default(),
            Output::default(),
            false,
        )
        .unwrap();
        let cursor = cursor.unwrap();
        let first_token = first["next_cursor"].as_str().unwrap();
        let now = Instant::now();
        assert!(cursor.matches(first_token, 1, None, now));
        assert!(!cursor.matches(first_token, 2, None, now));
        assert!(!cursor.matches(first_token, 1, Some(1025), now));
        assert!(!cursor.matches(first_token, 1, None, now + Duration::from_secs(61)));
        assert_eq!(published_ids(&first).collect::<Vec<_>>(), ["0"]);
        assert_eq!(first_ids, ["0"]);
        let (second, second_ids, successor) = cursor.render().unwrap();
        let successor = successor.unwrap();
        assert!(!successor.matches(first_token, 1, None, now));
        assert_eq!(published_ids(&second).collect::<Vec<_>>(), ["1"]);
        assert_eq!(second_ids, ["1"]);
        let (last, last_ids, finished) = successor.render().unwrap();
        assert!(last.get("next_cursor").is_none() && finished.is_none());
        assert_eq!(published_ids(&last).collect::<Vec<_>>(), ["2"]);
        assert_eq!(last_ids, ["2"]);
    }

    #[test]
    fn a_select_row_too_large_for_the_page_drops_its_options_and_says_why() {
        let element = || {
            let options: Vec<_> = (0..100)
                .map(|index| json!({"label":format!("候補{index}"),"value":format!("v{index}")}))
                .collect();
            json!({"id":"sem-1","role":"combobox","name":"項目","value":"v149","options":options,
                "options_total":150,"options_truncated":true,"options_truncation":["source_limit"]})
        };
        let start = |rows: Vec<Value>, budget, changes| {
            let meta = Map::from_iter([("truncated".into(), json!(false))]);
            ObservationCursor::first(
                meta,
                rows,
                1,
                budget,
                View::Semantic,
                Query::default(),
                Output::default(),
                changes,
            )
            .unwrap()
            .0
        };
        let small = start(vec![element()], 1024, false);
        let row = &small["elements"][0];
        assert!(row.get("options").is_none(), "{small}");
        assert_eq!(row["options_total"], 150);
        assert_eq!(row["value"], "v149");
        assert_eq!(row["options_truncated"], true);
        assert_eq!(row["options_truncation"], json!(["source_limit", "response_budget"]));
        assert!(small.to_string().len() <= 1024);
        let large = start(vec![element()], 32000, false);
        assert_eq!(large["elements"][0]["options"].as_array().unwrap().len(), 100);
        assert_eq!(large["elements"][0]["options_truncation"], json!(["source_limit"]));
        let delta = start(
            vec![json!({"op":"changed","id":"sem-1","element":element()})],
            1024,
            true,
        );
        let row = &delta["changes"][0]["element"];
        assert!(row.get("options").is_none() && row["options_total"] == 150, "{delta}");
        assert!(delta.to_string().len() <= 1024);
    }

    #[test]
    fn line_page_uses_exact_escaped_utf8_key_size_and_keeps_warning_on_every_page() {
        let meta = Map::from_iter([
            ("truncated".into(), json!(false)),
            ("revision".into(), json!(1)),
            ("warnings".into(), json!(["保護\n警告"])),
        ]);
        let rows: Vec<_> = (0..2)
            .map(|idx| {
                json!({"id":format!("e{idx}"),"role":"text",
            "name":format!("\"\\\n{}", "日".repeat(180))})
            })
            .collect();
        let output = Output {
            include: None,
            format: Some(Format::Lines),
        };
        let mut exact = meta.clone();
        exact.insert(
            "lines".into(),
            Value::Array(output.render_rows(&rows, false).values),
        );
        let exact = Value::Object(exact);
        let budget = exact.to_string().len();
        let start = |budget| {
            ObservationCursor::first(
                meta.clone(),
                rows.clone(),
                1,
                budget,
                View::Semantic,
                Query::default(),
                output.clone(),
                false,
            )
            .unwrap()
        };
        let (full, full_ids, next) = start(budget);
        assert_eq!(full, exact);
        assert_eq!(full_ids, ["e0", "e1"]);
        assert!(next.is_none());
        let (first, first_ids, next) = start(budget - 1);
        assert_eq!(first_ids, ["e0"]);
        assert_eq!(first["warnings"], exact["warnings"]);
        assert!(first.to_string().len() < budget);
        let (last, last_ids, next) = next.unwrap().render().unwrap();
        assert_eq!(last_ids, ["e1"]);
        assert_eq!(last["warnings"], exact["warnings"]);
        assert!(last.to_string().len() < budget);
        assert!(next.is_none());
    }

    #[test]
    fn protected_warning_cannot_be_dropped_to_fit_a_projected_page() {
        let meta = Map::from_iter([("warnings".into(), json!(["警".repeat(1024)]))]);
        let output = Output {
            include: Some(serde_json::from_value(json!(["name"])).unwrap()),
            format: Some(Format::Lines),
        };
        let result = ObservationCursor::first(
            meta,
            vec![json!({"id":"e1","name":"ok"})],
            1,
            1024,
            View::Semantic,
            Query::default(),
            output,
            false,
        );
        assert!(matches!(result, Err(error) if error.0 == LIMIT.0));
    }
}
