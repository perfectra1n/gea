//! Locking a conversation, for `gea issue lock`/`unlock` and `gea pr lock`/`unlock`.
//!
//! Gitea serves both through the issue routes (`PUT`/`DELETE /issues/{index}/lock`), with a pull
//! request addressed by its number, so this module takes an [`Issue`] and never asks which kind
//! it is: a pull request's caller reads it with `get_issue(pr.number)` and hands it over.
//!
//! Neither verb needs `--yes`: each is undone by the other.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_model::{Issue, LockIssueOption};

use super::shared::{self, Outcome};
use crate::args::{LockReason, open_enum};
use crate::cmd::support;

/// `-r/--reason`, shared by `issue lock` and `pr lock`.
#[derive(Debug, Default, ClapArgs)]
pub struct ReasonArg {
    /// Why, shown on the conversation: too-heated, off-topic, resolved, spam, or your own words
    #[arg(
        short = 'r',
        long,
        value_name = "REASON",
        value_parser = open_enum::<LockReason>(),
        hide_possible_values = true
    )]
    pub reason: Option<LockReason>,
}

/// What to do to the conversation.
#[derive(Debug, Clone, Copy)]
pub enum Change<'a> {
    /// Lock it, giving this reason if any.
    Lock(Option<&'a LockReason>),
    Unlock,
}

impl Change<'_> {
    /// Whether the conversation is locked once this change is made.
    fn locks(self) -> bool {
        match self {
            Self::Lock(_) => true,
            Self::Unlock => false,
        }
    }
}

/// Make `change` to `issue` (an issue or a pull request) in `slug`, and answer with it as it is
/// afterwards, and whether it changed.
///
/// One already in the wanted state is left alone and returned as it is: the user asked for a
/// state and it has it. A reason given for a locked conversation is not sent, and a note says so:
/// Gitea answers a second lock with success and keeps the first reason (measured,
/// `live_issues::a_pull_request_locks_unlocks_and_shows_its_timeline`). Both routes answer with
/// no body, so a change is followed by a read.
pub async fn apply(
    api: &Api,
    slug: &RepoSlug,
    issue: Issue,
    change: Change<'_>,
) -> Result<Outcome> {
    let n = issue.number;
    if issue.is_locked == change.locks() {
        if let Change::Lock(Some(_)) = change {
            support::warn(&format!(
                "#{n} is already locked, so its reason was not changed: Gitea keeps the reason a \
                 conversation was locked with; unlock it and lock it again to give another"
            ));
        }
        return Ok(Outcome::already(issue));
    }
    let (owner, name, index) = (&slug.owner, &slug.name, n.get());
    match change {
        Change::Lock(reason) => {
            let option = LockIssueOption { lock_reason: reason.map(|r| r.as_gitea().to_owned()) };
            api.issue().lock_issue(owner, name, index, &option).await?;
        }
        Change::Unlock => api.issue().unlock_issue(owner, name, index).await?,
    }
    // The change is made: a read that fails now must not report it as failed, or a re-run is
    // told "already locked" about a target the first run called a failure. The issue is shown
    // as it was read before, in its new state.
    match shared::get_issue(api, slug, n).await {
        Ok(now) => Ok(Outcome::changed(now)),
        Err(e) => {
            support::warn(&format!(
                "#{n} was changed, but reading it back failed: {}",
                gitea_core::error::render::error_line(&e)
            ));
            Ok(Outcome::changed(Issue { is_locked: change.locks(), ..issue }))
        }
    }
}
