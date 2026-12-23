//! A value refused at the clap boundary, in `gea`'s own words.
//!
//! clap reports a value its parser rejects as `error: invalid value 'x' for '<ARG>': …`, in its own
//! layout and outside `GEA_ERROR_FORMAT`. A parser that returns a [`Refusal`] is reported as the
//! usage error it would have been had the command parsed the string itself, so moving a value's
//! parsing into its type changes when it is refused, never how the refusal reads. A value one of
//! clap's own parsers refuses (a number, a path, a boolean, one of a closed set) is reworded as a
//! refusal too, by [`Refusal::of_clap`], naming the argument and what it takes.

use std::fmt;
use std::num::{IntErrorKind, ParseFloatError, ParseIntError};
use std::str::FromStr;

use clap::error::{ContextKind, ContextValue, ErrorKind as ClapKind};

use gitea_core::error::usage;
use gitea_core::http::redact;
use gitea_core::{Error, ErrorKind};

/// What a refusal shows in place of a typed value holding an address with an `@` after a `//`
/// ([`gitea_core::types::holds_unreadable_url`]), which it does not quote.
pub const WITHHELD: &str = gitea_core::types::WITHHELD_VALUE;

/// Why a value parser refused a value: a usage error's message, naming what to write instead.
///
/// The typed value, not the message, decides whether it may be quoted: a refusal built knowing
/// it ([`Refusal::quoting`], [`Refusal::unquotable`]) has already left out one that may hide a
/// password, and is kept whole; any other is replaced at the clap boundary
/// ([`Refusal::of_clap`]) when clap's raw value is such an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(String, Typed);

/// Whether a [`Refusal`] was built knowing the value it refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Typed {
    /// Built with the value in hand, and quoting it only when it may be quoted.
    Checked,
    /// Built from a message alone.
    Unchecked,
}

impl Refusal {
    /// A refusal with this message, every address it quotes masked broadly
    /// ([`gitea_core::types::masked_text`]), for display. A parser that quotes the value it was
    /// given builds its refusal with [`Refusal::quoting`] instead, which leaves the value out
    /// when no masking of it can be sure.
    pub fn new(message: impl Into<String>) -> Self {
        Self(gitea_core::types::masked_text(&message.into()), Typed::Unchecked)
    }

    /// A refusal whose message a parser composed knowing the value it refuses, and leaving it
    /// out: kept whole wherever it is reported, whatever the value.
    pub fn withholding(message: impl Into<String>) -> Self {
        Self(Self::new(message).0, Typed::Checked)
    }

