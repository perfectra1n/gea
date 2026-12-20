//! `gea commit compare`.

use clap::Args as ClapArgs;
use gitea_core::error::Result;
use gitea_core::http::encode;

use gitea_client::Api;
use gitea_core::types::RepoSlug;

use crate::args::RevArg;
use crate::cmd::support::{self, Emit, resolve, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the commits HEAD has that BASE has not, counted from their merge base.

Give the two refs as BASE...HEAD (three dots, as Gitea's compare page does) or as two
arguments. Two dots are refused: Gitea always compares from the merge base. HEAD may be a
fork's ref, as OWNER:REF or OWNER/REPO:REF.

  gea commit compare main...feature
  gea commit compare v1.1.0 v1.2.0
  gea commit compare main...feature --json total_commits
  gea commit compare main...feature -w
  gea commit compare main...alice:fix-typo")]
pub struct Args {
    /// BASE...HEAD, or BASE and HEAD as two arguments
    #[arg(value_name = "BASE...HEAD", num_args = 1..=2, required = true)]
    pub refs: Vec<String>,

    /// Open the comparison in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

/// The two sides of a comparison, parsed before the runtime starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareSpec {
    /// What HEAD is compared against: a ref of this repository.
    pub base: RevArg,
    /// What has the commits being listed: a ref here or of a fork.
    pub head: Head,
}

/// The HEAD side of a comparison: a ref of this repository, or `owner:ref` / `owner/repo:ref` for
/// a fork's, which is how Gitea's compare route and page name one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// `owner` or `owner/repo`, for a fork's ref.
    pub fork: Option<String>,
    /// The ref.
    pub rev: RevArg,
}

impl Head {
    fn parse(s: &str) -> Result<Self> {
        let Some((fork, rev)) = s.split_once(':') else {
            return Ok(Self {
                fork: None,
                rev: s.parse::<RevArg>().map_err(gitea_core::Error::from)?,
            });
        };
        let parts: Vec<&str> = fork.split('/').collect();
        let named = parts.len() <= 2
            && parts.iter().all(|p| {
                !p.is_empty()
                    && !p.starts_with('-')
                    && !p.chars().any(|c| c.is_whitespace() || c.is_control())
            });
        if !named {
            return Err(usage(format!(
                "{s} names no fork; a fork's ref is OWNER:REF or OWNER/REPO:REF"
            )));
        }
        Ok(Self {
            fork: Some(fork.to_owned()),
            rev: rev.parse::<RevArg>().map_err(gitea_core::Error::from)?,
        })
    }

    /// The side as the compare page's path takes it: each part path-encoded, `/` and `:` kept.
    /// A part that is or holds a `.` or `..` segment is refused ([`encode::path_like`]).
    fn path(&self) -> Result<String> {
        let rev = encode::path_like(self.rev.as_str())?;
        Ok(match &self.fork {
            Some(fork) => format!("{}:{rev}", encode::path_like(fork)?),
            None => rev.into_owned(),
        })
    }
}

impl std::fmt::Display for Head {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.fork {
            Some(fork) => write!(f, "{fork}:{}", self.rev),
            None => write!(f, "{}", self.rev),
        }
    }
}

impl CompareSpec {
    /// `["BASE...HEAD"]` or `["BASE", "HEAD"]`. `BASE..HEAD` is a usage error naming the
    /// three-dot form, because Gitea has no two-dot comparison and silently giving the three-dot
    /// answer to a two-dot question is how a review misses commits.
    ///
    /// Each side is one ref: a side holding `..` is a range, not a ref, and is refused in either
    /// form, as is a spec with more than one `...`, which has no single reading.
    pub fn parse(refs: &[String]) -> Result<Self> {
        let range = |s: &str| -> Result<()> {
            if s.contains("..") {
                return Err(usage(format!(
                    "{s} is a range, not a ref; pass BASE...HEAD with one ref on each side"
                )));
            }
            Ok(())
        };
        let base = |s: &str| -> Result<RevArg> {
            range(s)?;
            s.parse::<RevArg>().map_err(gitea_core::Error::from)
        };
        let head = |s: &str| -> Result<Head> {
            range(s)?;
            Head::parse(s)
        };
        match refs {
            [one] => {
                if one.matches("...").count() > 1 {
                    return Err(usage(format!(
                        "{one} has more than one `...`; pass BASE...HEAD, or BASE and HEAD"
                    )));
                }
                if let Some((b, h)) = one.split_once("...") {
                    return Ok(Self { base: base(b)?, head: head(h)? });
                }
                if one.contains("..") {
                    return Err(usage(format!(
                        "{one} is a two-dot range; use BASE...HEAD, because Gitea compares from \
                         the merge base"
                    )));
                }
                Err(usage(format!("{one} is one ref; pass BASE...HEAD, or BASE and HEAD")))
            }
            [b, h] => Ok(Self { base: base(b)?, head: head(h)? }),
            _ => Err(usage("pass BASE...HEAD, or BASE and HEAD")),
        }
    }

    /// The `{basehead}` the compare route and page take: `BASE...HEAD`.
    pub fn basehead(&self) -> String {
        format!("{}...{}", self.base, self.head)
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &Args,
    spec: &CompareSpec,
    emit: &mut Emit,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    if a.web {
        // The page wants a branch's `/` as it is, like `pr create`'s compare link.
        let tail = format!("{}...{}", encode::path_like(spec.base.as_str())?, spec.head.path()?);
        let url = support::WebUrl::root(rt).repo(&slug)?.segment("compare")?.path(&tail);
        return support::Interact::of(rt).open(&url);
    }
    let api = support::api(rt);
    let q = gitea_client::query::RepoCompareDiffQuery {
        files: Some(false),
        verification: Some(false),
        ..Default::default()
    };
    let compared =
        match api.repo().compare_diff(&slug.owner, &slug.name, &spec.basehead(), &q).await {
            Ok(compared) => compared,
            Err(e) if resolve::is_missing(&e) => {
                return Err(missing_side(&api, &slug, spec, e).await);
            }
            Err(e) => return Err(e),
        };
    let term = *rt.term();
    if !emit.machine() {
        match compared.total_commits {
            0 => support::note(
                &term,
                &format!("{} has no commits that {} has not", spec.head, spec.base),
            ),
            n => support::note(
                &term,
                &format!(
                    "{n} commit{} in {} that {} has not",
                    support::plural_s(u64::try_from(n).unwrap_or_default()),
                    spec.head,
                    spec.base
                ),
            ),
        }
    }
    emit.one_text(&compared, |term| {
        let mut table = crate::output::Table::new(term);
        if !compared.commits.is_empty() {
            super::table(&mut table, &compared.commits);
        }
        table.render_to_string()
    })
}

/// The error for a comparison the server could not find: the side that does not exist, named as
/// typed (BASE first), or the server's own answer when both sides exist.
async fn missing_side(
    api: &Api,
    slug: &RepoSlug,
    spec: &CompareSpec,
    e: gitea_core::Error,
) -> gitea_core::Error {
    // A fork's ref lives in the fork, which this repository cannot look it up in.
    let here = [Some(&spec.base), spec.head.fork.is_none().then_some(&spec.head.rev)];
    for side in here.into_iter().flatten() {
        if let Err(missing) = resolve::commit_of(api, slug, side).await
            && resolve::is_missing(&missing)
        {
            return missing;
        }
    }
    e
}
