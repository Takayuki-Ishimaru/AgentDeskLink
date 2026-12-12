use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::{Value, json};

use crate::cdp;
use crate::scoped::Target;
use crate::{Chromium, DriverError as Error, Result, check};

use super::Prepared;

const HEADER: &str = "X-Adl-Form-Cookie-Receipt";
const QUERY: &str = "__adl_form_cookie_receipt";

fn markers(request: &Value) -> impl Iterator<Item = &Value> {
    request["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| name.eq_ignore_ascii_case(HEADER))
        .map(|(_, value)| value)
}

pub(crate) fn is_probe(request: &Value) -> bool {
    markers(request).next().is_some()
        || request["url"]
            .as_str()
            .and_then(|url| url.split_once('?'))
            .is_some_and(|(_, query)| {
                query
                    .split('&')
                    .any(|pair| pair.split_once('=').is_some_and(|(name, _)| name == QUERY))
            })
}

fn is_cookie_receipt(event: &Value, target: &Target<'_>, url: &str, nonce: &str) -> bool {
    let params = &event["params"];
    let request = &params["request"];
    let mut headers = markers(request);
    event["sessionId"] == target.session
        && params["frameId"] == target.frame
        && matches!(params["resourceType"].as_str(), Some("Fetch" | "XHR"))
        && request["method"] == "GET"
        && request["url"] == url
        && headers.next().and_then(Value::as_str) == Some(nonce)
        && headers.next().is_none()
}

impl Chromium {
    pub(super) fn apply_form_cookies(
        &mut self,
        prepared: &Prepared,
        headers: Vec<Value>,
        until: Instant,
        cancel: &AtomicBool,
        authorize: &dyn Fn() -> bool,
    ) -> Result<()> {
        if !authorize() {
            return Err(Error::Denied);
        }
        let (document, loader, context_id) = self.form_context(until, cancel)?;
        if document != prepared.proof.document || loader != prepared.proof.loader {
            return Err(Error::Stale);
        }
        let nonce = self.evaluate_form(
            "Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, '0')).join('')".into(),
            context_id,
            until,
            cancel,
        )?;
        let nonce = nonce
            .as_str()
            .filter(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(Error::Browser)?;
        let active = self.active.as_mut().ok_or(Error::Browser)?;
        if self.handoff.is_some()
            || !active.handoff_authenticated
            || active.handoff_origin.as_ref() != Some(&prepared.url.origin())
        {
            return Err(Error::Stale);
        }
        let cdp = self.cdp.as_mut().ok_or(Error::Browser)?;
        let mut url = prepared.url.clone();
        url.set_fragment(None);
        url.query_pairs_mut().append_pair(QUERY, nonce);
        let url = url.as_str();
        // Fulfill this tagged request locally so Chromium applies the original
        // cookie attributes at the actual response URL without network egress.
        let options = json!({
            "method":"GET", "credentials":"same-origin", "cache":"no-store",
            "redirect":"error", "headers":{ HEADER: nonce },
        });
        let url_literal = json!(url);
        let expression = format!("fetch({url_literal},{options}).then(r => r.status === 204)");
        check(until, cancel)?;
        let mut evaluation = Some(cdp.send(
            "Runtime.evaluate",
            json!({"contextId":context_id, "expression":expression, "awaitPromise":true,
                "returnByValue":true, "silent":true}),
            Some(&self.session),
        )?);
        let mut fulfillment = None;
        let mut fulfilled = false;
        while evaluation.is_some() || !fulfilled {
            let event = cdp.receive(until, cancel)?;
            if let Some(id) = event["id"].as_u64() {
                if evaluation == Some(id) {
                    let reply = cdp::result(event)?;
                    if fulfillment.is_none() || reply["result"]["value"] != true {
                        return Err(Error::Browser);
                    }
                    evaluation = None;
                } else if fulfillment == Some(id) {
                    cdp::result(event)?;
                    fulfilled = true;
                }
                continue;
            }
            let target = Target {
                session: &self.session,
                frame: &self.frame,
            };
            if event["method"] == "Fetch.requestPaused" && is_probe(&event["params"]["request"]) {
                if fulfillment.is_some() || !is_cookie_receipt(&event, &target, url, nonce) {
                    cdp.deny(&event)?;
                    continue;
                }
                let request_id = event["params"]["requestId"]
                    .as_str()
                    .ok_or(Error::Browser)?;
                check(until, cancel)?;
                if !authorize() {
                    cdp.deny(&event)?;
                    return Err(Error::Denied);
                }
                fulfillment = Some(cdp.send(
                    "Fetch.fulfillRequest",
                    json!({"requestId":request_id, "responseCode":204, "responseHeaders":headers, "body":""}),
                    Some(target.session),
                )?);
            } else {
                active.serve_background(cdp, target, &event, until, cancel)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_receipt_needs_one_marker_and_the_exact_original_request_scope() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let url = "https://example.test/form?q=1";
        let mut event = json!({"sessionId":"session", "params":{"frameId":"frame",
        "resourceType":"Fetch", "request":{"method":"GET","url":url,"headers":{
            "x-adl-form-cookie-receipt":"proof"
        }}}});
        assert!(is_cookie_receipt(&event, &target, url, "proof"));
        assert!(!is_cookie_receipt(&event, &target, url, "stale"));
        assert!(!is_cookie_receipt(
            &event,
            &target,
            "https://example.test/form",
            "proof"
        ));
        event["params"]["frameId"] = json!("other");
        assert!(!is_cookie_receipt(&event, &target, url, "proof"));
        event["params"]["frameId"] = json!("frame");
        event["params"]["request"]["headers"][HEADER] = Value::Null;
        assert!(is_probe(&event["params"]["request"]));
        assert!(!is_cookie_receipt(&event, &target, url, "proof"));
        event["params"]["request"]["headers"] = json!({});
        event["params"]["request"]["url"] =
            json!("https://example.test/form?q=1&__adl_form_cookie_receipt=proof");
        assert!(is_probe(&event["params"]["request"]));
    }
}
