use crate::Reply;
use serde_json::{Value, json};

/// One filesystem step the config transaction asks its host to perform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Stat,
    Read,
    MatchesSnapshot,
    MakeDirectory,
    OpenExclusive,
    Close,
    Write,
    SetMode,
    Replace,
    Remove,
}

pub const TARGET: i32 = -1;
pub const LOCK: i32 = -2;
pub const TEMP: i32 = -3;
pub const BACKUP: i32 = -4;
pub(super) const FAILED: i32 = -1;
pub const MISSING: i32 = -2;
pub const SYMLINK: i32 = -3;
pub const NOT_REGULAR: i32 = -4;
pub const TOO_LARGE: i32 = -5;
pub const EXISTS: i32 = -6;
pub const INVALID_UTF8: i32 = -7;

/// The primitive of a caller that supplies none: every step fails. The
/// sidecar runs the transaction with its own primitive (`config_native`).
fn host(operation: Operation, subject: i32) -> i32 {
    let _ = (operation, subject);
    FAILED
}

pub(super) struct ConfigIo<F> {
    primitive: F,
    ancestors: i32,
}

impl<F: FnMut(Operation, i32) -> i32> ConfigIo<F> {
    pub(super) fn new(primitive: F, ancestors: i32) -> Self {
        Self {
            primitive,
            ancestors,
        }
    }

    fn run(&mut self, operation: Operation, subject: i32) -> i32 {
        (self.primitive)(operation, subject)
    }

    fn check_links(&mut self) -> Result<(), &'static str> {
        if self.run(Operation::Stat, TARGET) == SYMLINK {
            return Err("refusing: config file is a symlink");
        }
        for ancestor in 0..self.ancestors {
            if self.run(Operation::Stat, ancestor) == SYMLINK {
                return Err("refusing: a parent directory of the config is a symlink");
            }
        }
        Ok(())
    }

    pub(super) fn read(&mut self) -> Result<Option<i32>, &'static str> {
        self.check_links()?;
        let mode = match self.run(Operation::Stat, TARGET) {
            MISSING => return Ok(None),
            SYMLINK => return Err("refusing: config file is a symlink"),
            NOT_REGULAR => return Err("refusing: config path is not a regular file"),
            TOO_LARGE => return Err("refusing: config file is larger than 16 MiB"),
            mode if (0..=0o777).contains(&mode) => mode,
            _ => return Err("cannot inspect the config file"),
        };
        match self.run(Operation::Read, TARGET) {
            0 => Ok(Some(mode)),
            TOO_LARGE => Err("refusing: config file is larger than 16 MiB"),
            INVALID_UTF8 => Err("refusing: config file is not valid UTF-8"),
            _ => Err("cannot read config file"),
        }
    }

    pub(super) fn write(&mut self, backup: bool) -> Result<(), &'static str> {
        self.check_links()?;
        if self.run(Operation::MakeDirectory, TARGET) != 0 {
            return Err("cannot create the config directory");
        }
        self.check_links()?;
        match self.run(Operation::OpenExclusive, LOCK) {
            0 => {}
            EXISTS => return Err("refusing: config is locked by another writer"),
            _ => return Err("cannot create the config lock file"),
        }
        let result = if self.run(Operation::Close, LOCK) != 0 {
            Err("cannot create the config lock file")
        } else {
            self.write_locked(backup)
        };
        self.run(Operation::Remove, LOCK);
        result
    }

    fn write_locked(&mut self, backup: bool) -> Result<(), &'static str> {
        self.check_links()?;
        if self.run(Operation::MatchesSnapshot, TARGET) != 1 {
            return Err("refusing: config changed since it was read");
        }
        if backup {
            if self.run(Operation::OpenExclusive, BACKUP) != 0 {
                return Err("cannot create a backup of the config file");
            }
            let written = self.run(Operation::Write, BACKUP) == 0;
            let closed = self.run(Operation::Close, BACKUP) == 0;
            let error = if !written || !closed || self.run(Operation::SetMode, BACKUP) != 0 {
                Some("cannot create a backup of the config file")
            } else if self.run(Operation::MatchesSnapshot, BACKUP) != 1
                || self.run(Operation::MatchesSnapshot, TARGET) != 1
            {
                Some("refusing: config changed while creating backup")
            } else {
                None
            };
            if let Some(error) = error {
                self.run(Operation::Remove, BACKUP);
                return Err(error);
            }
        }
        if self.run(Operation::OpenExclusive, TEMP) != 0 {
            return Err("cannot write the config file");
        }
        let result = self.replace();
        if result.is_err() {
            self.run(Operation::Remove, TEMP);
        }
        result
    }

    fn replace(&mut self) -> Result<(), &'static str> {
        let written = self.run(Operation::Write, TEMP) == 0;
        let closed = self.run(Operation::Close, TEMP) == 0;
        if !written || !closed {
            return Err("cannot write the config file");
        }
        // Leave the temporary file owner-only if the platform cannot copy permissions.
        self.run(Operation::SetMode, TEMP);
        self.check_links()?;
        if self.run(Operation::MatchesSnapshot, TARGET) != 1 {
            return Err("refusing: config changed before replacement");
        }
        if self.run(Operation::Replace, TEMP) != 0 {
            return Err("cannot replace the config file");
        }
        Ok(())
    }
}

pub fn run(write: bool, request: &Value) -> Reply {
    run_with(write, request, host)
}

/// The config read or write transaction (operations 16 and 17) over a caller-supplied
/// primitive. Subjects are the negative constants of this module or an ancestor index.
pub fn run_with(
    write: bool,
    request: &Value,
    primitive: impl FnMut(Operation, i32) -> i32,
) -> Reply {
    let ancestors = request["ancestors"]
        .as_i64()
        .and_then(|count| i32::try_from(count).ok())
        .filter(|count| *count >= 0)
        .ok_or_else(|| "missing config ancestor count".to_owned())?;
    let mut io = ConfigIo::new(primitive, ancestors);
    Ok(if write {
        match io.write(request["backup"].as_bool() == Some(true)) {
            Ok(()) => json!({}),
            Err(error) => json!({ "error": error }),
        }
    } else {
        match io.read() {
            Ok(mode) => json!({ "mode": mode }),
            Err(error) => json!({ "error": error }),
        }
    })
}
