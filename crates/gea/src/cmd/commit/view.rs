//! `gea commit view`.

use clap::Args as ClapArgs;
use gitea_core::error::{Resource, Result};
use gitea_model::Commit;

use super::target;
use crate::args::RevArg;
use crate::cmd::diff_view::sanitize;
use crate::cmd::support::render::{Blank, date};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a commit: author, committer, date, parents, signature, stats, message and files.

REF is a branch, a tag or a commit SHA. Without one, shows the tip of the branch you are on
as the server has it, or of the default branch outside a checkout.

  gea commit view
  gea commit view f36d1a7
  gea commit view v1.2.0 --json files --jq '.files[].filename'
  gea commit view main -w")]
pub struct Args {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    /// Open the commit in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // A typed REF is resolved by the one request below; "here" (and `-w`, which needs the id)
    // is resolved first.
    let (slug, asked) = match (&a.rev, a.web) {
        (Some(rev), false) => (rt.repo(globals)?.slug.clone(), rev.to_string()),
        (rev, _) => {
            let found = target::resolve(rt, globals, &api, rev.as_ref()).await?;
            if a.web {
                return support::Interact::of(rt).open(&target::web_page(rt, &found)?);
            }
            (found.slug, found.sha.to_string())
        }
    };
    let q = gitea_client::query::RepoGetSingleCommitQuery {
        files: Some(true),
        stat: Some(true),
        verification: Some(true),
    };
    let commit = api
        .repo()
        .get_single_commit(&slug.owner, &slug.name, &asked, &q)
        .await
        .map_err(|e| e.retarget_not_found(Resource::Commit, &asked, Some(&slug)))?;
    emit.one_text(&commit, |term| detail(&commit, term))
}

/// The human view: facts, a blank line, the whole message, and the files it touched.
fn detail(c: &Commit, term: &Term) -> String {
    let rc = c.commit.as_ref();
    let person = |u: Option<&gitea_model::CommitUser>, account: Option<&gitea_model::User>| {
        let name = u.map(|u| format!("{} <{}>", u.name, u.email)).unwrap_or_default();
        match account.map(|a| a.login.as_str()).filter(|l| !l.is_empty()) {
            Some(login) => format!("{name} (@{login})"),
            None => name,
        }
    };
    let parents: Vec<&str> = c
        .parents
        .iter()
        .map(|p| gitea_core::types::sha::abbreviate(&p.sha, gitea_core::types::CommitSha::SHORT))
        .collect();
    let mut facts = Table::new(term);
    facts.row(["commit".to_owned(), c.sha.clone()]);
    facts.row([
        "author".to_owned(),
        sanitize(&person(rc.and_then(|r| r.author.as_ref()), c.author.as_ref()), false),
    ]);
    facts.row([
        "committer".to_owned(),
        sanitize(&person(rc.and_then(|r| r.committer.as_ref()), c.committer.as_ref()), false),
    ]);
    facts.row(["date".to_owned(), date(c.created.as_ref(), Blank::Dash)]);
    facts.row(["parents".to_owned(), parents.join(" ")]);
    facts.row(["signature".to_owned(), signature(rc.and_then(|r| r.verification.as_ref()))]);
    if let Some(s) = &c.stats {
        facts.row(["stats".to_owned(), format!("+{} -{}", s.additions, s.deletions)]);
    }
    let mut out = facts.render_to_string();
    let message = rc.map_or("", |r| r.message.as_str()).trim_end();
    if !message.is_empty() {
        out.push('\n');
        out.push_str(&sanitize(message, false));
        out.push('\n');
    }
    if !c.files.is_empty() {
        let mut files = Table::new(term);
        files.headers(["STATUS", "FILE"]);
        for f in &c.files {
            files.row([f.status.clone(), sanitize(&f.filename, false)]);
        }
        out.push('\n');
        out.push_str(&files.render_to_string());
    }
    out
}

/// `verified (gpg key …)`, `unsigned`, or `not verified: <reason>`.
fn signature(v: Option<&gitea_model::PayloadCommitVerification>) -> String {
    match v {
        Some(v) if v.verified => match v.signer.as_ref().map(|s| s.name.as_str()) {
            Some(name) if !name.is_empty() => format!("verified, signed by {name}"),
            _ => "verified".to_owned(),
        },
        Some(v) if v.signature.is_empty() => "unsigned".to_owned(),
        Some(v) => format!("not verified: {}", v.reason),
        None => "unknown".to_owned(),
    }
}
