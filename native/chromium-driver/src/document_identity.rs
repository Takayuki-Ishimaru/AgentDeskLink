//! The identity of the live document, for callers that bind an action to what they observed.

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::json;

use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

impl Chromium {
    /// The address and loader of the live main document. A page that moved on by itself (a reload,
    /// a redirect, a hash or history change) no longer answers to the address this driver last
    /// loaded, which reads as `Stale`.
    pub fn live_document_with_cancel(&mut self, cancel: &AtomicBool) -> Result<(String, String)> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let (url, _) = self.current.clone().ok_or(Error::Browser)?;
        let tree = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        let frame = &tree["frameTree"]["frame"];
        let live = format!(
            "{}{}",
            frame["url"].as_str().ok_or(Error::Browser)?,
            frame["urlFragment"].as_str().unwrap_or_default()
        );
        if frame["id"].as_str() != Some(self.frame.as_str()) || live != url {
            return Err(Error::Stale);
        }
        let loader = frame["loaderId"].as_str().ok_or(Error::Browser)?;
        check(until, cancel)?;
        Ok((url, loader.to_owned()))
    }
}
