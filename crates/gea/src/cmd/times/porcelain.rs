//! Shared plumbing for the Gitea-native groups (`times`, `stopwatch`, `wiki`, `mirror`,
//! `package`, `nodeinfo`): their cell formatting and their interaction helpers.
//!
//! It lives under `times` for a mechanical reason that has since expired: `cmd/mod.rs` was frozen
//! while several waves of work ran in parallel, so a neutral `cmd/support.rs` could not be
//! declared. [`crate::cmd::support`] now exists and owns the genuinely common half — the output
//! facade, the prompting gate, the `--output` writer, the test scaffolding — which this module
//! delegates to.
//!
//! A destructive action confirms on a terminal and demands `--yes` otherwise. Never prompt when
//! stdin is not a terminal: a command that blocks forever inside a CI job is worse than one that
//! fails.

use gitea_core::error::Result;

use crate::runtime::Runtime;

/// Everything general this module used to define now lives in [`crate::cmd::support`]; these
/// re-exports keep the six groups' call sites reading the same while there is one
/// implementation behind each name.
pub use crate::cmd::support::{item_cap as item_limit, note, usage};

// ------------------------------------------------------------------------------ human output

/// `-` for an absent value, so a column never collapses.
pub fn dash(s: &str) -> String {
    if s.trim().is_empty() { "-".to_owned() } else { s.to_owned() }
}

/// A timestamp as `2026-09-12 14:03` in the reader's own zone, or `-` for Gitea's "unset"
/// sentinel.
///
/// Local rather than UTC because the reader is a person deciding whether something happened this
/// morning, and `git log` sets that expectation.
pub fn when(t: Option<gitea_core::types::Timestamp>) -> String {
    when_in(t, &jiff::tz::TimeZone::system())
}

/// [`when`], with the zone named.
///
/// Split out so the formatting is testable: a test that went through [`when`] would assert a
/// different string on a developer's machine than in CI, which is how a snapshot becomes something
/// people re-accept without reading.
pub fn when_in(t: Option<gitea_core::types::Timestamp>, tz: &jiff::tz::TimeZone) -> String {
    match t {
        Some(ts) if !ts.is_unset() => {
            let z = ts.as_jiff().to_zoned(tz.clone());
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                z.year(),
                z.month(),
                z.day(),
                z.hour(),
                z.minute()
            )
        }
        _ => "-".to_owned(),
    }
}

// -------------------------------------------------------------------------------- interaction

/// Ask for a secret, echoing nothing.
pub fn ask_secret(rt: &Runtime, question: &str, flag: &str) -> Result<String> {
    if !crate::cmd::support::can_prompt(rt) {
        return Err(usage(format!("{question}; pass {flag}")));
    }
    use crate::cmd::support::interact::{Needed, secret};
    secret(Needed::Flag(flag), question)
}

/// Test scaffolding shared by the seven groups' unit tests.
///
/// A `#[cfg(test)]` module rather than a `tests/` file, because everything worth testing here is
/// crate-private: the renderers take `&Term` and the fetchers take `&Api`, and an integration test
/// would only be able to reach them by widening their visibility for no other reason.
#[cfg(test)]
pub mod testing {
    pub use crate::cmd::support::testing::{as_json, emitted, listed, method, one_page, term};

    /// An `Api` over a fake transport, at the base this wave's snapshots name.
    pub fn api(
        fake: std::sync::Arc<gitea_core::http::transport::FakeTransport>,
    ) -> gitea_client::Api {
        crate::cmd::support::testing::api_at(crate::cmd::support::testing::EXAMPLE, fake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_value_becomes_a_dash_so_a_column_never_collapses() {
        assert_eq!(dash(""), "-");
        assert_eq!(dash("   "), "-");
        assert_eq!(dash("main"), "main");
    }

    /// Bug this prevents: rendering Gitea's "unset" sentinel — Go's zero time, or the unix
    /// epoch — as `0001-01-01` or `1970-01-01` in a column.
    #[test]
    fn an_unset_timestamp_renders_as_a_dash() {
        assert_eq!(when(None), "-");
        assert_eq!(when(Some(gitea_core::types::Timestamp::default())), "-");
        // Go's zero time, which is what Gitea actually sends for an unset field.
        let go_zero = gitea_core::types::Timestamp::from_jiff(
            "0001-01-01T00:00:00Z".parse().expect("a valid instant"),
        );
        assert_eq!(when(Some(go_zero)), "-");
    }

    /// Pinned in UTC, because the point is the *format* and going through the system zone would
    /// make the assertion depend on where it runs.
    #[test]
    fn a_real_timestamp_is_rendered_to_the_minute() {
        let ts = gitea_core::types::Timestamp::from_jiff(
            "2026-09-10T09:15:42Z".parse().expect("a valid instant"),
        );
        assert_eq!(when_in(Some(ts), &jiff::tz::TimeZone::UTC), "2026-09-10 09:15");
    }
}
