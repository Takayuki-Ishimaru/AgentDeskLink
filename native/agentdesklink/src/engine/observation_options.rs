//! Candidate search and paging for one select (`adl_observe options`).
//!
//! The legacy contract: `options:{element_id, query?, offset?, limit?}` lists a select's choices with
//! `selected` and `disabled`, searched over the masked labels and values only, so a secret cannot be
//! probed by query. The default page is 50, the largest 100.

use adl_chromium_driver::{ListedOption, OptionList};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Failure, INVALID, LIMIT, Reply};
use crate::privacy::{clip, contains_private_text_with};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 100;
const MAX_QUERY_UNITS: usize = 512;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const REDACTED: &str = "[redacted]";
const MAX_TEXT: usize = 512;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OptionsRequest {
    pub element_id: String,
    #[serde(default, deserialize_with = "super::non_null_optional")]
    pub query: Option<String>,
    #[serde(default, deserialize_with = "super::non_null_optional")]
    pub offset: Option<u64>,
    #[serde(default, deserialize_with = "super::non_null_optional")]
    pub limit: Option<u64>,
}

pub(super) struct Page {
    query: String,
    offset: usize,
    limit: usize,
}

impl OptionsRequest {
    pub(super) fn parse(&self) -> Result<Page, Failure> {
        let query = self.query.clone().unwrap_or_default();
        let offset = self.offset.unwrap_or(0);
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT as u64);
        if self.element_id.is_empty()
            || self.element_id.len() > 256
            || query.encode_utf16().count() > MAX_QUERY_UNITS
            || offset > MAX_SAFE_INTEGER
            || !(1..=MAX_LIMIT as u64).contains(&limit)
        {
            return Err(INVALID);
        }
        Ok(Page {
            query: query.to_lowercase(),
            offset: usize::try_from(offset).map_err(|_| INVALID)?,
            limit: limit as usize,
        })
    }
}

fn mask(text: &str, hidden: bool, allow_personal: bool) -> String {
    if hidden || contains_private_text_with(text, allow_personal) {
        REDACTED.to_owned()
    } else {
        clip(text, MAX_TEXT).to_owned()
    }
}

struct Matched {
    items: Vec<Value>,
    matched: usize,
}

/// Mask first, then search and page: a query only ever sees what the caller may read.
fn select(list: &OptionList, page: &Page, allow_personal: bool) -> Matched {
    // A select whose own label names a secret lists only redacted choices.
    let hidden = contains_private_text_with(&list.label, allow_personal)
        || (!allow_personal && crate::privacy::is_personal_field_label(&list.label))
        || adl_engine_core::privacy::is_sensitive_label([list.label.as_str()]);
    let mut items = Vec::new();
    let mut matched = 0;
    for option in list.items.iter() {
        let option = masked(option, hidden, allow_personal);
        if !page.query.is_empty()
            && !option["label"].as_str().is_some_and(|text| text.to_lowercase().contains(&page.query))
            && !option["value"].as_str().is_some_and(|text| text.to_lowercase().contains(&page.query))
        {
            continue;
        }
        if matched >= page.offset && items.len() < page.limit {
            items.push(option);
        }
        matched += 1;
    }
    Matched { items, matched }
}

fn masked(option: &ListedOption, hidden: bool, allow_personal: bool) -> Value {
    json!({"label":mask(&option.label, hidden, allow_personal),"value":mask(&option.value, hidden, allow_personal),
        "disabled":option.disabled,"selected":option.selected})
}

