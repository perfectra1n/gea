//! A change's diff or patch as the server's bytes, hand-written beside the generated methods.
//!
//! The generated `download_commit_diff_or_patch` and `download_pull_diff_or_patch` answer a
//! `String`, decoded lossily ([`crate::text`]): fine for showing a diff, wrong for a patch someone
//! will `git am`, where a file in Latin-1 or Shift-JIS comes back with U+FFFD in place of its
//! bytes and no longer applies. These two send the same requests (same routes, scope and
//! `Accept`) through the same [`Client`](gitea_core::http::Client), so authentication, TLS, dry
//! run and redaction are unchanged, and answer the body exactly as it arrived.

use gitea_core::Result;
use gitea_core::http::{Accept, Request, encode};

use crate::Api;

impl Api {
    /// `GET /repos/{owner}/{repo}/git/commits/{sha}.{diffType}`, as bytes.
    pub async fn commit_diff_bytes(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
        diff_type: &str,
    ) -> Result<Vec<u8>> {
        let req = Request::get(format!(
            "/repos/{}/{}/git/commits/{}.{}",
            encode::seg(owner)?,
            encode::seg(repo)?,
            encode::seg(sha)?,
            encode::seg(diff_type)?
        ))
        .scope("read:repository")
        .accept(Accept::Text);
        crate::body_bytes(self.client(), req).await
    }

    /// `GET /repos/{owner}/{repo}/pulls/{index}.{diffType}`, as bytes.
    pub async fn pull_diff_bytes(
        &self,
        owner: &str,
        repo: &str,
        index: i64,
        diff_type: &str,
        query: &crate::query::RepoDownloadPullDiffOrPatchQuery,
    ) -> Result<Vec<u8>> {
        let req = query.apply(
            Request::get(format!(
                "/repos/{}/{}/pulls/{}.{}",
                encode::seg(owner)?,
                encode::seg(repo)?,
                index,
                encode::seg(diff_type)?
            ))
            .scope("read:repository")
            .accept(Accept::Text),
        );
        crate::body_bytes(self.client(), req).await
    }
}
