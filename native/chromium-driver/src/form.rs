use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::network::{self, Method};
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

#[path = "form_cookie_update.rs"]
pub(crate) mod cookie_update;

const MAX_FIELDS: usize = 64;
const MAX_VALUE: usize = 4096;
const MAX_BODY: usize = 16 * 1024;
const LIFETIME: Duration = Duration::from_secs(60);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct FormField {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct FormDescriptor {
    pub selector: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FormPreview {
    pub token: u64,
    pub document_url: String,
    pub url: String,
    pub method: String,
    pub fields: Vec<FormField>,
    pub body_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SubmitResult {
    pub status: u16,
    pub url: String,
}

pub(crate) struct Prepared {
    token: u64,
    expires: Instant,
    selector: String,
    proof: Proof,
    url: Url,
    body: Vec<u8>,
}

#[derive(Deserialize, Eq, PartialEq)]
struct Proof {
    #[serde(skip)]
    loader: String,
    document: String,
    action: String,
    fields: Vec<Control>,
}

#[derive(Deserialize, Eq, PartialEq)]
struct Control {
    name: String,
    value: String,
    editable: bool,
    hidden: bool,
}

#[derive(Deserialize)]
struct Discovered {
    #[serde(flatten)]
    descriptor: FormDescriptor,
    action: String,
}

impl Chromium {
    pub fn list_forms_with_cancel(&mut self, cancel: &AtomicBool) -> Result<Vec<FormDescriptor>> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        self.active.as_ref().ok_or(Error::Unsupported)?;
        let (document, _, context_id) = self.form_context(until, cancel)?;
        let expression = format!("({LIST})({PROBE})");
        let value = self.evaluate_form(expression, context_id, until, cancel)?;
        let discovered: Vec<Discovered> =
            serde_json::from_value(value).map_err(|_| Error::Unsupported)?;
        let scope = &self.active.as_ref().ok_or(Error::Unsupported)?.scope;
        let document = scope.route(&document, true)?;
        check(until, cancel)?;
        Ok(discovered
            .into_iter()
            .filter(|entry| {
                scope
                    .route(&entry.action, true)
                    .is_ok_and(|url| url.origin() == document.origin())
            })
            .map(|entry| entry.descriptor)
            .collect())
    }

    pub fn prepare_form_with_cancel(
        &mut self,
        selector: &str,
        overrides: &[FormField],
        cancel: &AtomicBool,
    ) -> Result<FormPreview> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if selector.is_empty()
            || selector.len() > 512
            || selector.chars().any(char::is_control)
            || overrides.len() > MAX_FIELDS
        {
            return Err(Error::InvalidInput);
        }
        self.active.as_ref().ok_or(Error::Unsupported)?;
        self.pending_form = None;
        let proof = self.form_proof(selector, until, cancel)?;
        let scope = &self.active.as_ref().ok_or(Error::Unsupported)?.scope;
        let url = scope.route(&proof.action, true)?;
        let document = scope.route(&proof.document, true)?;
        if document.origin() != url.origin() {
            return Err(Error::Denied);
        }
        let (body, fields) = encode(&proof.fields, overrides)?;
        check(until, cancel)?;
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if token == 0 {
            return Err(Error::Limit);
        }
        let preview = FormPreview {
            token,
            document_url: proof.document.clone(),
            url: url.to_string(),
            method: "POST".to_owned(),
            fields,
            body_sha256: format!("{:x}", Sha256::digest(&body)),
        };
        self.pending_form = Some(Prepared {
            token,
            expires: Instant::now() + LIFETIME,
            selector: selector.to_owned(),
            proof,
            url,
            body,
        });
        Ok(preview)
    }

    pub fn submit_form_with_cancel(
        &mut self,
        token: u64,
        cancel: &AtomicBool,
    ) -> Result<SubmitResult> {
        self.submit_form_with_deadline(token, cancel, Instant::now() + OPERATION)
    }

    pub fn submit_form_with_deadline(
        &mut self,
        token: u64,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<SubmitResult> {
        self.submit_form_with_guard(token, cancel, deadline, &|| true)
    }

    pub fn submit_form_with_guard(
        &mut self,
        token: u64,
        cancel: &AtomicBool,
        deadline: Instant,
        authorize: &dyn Fn() -> bool,
    ) -> Result<SubmitResult> {
        let prepared = self.pending_form.take().ok_or(Error::Stale)?;
        let now = Instant::now();
        let expiry = prepared.expires.min(deadline);
        if prepared.token != token || expiry <= now {
            return Err(Error::Stale);
        }
        let until = expiry.min(now + OPERATION);
        check(until, cancel)?;
        let proof =
            self.form_proof(&prepared.selector, until, cancel)
                .map_err(|error| match error {
                    Error::Unsupported | Error::Denied => Error::Stale,
                    other => other,
                })?;
        if prepared.proof != proof || expiry <= Instant::now() {
            return Err(Error::Stale);
        }
        let active = self.active.as_ref().ok_or(Error::Unsupported)?;
        let scope = active.scope.clone();
        let authenticated = active.handoff_origin.clone().filter(|origin| {
            active.handoff_authenticated && *origin == prepared.url.origin()
        });
        let method = Method::Write {
            verb: "POST",
            body: &prepared.body,
            content_type: Some(network::FORM_CONTENT_TYPE),
        };
        let response = if let Some(ref origin) = authenticated {
            let cookies = self.command(
                "Network.getCookies",
                json!({"urls":[prepared.url.as_str()]}),
                until,
                cancel,
            )?;
            let headers = form_cookie_headers(&cookies["cookies"])?;
            network::fetch_in_browser_session(
                &scope, &prepared.url, method, Some(&headers), origin, None, until, cancel,
                || {
                    if !authorize() || self.form_proof(&prepared.selector, until, cancel)? != prepared.proof {
                        return Err(Error::Denied);
                    }
                    let fresh = self.command(
                        "Network.getCookies",
                        json!({"urls":[prepared.url.as_str()]}),
                        until,
                        cancel,
                    )?;
                    if form_cookie_headers(&fresh["cookies"])? != headers {
                        return Err(Error::Stale);
                    }
                    check(until, cancel)?;
                    if !authorize() {
                        return Err(Error::Denied);
                    }
                    Ok(())
                },
            )
        } else {
            network::fetch_with_guard(&scope, &prepared.url, method, None, until, cancel,
                || if authorize() { Ok(()) } else { Err(Error::Denied) })
        }?;
        if authenticated.is_some() {
            let headers: Vec<_> = response
                .headers
                .iter()
                .filter(|(name, _)| name == "set-cookie")
                .map(|(name, value)| json!({"name":name, "value":value}))
                .collect();
            if !headers.is_empty() {
                self.apply_form_cookies(&prepared, headers, until, cancel, authorize)
                    .map_err(|_| Error::WriteUncertain)?;
            }
        }
        Ok(SubmitResult {
            status: response.status,
            url: prepared.url.to_string(),
        })
    }

    fn form_proof(&mut self, selector: &str, until: Instant, cancel: &AtomicBool) -> Result<Proof> {
        let (document, loader, context_id) = self.form_context(until, cancel)?;
        let selector = serde_json::to_string(selector).map_err(|_| Error::InvalidInput)?;
        let expression = format!("({PROBE})({selector})");
        let value = self.evaluate_form(expression, context_id, until, cancel)?;
        let mut proof: Proof = serde_json::from_value(value).map_err(|_| Error::Unsupported)?;
        if proof.document != document || proof.fields.len() > MAX_FIELDS {
            return Err(Error::Stale);
        }
        proof.loader = loader;
        Ok(proof)
    }

    fn form_context(
        &mut self,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<(String, String, i64)> {
        let document = self.current.as_ref().ok_or(Error::Stale)?.0.clone();
        let tree = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        let frame = &tree["frameTree"]["frame"];
        let loader = frame["loaderId"].as_str().ok_or(Error::Stale)?;
        if frame["id"] != self.frame || frame["url"] != document {
            return Err(Error::Stale);
        }
        let context = self.command(
            "Page.createIsolatedWorld",
            json!({"frameId":self.frame, "worldName":"adl-form-proof"}),
            until,
            cancel,
        )?;
        let context_id = context["executionContextId"].as_i64().ok_or(Error::Stale)?;
        Ok((document, loader.to_owned(), context_id))
    }

    fn evaluate_form(
        &mut self,
        expression: String,
        context_id: i64,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<serde_json::Value> {
        let mut value = self.command(
            "Runtime.evaluate",
            json!({"contextId":context_id, "expression":expression, "returnByValue":true, "silent":true}),
            until,
            cancel,
        )?;
        if value.get("exceptionDetails").is_some() {
            return Err(Error::InvalidInput);
        }
        Ok(value["result"]["value"].take())
    }
}

fn form_cookie_headers(cookies: &Value) -> Result<Value> {
    let rows = cookies.as_array().ok_or(Error::Browser)?;
    if rows.len() > 128 {
        return Err(Error::Limit);
    }
    let mut pairs = BTreeMap::new();
    let mut length = 0;
    for cookie in rows {
        // A partitioned cookie needs an exact top-level partition proof, and
        // duplicate names require Chromium's original request ordering.
        if cookie.get("partitionKey").is_some() || cookie["partitionKeyOpaque"] == true {
            return Err(Error::Unsupported);
        }
        let name = cookie["name"].as_str().ok_or(Error::Browser)?;
        let value = cookie["value"].as_str().ok_or(Error::Browser)?;
        if name.is_empty()
            || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^`|~_".contains(&byte))
            || !value.bytes().all(|byte| matches!(byte, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e))
            || pairs.contains_key(name)
        {
            return Err(Error::Unsupported);
        }
        length += usize::from(!pairs.is_empty()) * 2 + name.len() + value.len() + 1;
        if length > 8192 {
            return Err(Error::Limit);
        }
        pairs.insert(name, value);
    }
    if pairs.is_empty() {
        return Ok(json!({}));
    }
    // CDP can enumerate distinct names in a different order on the next read.
    let header = pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(json!({"Cookie":header}))
}

#[cfg(test)]
mod cookie_tests {
    use super::*;

    #[test]
    fn form_cookie_headers_refuse_ambiguity_and_invalid_cookie_bytes() {
        assert_eq!(
            form_cookie_headers(&json!([{"name":"session","value":"test%20value"},{"name":"theme","value":"dark"}]))
                .unwrap(),
            json!({"Cookie":"session=test%20value; theme=dark"})
        );
        assert_eq!(
            form_cookie_headers(&json!([{"name":"theme","value":"dark"},{"name":"session","value":"test%20value"}]))
                .unwrap(),
            json!({"Cookie":"session=test%20value; theme=dark"})
        );
        for cookies in [
            json!([{"name":"session","value":"first"},{"name":"session","value":"second"}]),
            json!([{"name":"session","value":"test; added=bad"}]),
            json!([{"name":"session\r\nheader","value":"test"}]),
            json!([{"name":"session","value":"test","partitionKey":{"topLevelSite":"https://example.test"}}]),
        ] {
            assert!(matches!(form_cookie_headers(&cookies), Err(Error::Unsupported)));
        }
        assert!(matches!(
            form_cookie_headers(&json!([{"name":"session","value":"x".repeat(8192)}])),
            Err(Error::Limit)
        ));
    }
}

const LIST: &str = r#"probe => {
    const entries = [];
    const forms = Reflect.get(Document.prototype, 'forms', document);
    const length = Reflect.get(HTMLCollection.prototype, 'length', forms);
    const root = Reflect.get(Document.prototype, 'documentElement', document);
    for (let i = 0; i < Math.min(length, 64) && entries.length < 16; i++) {
        const path = [];
        let node = HTMLCollection.prototype.item.call(forms, i);
        for (; node && node !== root && path.length < 24; node = Reflect.get(Node.prototype, 'parentElement', node)) {
            let count = 1;
            const previous = item => Reflect.get(Element.prototype, 'previousElementSibling', item);
            for (let prev = previous(node); prev && count <= 4096; prev = previous(prev)) count++;
            if (count > 4096) break;
            path.unshift(`:nth-child(${count})`);
        }
        if (node !== root || path.length === 0) continue;
        const selector = ['html', ...path].join(' > ');
        if (selector.length > 512) continue;
        const form = probe(selector);
        if (!form) continue;
        const counts = new Map();
        for (const field of form.fields) counts.set(field.name, (counts.get(field.name) ?? 0) + 1);
        const fields = form.fields.filter(field => field.editable && counts.get(field.name) === 1).map(field => field.name);
        entries.push({selector, fields, action:form.action});
    }
    return entries;
}"#;

fn encode(controls: &[Control], overrides: &[FormField]) -> Result<(Vec<u8>, Vec<FormField>)> {
    let mut names = BTreeSet::new();
    for field in overrides {
        if !names.insert(&field.name) || field.value.len() > MAX_VALUE || field.value.contains('\0')
        {
            return Err(Error::InvalidInput);
        }
        let mut matches = controls.iter().filter(|control| control.name == field.name);
        if !matches
            .next()
            .is_some_and(|control| control.editable && !control.hidden)
            || matches.next().is_some()
        {
            return Err(Error::InvalidInput);
        }
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    let mut fields = Vec::with_capacity(controls.len());
    for control in controls {
        if control.name.is_empty()
            || control.name.len() > 256
            || control.name.chars().any(char::is_control)
            || control.value.len() > MAX_VALUE
            || control.value.contains('\0')
        {
            return Err(Error::Limit);
        }
        let value = overrides
            .iter()
            .find(|field| field.name == control.name)
            .map_or(control.value.as_str(), |field| field.value.as_str());
        let value = value
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', "\r\n");
        serializer.append_pair(&control.name, &value);
        fields.push(FormField {
            name: control.name.clone(),
            value: if control.hidden {
                "[hidden]".to_owned()
            } else {
                value
            },
        });
    }
    let body = serializer.finish().into_bytes();
    if body.len() > MAX_BODY {
        return Err(Error::Limit);
    }
    Ok((body, fields))
}

// This fixed probe runs in a Chromium isolated world. It only reads native DOM properties
// and avoids formdata, submit and other events that can invoke website handlers.
const PROBE: &str = r#"selector => {
    const matches = Document.prototype.querySelectorAll.call(document, selector);
    if (matches.length !== 1) return null;
    const form = matches[0];
    const formGet = key => Reflect.get(HTMLFormElement.prototype, key, form);
    const protectedNode = node => Element.prototype.closest.call(node, "[data-adl-sensitive], [data-adl-classification='SECRET' i], [data-adl-classification='UNKNOWN' i], [hidden], [inert], [aria-hidden='true' i]");
    const visibility = {checkOpacity: true, checkVisibilityCSS: true, contentVisibilityAuto: true};
    const connected = node => Reflect.get(Node.prototype, 'isConnected', node);
    if (!(form instanceof HTMLFormElement) || !connected(form) || protectedNode(form)
        || formGet('method') !== 'post' || formGet('enctype') !== 'application/x-www-form-urlencoded'
        || !['', '_self'].includes(formGet('target')) || !formGet('elements')
        || !['', 'utf-8'].includes(formGet('acceptCharset').trim().toLowerCase())
        || Element.prototype.getAttribute.call(form, 'rel')
        || Document.prototype.querySelector.call(document, 'base[target]')) return null;
    const rect = Element.prototype.getBoundingClientRect.call(form);
    if (rect.width <= 0 || rect.height <= 0 || !Element.prototype.checkVisibility.call(form, visibility)) return null;
    const controls = formGet('elements');
    const length = Reflect.get(HTMLCollection.prototype, 'length', controls);
    const fields = [];
    const append = (name, value, editable, hidden) => {
        if (fields.length >= 64 || name.length > 256 || value.length > 4096) return false;
        fields.push({name, value, editable, hidden});
        return true;
    };
    if (length > 64) return null;
    for (let index = 0; index < length; index++) {
        const item = HTMLCollection.prototype.item.call(controls, index);
        if (!connected(item) || item.matches(':disabled')) continue;
        if (item instanceof HTMLButtonElement || item instanceof HTMLOutputElement
            || item instanceof HTMLFieldSetElement) continue;
        const name = item.getAttribute('name');
        if (!name) continue;
        if (protectedNode(item) || item.hasAttribute('dirname') || name === '_charset_' ||
            /(?:password|one-time-code|cc-)/i.test(item.getAttribute('autocomplete') ?? '')) return null;
        const hidden = item instanceof HTMLInputElement && item.type === 'hidden';
        if (!hidden && !item.checkVisibility(visibility)) return null;
        if (item instanceof HTMLInputElement) {
            const type = item.type;
            if (['submit', 'reset', 'button'].includes(type)) continue;
            if (['checkbox', 'radio'].includes(type)) {
                if (item.checked && !append(name, item.value, false, false)) return null;
            } else if (hidden) {
                if (!append(name, item.value, false, true)) return null;
            } else if (['text', 'search', 'email', 'tel', 'url', 'number'].includes(type)) {
                if (!append(name, item.value, !item.readOnly, false)) return null;
            } else return null;
        } else if (item instanceof HTMLTextAreaElement) {
            if (!append(name, item.value, !item.readOnly, false)) return null;
        } else if (item instanceof HTMLSelectElement) {
            for (const option of item.selectedOptions) {
                if (!option.matches(':disabled') && !append(name, option.value, false, false)) return null;
            }
        } else return null;
    }
    return {document: Reflect.get(Document.prototype, 'URL', document), action: formGet('action'), fields};
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn control(name: &str, value: &str, hidden: bool) -> Control {
        Control {
            name: name.to_owned(),
            value: value.to_owned(),
            editable: !hidden,
            hidden,
        }
    }

    #[test]
    fn approved_encoding_withholds_hidden_values_and_normalizes_newlines() {
        let controls = [control("q", "old", false), control("token", "a&b", true)];
        let overrides = [FormField {
            name: "q".to_owned(),
            value: "春 \n+%".to_owned(),
        }];
        let (body, preview) = encode(&controls, &overrides).unwrap();
        assert_eq!(body, b"q=%E6%98%A5+%0D%0A%2B%25&token=a%26b");
        assert_eq!(preview[0].value, "春 \r\n+%");
        assert_eq!(preview[1].value, "[hidden]");
    }

    #[test]
    fn overrides_cannot_target_hidden_or_ambiguous_controls() {
        let controls = [
            control("q", "a", false),
            control("q", "b", false),
            control("token", "hidden", true),
        ];
        for name in ["q", "token", "absent"] {
            let overrides = [FormField {
                name: name.to_owned(),
                value: "replacement".to_owned(),
            }];
            assert_eq!(encode(&controls, &overrides), Err(Error::InvalidInput));
        }
    }
}
