//! State filters and sort orders.

use std::fmt;

use clap::ValueEnum;
use serde::Serialize;

/// Which items a list shows: `open` (the default), `closed`, or `all`.
///
/// The variants carry no doc comments on purpose: clap would print them as a "Possible values"
/// list in `--help`, where every list flag shows a one-line `[possible values: ..]` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum StateFilter {
    #[default]
    Open,
    Closed,
    All,
}

impl StateFilter {
    /// The `state` query value Gitea's list endpoints take.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

impl fmt::Display for StateFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_query())
    }
}

/// The state an issue, pull request or milestone can be set to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenClosed {
    Open,
    Closed,
}

impl OpenClosed {
    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl fmt::Display for OpenClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A filter that names one state converts to it; `all` does not, since nothing can be set to it.
impl TryFrom<StateFilter> for OpenClosed {
    type Error = StateFilter;

    fn try_from(filter: StateFilter) -> Result<Self, Self::Error> {
        match filter {
            StateFilter::Open => Ok(Self::Open),
            StateFilter::Closed => Ok(Self::Closed),
            StateFilter::All => Err(filter),
        }
    }
}

/// Ascending or descending, as a search endpoint's `order` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SortOrder {
    Asc,
    Desc,
}

impl SortOrder {
    /// The `order` query value.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a variant whose clap name and wire value drift apart, so the flag
    /// accepts one word and the request sends another.
    #[test]
    fn clap_names_are_the_wire_values() {
        for v in StateFilter::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_query()));
        }
        for v in OpenClosed::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_str()));
            assert_eq!(serde_json::to_value(v).ok(), Some(serde_json::json!(v.as_str())));
        }
        for v in SortOrder::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_query()));
        }
    }

    #[test]
    fn only_a_single_state_converts_to_one_to_set() {
        assert_eq!(OpenClosed::try_from(StateFilter::Open), Ok(OpenClosed::Open));
        assert_eq!(OpenClosed::try_from(StateFilter::Closed), Ok(OpenClosed::Closed));
        assert_eq!(OpenClosed::try_from(StateFilter::All), Err(StateFilter::All));
    }

    /// The flag is as strict as the string list it replaced.
    #[test]
    fn an_unknown_state_is_still_rejected() {
        assert!(StateFilter::from_str("merged", false).is_err());
        assert!(SortOrder::from_str("up", false).is_err());
    }
}