    /// The refusal of `raw` with the message `message` makes of it, handed as a [`Shown`]: the
    /// value as typed (masked broadly, as [`Refusal::new`] masks), or [`WITHHELD`] when it holds
    /// an address with an `@` after a `//`, which may hide a password in more shapes than any
    /// masking tells apart. The one way a parser quotes what it was given.
    pub fn quoting(raw: &str, message: impl FnOnce(Shown<'_>) -> String) -> Self {
        Self(Self::new(message(Shown(raw))).0, Typed::Checked)
    }

    /// A refusal with this message passed through [`gitea_core::types::echoed`], which masks
    /// what surely carries credentials (a URL, `USER:PASS@HOST/…`) and keeps the rest as typed:
    /// masked broadly, as [`Refusal::new`] masks, a name such as `alice:deps@v2/bump~` would be
    /// hidden from the person who has to fix it. Only the argument parsers quote a name so.
    pub(in crate::args) fn echoing(message: impl Into<String>) -> Self {
        Self(gitea_core::types::echoed(&message.into()), Typed::Unchecked)
    }

    /// The refusal of a value holding an address with an `@` after its `://` (or a leading
    /// `//`), which may hide a password in more shapes than any masking tells apart: `None` for
    /// any other value. It does not quote the value. The one check every parser that quotes
    /// what it was given makes first ([`gitea_core::types::holds_unreadable_url`]).
    pub fn unquotable(raw: &str, what: &str) -> Option<Self> {
        gitea_core::types::holds_unreadable_url(raw).then(|| {
            let refused = Self::new(format!(
                "that value is not {what}: it holds an address with an '@', which may hide a \
                 password"
            ));
            Self(refused.0, Typed::Checked)
        })
    }

    /// Any other clap error (an argument no command takes, a missing value) that would quote a
    /// value holding an address with an `@`: a refusal that does not, for clap's own rendering
    /// would print it whole. `None` when clap quotes nothing of the kind.
    pub fn unquotable_in_clap(e: &clap::Error) -> Option<Self> {
        let unsafe_ = |s: &str| gitea_core::types::holds_unreadable_url(s);
        let quotes = e.context().any(|(_, value)| match value {
            ContextValue::String(s) => unsafe_(s),
            ContextValue::Strings(all) => all.iter().any(|s| unsafe_(s)),
            _ => false,
        });
        quotes.then(|| {
            Self::new(
                "an argument holds an address with an '@', which may hide a password, and is not \
                 one this command takes as it stands; see --help",
            )
        })
    }

    /// The refusal behind a clap error, when a value parser of ours is what clap is reporting.
    pub fn in_clap(e: &clap::Error) -> Option<&Self> {
        if e.kind() != ClapKind::ValueValidation {
            return None;
        }
        std::error::Error::source(e)?.downcast_ref::<Self>()
    }

    /// Any value clap refused, as a refusal: one of our own parsers' as it was written, and one of
    /// clap's reworded to name the argument and what it takes. `None` when clap refused something
    /// other than a value (an unknown flag, a missing argument, `--help`).
    pub fn of_clap(e: &clap::Error) -> Option<Self> {
        // A value holding an address with an `@`, whichever parser refused it: unquoted, unless
        // the parser's own refusal already quotes no address.
        let unquotable = context_str(e, ContextKind::InvalidValue)
            .filter(|v| gitea_core::types::holds_unreadable_url(v))
            .map(|_| {
                let arg = context_str(e, ContextKind::InvalidArg).unwrap_or("this argument");
                Self::new(format!(
                    "{arg} does not take that value: it holds an address with an '@', which may \
                     hide a password"
                ))
            });
        if let Some(ours) = Self::in_clap(e) {
            // Ours stands when the raw value may be quoted, or when it was built knowing that
            // value (and so left it out); else it may quote it, and is replaced.
            return Some(match unquotable {
                Some(unquotable) if ours.1 == Typed::Unchecked => unquotable,
                _ => ours.clone(),
            });
        }
        if let Some(unquotable) = unquotable
            && matches!(e.kind(), ClapKind::ValueValidation | ClapKind::InvalidValue)
        {
            return Some(unquotable);
        }
        match e.kind() {
            // clap names no argument for this one; neither can its rewording.
            ClapKind::InvalidUtf8 => {
                Some(Self::new("a value on the command line is not UTF-8 text, which gea needs"))
            }
            ClapKind::ValueValidation | ClapKind::InvalidValue => {
                let arg = context_str(e, ContextKind::InvalidArg)?;
                // Masked in every shape a value is typed, a bare `user:pass@host/…` included,
                // which the message's own masking cannot tell from prose.
                let value =
                    redact::typed(context_str(e, ContextKind::InvalidValue).unwrap_or_default());
                Some(Self::new(refused(e, arg, &value)))
            }
            _ => None,
        }
    }
}

/// A value taken as typed and printed back, in an address on standard output (`browse -b`):
/// refused, unquoted, when it holds an address with a password in it however that is read
/// ([`gitea_core::http::redact::Typed`]), since what it is printed in then holds the password.
pub fn no_password(raw: &str) -> Result<String, Refusal> {
    let hides = gitea_core::types::holds_unreadable_url(raw)
        || !gitea_core::http::redact::Typed::of([raw]).is_empty();
    match hides {
        true => Err(Refusal::withholding(
            "that value holds an address with an '@' and what may be a password, which this \
             would print",
        )),
        false => Ok(raw.to_owned()),
    }
}

fn context_str(e: &clap::Error, kind: ContextKind) -> Option<&str> {
    match e.get(kind)? {
        ContextValue::String(s) => Some(s),
        _ => None,
    }
}

/// The value a [`Refusal::quoting`] message refuses, shown only as [`gitea_core::types::shown`]
/// shows a typed value: by `show`, or as [`WITHHELD`] when it may hide a password. Which it is
/// is decided from the value itself, never from the text a message is handed.
#[derive(Debug, Clone, Copy)]
pub struct Shown<'a>(&'a str);

impl Shown<'_> {
    /// The value as `show` makes it, or [`WITHHELD`].
    pub fn text(self, show: impl FnOnce(&str) -> String) -> String {
        gitea_core::types::shown(self.0, show)
    }

    /// The value as `show` makes it, in quotes, or [`WITHHELD`] bare, which is no value to quote
    /// ([`gitea_core::types::shown_quoted`]).
    pub fn quoted(self, show: impl FnOnce(&str) -> String) -> String {
        gitea_core::types::shown_quoted(self.0, show)
    }
}

