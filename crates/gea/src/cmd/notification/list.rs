//! `gea notification list`.

use clap::Args as ClapArgs;
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::ids::NotificationId;
use gitea_model::NotificationThread;

use super::mark_each;
use crate::args::ThreadState;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Include read and pinned threads, not just unread ones
    #[arg(short = 'a', long)]
    pub all: bool,
    /// Only threads in this state; repeatable
    #[arg(short = 's', long = "state", value_name = "STATE", value_enum)]
    pub states: Vec<ThreadState>,
    /// Mark everything that was listed as read, once it has been printed
    #[arg(long = "mark-read")]
    pub mark_read: bool,
}

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let window = support::Window::new(None, globals);
    let states = status_types(args);

    // `globals.repo` is read directly rather than through `rt.repo()`: `Some` here means the user
    // *typed* `-R`, and asking the resolver would also silently narrow the inbox for anyone who
    // happens to be inside a checkout.
    let threads: Vec<NotificationThread> = match &globals.repo {
        Some(r) => {
            let q = query::NotifyGetRepoListQuery {
                all: Some(args.all),
                status_types: states.clone(),
                ..Default::default()
            };
            window.drain(api.notify().get_repo_list(&r.slug.owner, &r.slug.name, &q)).await?
        }
        None => {
            let q = query::NotifyGetListQuery {
                all: Some(args.all),
                status_types: states.clone(),
                ..Default::default()
            };
            window.drain(api.notify().get_list(&q)).await?
        }
    };

    emit.list_value(
        support::to_value(&threads)?,
        threads.len(),
        Shown::truncated("notifications"),
        |t| {
            t.headers(["ID", "STATE", "REPOSITORY", "TYPE", "SUBJECT", "UPDATED"]);
            for n in &threads {
                t.row([
                    n.id.to_string(),
                    ThreadState::from(n).to_string(),
                    n.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
                    n.subject.as_ref().map(|s| s.r#type.as_str().to_owned()).unwrap_or_default(),
                    n.subject.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
                    support::render::ago(n.updated_at.as_ref(), Blank::Empty),
                ]);
            }
        },
    )?;

    if args.mark_read {
        // After printing, and one thread at a time by id: `PUT /notifications` would also mark
        // threads that arrived *between* the listing and now, which is exactly how a notification
        // is lost. Only what the user just saw is marked.
        //
        // Concurrently, but still one PATCH per listed id, so that guarantee is untouched — the
        // set of threads is still exactly the set that was printed. A default listing is 30
        // threads, and 30 serial round trips against a self-hosted instance across a WAN is the
        // whole cost of the flag.
        //
        // `buffered`, never `buffer_unordered`: with the unordered form the error that surfaces is
        // whichever request *finished* first, which is nondeterministic run to run. `buffered`
        // yields in input order, so the reported failure is the first listed thread that refused —
        // the same one the sequential loop reported.
        mark_each(api, threads.iter().map(|n| NotificationId::new(n.id)), ThreadState::Read)
            .await?;
        support::note(rt.term(), &format!("marked {} thread(s) read", threads.len()));
    }
    Ok(())
}

/// `-s/--state` wins over `-a/--all`, and `--all` means "every state".
pub(super) fn status_types(args: &ListArgs) -> Vec<String> {
    let states: &[ThreadState] = if !args.states.is_empty() {
        &args.states
    } else if args.all {
        &[ThreadState::Unread, ThreadState::Read, ThreadState::Pinned]
    } else {
        // Gitea's own default, spelled out so the request says what it means.
        &[ThreadState::Unread]
    };
    states.iter().map(|s| s.as_str().to_owned()).collect()
}
