//! Who an allow-list or a review request names: a user, or a team of an organization.

use std::fmt;
use std::str::FromStr;

use super::{Refusal, UserArg};

/// A user (`alice`, `@me`) or a team (`acme/release`) in an allow-list or a review request.
///
/// One `/` makes a team: `ORG/TEAM`, both halves non-empty. Gitea's logins cannot hold a `/`, so
/// the two never overlap. Whether the team belongs to the organization that owns the repository
/// is the server's question, asked before any write (`cmd::protection::check_teams`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// A user, `@me` included.
    User(UserArg),
    /// A team, as `ORG/TEAM`.
    Team(TeamRef),
}

/// A team named as `ORG/TEAM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRef {
    /// `ORG/TEAM` as typed.
    full: String,
    /// Where the `/` is.
    slash: usize,
}

impl TeamRef {
    /// The organization.
    pub fn org(&self) -> &str {
        &self.full[..self.slash]
    }

    /// The team's name within it, which is what Gitea's allow-lists hold.
    pub fn team(&self) -> &str {
        &self.full[self.slash + 1..]
    }
}

impl Principal {
    /// The users and the teams of `list`, in order.
    pub fn split(list: &[Principal]) -> (Vec<&UserArg>, Vec<&TeamRef>) {
        let mut users = Vec::new();
        let mut teams = Vec::new();
        for p in list {
            match p {
                Self::User(u) => users.push(u),
                Self::Team(t) => teams.push(t),
            }
        }
        (users, teams)
    }
}

impl FromStr for Principal {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        if raw.trim().is_empty() {
            return Err(Refusal::new("the user or team is empty; pass USER or ORG/TEAM"));
        }
        let Some(slash) = raw.find('/') else {
            let Ok(user) = raw.parse::<UserArg>();
            return Ok(Self::User(user));
        };
        TeamRef::split(raw, slash).map(Self::Team).ok_or_else(|| {
            Refusal::new(format!(
                "{raw:?} is neither USER nor ORG/TEAM; a team is its organization, one '/', and \
                 its name"
            ))
        })
    }
}

impl TeamRef {
    /// `raw` as `ORG/TEAM` with its `/` at `slash`, when both halves are non-empty and the team
    /// holds no further `/`.
    fn split(raw: &str, slash: usize) -> Option<Self> {
        let (org, team) = (&raw[..slash], &raw[slash + 1..]);
        (!org.is_empty() && !team.is_empty() && !team.contains('/'))
            .then(|| Self { full: raw.to_owned(), slash })
    }
}

/// A team on its own (`--team ORG/TEAM`), where a user is not an answer.
impl FromStr for TeamRef {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        raw.find('/').and_then(|slash| Self::split(raw, slash)).ok_or_else(|| {
            Refusal::new(format!(
                "{raw:?} is not ORG/TEAM; a team is its organization, one '/', and its name"
            ))
        })
    }
}

impl AsRef<str> for Principal {
    /// As typed: `@me`, `alice`, `acme/release`.
    fn as_ref(&self) -> &str {
        match self {
            Self::User(u) => u.as_ref(),
            Self::Team(t) => &t.full,
        }
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_ref())
    }
}

impl fmt::Display for TeamRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_parses_user_me_and_org_team_and_refuses_half_teams() {
        assert_eq!(
            "alice".parse::<Principal>().ok(),
            Some(Principal::User(UserArg::Login("alice".into())))
        );
        assert_eq!("@me".parse::<Principal>().ok(), Some(Principal::User(UserArg::Me)));
        let Ok(Principal::Team(team)) = "acme/release".parse::<Principal>() else {
            panic!("a team")
        };
        assert_eq!(
            (team.org(), team.team(), team.to_string().as_str()),
            ("acme", "release", "acme/release")
        );
        for bad in ["acme/", "/t", "a/b/c", "", "  ", "/"] {
            let err = gitea_core::Error::from(bad.parse::<Principal>().expect_err(bad));
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
    }

    #[test]
    fn team_ref_is_org_slash_team() {
        let t: TeamRef = "acme/core".parse().unwrap();
        assert_eq!((t.org(), t.team(), t.to_string().as_str()), ("acme", "core", "acme/core"));
        for bad in ["acme", "acme/", "/core", "a/b/c", ""] {
            assert!(bad.parse::<TeamRef>().is_err(), "{bad}");
        }
    }

    #[test]
    fn split_keeps_users_and_teams_apart_in_order() {
        let list: Vec<Principal> =
            ["a", "o/t1", "@me", "o/t2"].iter().map(|s| s.parse().expect(s)).collect();
        let (users, teams) = Principal::split(&list);
        assert_eq!(users.iter().map(|u| u.to_string()).collect::<Vec<_>>(), ["a", "@me"]);
        assert_eq!(teams.iter().map(|t| t.team()).collect::<Vec<_>>(), ["t1", "t2"]);
    }
}