/// What `arg` takes, worded from what clap knows of why it refused `value`.
fn refused(e: &clap::Error, arg: &str, value: &str) -> String {
    if let Some(ContextValue::Strings(valid)) = e.get(ContextKind::ValidValue)
        && !valid.is_empty()
    {
        let mut message =
            format!("{value:?} is not one of the values {arg} takes: {}", valid.join(", "));
        if let Some(near) = context_str(e, ContextKind::SuggestedValue) {
            message.push_str(&format!("; did you mean {near:?}?"));
        }
        return message;
    }
    let Some(why) = std::error::Error::source(e) else {
        return format!("{arg} takes a value, not an empty one");
    };
    if let Some(int) = why.downcast_ref::<ParseIntError>() {
        return match int.kind() {
            IntErrorKind::Empty => format!("{arg} takes a whole number, not an empty value"),
            IntErrorKind::PosOverflow => {
                format!("{arg} takes a whole number, and {value} is too large")
            }
            IntErrorKind::NegOverflow => {
                format!("{arg} takes a whole number, and {value} is too small")
            }
            IntErrorKind::Zero => format!("{arg} takes a whole number from 1, not {value:?}"),
            _ => format!("{arg} takes a whole number, not {value:?}"),
        };
    }
    if why.is::<ParseFloatError>() {
        return format!("{arg} takes a number, not {value:?}");
    }
    // clap's own range check: `{n} is not in {lo}..={hi}`, or `{lo}..{hi}` with `hi` excluded.
    let why = why.to_string();
    if let Some((_, bounds)) = why.split_once(" is not in ")
        && let Some(range) = range(bounds)
    {
        return format!("{arg} takes a whole number {range}, not {value:?}");
    }
    format!("{arg} does not take {value:?}: {why}")
}

/// A clap range, `lo..=hi` or `lo..hi`, in words; a bound at the type's limit goes unsaid.
fn range(bounds: &str) -> Option<String> {
    let (lo, hi, inclusive) = match bounds.split_once("..=") {
        Some((lo, hi)) => (lo, hi, true),
        None => bounds.split_once("..").map(|(lo, hi)| (lo, hi, false))?,
    };
    let lo: i128 = lo.parse().ok()?;
    let hi: i128 = hi.parse().ok()?;
    let hi = if inclusive { hi } else { hi - 1 };
    let unbounded_above = hi >= i128::from(i64::MAX);
    let unbounded_below = lo <= i128::from(i64::MIN);
    Some(match (unbounded_below, unbounded_above) {
        (false, true) => format!("of at least {lo}"),
        (true, false) => format!("of at most {hi}"),
        (true, true) => "of any size".to_owned(),
        (false, false) => format!("from {lo} to {hi}"),
    })
}

/// The value parser for a type whose own parse error is not a [`Refusal`]: the `gitea_core` types
/// (`IssueIndex` and the other ids, `HexColor`, `AbbrevSha`), whose crate cannot name
/// `gea`'s refusal. The parse error's message becomes the refusal's.
///
/// `#[arg(value_parser = crate::args::refusing::<IssueIndex>)]`. Without it the refusal is still a
/// usage error, but [`Refusal::of_clap`]'s generic `--flag does not take "x": …` wording.
pub fn refusing<T>(s: &str) -> Result<T, Refusal>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    // A value refused is quoted in the refusal unless it holds an address with an `@`: then
    // not at all. One the type takes (a repository URL whose credentials it drops) is taken.
    s.parse().map_err(|e: T::Err| {
        Refusal::unquotable(s, "what this argument takes")
            .unwrap_or_else(|| Refusal::new(e.to_string()))
    })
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
    /// A usage error keeps its message; anything else is described as it would be printed on
    /// one line. Either keeps the command's hint, which the remedy that would have shown it does
    /// not survive this.
    fn from(e: Error) -> Self {
        match (e.kind(), e.ctx.hint.as_deref()) {
            (ErrorKind::Usage(message), None) => Self::new(message.clone()),
            (ErrorKind::Usage(message), Some(hint)) => Self::new(format!("{message}; {hint}")),
            _ => Self::new(gitea_core::error::render::error_line(&e)),
        }
    }
}

