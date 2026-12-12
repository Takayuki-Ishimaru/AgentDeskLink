use crate::config::native_runtime_settings;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

#[cfg(test)]
mod tests;

const SNAP_NOTE: &str = "Snap 版の Chromium は専用プロファイルで安定して起動できないため、自動利用しません。 / Snap-packaged Chromium cannot reliably open the isolated browser profile.";

#[derive(Clone, Copy)]
enum Browser {
    Chrome,
    Edge,
    #[cfg(any(not(windows), test))]
    Chromium,
}

impl Browser {
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Chrome => ("chrome", "Google Chrome"),
            Self::Edge => ("msedge", "Microsoft Edge"),
            #[cfg(any(not(windows), test))]
            Self::Chromium => ("chromium", "Chromium"),
        }
    }
}

type Candidate = (Browser, PathBuf);

#[cfg(any(windows, test))]
fn windows_candidates(roots: [Option<PathBuf>; 3], default: bool) -> Vec<Candidate> {
    let [program_files, program_files_x86, local_app_data] = roots;
    let chrome = (Browser::Chrome, "Google/Chrome/Application/chrome.exe");
    let edge = (Browser::Edge, "Microsoft/Edge/Application/msedge.exe");
    if default {
        [program_files, program_files_x86, local_app_data]
            .into_iter()
            .flatten()
            .flat_map(|base| [(chrome.0, base.join(chrome.1)), (edge.0, base.join(edge.1))])
            .collect()
    } else {
        [
            local_app_data.clone(),
            program_files.clone(),
            program_files_x86.clone(),
        ]
        .into_iter()
        .flatten()
        .map(|base| (chrome.0, base.join(chrome.1)))
        .chain(
            [program_files_x86, program_files, local_app_data]
                .into_iter()
                .flatten()
                .map(|base| (edge.0, base.join(edge.1))),
        )
        .collect()
    }
}

#[cfg(any(target_os = "macos", test))]
fn mac_candidates(home: Option<&Path>) -> Vec<Candidate> {
    [
        (
            Browser::Chrome,
            "Google Chrome.app/Contents/MacOS/Google Chrome",
        ),
        (
            Browser::Edge,
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ),
        (Browser::Chromium, "Chromium.app/Contents/MacOS/Chromium"),
    ]
    .into_iter()
    .flat_map(|(kind, path)| {
        std::iter::once((kind, Path::new("/Applications").join(path)))
            .chain(home.map(|home| (kind, home.join("Applications").join(path))))
    })
    .collect()
}

#[cfg(any(all(not(windows), not(target_os = "macos")), test))]
fn linux_candidates(default: bool) -> Vec<Candidate> {
    use Browser::{Chrome, Chromium, Edge};
    let paths: &[(Browser, &str)] = if default {
        &[
            (Chromium, "/usr/bin/chromium"),
            (Chromium, "/usr/bin/chromium-browser"),
            (Chrome, "/usr/bin/google-chrome"),
            (Chrome, "/usr/bin/google-chrome-stable"),
            (Edge, "/usr/bin/microsoft-edge"),
        ]
    } else {
        &[
            (Chrome, "/opt/google/chrome/chrome"),
            (Chrome, "/usr/bin/google-chrome-stable"),
            (Chrome, "/usr/bin/google-chrome"),
            (Chromium, "/usr/bin/chromium"),
            (Chromium, "/usr/bin/chromium-browser"),
            (Chromium, "/usr/lib/chromium/chromium"),
            (Chromium, "/snap/bin/chromium"),
            (Edge, "/usr/bin/microsoft-edge"),
            (Edge, "/usr/bin/microsoft-edge-stable"),
            (Edge, "/opt/microsoft/msedge/msedge"),
        ]
    };
    paths
        .iter()
        .map(|&(kind, path)| (kind, PathBuf::from(path)))
        .collect()
}

fn candidates(default: bool) -> Vec<Candidate> {
    #[cfg(windows)]
    {
        windows_candidates(
            ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"].map(|key| {
                std::env::var_os(key)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            }),
            default,
        )
    }
    #[cfg(target_os = "macos")]
    {
        let home = if default {
            None
        } else {
            std::env::var_os("HOME").map(PathBuf::from)
        };
        mac_candidates(home.as_deref().filter(|home| home.is_absolute()))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        linux_candidates(default)
    }
}

fn executable(file: &Path) -> Option<PathBuf> {
    if !file.is_absolute() {
        return None;
    }
    let real = file.canonicalize().ok()?;
    let info = fs::metadata(&real).ok()?;
    if !info.is_file() || info.len() == 0 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if info.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(real)
}

#[cfg(any(target_os = "linux", test))]
fn snap_launcher(header: &[u8]) -> bool {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    header.starts_with(b"#!")
        && header.windows(4).enumerate().any(|(index, bytes)| {
            bytes.eq_ignore_ascii_case(b"snap")
                && index
                    .checked_sub(1)
                    .is_none_or(|before| !word(header[before]))
                && header.get(index + 4).is_none_or(|&after| !word(after))
        })
}

