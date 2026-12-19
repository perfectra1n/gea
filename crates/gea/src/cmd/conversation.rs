//! What an issue and a pull request share beyond their own routes: being pinned.
//!
//! Gitea pins both through the issue routes (`POST`/`DELETE /issues/{index}/pin`,
//! `PATCH /issues/{index}/pin/{position}`), a pull request addressed by its number, so nothing
//! here asks which kind it is. `gea issue pin` and `gea pr pin` are one read-then-write.

use gitea_client::Api;
use gitea_core::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_model::Issue;

use crate::cmd::support;

/// Whether [`pin`] found the conversation pinned already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pinning {
    /// It was not pinned, and now is.
    Pinned,
    /// It was pinned before; only a `--position` moved it, if one was given.
    AlreadyPinned,
}

/// `--position` counts from 1. Checked before anything is sent: a `--position 0` refused *after*
/// the pin left the conversation pinned, with exit 2, which every user reads as "nothing
/// happened".
pub fn check_position(position: Option<i64>) -> Result<()> {
    match position {
        Some(position) if position < 1 => Err(support::usage("--position counts from 1")),
        Some(_) | None => Ok(()),
    }
}

/// Pin `index` of `slug` (an issue or a pull request), at `position` when one is given, and
/// answer with it as it is afterwards.
///
/// Pinning something already pinned is a 400 from Gitea, and `pin 42 --position 1` on an
/// already-pinned conversation is a reasonable thing to type, so one read decides whether to pin
/// first. Both writes answer with no body, so a `pin_order` that reflects them comes from a fresh
/// read; when nothing was written the conversation in hand is the current one.
pub async fn pin(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    position: Option<i64>,
) -> Result<(Issue, Pinning)> {
    let (owner, name) = (&slug.owner, &slug.name);
    let issue = api.issue().get_issue(owner, name, index.get()).await?;
    let pinning = if issue.pin_order == 0 { Pinning::Pinned } else { Pinning::AlreadyPinned };
    if pinning == Pinning::Pinned {
        api.issue().pin_issue(owner, name, index.get()).await?;
    }
    if let Some(position) = position {
        api.issue().move_issue_pin(owner, name, index.get(), position).await?;
    }
    let wrote = pinning == Pinning::Pinned || position.is_some();
    let issue = if wrote { api.issue().get_issue(owner, name, index.get()).await? } else { issue };
    Ok((issue, pinning))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    const ROUTE: &str = "/api/v1/repos/o/r/issues/5";

    fn serving(pin_order: i64) -> Arc<gitea_core::http::FakeTransport> {
        let issue = format!(r#"{{"number":5,"title":"t","pin_order":{pin_order}}}"#);
        let fake = testing::on(testing::transport(), "GET", ROUTE, Canned::json(200, issue));
        let fake = testing::on(fake, "POST", &format!("{ROUTE}/pin"), testing::empty());
        Arc::new(testing::on(fake, "PATCH", &format!("{ROUTE}/pin/2"), testing::empty()))
    }

    #[tokio::test]
    async fn an_unpinned_conversation_is_pinned_then_read_again() {
        let fake = serving(0);
        let api = testing::api(fake.clone());
        let (_, pinning) =
            pin(&api, &RepoSlug::new("o", "r"), IssueIndex::new(5), None).await.unwrap();
        assert_eq!(pinning, Pinning::Pinned);
        assert_eq!(testing::calls(&fake, "POST", &format!("{ROUTE}/pin")).len(), 1);
        assert_eq!(testing::calls(&fake, "GET", ROUTE).len(), 2, "read, write, read again");
    }

    /// Gitea answers a pin of a pinned conversation with a 400; it is moved, or left alone.
    #[tokio::test]
    async fn a_pinned_conversation_is_only_moved_and_never_pinned_twice() {
        let fake = serving(3);
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("o", "r");
        let (_, pinning) = pin(&api, &slug, IssueIndex::new(5), None).await.unwrap();
        assert_eq!(pinning, Pinning::AlreadyPinned);
        assert_eq!(fake.call_count(), 1, "one read, nothing written, nothing re-read");
        pin(&api, &slug, IssueIndex::new(5), Some(2)).await.unwrap();
        assert!(testing::calls(&fake, "POST", &format!("{ROUTE}/pin")).is_empty());
        assert_eq!(testing::calls(&fake, "PATCH", &format!("{ROUTE}/pin/2")).len(), 1);
    }

    #[test]
    fn position_counts_from_one() {
        assert!(check_position(Some(0)).is_err());
        assert!(check_position(Some(1)).is_ok());
        assert!(check_position(None).is_ok());
    }
}
