//! A value refused at the clap boundary, in `gea`'s own words.
//!
//! clap reports a value its parser rejects as `error: invalid value 'x' for '<ARG>': …`, in its own
//! layout and outside `GEA_ERROR_FORMAT`. A parser that returns a [`Refusal`] is reported as the
//! usage error it would have been had the command parsed the string itself, so moving a value's
//! parsing into its type changes when it is refused, never how the refusal reads.

use std::fmt;
use std::str::FromStr;

use gitea_core::error::usage;
use gitea_core::{Error, ErrorKind};

/// Why a value parser refused a value: a usage error's message, naming what to write instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(String);

impl Refusal {
    /// A refusal with this message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// The refusal behind a clap error, when a value parser of ours is what clap is reporting.
    pub fn in_clap(e: &clap::Error) -> Option<&Self> {
        if e.kind() != clap::error::ErrorKind::ValueValidation {
            return None;
        }
        std::error::Error::source(e)?.downcast_ref::<Self>()
    }
}

/// The value parser for a type whose own parse error is not a [`Refusal`]: the `gitea_core` types
/// (`IssueIndex` and the other ids, `HexColor`, `AbbrevSha`, `RepoRef`), whose crate cannot name
/// `gea`'s refusal. The parse error's message becomes the refusal's.
///
/// `#[arg(value_parser = crate::args::refusing::<IssueIndex>)]`. Without it clap reports the
/// error in its own layout, outside `GEA_ERROR_FORMAT`; a test walks every argument to hold this.
pub fn refusing<T>(s: &str) -> Result<T, Refusal>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    s.parse().map_err(|e: T::Err| Refusal::new(e.to_string()))
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Self {
        usage(r.0)
    }
}

impl From<Error> for Refusal {
    /// A usage error keeps its message; anything else is described as it would be printed.
    fn from(e: Error) -> Self {
        match *e.kind {
            ErrorKind::Usage(message) => Self(message),
            ref other => Self(gitea_core::error::render::headline(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refuse(_: &str) -> Result<String, Refusal> {
        Err(Refusal::new("write it as YYYY-MM-DD"))
    }

    /// Bug this prevents: a refusal from a typed argument printed in clap's layout, with clap's
    /// `invalid value` preamble, instead of as the usage error `gea` printed before.
    #[test]
    fn a_refusal_comes_back_out_of_clap_whole() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v").value_parser(refuse))
            .try_get_matches_from(["t", "--v", "x"])
            .expect_err("the parser refuses");
        assert_eq!(Refusal::in_clap(&err), Some(&Refusal::new("write it as YYYY-MM-DD")));

        let e = Error::from(Refusal::new("write it as YYYY-MM-DD"));
        assert_eq!(e.exit_code(), 2);
        assert_eq!(Refusal::from(e), Refusal::new("write it as YYYY-MM-DD"));
    }

    #[test]
    fn clap_errors_of_its_own_are_not_refusals() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v").value_parser(clap::value_parser!(u8)))
            .try_get_matches_from(["t", "--v", "x"])
            .expect_err("not a number");
        assert_eq!(Refusal::in_clap(&err), None);
    }
}
