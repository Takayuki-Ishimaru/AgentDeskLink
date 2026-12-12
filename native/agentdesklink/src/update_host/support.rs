//! Shared fixtures of the update host tests and the `updates` module tests:
//! a valid native VSIX, release metadata and a scripted transport.

use super::*;
use std::{
    sync::{Mutex, atomic::AtomicUsize},
    thread,
};
use zip::{CompressionMethod, ZipWriter, write::FileOptions};

pub(crate) const ENGINE: &[u8] = b"native-engine-bytes";
pub(crate) const VERSION: &str = "9.9.9";

pub(crate) fn executable() -> String {
    if cfg!(windows) {
        "agentdesklink.exe".to_owned()
    } else {
        "agentdesklink".to_owned()
    }
}

pub(crate) fn asset_url(version: &str, platform: &str, arch: &str, tag: &str) -> String {
    format!(
        "https://github.com/{REPOSITORY}/releases/download/{tag}/agentdesklink-{platform}-{arch}-{version}-native.vsix"
    )
}

pub(crate) fn vsix(version: &str, platform: &str, arch: &str) -> Vec<u8> {
    let executable = executable();
    let product = json!({
        "name": "agentdesklink",
        "publisher": "agentdesklink",
        "version": version,
        "agentdesklinkProfile": "native",
    });
    let manifest = json!({
        "schemaVersion": 4,
        "target": format!("{platform}-{arch}"),
        "executable": executable,
        "sha256": format!("{:x}", Sha256::digest(ENGINE)),
        "helper": null,
    });
    let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
    let options = FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o600);
    for (name, data) in [
        ("extension/package.json".to_owned(), product.to_string().into_bytes()),
        ("extension/runtime/manifest.json".to_owned(), manifest.to_string().into_bytes()),
        ("extension/runtime/".to_owned() + &executable, ENGINE.to_vec()),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(&data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

pub(crate) fn candidate(url: &str, sha256: &str) -> Candidate {
    Candidate {
        version: VERSION.to_owned(),
        url: url.to_owned(),
        sha256: sha256.to_owned(),
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Release metadata for `version` as the Releases API returns it: one
/// prerelease with the native asset of this OS and CPU.
pub(crate) fn releases(version: &str, sha256: &str, body: Option<&str>) -> Vec<u8> {
    let (platform, arch) = host();
    let name = format!("agentdesklink-{platform}-{arch}-{version}-native.vsix");
    json!([{
        "tag_name": format!("v{version}"),
        "draft": false,
        "prerelease": true,
        "body": body,
        "assets": [{
            "name": name,
            "state": "uploaded",
            "digest": format!("sha256:{sha256}"),
            "browser_download_url": asset_url(version, platform, arch, &format!("v{version}")),
        }],
    }])
    .to_string()
    .into_bytes()
}

type Hook = Box<dyn FnMut(&str) + Send>;

/// A transport that serves release metadata and one asset from memory,
/// records every request and can stop at either stage until cancelled.
#[derive(Default)]
pub(crate) struct Script {
    pub releases: Mutex<Vec<u8>>,
    pub asset: Mutex<Vec<u8>>,
    requests: Mutex<Vec<String>>,
    hang: Mutex<Vec<&'static str>>,
    fail: Mutex<Vec<&'static str>>,
    hook: Mutex<Option<Hook>>,
    running: AtomicUsize,
    peak: AtomicUsize,
}

impl Script {
    pub(crate) fn serving(releases: Vec<u8>, asset: Vec<u8>) -> Arc<Self> {
        let script = Self::default();
        *script.releases.lock().unwrap() = releases;
        *script.asset.lock().unwrap() = asset;
        Arc::new(script)
    }

    /// Requests of `"releases"` or `"asset"` wait until cancelled.
    pub(crate) fn hang(&self, kind: &'static str) {
        self.hang.lock().unwrap().push(kind);
    }

    /// Ends [`Self::hang`] for `kind`.
    pub(crate) fn unhang(&self, kind: &'static str) {
        self.hang.lock().unwrap().retain(|other| *other != kind);
    }

    /// The most requests that were ever in flight at the same time.
    pub(crate) fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Requests of `kind` fail as a network error.
    pub(crate) fn fail(&self, kind: &'static str) {
        self.fail.lock().unwrap().push(kind);
    }

    /// Runs after each request has been served (or has been cancelled).
    pub(crate) fn after(&self, hook: impl FnMut(&str) + Send + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(hook));
    }

    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    pub(crate) fn count(&self, kind: &str) -> usize {
        self.requests()
            .iter()
            .filter(|url| (url.as_str() == RELEASES_URL) == (kind == "releases"))
            .count()
    }
}

impl Transport for Script {
    fn get(
        &self,
        url: &Url,
        output: &mut dyn Write,
        _limit: usize,
        _deadline: Instant,
        cancelled: &AtomicBool,
    ) -> std::result::Result<StreamedResponse, DriverError> {
        let kind = if url.as_str() == RELEASES_URL {
            "releases"
        } else {
            "asset"
        };
        self.requests.lock().unwrap().push(url.to_string());
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(running, Ordering::SeqCst);
        let outcome = (|| {
            if self.fail.lock().unwrap().contains(&kind) {
                return Err(DriverError::Transport);
            }
            while self.hang.lock().unwrap().contains(&kind) {
                if cancelled.load(Ordering::Acquire) {
                    return Err(DriverError::Cancelled);
                }
                thread::sleep(Duration::from_millis(5));
            }
            let bytes = if kind == "releases" {
                self.releases.lock().unwrap().clone()
            } else {
                self.asset.lock().unwrap().clone()
            };
            output
                .write_all(&bytes)
                .map_err(|_| DriverError::Transport)?;
            Ok(StreamedResponse {
                status: 200,
                location: None,
            })
        })();
        if let Some(hook) = self.hook.lock().unwrap().as_mut() {
            hook(kind);
        }
        self.running.fetch_sub(1, Ordering::SeqCst);
        outcome
    }
}

