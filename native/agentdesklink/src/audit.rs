use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};
use uuid::Uuid;

pub(crate) enum Event<'a> {
    Open {
        session_id: &'a str,
    },
    Capture {
        session_id: &'a str,
    },
    /// A navigation moved a browser session to another origin. Like every record, no address.
    OriginChanged {
        session_id: &'a str,
    },
    ActionStarted {
        session_id: &'a str,
        action: &'static str,
    },
    ActionCompleted {
        session_id: &'a str,
        action: &'static str,
    },
    ApplicationLifecycle {
        action: &'static str,
    },
}

#[derive(Serialize)]
struct Record<'a> {
    audit_id: &'a str,
    time: String,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'static str>,
}

impl<'a> Event<'a> {
    fn record(self, audit_id: &'a str) -> io::Result<Record<'a>> {
        let (event, session_id, action) = match self {
            Self::Open { session_id } => ("open", Some(session_id), None),
            Self::Capture { session_id } => ("capture", Some(session_id), None),
            Self::OriginChanged { session_id } => ("origin_changed", Some(session_id), None),
            Self::ActionStarted { session_id, action } => {
                ("action_started", Some(session_id), Some(action))
            }
            Self::ActionCompleted { session_id, action } => {
                ("action_completed", Some(session_id), Some(action))
            }
            Self::ApplicationLifecycle { action } => ("application_lifecycle", None, Some(action)),
        };
        if session_id.is_some_and(|session_id| {
            !session_id.starts_with("s_")
                || session_id.len() > 128
                || !session_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid audit session identifier",
            ));
        }
        Ok(Record {
            audit_id,
            time: DateTime::<Utc>::from(SystemTime::now())
                .to_rfc3339_opts(SecondsFormat::Millis, true),
            event,
            session_id,
            action,
        })
    }
}

pub(crate) struct AuditLog {
    path: PathBuf,
    writer: Mutex<()>,
}

impl AuditLog {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let log = Self {
            path: path.to_owned(),
            writer: Mutex::new(()),
        };
        log.open_file()?;
        Ok(log)
    }

    pub(crate) fn record(&self, event: Event<'_>) -> io::Result<String> {
        let id = format!("a_{}", Uuid::new_v4());
        let record = event.record(&id)?;
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        let _guard = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("audit writer lock unavailable"))?;
        let mut file = self.open_file()?;
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(id)
    }

    fn open_file(&self) -> io::Result<File> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            let mut directories = fs::DirBuilder::new();
            directories.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                directories.mode(0o700);
            }
            directories.create(parent)?;
        }
        match fs::metadata(&self.path) {
            Ok(metadata) if !metadata.is_file() => return Err(not_a_file()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Avoid blocking if a local process replaces a regular log with a FIFO.
            options.mode(0o600).custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(&self.path)?;
        if !file.metadata()?.is_file() {
            return Err(not_a_file());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
}

fn not_a_file() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "audit log must be a regular file",
    )
}