/// Build the reply, dropping trailing items until it fits the byte budget (E_RESOURCE_LIMIT when
/// even the first item cannot).
pub(super) fn reply(
    request: &OptionsRequest,
    page: &Page,
    list: &OptionList,
    revision: u64,
    read_only: bool,
    budget: usize,
    allow_personal: bool,
) -> Reply {
    let read = select(list, page, allow_personal);
    let make = |count: usize| {
        let next = (page.offset + count < read.matched).then_some(page.offset + count);
        let mut result = json!({"ok":true,"revision":revision,
            "truncated":list.source_limited || next.is_some(),
            "options":{"element_id":request.element_id,"offset":page.offset,"total":list.total,
                "matched":read.matched,"items":read.items[..count],"next_offset":next}});
        if read_only {
            result["read_only"] = json!(true);
        }
        if list.source_limited {
            result["options"]["source_limited"] = json!(true);
        }
        result
    };
    let size = |count: usize| make(count).to_string().len();
    let (mut low, mut high) = (0, read.items.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        if size(middle) <= budget {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if (low == 0 && !read.items.is_empty()) || size(low) > budget {
        return Err(LIMIT);
    }
    Ok(make(low))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn list(count: usize) -> OptionList {
        let items = (0..count)
            .map(|index| ListedOption {
                label: format!("候補{index}"),
                value: format!("v{index}"),
                disabled: index == 0,
                selected: index + 1 == count,
            })
            .collect();
        OptionList { label: "項目".into(), total: count, source_limited: false, items: Arc::new(items) }
    }

    fn request(query: Option<&str>, offset: Option<u64>, limit: Option<u64>) -> OptionsRequest {
        OptionsRequest { element_id: "sem-1".into(), query: query.map(str::to_owned), offset, limit }
    }

    fn run(request: &OptionsRequest, list: &OptionList, budget: usize) -> Reply {
        reply(request, &request.parse()?, list, 3, false, budget, false)
    }

    #[test]
    fn pages_150_options_fifty_at_a_time_by_default_and_one_hundred_at_most() {
        let all = list(150);
        let first = run(&request(None, None, None), &all, 32000).unwrap();
        assert_eq!(first["options"]["items"].as_array().unwrap().len(), 50);
        assert_eq!(first["options"]["next_offset"], 50);
        assert_eq!(first["options"]["total"], 150);
        assert_eq!(first["options"]["items"][0]["disabled"], true);
        assert_eq!(first["truncated"], true);
        let hundred = run(&request(None, None, Some(100)), &all, 32000).unwrap();
        assert_eq!(hundred["options"]["items"].as_array().unwrap().len(), 100);
        assert_eq!(hundred["options"]["next_offset"], 100);
        let last = run(&request(None, Some(100), Some(100)), &all, 32000).unwrap();
        assert_eq!(last["options"]["items"].as_array().unwrap().len(), 50);
        assert!(last["options"]["next_offset"].is_null());
        assert_eq!(last["truncated"], false);
        assert_eq!(last["options"]["items"][49]["selected"], true);
        assert_eq!(last["revision"], 3);
    }

    #[test]
    fn offset_beyond_the_matches_is_an_empty_final_page() {
        let all = list(150);
        let page = run(&request(None, Some(150), None), &all, 32000).unwrap();
        assert!(page["options"]["items"].as_array().unwrap().is_empty());
        assert!(page["options"]["next_offset"].is_null());
        assert_eq!(page["options"]["matched"], 150);
        assert_eq!(page["options"]["offset"], 150);
        let far = run(&request(None, Some(9_007_199_254_740_991), None), &all, 32000).unwrap();
        assert!(far["options"]["items"].as_array().unwrap().is_empty());
    }

    #[test]
    fn search_is_a_case_insensitive_substring_over_label_and_value() {
        let all = list(150);
        let one = run(&request(Some("候補149"), None, None), &all, 1024).unwrap();
        assert_eq!(one["options"]["matched"], 1);
        assert_eq!(one["options"]["items"][0]["value"], "v149");
        assert_eq!(one["options"]["items"][0]["selected"], true);
        assert!(one.to_string().len() <= 1024);
        let by_value = run(&request(Some("V14"), None, Some(100)), &all, 32000).unwrap();
        assert_eq!(by_value["options"]["matched"], 11);
        assert_eq!(by_value["options"]["items"].as_array().unwrap().len(), 11);
        let none = run(&request(Some("zzz"), None, None), &all, 32000).unwrap();
        assert_eq!(none["options"]["matched"], 0);
        assert_eq!(none["truncated"], false);
    }

    #[test]
    fn invalid_arguments_use_the_legacy_ranges() {
        let all = list(3);
        for bad in [
            request(None, None, Some(0)),
            request(None, None, Some(101)),
            request(None, Some(9_007_199_254_740_992), None),
            request(Some(&"あ".repeat(513)), None, None),
            OptionsRequest { element_id: String::new(), query: None, offset: None, limit: None },
        ] {
            assert_eq!(run(&bad, &all, 32000).unwrap_err().0, INVALID.0);
        }
        assert!(run(&request(Some(&"あ".repeat(512)), None, Some(100)), &all, 32000).is_ok());
        let parsed: Result<OptionsRequest, _> =
            serde_json::from_value(json!({"element_id":"a","extra":1}));
        assert!(parsed.is_err());
        let parsed: Result<OptionsRequest, _> =
            serde_json::from_value(json!({"element_id":"a","limit":1.5}));
        assert!(parsed.is_err());
        let parsed: Result<OptionsRequest, _> =
            serde_json::from_value(json!({"element_id":"a","offset":-1}));
        assert!(parsed.is_err());
    }

    #[test]
    fn the_page_shrinks_to_the_budget_and_fails_when_one_item_cannot_fit() {
        let all = list(150);
        let tiny = run(&request(None, None, Some(100)), &all, 1024).unwrap();
        let shown = tiny["options"]["items"].as_array().unwrap().len();
        assert!((1..100).contains(&shown));
        assert_eq!(tiny["options"]["next_offset"], shown);
        assert!(tiny.to_string().len() <= 1024);
        let mut huge = list(1);
        Arc::get_mut(&mut huge.items).unwrap()[0].label = "あ".repeat(170);
        let request = request(None, None, None);
        assert_eq!(run(&request, &huge, 300).unwrap_err().0, LIMIT.0);
    }

    #[test]
    fn private_options_are_masked_before_the_query_sees_them() {
        let mut all = list(2);
        {
            let items = Arc::get_mut(&mut all.items).unwrap();
            items[0].label = "Password=PRIVATE_CANARY".into();
            items[1].label = "Blue".into();
        }
        let hidden = run(&request(Some("PRIVATE_CANARY"), None, None), &all, 32000).unwrap();
        assert_eq!(hidden["options"]["matched"], 0);
        let page = run(&request(None, None, None), &all, 32000).unwrap();
        assert!(!page.to_string().contains("PRIVATE_CANARY"));
        assert_eq!(page["options"]["items"][0]["label"], REDACTED);
        let mut person = list(1);
        person.label = "メール user@example.com".into();
        let page = run(&request(Some("候補0"), None, None), &person, 32000).unwrap();
        assert_eq!(page["options"]["matched"], 0);
        assert_eq!(page["options"]["total"], 1);
    }

    #[test]
    fn source_limited_lists_are_marked_and_read_only_is_reported() {
        let mut all = list(3);
        all.total = 12_000;
        all.source_limited = true;
        let page = reply(&request(None, None, None), &request(None, None, None).parse().unwrap(), &all, 1, true, 32000, false).unwrap();
        assert_eq!(page["options"]["source_limited"], true);
        assert_eq!(page["truncated"], true);
        assert_eq!(page["read_only"], true);
        assert_eq!(page["options"]["total"], 12_000);
    }

    #[test]
    fn a_secret_labelled_select_lists_only_redacted_choices() {
        let mut all = list(2);
        all.label = "Password".into();
        let page = run(&request(Some("候補"), None, None), &all, 32000).unwrap();
        assert_eq!(page["options"]["matched"], 0);
        assert!(page["options"]["items"].as_array().unwrap().iter().all(|item| item["label"] == REDACTED));
    }
}
