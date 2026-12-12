//! A local stand-in for GitHub, for debug builds only (see
//! `update_host::transport`). `ADL_UPDATE_FIXTURE_DIR` names a directory:
//! `releases.json` answers the Releases API request, a file named like the
//! last segment of an asset URL answers that download, and `<name>.hang`
//! makes the request wait until it is cancelled (to test cancellation at a
//! stage). Every requested URL is appended to `requests.log`. Redirects are
//! not modelled here; `update_host::follow` is tested on its own.

use super::{RELEASES_URL, Transport};
use adl_chromium_driver::{DriverError, StreamedResponse};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use url::Url;

pub struct Fixture {
    directory: PathBuf,
}

impl Fixture {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn log(&self, url: &Url) {
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.directory.join("requests.log"))
        {
            let _ = writeln!(file, "{url}");
        }
    }
}

impl Transport for Fixture {
    fn get(
        &self,
        url: &Url,
        output: &mut dyn Write,
        limit: usize,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<StreamedResponse, DriverError> {
        self.log(url);
        let name = if url.as_str() == RELEASES_URL {
            "releases.json".to_owned()
        } else {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .filter(|name| !name.is_empty() && !name.contains(['/', '\\']))
                .ok_or(DriverError::Denied)?
                .to_owned()
        };
        let hang = self.directory.join(format!("{name}.hang"));
        while hang.exists() {
            if cancelled.load(Ordering::Acquire) {
                return Err(DriverError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(DriverError::Timeout);
            }
            thread::sleep(Duration::from_millis(10));
        }
        let Ok(bytes) = fs::read(self.directory.join(&name)) else {
            return Ok(StreamedResponse {
                status: 404,
                location: None,
            });
        };
        if bytes.len() > limit {
            return Err(DriverError::Limit);
        }
        for chunk in bytes.chunks(16 * 1024) {
            if cancelled.load(Ordering::Acquire) {
                return Err(DriverError::Cancelled);
            }
            output
                .write_all(chunk)
                .map_err(|_| DriverError::Transport)?;
        }
        Ok(StreamedResponse {
            status: 200,
            location: None,
        })
    }
}