fn is_snap(candidate: &Path, real: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        if candidate.starts_with("/snap") || real.starts_with("/snap") {
            return true;
        }
        let read = || -> Option<Vec<u8>> {
            if fs::metadata(real).ok()?.len() > 16 * 1024 {
                return None;
            }
            let mut header = Vec::new();
            fs::File::open(real)
                .ok()?
                .take(4096)
                .read_to_end(&mut header)
                .ok()?;
            Some(header)
        };
        read().is_some_and(|header| snap_launcher(&header))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (candidate, real);
        false
    }
}

#[cfg(any(windows, test))]
fn version_tuple(name: &str) -> Option<[u32; 4]> {
    let mut parts = name.split('.');
    let mut version = [0; 4];
    for component in &mut version {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *component = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

#[cfg(any(target_os = "macos", test))]
fn version_in_plist(plist: &str) -> Option<String> {
    let version = regex::Regex::new(
        r"<key>\s*CFBundleShortVersionString\s*</key>\s*<string>\s*([0-9]{1,10}(?:\.[0-9]{1,10}){0,5})\s*</string>",
    ).ok()?.captures(plist)?;
    Some(version[1].to_owned())
}

fn version_hint(executable: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let mut latest = None;
        for entry in fs::read_dir(executable.parent()?)
            .ok()?
            .take(4096)
            .flatten()
        {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(order) = version_tuple(&name)
                && latest
                    .as_ref()
                    .is_none_or(|(previous, _)| order > *previous)
            {
                latest = Some((order, name));
            }
        }
        latest.map(|(_, name)| name)
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::Read;
        const LIMIT: usize = 1024 * 1024;
        let file = executable.parent()?.parent()?.join("Info.plist");
        let info = fs::metadata(&file).ok()?;
        if !info.is_file() || info.len() > LIMIT as u64 {
            return None;
        }
        let mut text = String::new();
        fs::File::open(file)
            .ok()?
            .take(LIMIT as u64 + 1)
            .read_to_string(&mut text)
            .ok()?;
        if text.len() > LIMIT {
            return None;
        }
        version_in_plist(&text)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = executable;
        None
    }
}

pub fn discover_chromium() -> Option<PathBuf> {
    candidates(true).into_iter().find_map(|(_, path)| {
        let real = executable(&path)?;
        // Keep the installed launcher path for automatic selection; some
        // distributions use an executable wrapper at the standard location.
        (!is_snap(&path, &real)).then_some(path)
    })
}

/// One installed Chromium-family browser, as the settings panel lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Installed {
    pub id: &'static str,
    pub label: String,
    pub executable_path: String,
    pub usable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// The installed browsers and the one a saved choice names, if it is usable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Discovery {
    pub installed: Vec<Installed>,
    pub selected: Option<Installed>,
}

pub const INVALID_PROXY: &str =
    "ブラウザーのプロキシ設定が無効です。 / Invalid browser proxy settings.";

fn user_message(error: &'static str) -> &'static str {
    match error {
        "invalid native browser proxy settings" => INVALID_PROXY,
        other => other,
    }
}

fn find(choice: Option<&str>, runtime_settings: Option<&str>) -> Result<Discovery, &'static str> {
    native_runtime_settings(runtime_settings)?;
    let installed = installed(candidates(false));
    let selected = select(&installed, choice).cloned();
    Ok(Discovery {
        installed,
        selected,
    })
}

/// Browser discovery for the extension host. `choice` is a browser id (`chrome`, `msedge`,
/// `chromium`). `runtime_settings` is the runtime settings JSON, which is
/// validated before anything is probed. The error is a message for the user.
pub fn discover(
    choice: Option<&str>,
    runtime_settings: Option<&str>,
) -> Result<Discovery, &'static str> {
    find(choice, runtime_settings).map_err(user_message)
}

fn installed(candidates: Vec<Candidate>) -> Vec<Installed> {
    let mut seen = BTreeSet::new();
    candidates
        .into_iter()
        .filter_map(|(kind, path)| {
            let real = executable(&path)?;
            let executable_path = real.to_str()?.to_owned();
            if !seen.insert(real.clone()) {
                return None;
            }
            let snap = is_snap(&path, &real);
            let (id, name) = kind.names();
            Some(Installed {
                id,
                label: if snap {
                    format!("{name} (snap)")
                } else {
                    name.to_owned()
                },
                executable_path,
                usable: !snap,
                note: snap.then_some(SNAP_NOTE),
                version: version_hint(&real),
            })
        })
        .collect()
}

fn select<'a>(installed: &'a [Installed], choice: Option<&str>) -> Option<&'a Installed> {
    let choice = choice?;
    installed
        .iter()
        .find(|browser| browser.id == choice && browser.usable)
}
