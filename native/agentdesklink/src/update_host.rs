use adl_chromium_driver::{DriverError, StreamedResponse, stream_https_get};
use adl_extension_core::{
    allows_github_update_url, find_github_update, verify_native_update_archive,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::{Builder, TempDir};
use url::Url;

#[cfg(debug_assertions)]
mod fixture;
#[cfg(test)]
pub(crate) mod support;
#[cfg(test)]
mod tests;

const REPOSITORY: &str = "Takayuki-Ishimaru/AgentDeskLink";
pub(crate) const RELEASES_URL: &str =
    "https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100";
const RELEASE_LIMIT: usize = 1024 * 1024;
const ARCHIVE_LIMIT: usize = 512 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
pub const INTERRUPTED: &str = "更新の取得を中止しました（キャンセルまたはタイムアウト）。";
const DENIED_URL: &str = "更新先として許可されていない URL です。";
const INVALID_REQUEST: &str = "ネイティブ更新の要求が無効です。";
const INVALID_ARCHIVE: &str = "更新ファイルのネイティブ版情報が一致しません。 / The native update package metadata does not match.";
const INVALID_DIGEST: &str = "ダウンロードの SHA-256 が一致しません。";
const STAGING_FAILED: &str = "更新ファイルを安全に保存できませんでした。";

pub type Result<T> = std::result::Result<T, String>;

/// How the update host reaches the network. Production is [`Network`]; tests
/// give it local fixtures, so no test ever contacts GitHub.
pub trait Transport: Send + Sync {
    fn get(
        &self,
        url: &Url,
        output: &mut dyn Write,
        limit: usize,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> std::result::Result<StreamedResponse, DriverError>;
}

/// HTTPS to the fixed GitHub endpoints through the chromium driver's guarded
/// client (no implicit redirects, no credentials, no partial bodies).
pub struct Network;

impl Transport for Network {
    fn get(
        &self,
        url: &Url,
        mut output: &mut dyn Write,
        limit: usize,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> std::result::Result<StreamedResponse, DriverError> {
        stream_https_get(url, &mut output, limit, deadline, cancelled)
    }
}

/// The transport of this process. Debug builds read `ADL_UPDATE_FIXTURE_DIR`
/// and then serve a local directory instead of the network (never the other
/// way round); release builds always use [`Network`].
pub fn transport() -> Arc<dyn Transport> {
    #[cfg(debug_assertions)]
    if let Some(directory) = std::env::var_os("ADL_UPDATE_FIXTURE_DIR") {
        return Arc::new(fixture::Fixture::new(directory.into()));
    }
    Arc::new(Network)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Discovery {
    rollout_id: Option<String>,
}

/// A release the rules of `adl_extension_core` selected: the version, the
/// canonical asset URL and the SHA-256 the release metadata promises.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

pub(crate) fn host() -> (&'static str, &'static str) {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    (platform, architecture)
}

fn allowed(url: &Url) -> bool {
    let query = url
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    allows_github_update_url(&json!({
        "secure": url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port().is_none(),
        "host": url.host_str(),
        "path": url.path(),
        "query": query,
    }))
    .is_ok_and(|value| value == true)
}

fn follow(mut url: Url, mut transfer: impl FnMut(&Url) -> Result<StreamedResponse>) -> Result<()> {
    for hop in 0..=MAX_REDIRECTS {
        if !allowed(&url) {
            return Err(DENIED_URL.into());
        }
        let response = transfer(&url)?;
        match response.status {
            200..=299 => return Ok(()),
            301 | 302 | 303 | 307 | 308 if hop < MAX_REDIRECTS => {
                url = response
                    .location
                    .filter(|location| !location.is_empty())
                    .and_then(|location| url.join(&location).ok())
                    .ok_or("更新先のリダイレクトを解決できませんでした。")?;
            }
            301 | 302 | 303 | 307 | 308 => {
                return Err("更新先のリダイレクトを解決できませんでした。".into());
            }
            status => return Err(format!("更新先が HTTP {status} を返しました。")),
        }
    }
    unreachable!("terminal redirects return immediately")
}

fn download(
    transport: &dyn Transport,
    url: Url,
    target: &mut dyn Write,
    limit: usize,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<()> {
    follow(url, |next| {
        transport.get(next, &mut *target, limit, deadline, cancelled).map_err(|error| {
            match error {
                DriverError::Cancelled | DriverError::Timeout => INTERRUPTED,
                DriverError::Limit => "更新ファイルがサイズ上限を超えています。",
                _ => "更新先から安全にファイルを取得できませんでした。",
            }
            .into()
        })
    })
}

/// Looks for a newer native release for this OS and CPU. `rollout_id` applies
/// the staged rollout (automatic checks); `None` ignores it (manual checks).
pub fn discover(
    transport: &dyn Transport,
    rollout_id: Option<&str>,
    cancelled: &AtomicBool,
) -> Result<Option<Candidate>> {
    let update = discover_value(
        transport,
        Discovery {
            rollout_id: rollout_id.map(str::to_owned),
        },
        cancelled,
    )?;
    if update.is_null() {
        return Ok(None);
    }
    serde_json::from_value(update)
        .map(Some)
        .map_err(|_| "更新先のリリース情報が無効です。".into())
}

fn discover_value(
    transport: &dyn Transport,
    request: Discovery,
    cancelled: &AtomicBool,
) -> Result<Value> {
    if request
        .rollout_id
        .as_ref()
        .is_some_and(|id| id.len() > 1024)
    {
        return Err(INVALID_REQUEST.into());
    }
    let mut bytes = Vec::new();
    download(
        transport,
        Url::parse(RELEASES_URL).map_err(|_| DENIED_URL)?,
        &mut bytes,
        RELEASE_LIMIT,
        Instant::now() + Duration::from_secs(15),
        cancelled,
    )?;
    check_cancelled(cancelled)?;
    let releases: Value =
        serde_json::from_slice(&bytes).map_err(|_| "更新先のリリース情報が無効です。")?;
    let (platform, arch) = host();
    find_github_update(&json!({
        "releases": releases,
        "platform": platform,
        "arch": arch,
        "rolloutId": request.rollout_id,
        "native": true,
    }))
}

fn asset(candidate: &Candidate, platform: &str, arch: &str) -> Result<Url> {
    let version = candidate.version.as_str();
    if version.is_empty()
        || version.len() > 128
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
        || candidate.sha256.len() != 64
        || !candidate
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(INVALID_REQUEST.into());
    }
    let filename = format!("agentdesklink-{platform}-{arch}-{version}-native.vsix");
    let initial = Url::parse(&candidate.url).map_err(|_| DENIED_URL)?;
    if !allowed(&initial)
        || initial.host_str() != Some("github.com")
        || ![version.to_owned(), format!("v{version}")]
            .iter()
            .any(|tag| {
                initial.path() == format!("/{REPOSITORY}/releases/download/{tag}/{filename}")
            })
    {
        return Err(DENIED_URL.into());
    }
    Ok(initial)
}

struct HashingFile {
    output: BufWriter<File>,
    digest: Sha256,
}

impl Write for HashingFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let amount = self.output.write(bytes)?;
        self.digest.update(&bytes[..amount]);
        Ok(amount)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

struct CancellableFile<'a>(&'a mut File, &'a AtomicBool);

impl Read for CancellableFile<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.1.load(Ordering::Acquire) {
            return Err(io::Error::other(INTERRUPTED));
        }
        self.0.read(output)
    }
}

impl Seek for CancellableFile<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if self.1.load(Ordering::Acquire) {
            return Err(io::Error::other(INTERRUPTED));
        }
        self.0.seek(position)
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(INTERRUPTED.into())
    } else {
        Ok(())
    }
}