/// What gea says when clap refuses `raw` for an argument parsed by `parser`: the refusal as
/// [`Refusal::of_clap`] reports it, where an address that may hide a password is judged.
#[cfg(test)]
pub fn said_at_clap<T: Clone + Send + Sync + 'static>(
    parser: impl Fn(&str) -> Result<T, Refusal> + Clone + Send + Sync + 'static,
    raw: &str,
) -> String {
    let err = clap::Command::new("t")
        .arg(clap::Arg::new("v").long("v").value_parser(parser))
        .try_get_matches_from(["t", "--v", raw])
        .expect_err("the parser refuses");
    Refusal::of_clap(&err).expect("a value refusal").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a refusal that quotes `USER:PASS@HOST/…`, written with no scheme,
    /// printing the password, where one with a scheme was masked.
    #[test]
    fn a_refusal_masks_an_address_written_without_a_scheme() {
        let said =
            Refusal::new("\"ada:p@ss@forge.test/o/r\" is not an owner/name pair").to_string();
        assert!(!said.contains("p@ss") && said.contains("forge.test/o/r"), "{said}");
        let plain = "\"fix@v2\" and a:b";
        assert_eq!(Refusal::new(plain).to_string(), plain);
    }

    /// Bug this prevents: a refusal built with [`Refusal::echoing`] printing whatever it was
    /// handed, a password included, when a caller forgot to echo its value first. It masks what
    /// surely carries credentials itself, and keeps a name display masking would hide.
    #[test]
    fn an_echoing_refusal_masks_what_surely_carries_credentials() {
        let said = Refusal::echoing("ada:s3cret@forge.test/o/r is not a branch").to_string();
        assert!(!said.contains("s3cret") && said.contains("forge.test/o/r"), "{said}");
        let said = Refusal::echoing("\"https://u:s3cret@h/o\" is not a branch").to_string();
        assert!(!said.contains("s3cret"), "{said}");
        let kept = "alice:deps@v2/bump~ is not a branch";
        assert_eq!(Refusal::echoing(kept).to_string(), kept);
    }

    /// Bug this prevents: a typed value that is the placeholder's own text read as the
    /// placeholder, and so left unquoted, because the message was handed a string that might be
    /// either. The message is told which it has.
    #[test]
    fn a_value_that_reads_like_the_placeholder_is_still_quoted() {
        let said = Refusal::quoting(WITHHELD, |shown| {
            format!("{} is no good", shown.quoted(str::to_owned))
        })
        .to_string();
        assert_eq!(said, format!("{WITHHELD:?} is no good"));
    }

    /// A parser quotes what it was given through [`Refusal::quoting`], which leaves out a
    /// value holding an address with an `@` after a `//`, and keeps the rest of the message.
    #[test]
    fn a_refusal_quoting_its_value_leaves_out_one_that_may_hide_a_password() {
        let no_good = |shown: Shown<'_>| {
            format!("{} is no good; write it as https://h/o", shown.quoted(str::to_owned))
        };
        for raw in ["x=//ada:my p/ss@h/o", "see //ada:my long s3cret@forge.test/o/r"] {
            let said = Refusal::quoting(raw, no_good).to_string();
            assert_eq!(said, format!("{WITHHELD} is no good; write it as https://h/o"), "{raw}");
        }
        let said = Refusal::quoting("a..b", no_good).to_string();
        assert_eq!(said, "\"a..b\" is no good; write it as https://h/o");
        // A message alone is masked for display, never replaced.
        let git = "\"x//y\" is not a valid branch or tag name: it contains '..', '//' or '@{'";
        assert_eq!(Refusal::new(git).to_string(), git);
    }

    #[test]
    fn only_the_typed_value_decides_whether_a_refusal_quotes_it() {
        let said = |argv: &[&str]| {
            let words: Vec<std::ffi::OsString> =
                std::iter::once("gea").chain(argv.iter().copied()).map(Into::into).collect();
            match crate::cli::Parsed::from_argv(&words) {
                Err(crate::exit::Fail::Run(e)) => e.to_string(),
                _ => panic!("{argv:?} was not refused as gea's usage error"),
            }
        };
        let git = "is not a valid branch or tag name: it contains '..', '//' or '@{'";
        assert_eq!(said(&["pr", "create", "--base", "a..b"]), format!("\"a..b\" {git}"));
        assert_eq!(said(&["pr", "create", "--base", "x//y"]), format!("\"x//y\" {git}"));
        assert_eq!(said(&["branch", "create", "a..b"]), format!("\"a..b\" {git}"));
        assert_eq!(
            said(&["repo", "migrate", "https://h/a/b", "--lfs", "--lfs-endpoint", "ssh://git@h/x"]),
            "LFS is served over http or https, so --lfs-endpoint is written https://host/path, \
             not that value (not shown: an address in it may hide a password)"
        );
    }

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

    /// Bug this prevents: a refusal built from a lookup `gea` made itself, in a list it read,
    /// saying `(HTTP 404)` as if the server had answered so: the headline is the whole error's,
    /// which knows no server answered.
    #[test]
    fn a_refusal_from_a_local_miss_names_no_http_status() {
        let e = Error::new(ErrorKind::ResourceNotFound {
            kind: gitea_core::error::Resource::Label,
            id: "bug".into(),
            slug: None,
            org: None,
            server_message: None,
        });
        assert_eq!(Refusal::from(e), Refusal::new("there is no label bug"));
    }

    #[test]
    fn clap_errors_of_its_own_are_not_refusals() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v").value_parser(clap::value_parser!(u8)))
            .try_get_matches_from(["t", "--v", "x"])
            .expect_err("not a number");
        assert_eq!(Refusal::in_clap(&err), None);
    }

    fn reworded(arg: clap::Arg, value: &str) -> Option<String> {
        let err = clap::Command::new("t")
            .arg(arg.long("v").allow_hyphen_values(true))
            .try_get_matches_from(["t", "--v", value])
            .expect_err("the parser refuses");
        Refusal::of_clap(&err).map(|r| r.to_string())
    }

    /// Bug this prevents: a value clap's own parser refused (`--limit abc`) printed in clap's
    /// layout, outside `GEA_ERROR_FORMAT=json`, while every other bad value is a usage error.
    /// The rewording names the flag and what it takes, as clap's did.
    #[test]
    fn a_value_claps_parsers_refuse_is_reworded_naming_the_flag() {
        let n = || clap::Arg::new("v").value_name("N");
        let number = n().value_parser(clap::value_parser!(u32));
        assert_eq!(
            reworded(number.clone(), "abc").as_deref(),
            Some(r#"--v <N> takes a whole number, not "abc""#)
        );
        assert_eq!(
            reworded(number.clone(), "-5").as_deref(),
            Some(r#"--v <N> takes a whole number from 0 to 4294967295, not "-5""#)
        );
        assert_eq!(
            reworded(number, "").as_deref(),
            Some("--v <N> takes a whole number, not an empty value")
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(u64).range(1..)), "0").as_deref(),
            Some(r#"--v <N> takes a whole number of at least 1, not "0""#)
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(i64)), "99999999999999999999").as_deref(),
            Some("--v <N> takes a whole number, and 99999999999999999999 is too large")
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(f64)), "x").as_deref(),
            Some(r#"--v <N> takes a number, not "x""#)
        );
        assert_eq!(
            reworded(n().value_parser(["open", "closed"]), "opn").as_deref(),
            Some(
                r#""opn" is not one of the values --v <N> takes: open, closed; did you mean "open"?"#
            )
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(std::path::PathBuf)), "").as_deref(),
            Some("--v <N> takes a value, not an empty one")
        );
    }

    /// Bug this prevents: a refused value that is a URL with a password in it echoed back whole,
    /// by clap's own parsers' rewording or by a message of ours that quotes it. Every way a
    /// refusal is made — [`Refusal::new`], [`Refusal::of_clap`] over one of clap's parsers and
    /// over one of ours ([`Refusal::in_clap`]), and from an [`Error`] — masks it.
    #[test]
    fn every_refusal_masks_a_password_it_quotes() {
        const SECRET: &str = "S3cr?tZq9";
        let typed = format!("https://user:{SECRET}@h/o/r");
        let quoting =
            |s: &str| -> Result<String, Refusal> { Err(Refusal::new(format!("{s:?} is no good"))) };
        let refused_by = |parser: clap::Arg| {
            let err = clap::Command::new("t")
                .arg(parser.long("v"))
                .try_get_matches_from(["t", "--v", &typed])
                .expect_err("the parser refuses");
            Refusal::of_clap(&err).expect("a value refusal").to_string()
        };
        let said = [
            Refusal::new(format!("{typed:?} is no good")).to_string(),
            refused_by(clap::Arg::new("v").value_parser(clap::value_parser!(u32))),
            refused_by(clap::Arg::new("v").value_parser(["open", "closed"])),
            refused_by(clap::Arg::new("v").value_parser(quoting)),
            Refusal::from(usage(format!("{typed:?} is no good"))).to_string(),
        ];
        for s in said {
            assert!(!s.contains("S3cr") && !s.contains("tZq9"), "{s}");
            // Quoted masked, or, by clap's refusals of a value with an `@` after its `://`,
            // not quoted at all.
            let unquoted = s.contains("holds an address with an '@'") && !s.contains("h/o/r");
            assert!(unquoted || s.contains("<redacted>@h/o/r"), "{s}");
        }
    }

    #[test]
    fn what_clap_refuses_that_is_not_a_value_keeps_claps_rendering() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v"))
            .try_get_matches_from(["t", "--w"])
            .expect_err("unknown flag");
        assert_eq!(Refusal::of_clap(&err), None);
    }
}
