//! The helper's only error type: a protocol error code plus whether the
//! operation may already have taken effect.
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub uncertain: bool,
}

pub type Outcome<T> = Result<T, Failure>;

pub const fn fail(code: &'static str) -> Failure {
    Failure {
        code,
        uncertain: false,
    }
}

pub const fn fail_uncertain(code: &'static str, uncertain: bool) -> Failure {
    Failure { code, uncertain }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code)
    }
}

impl std::error::Error for Failure {}