/// A verified VSIX in a private temporary directory. Dropping it deletes the
/// file and the directory; hold it only while VS Code installs it.
pub struct Staged {
    _directory: TempDir,
    pub file: PathBuf,
}

fn stage_with(
    parent: &Path,
    candidate: &Candidate,
    cancelled: &AtomicBool,
    fetch: impl FnOnce(Url, &mut HashingFile) -> Result<()>,
) -> Result<Staged> {
    check_cancelled(cancelled)?;
    let (platform, arch) = host();
    let url = asset(candidate, platform, arch)?;
    let directory = Builder::new()
        .prefix("agentdesklink-update-")
        .tempdir_in(parent)
        .map_err(|_| STAGING_FAILED)?;
    let file = directory.path().join("agentdesklink.vsix");
    let mut open = OpenOptions::new();
    open.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut data = HashingFile {
        output: BufWriter::with_capacity(64 * 1024, open.open(&file).map_err(|_| STAGING_FAILED)?),
        digest: Sha256::new(),
    };
    fetch(url, &mut data)?;
    check_cancelled(cancelled)?;
    data.flush().map_err(|_| STAGING_FAILED)?;
    let HashingFile { mut output, digest } = data;
    if format!("{:x}", digest.finalize()) != candidate.sha256 {
        return Err(INVALID_DIGEST.into());
    }
    output.get_ref().sync_all().map_err(|_| STAGING_FAILED)?;
    let request = serde_json::to_vec(
        &json!({"platform": platform, "arch": arch, "version": candidate.version}),
    )
    .map_err(|_| INVALID_REQUEST)?;
    let valid =
        verify_native_update_archive(CancellableFile(output.get_mut(), cancelled), &request);
    check_cancelled(cancelled)?;
    if !valid {
        return Err(INVALID_ARCHIVE.into());
    }
    drop(output);
    Ok(Staged {
        _directory: directory,
        file,
    })
}

/// Downloads, hashes and verifies the candidate's package.
pub fn stage(
    transport: &dyn Transport,
    candidate: &Candidate,
    cancelled: &AtomicBool,
) -> Result<Staged> {
    let parent = std::env::temp_dir()
        .canonicalize()
        .map_err(|_| STAGING_FAILED)?;
    stage_in(&parent, transport, candidate, cancelled)
}

/// [`stage`] with the temporary directory's parent chosen by the caller.
pub fn stage_in(
    parent: &Path,
    transport: &dyn Transport,
    candidate: &Candidate,
    cancelled: &AtomicBool,
) -> Result<Staged> {
    stage_with(parent, candidate, cancelled, |url, output| {
        download(
            transport,
            url,
            output,
            ARCHIVE_LIMIT,
            Instant::now() + Duration::from_secs(300),
            cancelled,
        )
    })
}
