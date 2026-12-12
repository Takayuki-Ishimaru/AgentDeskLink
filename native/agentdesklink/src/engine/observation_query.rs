use super::observation_output::Output;
use super::observation_scope::Scope;
use super::{Failure, INTERNAL, INVALID, LIMIT, Reply, STALE, TARGET};
use adl_engine_core::observation_query::{delta, text_slice};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_HISTORY: usize = 8;
const MAX_LOCATOR_HISTORY: usize = 16;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Representation {
    Auto,
    Full,
    Delta,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Query {
    pub scope: Option<String>,
    pub depth: Option<u64>,
    pub since: Option<u64>,
    pub representation: Option<Representation>,
}

impl Query {
    pub(super) fn parse(&self) -> Result<Scope, Failure> {
        if self.depth.is_some_and(|depth| !(1..=64).contains(&depth)) {
            return Err(INVALID);
        }
        Scope::parse(self.scope.as_deref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum View {
    Document,
    Semantic,
    Structured,
    Desktop,
}

pub(super) struct Observation {
    pub view: View,
    pub document: Option<[u8; 32]>,
    pub meta: Map<String, Value>,
    pub rows: Vec<Value>,
}

#[derive(Default)]
pub(super) struct History {
    snapshots: VecDeque<Observation>,
    locators: VecDeque<Observation>,
    published: BTreeMap<(u64, View), BTreeSet<String>>,
}

pub(super) struct Projection {
    pub meta: Map<String, Value>,
    pub rows: Vec<Value>,
    pub changes: bool,
    pub unchanged: Vec<String>,
}

impl History {
    pub(super) fn view_at(&self, revision: u64) -> Option<View> {
        self.snapshots
            .iter()
            .rev()
            .find(|row| row.revision() == revision)
            .map(|row| row.view)
    }

    pub(super) fn changed_at(&self, current: &Observation, revision: u64) -> bool {
        self.snapshots
            .iter()
            .rev()
            .find(|row| row.view == current.view && row.revision() == revision)
            .is_some_and(|last| {
                last.document != current.document
                    || last.rows != current.rows
                    || last.meta.get("http_status") != current.meta.get("http_status")
                    || last.meta.get("truncated") != current.meta.get("truncated")
            })
    }

    pub(super) fn remember(&mut self, current: Observation) {
        self.snapshots
            .retain(|row| !(row.view == current.view && row.revision() == current.revision()));
        self.snapshots.push_back(current);
        if self.snapshots.len() > MAX_HISTORY {
            self.snapshots.pop_front();
        }
    }

    pub(super) fn remember_locator(&mut self, current: Observation) {
        self.locators
            .retain(|row| row.revision() == current.revision() && row.rows != current.rows);
        self.locators.push_back(current);
        if self.locators.len() > MAX_LOCATOR_HISTORY {
            self.locators.pop_front();
        }
    }

    pub(super) fn record_published(&mut self, view: View, revision: u64, ids: &[String]) {
        self.published.retain(|(retained, kind), _| {
            *retained == revision
                || self
                    .snapshots
                    .iter()
                    .any(|row| row.view == *kind && row.revision() == *retained)
        });
        if let Some(source) = self
            .snapshots
            .iter()
            .find(|row| row.revision() == revision && row.view == view)
        {
            let known: BTreeSet<_> = source
                .rows
                .iter()
                .filter_map(|row| row["id"].as_str())
                .collect();
            let recorded = self.published.entry((revision, view)).or_default();
            recorded.retain(|id| known.contains(id.as_str()));
            recorded.extend(ids.iter().filter(|id| known.contains(id.as_str())).cloned());
        }
    }

    pub(super) fn text_view(&self, id: &str, revision: u64) -> Result<View, Failure> {
        let published = self
            .published
            .iter()
            .rev()
            .find_map(|(&(seen, view), ids)| {
                (view != View::Desktop && ids.contains(id)).then_some((seen, view))
            });
        let locator = self
            .locators
            .iter()
            .rev()
            .find(|row| row.rows.iter().any(|row| row["id"] == id))
            .map(|row| (row.revision(), row.view));
        if let Some((seen, view)) = published
            .into_iter()
            .chain(locator)
            .max_by_key(|&(seen, _)| seen)
        {
            return if seen == revision {
                Ok(view)
            } else {
                Err(STALE)
            };
        }
        Err(TARGET)
    }

    pub(super) fn project(
        &self,
        current: &Observation,
        revision: u64,
        scope: &Scope,
        query: &Query,
        output: &Output,
    ) -> Result<Projection, Failure> {
        let base = if let Some(since) = query.since {
            if since > revision {
                return Err(INVALID);
            }
            Some(
                self.snapshots
                    .iter()
                    .find(|row| row.view == current.view && row.revision() == since)
                    .ok_or(STALE)?,
            )
        } else {
            None
        };
        let mut meta = current.meta.clone();
        let selection = scope.select(&current.rows, query.depth, true)?;
        let mut rows: Vec<_> = selection.iter().map(|row| wire_row(row)).collect();
        let mut changes = false;
        let mut unchanged = Vec::new();
        if let Some(base) = base {
            let replacement = base.document != current.document;
            if query.representation != Some(Representation::Full) && !replacement {
                let previous: Vec<_> = scope
                    .select(&base.rows, query.depth, false)?
                    .into_iter()
                    .cloned()
                    .collect();
                let selected: Vec<_> = selection.into_iter().cloned().collect();
                let diff = delta(&previous, &selected).map_err(|_| INTERNAL)?;
                let diff: Vec<_> = diff
                    .into_iter()
                    .map(|mut change| {
                        if let Some(element) = change.get_mut("element") {
                            *element = wire_row(element);
                        }
                        change
                    })
                    .collect();
                if query.representation != Some(Representation::Auto)
                    || output.complete_size(&meta, &diff, true)
                        <= output.complete_size(&meta, &rows, false)
                {
                    if let Some(published) = self.published.get(&(base.revision(), base.view)) {
                        let changed: BTreeSet<_> =
                            diff.iter().filter_map(|row| row["id"].as_str()).collect();
                        let recorded: BTreeSet<_> = previous
                            .iter()
                            .filter_map(|row| row["id"].as_str())
                            .collect();
                        unchanged = selected
                            .iter()
                            .filter_map(|row| row["id"].as_str())
                            .filter(|id| {
                                published.contains(*id)
                                    && recorded.contains(*id)
                                    && !changed.contains(*id)
                            })
                            .map(str::to_owned)
                            .collect();
                    }
                    rows = diff;
                    changes = true;
                }
            }
            if !changes {
                meta.insert("reset".into(), json!(true));
            }
        }
        if query.representation.is_some() {
            meta.insert(
                "representation".into(),
                json!(if changes { "delta" } else { "full" }),
            );
        }
        Ok(Projection {
            meta,
            rows,
            changes,
            unchanged,
        })
    }

    pub(super) fn text(
        &self,
        view: View,
        revision: u64,
        request: &TextRequest,
        budget: usize,
    ) -> Reply {
        let (source, row) = self
            .locators
            .iter()
            .rev()
            .chain(self.snapshots.iter().rev())
            .find_map(|source| {
                if source.view != view || source.revision() != revision {
                    return None;
                }
                source
                    .rows
                    .iter()
                    .find(|row| row["id"] == request.element_id)
                    .map(|row| (source, row))
            })
            .ok_or(TARGET)?;
        let text = row["value"]
            .as_str()
            .or_else(|| row["name"].as_str())
            .unwrap_or("");
        let length = request.length.unwrap_or(4096);
        if request.offset > 1_048_576 || !(1..=8192).contains(&length) {
            return Err(INVALID);
        }
        let full = text_slice(text, request.offset, length).map_err(|_| INVALID)?;
        let mut best = 0;
        let mut upper = full.content.len();
        let render = |max_bytes| {
            let content = crate::privacy::clip(full.content, max_bytes);
            let end = request.offset + content.encode_utf16().count();
            let next = (end < full.total_length).then_some(end);
            let source_limited = source.view == View::Document && source.meta["truncated"] == true;
            let mut result = json!({"ok":true,"revision":revision,"truncated":source_limited || next.is_some(),
                "text":{"element_id":request.element_id,"offset":request.offset,"content":content,
                "total_length":full.total_length,"next_offset":next}});
            if source_limited {
                result["text"]["source_limited"] = json!(true);
            }
            if source.meta.get("read_only").and_then(Value::as_bool) == Some(true) {
                result["read_only"] = json!(true);
            }
            let redactions = content.matches("[redacted]").count();
            if redactions != 0 {
                result["redactions"] = json!(redactions);
            }
            result
        };
        let entire = render(upper);
        if entire.to_string().len() <= budget {
            return Ok(entire);
        }
        while best < upper {
            let trial = (best + upper).div_ceil(2);
            if render(trial).to_string().len() <= budget {
                best = trial;
            } else {
                upper = trial - 1;
            }
        }
        let result = render(best);
        if result.to_string().len() > budget
            || (!full.content.is_empty() && result["text"]["content"] == "")
        {
            return Err(LIMIT);
        }
        Ok(result)
    }
}

impl Observation {
    fn revision(&self) -> u64 {
        self.meta["revision"].as_u64().unwrap_or_default()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TextRequest {
    pub element_id: String,
    #[serde(default)]
    pub offset: usize,
    pub length: Option<usize>,
}

fn wire_row(row: &Value) -> Value {
    let mut result = row.clone();
    if row["role"] != "document" && row.get("depth").is_none() {
        return result;
    }
    let Some(obj) = result.as_object_mut() else {
        return result;
    };
    obj.remove("depth");
    for (field, bound, marker) in [
        ("name", 160, "name_truncated"),
        ("value", 256, "value_truncated"),
    ] {
        if let Some(text) = row[field].as_str()
            && text.len() > bound
        {
            obj.insert(field.into(), json!(crate::privacy::clip(text, bound)));
            obj.insert(marker.into(), json!(true));
            // The length of the whole text in UTF-16 units, the unit `text:{offset,length}` reads in.
            obj.entry("text_length")
                .or_insert_with(|| json!(text.encode_utf16().count()));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::observation_output::Format;
    use super::*;

    #[test]
    fn automatic_line_delta_compares_unprojected_values_and_publishes_identity() {
        let snapshot = |revision, changed| Observation {
            view: View::Semantic,
            document: Some([1; 32]),
            meta: Map::from_iter([("revision".to_owned(), json!(revision))]),
            rows: vec![
                json!({"id":"e1", "role":"button", "name":"Before"}),
                json!({"id":"e2", "role":"button", "name":changed}),
                json!({"id":"e3", "role":"link", "name":"After"}),
            ],
        };
        let mut history = History::default();
        history.remember(snapshot(1, "Old"));
        history.record_published(View::Semantic, 1, &["e1".into(), "e2".into()]);
        let current = snapshot(2, "New");
        let query = Query {
            since: Some(1),
            representation: Some(Representation::Auto),
            ..Query::default()
        };
        let output = Output {
            include: Some(serde_json::from_value(json!(["role"])).unwrap()),
            format: Some(Format::Lines),
        };
        let result = history
            .project(&current, 2, &query.parse().unwrap(), &query, &output)
            .unwrap();
        assert!(result.changes);
        assert_eq!(result.unchanged, ["e1"]);
        let rows = output.render_rows(&result.rows, true);
        assert_eq!(rows.values, [json!("~ e2 button \"\"")]);
        assert_eq!(rows.ids, [Some("e2".into())]);
    }

    #[test]
    fn a_dropped_title_does_not_mark_complete_body_text_as_truncated() {
        let snapshot = adl_chromium_driver::Snapshot {
            url: "https://example.test/".into(),
            document_id: "loader".into(),
            title: String::new(),
            title_truncated: true,
            text: "complete public text".into(),
            text_truncated: false,
            status: 200,
        };
        let response = super::super::observation(snapshot, "s_fixture", 1, 1024, true, false);
        assert_eq!(response["elements"][0]["name_truncated"], true);
        assert_eq!(response["elements"][0]["value"], "complete public text");
        assert_eq!(response["truncated"], false);
    }

    #[test]
    fn delta_carries_only_previously_delivered_unchanged_handles() {
        let snapshot = |revision, rows| Observation {
            view: View::Semantic,
            document: Some([1; 32]),
            meta: Map::from_iter([("revision".to_owned(), json!(revision))]),
            rows,
        };
        let known = json!({"id":"known","name":"Public"});
        let unseen = json!({"id":"unseen","name":"Later page"});
        let mut history = History::default();
        history.remember(snapshot(
            1,
            vec![
                known.clone(),
                unseen.clone(),
                json!({"id":"changed","name":"Before"}),
                json!({"id":"removed","name":"Removed"}),
            ],
        ));
        history.record_published(
            View::Semantic,
            1,
            &["known".into(), "changed".into(), "removed".into()],
        );
        let current = snapshot(
            2,
            vec![known, unseen, json!({"id":"changed","name":"After"})],
        );
        let query = Query {
            since: Some(1),
            ..Query::default()
        };
        let result = history
            .project(
                &current,
                2,
                &query.parse().unwrap(),
                &query,
                &Output::default(),
            )
            .unwrap();
        assert!(result.changes);
        assert_eq!(result.unchanged, ["known"]);
        assert_eq!(
            result
                .rows
                .iter()
                .map(|row| row["op"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["changed", "removed"]
        );
    }

    #[test]
    fn repeated_locator_reads_keep_a_bounded_text_history() {
        let mut history = History::default();
        history.remember(Observation {
            view: View::Semantic,
            document: Some([1; 32]),
            meta: Map::from_iter([("revision".to_owned(), json!(1))]),
            rows: vec![json!({"id":"stable","name":"Stable"})],
        });
        history.record_published(View::Semantic, 1, &["stable".into()]);
        for index in 0..300 {
            let id = format!("locator-{index}");
            history.remember_locator(Observation {
                view: View::Semantic,
                document: Some([1; 32]),
                meta: Map::from_iter([("revision".to_owned(), json!(1))]),
                rows: vec![json!({"id":id,"name":"Public"})],
            });
            history.record_published(View::Semantic, 1, &[id]);
        }
        assert_eq!(history.locators.len(), MAX_LOCATOR_HISTORY);
        assert_eq!(history.published[&(1, View::Semantic)].len(), 1);
        assert!(history.text_view("locator-0", 1).is_err());
        assert_eq!(history.text_view("locator-299", 1).unwrap(), View::Semantic);
        assert!(history.text_view("locator-299", 2).is_err());
        assert_eq!(history.text_view("stable", 1).unwrap(), View::Semantic);
    }
}
