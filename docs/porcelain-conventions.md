# Porcelain conventions

Layer 3 is the hand-written, `gh`-shaped surface. Layer 2 (`gea raw`) already reaches every endpoint, so layer 3 exists **only** to be nicer than layer 2 for things people do daily. A porcelain command that is merely a renamed `gea raw` call is not worth its maintenance.

These rules exist so that commands written by different people at different times feel like one tool. Where a rule seems arbitrary, it is usually copying `gh` deliberately, because transferable muscle memory is the whole reason this project is shaped like `gh`.

## What earns a porcelain command

At least one of:

- **Context inference** — resolves the repository, the current branch, or the current user, so the user types less than the API requires.
- **Multi-call orchestration** — one command that is several API calls (`pr create --fill` reads commits; `repo fork --clone` forks then clones then renames remotes).
- **Interactive fallback** — prompts when a required value is missing and stdin is a terminal.
- **Human rendering** — a table or detail view materially better than pretty-printed JSON.

If a command does none of these, leave it to `gea raw` and say so in the group's `--help`.

## Building a command

Every leaf is the same handful of steps on the same shared modules. Write it this way and `--json`, `--csv`, `--output`, `--dry-run`, `--no-input`, `--page` and `GEA_ERROR_FORMAT` work without the leaf mentioning them.

### The skeleton

```rust
pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // 1. Output flags, before anything else: a bare `--json` lists the fields here and the
    //    command stops, with no host, no token and no request. A bad `--jq` is exit 2 here.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    // 2. Checks that need no runtime (a `SetEdit` pair, a parsed `-f key=value`), so a
    //    contradiction is a usage error before any credential lookup.
    // 3. One runtime, one `Api`, one bound `Emit`. `support::in_runtime(globals, emit, ..)` is
    //    exactly these lines, for a group with nothing to capture between 1 and 3.
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let mut emit = emit.bind(rt.term());
        match &args.command {
            Cmd::Close(a) => close(&rt, &api, &mut emit, globals, a).await,
            // … one arm per subcommand, no `_ =>`
        }
    })
}

async fn close(rt: &Runtime, api: &Api, emit: &mut Emit, globals: &GlobalOpts, a: &CloseArgs) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    // 4. Resolve. Flags arrive typed (`IssueIndex`, `StateFilter`, `UserArg`, …); names become
    //    ids through `support::resolve`. Close, reopen and delete check every target first.
    let plan = Plan::resolve(&a.numbers, async |n: &IssueIndex| {
        api.issue().get_issue(&slug.owner, &slug.name, n.get()).await
    })
    .await?;
    // 5. Ask: one confirmation for every target, refused naming `--yes` when nobody can answer.
    plan.confirm(a.yes, |issue| format!("close issue #{}", issue.number))?;
    // 6. Act, and print each result through the one `Emit`. A failure is an `Error`, returned.
    plan.run(async |issue| {
        let closed = api.issue().edit_issue(&slug.owner, &slug.name, issue.number, &CLOSE).await?;
        emit.one_text(&closed, |_| format!("Closed issue #{}\n", closed.number))
    })
    .await
}
```

A leaf that edits text opens the editor between 4 and 6 (`BodyOpts::resolve`, or `Interact::of(rt).edit(seed, Ext::Markdown)`); a `-w/--web` leaf builds a `WebUrl` and hands it to `Interact::open` instead of acting. A list replaces 4–6 with `support::fetch` and `emit.list`.

### Need X, use Y

| Need | Use |
| --- | --- |
| `--json` fields | `FieldTable::Op("opId")` or `Model(FIELDS_…)`; `Local` only for a document `gea` computes; `None`/`Prose`/`Ignored` to refuse or skip |
| Print a result | `Emit::one` / `one_text` / `detail` (one object), `list` / `list_value` (a collection, with `Shown::counted` or `Shown::truncated`), `line` (one line of prose), `text` (verbatim text), `done` (stderr confirmation) |
| A note or warning | `support::note(term, ..)` (stderr, terminal only), `support::warn(..)` (stderr, always) |
| A list under `-L`, `--limit`, `--paginate`, `--page` | `support::fetch(globals, a.limit, stream, \|p\| ops.x_page(.., p))` → `Fetched::counted(noun)`; `Window::new(..).drain(stream)` with no `_page` twin; `support::pages` for `{data}` / `{total_count}` routes; `support::scan(window, max_scan, judge, fetch)` for an Actions `{total_count}` route at a fixed page size, with a client-side filter (`Scan::{Keep, Skip, Stop}`) and a scan cap: use `pages` for a plain list, `scan` when a client-side filter or a command-local `-L` decides what counts. A route Gitea pages but the spec declares no `page`/`limit` for (runners, artifacts) is requested by hand (`Request::get(..).scope(..).query("page", ..)`) and walked to the end |
| A state flag | `args::StateFilter` (`open`/`closed`/`all`), `OpenClosed`, `PrStateFilter` + `PrState`, `ThreadState` |
| An Actions status | `args::ActionsOutcome` → `RunStatus` / `Conclusion`; `RunStatusFilter` for `--status` |
| A flag whose values the spec enumerates | `value_parser = args::open_enum::<E>()` (passes unknown values through) or `known_enum::<E>()` (rejects them, as `value_parser = [..]` did) |
| A pull request positional | `args::PrSelector` (`PrRef::{Number, Url, Branch}`); a `PrRef::Url` is read only through `url.on(rt.host())?` |
| A user flag that takes `@me` | `args::UserArg`; `UserArg::resolve` / `resolve_or_me`, or `args::resolve_users` for a list (one `GET /user`) |
| A repository argument | `args::RepoArg` + `RepoArg::complete(host, api, DefaultOwner::Me \| Org(..))` |
| Repo, org, user or instance scope | `args::OwnerScope::from_flags(org, mine, global, \|\| repo)` |
| A deadline or a time window | `args::Deadline` (bare date = UTC midnight), `args::DueDay` (an issue's due day, sent as 23:59:59 at UTC+13), `args::TimeBound` (bare date = local midnight) |
| A tracked-time duration | `args::WorkDuration` (`1h25m`); `args::duration::format` to print one |
| A value parser's refusal | `args::Refusal` as the `FromStr::Err`, so clap reports it as a `gea` usage error |
| `--yes` | flatten `args::YesArg`; `support::confirm(a.yes, Action::Fragment("delete webhook 4"))`, or `confirm_typed` for the one action with no undo |
| Close, reopen, delete | `support::targets::Plan::resolve` → `plan.confirm` → `plan.run` |
| A commit id, a colour, an id | `gitea_core::types::{CommitSha, AbbrevSha, HexColor}` and `types::ids::{IssueIndex, IssueId, LabelId, …}` as clap value types |
| Compare two repositories | `RepoSlug::same_repo` (Gitea ignores case) |
| Read a web URL (a pull request, a run, a comment, a status's `target_url`) | `types::InstanceUrl::parse(url, markers, read)`, then `.on(rt.host())?` for its repository and page: a URL on another instance is a usage error |
| Compare two names ignoring case (labels, boards, logins, owners) | `support::resolve::same_name_ci(a, b)`, the one rule (Unicode-aware) `pick`'s `Matching::IgnoreCase` and `Compare::IgnoreCase` apply |
| A label, milestone or team by name | `support::resolve::{label, label_ids, milestone, milestone_id(.., IdFallback::Refuse), team}`; any other name: `resolve::pick(items, name, key, Matching::…)` and `Miss::into_error` |
| The branch to act on | `resolve::current_branch(git, "-H/--head")`, `current_or_default_branch`, `default_branch`; its pull request: `resolve::pr_for_branch` |
| The commit you are on | `resolve::here(git, instead)` → `Here::{Branch, Detached}`; the server's tip of a branch: `resolve::branch_tip`, then `resolve::note_if_local_differs(git, branch, &tip)`; whether the checkout is the repository's: `resolve::from_checkout(&ctx.source)` |
| A short SHA a user typed | `gitea_core::types::AbbrevSha` → `resolve::expand_sha(local, api, slug, &short)` (local `git` only when `from_checkout`); `err.answered_not_found()` for either 404 shape |
| A commit's status checks, exit 0/1/8 | `cmd::status_checks::show(rt, emit, api, Checked { host, slug, sha, subject: CheckSubject::… })`; a summary only: `combined` + `summary`; the parts: `verdict`, `table`, `report`, `finish` |
| A diff, or any text a contributor chose | `cmd::diff_view::render(text, term, allow_escapes)` (defang, then colour); `diff_view::sanitize(text, allow)` for a block (a message); `diff_view::sanitize_line(text, allow)` for a one-line value (a file name, a path, a subject), which shows `\t`, `\n` and `\r` as caret notation too |
| Any revision (`HEAD~2`, a branch, a short or whole SHA) as a whole commit id | `commit::target::revision(git, api, slug, &LocalRev)` (local `git` only when `from_checkout`; `HEAD` and revision syntax are refused unsent when no checkout resolves them, via `LocalRev::on_server`) |
| An Actions run positional | `run::run_ref::RunRef` (id, `#number`, URL), optional where a picker makes sense: `run::pick::run_or_pick(rt, api, slug, given, Pickable::…)` |
| Job logs | flatten `run::LogShape` (`--timestamps`, `--tail`); `log_shape::shape(log, &how, &steps)`, `log_shape::for_terminal(term, text)` before printing; tail a running job with `run::follow::follow_jobs` (the one log-polling loop) |
| An Actions runner by id or name, at a scope | flatten `runner::ScopeArgs` (`--org`, `--user`, `--admin`); `runner::Runners { api, scope }` for every route, `Runners::resolve(&RunnerRef)` |
| A workflow by file, path or display name | `workflow::resolve_file(api, slug, given, ref)`; `workflow::looks_like_file` to pass a file through unresolved |
| Secrets or variables from a dotenv file | `args::parse_dotenv`; `secret::read_env_file(file)` (every name checked first) and `secret::set_each(pairs, set)` |
| Files written to disk | flatten `support::transfer::SaveArgs` (`-D`, `-O`, `--clobber`, `--skip-existing`); `destination(name)` + `proceed(term, &dest)`, then `transfer::Sink::save` (progress bar, binary guard, the defanged "Downloaded" line); a ZIP to unpack: `support::download::unpack_dir` (undo it on a refusal), `spool`, `Unpack::plan` for every archive before any `Unpack::write`; refuse the leaf under `--dry-run` in `cmd::policy::DRY_RUN_REFUSED` |
| A branch, tag or commit to resolve on the server | `args::RevArg` (not classified locally); a new branch or tag name: `args::RefName` (`git check-ref-format`) |
| A user or a team in an allow-list or a review request | `args::Principal` (`USER` \| `ORG/TEAM`, `@me` included); `Principal::split`; `protection::check_teams` before any write; `protection::AllowListEdit::resolve(api, set_edit)` then `.apply(users, teams)` |
| `--x` / `--no-x` | two `bool` fields with `overrides_with` each other, read with `args::Switch::from_flags(on, off).get()` |
| A branch or tag protection rule by name | `protection::RulePattern` (`glob` / `exactly`), `protection::find` / `require(rules, RuleLookup::{LiteralBranch(typed), Pattern(&pattern)}, slug)` over the rule list (`Rule` is implemented for `BranchProtection` and `TagProtection`); only a literal branch name falls back to the escaped rule |
| A table row or detail value the server sent (a name, a subject, a check) | `Table::text_row([...])` and `render::fact(key, value)`, which defang every cell as one line (`output::table::defang_line`: `\t`, `\n`, `\r` too); a whole message or diff printed as a block: `defang_block` (`diff_view::sanitize`); `Table::row` only for a cell styled on purpose |
| A command in a hint that names a branch, tag or rule | `ctx.command_with("branch view", &[name])` (`.flag("--x")` for a constant flag, `.flag_value(..)` for a named value): `RepoContext::command_with` adds `--host <saved name> -R owner/name` and quotes each operand only where a shell would split or expand it |
| `--add-X` / `--remove-X` | `support::SetEdit::new(&add, &remove)`, `.validate(flag, Compare::…)` before the runtime, `.apply(current, ..)` for a replace-only route |
| A title and body | flatten `support::BodyOpts` (`-b`, `-F`, `-e`) and `resolve(rt, seed)`; other flag names: `editor::BodySource` |
| Open the editor | `Interact::of(rt).edit(seed, Ext::Markdown)` (the editor is `interact::EditorCmd`'s choice) |
| `-w/--web` | `Interact::of(rt).open(&WebUrl::root(rt).repo(&slug).segment("issues").segment(&n.to_string()))`; prints the URL in a pipe |
| Ask a question | `support::interact::{ask, ask_with_help, select, ask_yes_no, secret, secret_confirmed}`, each with a `Needed::Flag("--x")` |
| A value from a file, `-` meaning stdin | a `support::FileArg` flag; `value_file::read_value(flag, &file, Shape::…)`; `value_file::one_stdin` when two flags may both be `-`; a value nothing gave, from a pipe: `value_file::read_piped(missing, shape)` |
| A secret, a password | `interact::read_secret(given, &SecretAsk { .., piped, ask: Ask::Once \| Confirmed, in_dry_run: InDryRun::Mask })`: the flag's value, its file, a hidden prompt, a pipe, in that order |
| Table cells | `support::render::{ago, date, local_time, rfc3339, yes_no, state_cell, label_chip, markdown, dash}` |
| Poll until something finishes, `-i/--interval`, `--timeout` | `support::Interval` / `support::Timeout` as the flag types (bare seconds or `5s`, `10m`; `--timeout 0` = no deadline); `Ticker::start(interval, timeout)?` and `ticker.next().await` → `Tick::{Poll, TimedOut}`; `Outage::record(result)?` around each poll; `poll::changes` for `name: before → after` lines; a timed-out wait is `ErrorKind::StillPending { what, waited: ticker.waited(), resume }` (exit 8), its `resume` built with `support::Resume::new(&["run", "watch", id]).switch(..).opt_if(..).interval(..).opt("--timeout", t).on(here)` from the flags actually given: a structured `render::Command`, every value through `Command::flag_value`, carrying the `--host` and `-R` of `here` |
| A usage error | `support::usage(..)`; a missing value that cannot be asked for: `support::missing(flag, what)` |
| A 404 that names what the user typed | `err.retarget_not_found(Resource::…, id, Some(slug))` (`resolve::retarget_missing(err, Resource::…, id, slug)` for either 404 shape); extra advice: `err.with_hint(..)`; a local miss: `support::not_found(Resource::…, id, slug)`; whether the server answered not found: `err.not_found()` (`NotFound::{Object, Unprobed, Repository, Route}`), or its two readings `err.is_not_found()` (object or route) and `err.answered_not_found()` (object, probed or not) — never a match on the `ErrorKind`s of your own |
| Let the user pick a row of a list (`--select`) | flatten `support::select::SelectArg` (`cmd::policy` refuses what it cannot be combined with); `impl Selectable` for the row (its view and follow-up commands); `select::ensure_can_pick(rt)?` before fetching, then `select::pick(rt, &rows, noun, window, select::carry_globals(rt, globals))` inside the runtime, and run the returned `Picked` **after** `in_runtime` returns |
| A field the server makes costly to compute | `emit.selects(field)` (`Triad::selects` under it): ask for it only when machine output will show it |
| A list drained through `Window` by hand | `Shown::paged(window)`, so an empty `--page N` past the end says so |
| A poll loop that timed out inside an outage | `Outage::take_failure()` to report the failure it was riding out, not a success it never saw |
| Whether a pull request is open | `args::PrState::from(&pr).is_open()` |
| A dirty-tree check before moving a branch | `GitCtx::porcelain_status` (always lists untracked files, whatever `status.showUntrackedFiles` says) |
| Steps after a create or edit's main write (boards, links, a push) | `support::follow_ups::FollowUps`: `record(what, retry, result)` each independent step, `fail(what, err)` a read the later steps need, `skip(what, run)` a step that needs a failed one (joined to its retry with `&&`), then `finish()` for `ErrorKind::PartlyDone` (exit 1) |
| Match a glob (paths, status contexts, asset names) | `support::glob::Glob::new(pattern)?.matches(text, Dialect::…)` (`PATH` for paths, `NAME` for one name such as an asset's, `CONTEXT` for a status context as Gitea reads it, where `^` does not negate a class); `glob::is_glob` tells a glob from a name; a `--path`-style argument is `args::PathGlob` |
| A unit test of a whole command line | `testing::run_captured(argv, fake, testing::checkout)`; the group's whole output contract in one snapshot: `testing::output_report`; a fake server: `testing::{transport, on, one_page, calls, body}` |

### Values and secrets from a file or stdin

A flag that names a file takes `support::FileArg` (`-` is stdin) and is read by `value_file::read_value(flag, &file, shape)`. The `Shape` is the flag's documented contract, chosen once: `Verbatim` for a key or signature, `TrimNewline` for a token or value written by `echo`, `FirstLine` for a password (from stdin only that line is read). Stdin is read only from a pipe, so `-` on a terminal is a usage error and never a hang; a value that is not UTF-8, or is empty once shaped, is a usage error naming the flag. A secret goes through `interact::read_secret` instead, which tries the inline value, then the file, then a hidden prompt (`Ask::Confirmed` asks twice and refuses empty), then a pipe, then fails with the caller's `missing` message naming the file flag. Under a dry run of a write it reads nothing and returns the redaction mask, because the request it would travel in is withheld; `InDryRun::Read` is only for a password that authenticates a read the dry run really sends. Nothing else reads `std::io::stdin()` for a value, and a source scan holds the tree to that.

### Watch and follow loops

A loop that polls until something finishes takes `-i/--interval` as `support::Interval` (whole seconds, 1s to 1h, a bare number or the duration grammar) and `--timeout` as `support::Timeout` (only `0` means no deadline: a timeout under a second is raised to one, and `Ticker::start` says so), and sleeps on `support::Ticker`, which runs on `tokio::time` so its tests pause the clock instead of sleeping. Wrap each poll in `Outage::record`: a transient failure (network, timeout, 5xx, rate limit) is ridden out for `OUTAGE_GRACE` with one warning, anything else ends the loop at once. When `ticker.next()` says `Tick::TimedOut`, a loop waiting for a result returns `ErrorKind::StillPending` with the command that resumes the wait (exit 8), as a `render::Command` built with `render::command_with`, so the rendering can add the instance's `--host` among its flags; a loop that only streams events ends with 0. No loop installs a `SIGINT` handler: Ctrl-C ends the process at once, wherever it is, and the shell sees 130. Under `--dry-run`, a watch or follow flag is refused by `cmd::policy` (`--follow` already is; a flag with another id, such as `--watch`, gets its own entry in `DRY_RUN_REFUSED_FLAGS`), and `Ticker::start` refuses a dry run of a write as a backstop; a read-only watch leaf runs as usual.

### Status checks and diffs

A leaf that reports the status checks on a commit does not render them itself: it resolves its subject to a `CommitSha` and calls `cmd::status_checks::show(rt, emit, api, Checked { host, slug, sha, subject })`, which fetches the combined status (a 404 or a repository with no CI is "no checks"), prints the `CHECK STATE AGE DETAILS` table with its summary and `next: gea ci …` line (on stdout on a terminal, on stderr in a pipe so stdout stays TSV), or the `CombinedStatus` document under `--json`, and returns the exit-code contract: 0 when every check passed or none reported, `ChecksFailed` (1) when one failed, `ChecksPending` (8) while one is pending, a failure outranking a pending sibling. `subject` is a `gitea_core::error::CheckSubject` — `PullRequest { index }` or `Commit { rev, sha }` — which the error's headline and advice name, `host` is `rt.host()`, the instance a run must be on for the hint to follow it; the `next:` hint and the advice always carry `--host <saved name> -R owner/name`. A view that only summarises calls `status_checks::combined` and `summary`; one check's reading is `status_checks::tally`, the whole set's `verdict`. Text a contributor chose goes through `cmd::diff_view::render` (a diff), `sanitize` (a block, such as a message) or `sanitize_line` (a one-line value: a file name, a path, a subject, so it cannot forge a line or a column of its own), which show escape sequences as caret notation unless `--allow-escape-sequences` is given; a diff or patch leaf prints through `diff_view::for_output(text, term, DiffKind, Dest::of(globals), allow)`, which writes a patch saved with `--output` (or given `--allow-escape-sequences`) as the server's exact bytes, so it still applies with `git am`, defangs a patch in a pipe like a diff (a pipe often ends on a terminal) but never colours it, and never colours a diff saved with `--output`.

### What a reviewer checks

- **No output or interaction outside its owner.** No `println!`, `print!` or `io::stdout()` outside `output/` (use `Emit`, or `output::stdout()` in the rare leaf that streams); no `inquire::` or `open::` outside `support::interact`; no `eprintln!` (use `support::note`/`warn`). `plumbing-check` and the source scan in `output/` fail the build on each, at a budget of zero (see [ratchets.md](ratchets.md)). The panic ratchet means no new `unwrap`/`expect`/`panic!` either.
- **Typed at the clap boundary.** A flag with a known set of values, or a structure, is a type from `gea::args` or `gitea_core::types`, never a `String` compared later. No `value_parser = [..]`, no `.as_str() == "open"` on a state.
- **One `Emit` per run**, prepared before the runtime and bound once. A verb takes `&mut Emit`; it does not build a second one or a `Pipeline`.
- **Dry runs need nothing new.** Do not check `--dry-run` to print "would …" yourself; the report is written for you. The only dry-run code a leaf may hold is what [Writing a command that honours `--dry-run`](#writing-a-command-that-honours---dry-run) lists.
- **`--page` only through `Window`.** A list that honours it is added to `cmd::policy::PAGED`; every other leaf refuses it for you.
- **Every new leaf comes with:** a live itest in `crates/gea-itest/tests/live_*.rs` carrying `cover!(porcelain: ["group verb"])` (the porcelain coverage budget is zero); a dry-run `Case` in `cmd/dry_run_tests/`, or a `cmd::policy::READ_ONLY` entry for a read; and, if it takes `--json`, a `cmd::schema::SCHEMA` row naming the same `FieldTable`.

## Naming

- **Verbs match `gh`**: `list`, `view`, `create`, `edit`, `close`, `reopen`, `delete`, `comment`, `checkout`, `merge`, `diff`, `status`. Not `get`/`update`/`remove`.
- **Groups are singular**: `gea pr`, `gea issue`, `gea label` — never `prs`, `issues`.
- `list` is plural in output but singular in the command name. `gh` does this; consistency beats grammar.
- Gitea-only groups still follow the same verbs: `gea times list`, `gea wiki view`.
- **A verb must describe what the API does, not what its route is called.** Where the two differ, the route is the one that is wrong for a user. `gea git-hook disable` exists rather than `delete` because `DELETE /repos/{o}/{r}/hooks/git/{id}` only empties the hook's script — the hook is one of a fixed set and survives. Copying the route's name there would be a silent lie about what just happened to a production repository.
- The built-in `tea` aliases are `pull` → `pr`, `labels` → `label`, `ms` → `milestone`, `login` → `auth login`, `whoami` → `auth status`. They are **hidden**: they work, and they appear in no `--help`, no completion script, and no `gea alias list`. `gh`'s names are still the only names the tool advertises. They live in **one table**, `cmd::alias::BUILTIN`, applied by the same argv rewrite that expands user aliases — not scattered across the groups as clap aliases, which could not express the two that expand to two words. A user's own alias of the same name wins. Do not add more without a reason as concrete as `tea` muscle memory.

## Addressing by title, not id

`gea project` follows a convention `gea milestone` already set: **the user names things by title, never by numeric id.** Gitea's project routes are all `/projects/{id}/columns/{column_id}`, and nobody knows that a board called `Roadmap` is id 3 — the same reasoning that put the milestone lookup in `crates/gea/src/cmd/support/resolve.rs` and is written out in full in `crates/gea/src/cmd/milestone.rs`'s module doc. Every name-to-thing lookup (labels, milestones, teams, boards, columns, jobs) goes through that module's `pick`, under a `Matching` rule the caller states. Two names that are one name ignoring case are compared with `support::resolve::same_name_ci` and nothing else: `pick`'s `IgnoreCase`, `SetEdit`'s `Compare::IgnoreCase` and every owner, login and label comparison use it, and it is Unicode-aware, so `Ärger` is `ärger` everywhere.

The corollary `gea milestone` established holds here too: an **ambiguous** title is refused, not guessed. Gitea does not require titles to be unique — real testing found two milestones called `1.0` on the same repository — and `gea milestone` answers that by listing the colliding ids and naming the `gea api` routes that rename or delete one by id (a name-based `edit` or `delete` would be refused the same way); it will not guess which was meant. Names and titles match ignoring case, and a single exact match wins over ones that differ only in case: a title is ambiguous when several match it ignoring case and no single one matches exactly, which includes two of the very same title (`Matching::IgnoreCase`). The `gea milestone` verbs that change or delete one (`edit`, `close`, `reopen`, `delete`) are the exception: they want the title exactly, case included, so `milestone delete v2 --yes` typed twice never deletes `V2`, and a title that matches only ignoring case is refused with the one it would have been (`did you mean "V2"?`). The checks that refuse a duplicate on create or rename (`label create`, `project create`, `project edit --title`) use the same rule, so a check and the lookup it guards agree. `gea project` lists the matches the same way, and adds the one thing `gea milestone` does not have: the commands that name one board (`view`, `edit`, `close`, `reopen`, `delete`) accept `--id` as a single escape hatch, so an ambiguous board can be pinned to one of the ids the error just listed instead of requiring a rename; the title given beside it must still name that board. The card and column commands take no `--id`, so there the error gives the `project edit --id` command that renames one.

## Flags every command shares

Inherited from `GlobalOpts`; **do not redeclare them**:

`-R/--repo`, `--host`, `--login`, `--json`, `--csv`, `--jq`, `--template`, `--color`, `--sudo`, `--otp`, `--debug`, `--paginate`, `--limit`, `--page`, `--output`, `--force`, `--no-retry`, `--max-retries`, `--insecure-skip-tls-verify`, `--dry-run`, `--no-input`, `--cwd`.

This is not a style rule. **clap answers a duplicate long name with a panic, not an error**, so a command redeclaring one of these crashes on an ordinary command line instead of printing usage. Pick a different name: `repo edit --as-template` and `repo create --from-template` both exist for exactly this reason, and [gh-differences.md](gh-differences.md) records why. Do not reach for clap's `global` suppression instead — it is tree-wide, so one command suppressing `--limit` deletes the global `--limit` everywhere else in the tool. `crates/gea/tests/porcelain_cli.rs` walks the whole tree through clap's own consistency checks and is what catches this.

## Flags with fixed meanings

Copy these exactly. A flag that means something different here than in `gh` is worse than a missing flag, because it fails silently in a script someone adapted.

| Flag | Meaning |
| --- | --- |
| `-b/--body <text>` | Body text inline |
| `-F/--body-file <path>` | Body from a file; **`-` means stdin** |
| `-e/--editor` | Open the editor (`GEA_EDITOR` → config → `GIT_EDITOR` → `core.editor` → `VISUAL` → `EDITOR` → `vi`, resolved only by `support::interact::EditorCmd`); **first line is the title, the rest is the body** |
| `-w/--web` | Open in a browser instead of acting |
| `--title` | Title. **There is no `-t`** — `-t` is the global `--template` |
| `-l/--label` | Repeatable |
| `-a/--assignee` | Repeatable; `@me` means the authenticated user |
| `-m/--milestone` | By title, not id — resolve it for the user |
| `-s/--state` | `open` \| `closed` \| `all`, default `open` for list commands |
| `--owner <ORG>` | Organisation or user board instead of the repository board |
| `-L <n>` | Maximum items, default 30. **Short only** — the long form is the global `--limit`, which means the same thing |
| `--yes` | Skip a destructive confirmation. Flatten `args::YesArg`, whose help is the same on every leaf |
| `--add-X` / `--remove-X` | Edit commands mutate; they never replace a whole set |

`--owner` exists because Gitea exposes the same project routes twice: once under `/{owner}/{repo}/projects/...` for a repository board, and once under `/{owner}/-/projects/...` for an organisation or user board. Same verbs, one flag picks which. It does not collide with any global flag — `--owner` is not among `GlobalOpts`'s names.

`--add-label`/`--remove-label` rather than `--label` on `edit` is `gh`'s convention and it matters: replace-semantics on an edit silently discards labels someone else added.

The same value in both lists (`--add-label bug --remove-label bug`) is a usage error, exit 2, refused before any request: it has no answer a script could rely on. Every pair goes through `support::SetEdit`, which validates it and computes the edited set; the caller picks the comparison (`Compare::IgnoreCase` for labels and logins, `Compare::Exact` for webhook event names). Labels are named by name but attached by id, so a label edit goes through `support::resolve::plan_label_change`: it keeps the attached labels by id, resolves only the added names, and removes by name among the attached labels. A removed name no attached label has is looked up too: a label that exists is a note (nothing to remove), and a name no label has is refused, before any write, as a typo would otherwise be ignored.

## Global behaviours every command inherits

Several global flags change what a command does without the command asking for them. Each has **one typed entry point**, and a command uses that entry point or nothing at all; reaching around it is how a flag ends up honoured by forty commands and silently ignored by the forty-first.

| Behaviour | What a new command does | Enforced by |
| --- | --- | --- |
| `--dry-run` | **Nothing**, if every change it makes is an API request through `Runtime` (or `runtime::client_builder`) or a `git` command through `rt.git()` / `rt.git_in(dir)`. Both seams withhold writes and the command stops at its first one. | `cmd/dry_run_tests`: every porcelain leaf must be a write with a `Case`, listed in `cmd::policy::READ_ONLY`, or refused |
| `--csv`, `--output` | **Nothing**, if its output goes through `Emit`. CSV is an encoding of the `--json` pipeline over the same field table, and `--output`'s file receives whatever stdout would have, opened once per run. | `tests/globals.rs`, `output::csv` |
| `--limit`, `--paginate`, `--page` | A list fetches through `support::fetch` (an `ItemStream` plus its `_page` twin, asked for the banner's total only when the list came back full) or drains through `support::Window`; a route that wraps its pages in an object (`{data}`, `{total_count, …}`) goes through `support::pages`. All three honour `-L`/`--limit` and `--paginate`. A list that takes `--page` is added to `cmd::policy::PAGED`. | `cmd::policy::check` refuses `--page` on every other leaf |
| `--output` | Print through the command's `Emit` and draw with `emit.term()` (the terminal, or a pipe when `--output` names a file), never with `rt.term()`, which is the terminal the command runs on and is for stderr notes, prompts and the browser. | `support::testing::printed_and_saved` (a leaf's output, saved from a colour terminal, equals what it pipes) |
| `--no-input` | Ask whether it may prompt through `support::can_prompt(rt)` / `support::may_prompt()` (both go through `interact::prompting`, which returns a typed `Prompting` with the reason). Never test a TTY yourself. | `interact::prompting`; an explicit `--editor` is refused by `cmd::policy` |
| `GEA_ERROR_FORMAT` | **Nothing**: return a `gitea_core::Error`. `exit::report` writes it as text or as one JSON line. | `exit::ErrorFormat` |

`gea schema` must list a command that takes `--json`: add a row to `cmd::schema::SCHEMA` naming the same field table it resolves `--json` against. `tests/schema.rs` runs every command's bare `--json` and fails on a missing or disagreeing row.

### Writing a command that honours `--dry-run`

- **API writes and `git` writes need no code.** Build clients only with `Runtime::new` or `runtime::client_builder`, and run `git` only through `rt.git()` or `rt.git_in(dir)`. A client built with `Client::builder` directly bypasses the dry run. The one exception is the OAuth refresh, which builds with `runtime::upkeep_client_builder`: renewing a token is credential upkeep a read-only command performs too. Nothing that changes what a command acts on may use it.
- **Do not write local state before the first API write** (a draft file, a config entry), or skip it when `crate::session::dry_run()` is `Some` — `pr create`'s recovery draft is the example.
- **An error handler around a write must let a withheld write through untouched**: match `gitea_core::dry_run::withheld(&err)` first and return it, rather than treating it as a failure to report or recover from (`issue create`'s draft rescue is the example).
- **A loop over independent targets may carry on past a withheld write** — check `withheld(&err)`, print nothing for that target, and continue — so the report lists every write the run would have made. `support::targets::Plan::run` does this for you.
- **A side effect that is neither HTTP nor `git`** (`config.toml`, the keyring, a file download, a browser) cannot be withheld: add the leaf to `cmd::policy::DRY_RUN_REFUSED` with the reason, and list in its `unless` any flag under which it only reads (`browse -n`, `upgrade --check`). A flag with that kind of effect (`--web`, `--editor`) is refused for every leaf there too, in `cmd::policy::DRY_RUN_REFUSED_FLAGS`; a test requires each entry to name an argument some command really has.
- Add a `Case` for the leaf in `crates/gea/src/cmd/dry_run_tests/`, or, if it reads, list it in `cmd::policy::READ_ONLY` — which is also what keeps its `--json` its own under `--dry-run`. A read that a flag turns into a write (`notification list --mark-read`) names that flag's id in its entry's `writes_with`, and has a `Case` giving the flag (or refuses a dry run with it). `cmd::policy::Effect::of` is the one classification, `gea api`/`gea web` by method included.
- Under `--dry-run --json` (or `--jq`) on a write, stdout is the JSON report alone: `output::stdout()` (and so the output facade) sends the command's own output to stderr while the command runs. Print through the facade or `output::stdout()` as usual; never `println!` or `io::stdout()`, which a source scan refuses.

### Commands that only look: `gea doctor` and shell completion

`gea doctor` and the shell completion engine build their runtime with `Runtime::inspect`, never `Runtime::new`: it resolves the host and repository through the same `runtime::locate` (which also says *why* it chose the host, a `HostSource`), and then writes nothing, structurally. An OAuth session is used as stored and never renewed, `hosts.toml` is not saved, nothing is asked (`interact::Why::Inspect`), every client and git context withholds what would write as a dry run does (`session::begin_inspect`), and warnings are kept for `take_warnings` instead of printed. Both contact only the selected host.

A doctor check is one function returning a `doctor::check::Check` (`name`, `Status::{Ok, Warning, Failed, Skipped}`, `detail`, `fix`), added to `CheckName` and to `doctor::collect`. A check that is not ok gives a `Fix` that is a command, or `Fix::advice` for a remedy that cannot run as shown (the report puts advice with the detail, never in `fix`, which holds only runnable commands): `Fix::from_error` for a failure an `ErrorKind` already explains (so the doctor and the failing command say the same thing), `Fix::gea` for a `render::Command`, `Fix::shell` for another program. A local check takes what it reads as arguments (`offline::Local`), so a test hands it the state it is about; a network check goes through the inspect runtime with one attempt and a 10 s bound. Details name things and places, never a secret.

### Completion: how an argument gets its values

`gea completion`'s scripts call `gea` back (`GEA_COMPLETE`, answered by `cmd::completion::engine` before anything else in `main`). Values are attached to the tree by one walk, `completion::sources::annotate`, which asks three tables in order: `UNDER` (an argument id under one command or group, where an id means something particular there, such as `secret get NAME`), `TYPES` (the argument's value type: `RepoArg`, `UserArg`, `PrSelector`, `Principal`, `TeamRef`, `RevArg`, `RepoRef`), and `IDS` (the id with `add_`/`remove_` and a plural taken off: `label`, `milestone`, `branch`, `team`, …). So a new leaf whose arguments are typed the usual way completes with no change here. An argument with its own possible values (a `ValueEnum`) or a path, directory or URL hint keeps clap's completion.

A test fails when an argument names something on the instance (its id or value name is a label, branch, team, user, repository, …) and has no source; an argument that names something *new* (`branch create BRANCH`) goes in `NO_SOURCE` with the reason. The `completion_sources` snapshot lists every argument's source, so a change to it shows in review. A new source is a `Source` variant: an offline one reads the configuration or git, an instance one adds its request to `completion::api::plan` (one GET, one page of `LIMIT`, read from the JSON by name). Instance sources go through `Runtime::inspect` on a worker thread bounded by `DEADLINE`, ask only the selected, saved host with a credential and `api_completion` on, and fail silently.

## Interaction rules

- **Prompt only when stdin *and* stdout are both terminals** and prompting is not disabled (`--no-input`, `--dry-run`, `GEA_PROMPT_DISABLED`, or `prompt = "disabled"` in config). `support::interact::prompting` is the one place that decides, for the git gea runs too: every `GitCli` is made by `runtime::checkout_git`, which gives it that gate (`Asking::Git`: refused outright only, never for want of a terminal on gea's streams), so a git that may not prompt runs with `GIT_TERMINAL_PROMPT=0`, `credential.interactive=false`, and `false` as every askpass (`GIT_ASKPASS`, `SSH_ASKPASS` with `SSH_ASKPASS_REQUIRE=force`), answering no.
- An editor (`-e`, and every editor fallback) is opened only through `support::Interact::edit` (or `BodyOpts`, which calls it), which applies one rule. If stdin and stdout are both terminals, the editor inherits them. Otherwise, on Unix, it runs on `/dev/tty` when that opens, so `-e --json | jq` works. Otherwise, if stdin is a terminal or the editor was chosen for gea or git (`GEA_EDITOR`, `editor` in config.toml, `GIT_EDITOR` or `core.editor`; `interact::EditorSource` records which), it inherits gea's streams and runs, because a chosen editor may be a GUI one (`code --wait`) that needs no terminal. With no terminal at all and only `VISUAL`, `EDITOR` or the platform default (`vi`, or `notepad`) to run, it is a usage error naming `-b/--body` and `-F/--body-file`: CI images export `VISUAL` and `EDITOR` without meaning anything by them. Apart from that, it is refused for exactly what refuses a prompt: a dry run of a write, `--no-input`, `GEA_PROMPT_DISABLED`, or the host's `prompt = "disabled"` (`interact::refusal` decides both). The editor value runs as git runs `core.editor`: through `sh -c '<editor> "$@"'` on Unix, and on Windows split on whitespace with double quotes honoured and backslashes left alone.
- When a required value is missing and prompting is unavailable, **error naming the flag** — never hang, never guess. Every `support::interact` question takes a `Needed` (`Needed::Flag("--host")`, or `Needed::Value("the redirect URL")` where no flag exists), and both the refusal and a failed prompt name that, not the prompt's wording.
- Destructive actions confirm on a terminal and require `--yes` otherwise, through `support::confirm(args.yes, Action::Fragment("delete webhook 4"))` (or `Action::Question` for a whole sentence): the leaf flattens `args::YesArg`, "no" is exit 130, and with nobody to ask the refusal names `--yes`.
- `close`, `reopen` and `delete` go through `support::targets::Plan`, so a leaf that comes to accept several targets inherits this contract: `Plan::resolve` checks every target before any is changed (one target's failure is its own error; several are one `TargetsFailed` with `TargetsPhase::Check`, nothing is written, and the advice is to run the whole command again), `plan.confirm(args.yes, |t| fragment)` asks once, and `plan.run(async |t| ..)` acts on each and prints what the leaf prints for it, carrying on past a failure, which is listed once, in the `TargetsFailed` (`TargetsPhase::Act`) the command ends with. A failure every later target would meet too (`Error::stops_a_batch`: credential, transport, a 502/503/504 gateway error, rate limit, Ctrl-C) stops the checks or the batch, whichever it meets, and is the answer under its own exit code; a 403 or another 5xx can be about the one object, so the batch goes on. A batch whose every request shares one permission may stop on more: `gea ci rerun` adds a 403 and every 5xx in its own predicate, which calls `stops_a_batch`. `TargetsFailed` exits with the code its failures share, or 1 when they differ; its `retry` is the command to run again, as a `render::Command`, when the caller can build one (`gea ci rerun` passes its own), and the advice says it in words otherwise. Under `--json`/`--jq`/`--template`/`--csv`, the documents the step prints through `Emit` for several targets come out as one array after the last (see `docs/output.md`), with nothing for the leaf to do; a dry run that withheld any write prints no array. With one target, the output, the confirmation and the exit code are what the leaf printed before it took several.
- The editor opens through `support::Interact::of(rt).edit(seed, Ext::Markdown)`, a page through `Interact::open(&WebUrl)`; build the address with `support::WebUrl` (`WebUrl::root(rt).repo(&slug).segment("pulls").query(..)`), never with `format!`.
- `@me` is resolved for any user-valued flag, an owner that may be a user included: type the flag as `gea::args::UserArg` and resolve it with `UserArg::resolve`, `UserArg::resolve_opt` for one that is only there when given, or `args::resolve_users` (one `GET /user` however many say `@me`).

## Output

Every command routes through `support::Emit`. Never `println!` a result directly.

- Give `Emit` the command's `FieldTable` (an operation id or a `gitea_client::fields` table) so `--json` works and bare `--json` can list names, and fill the shared `Table` it hands the human view.
- Render cells with `cmd::support::render`: `ago`, `date`, `local_time`/`when` and `rfc3339` for timestamps (an unset Gitea timestamp becomes the `Blank` you pass, never `1970-01-01` or `55 years ago`), `yes_no` for booleans, `state_cell` for state words, `label_chip` and `markdown`. Keep the `Blank` and `YesNo` form the command already prints; a column's blank and yes/no wording is part of its output.
- **Human output goes to stdout; progress and warnings go to stderr.** A `Showing N of M` banner is terminal-only.
- An empty list is **exit 0** with an empty table (or `[]` under `--json`), plus a one-line "no results" note on stderr for a terminal. Emptiness is not an error.
- Never invent field names. `--json` names are the API's own, snake_case — see [output.md](output.md) for why.

## Errors

- Report through `gitea_core::Error`. Do not build strings and do not print your own diagnostics: `error::render` owns presentation, and it guarantees every error carries a "what to do" section.
- A refusal made before any request is `support::usage`, exit 2. A 404 for something the user named keeps its kind, exit code, request and server message: re-point it with `retarget_not_found`, and add the command's own explanation with `with_hint` rather than rewriting the error.
- If a call fails in a way the taxonomy cannot express, **add a variant** rather than degrading to `Usage` or a bare message. The taxonomy is the product here.
- Never swallow a server message. `tea`'s worst UX bug is printing `failed to merge PR, is it still open?` for every refusal while discarding the actual reason.

## Repository context

Take a resolved `RepoContext` from `Runtime`. Never call `resolve_repo` yourself, and never parse a remote URL in a command — that logic lives in `gitea_core::context` and has a seven-form test table behind it.

A web URL on the command line or in a server's answer (a pull request, a run, a comment, a commit status's `target_url`) names an instance as well as a repository. Parse it with `gitea_core::types::InstanceUrl::parse`, never by splitting the string: the repository and page it names are reachable only through `InstanceUrl::on(rt.host())`, which refuses a URL on another instance as a usage error, so a URL from `other.example` can never act on the same-named repository here.

Commands that genuinely work without a repository (`gea auth`, `gea search`, `gea api`, `gea org list`) must not trigger resolution at all, so they work outside a checkout.

## Newtyped ids

Use `IssueIndex` for what users type as `#42`, and `IssueId`/`CommentId` for database ids. The API is inconsistent about which a path wants, and mixing them silently operates on a *different, real* issue. The newtypes make that a compile error; do not `.get()` your way around them.

A flag or positional typed as a `gitea_core` type (an id, `HexColor`, `AbbrevSha`, `RepoRef`) takes `value_parser = crate::args::refusing::<T>`, and a type of `gea`'s own refuses with `args::Refusal`, so the refusal reads in the type's own words. Every value clap refuses, whichever parser refused it (a number, a path, a boolean, one of a closed set of values), is `gea`'s usage error, exit 2, and JSON under `GEA_ERROR_FORMAT=json`: `args::Refusal::of_clap` rewords a refusal of clap's own to name the flag and what it takes (`--limit <N> takes a whole number, not "abc"`). A test walks every argument of every command, `gea raw`'s leaves included, to hold this.

## Tests

Per command, at minimum:

- A `FakeTransport` unit test for the request it builds — method, path, query, body (`support::testing`: `transport`, `on`, `calls`, `body`).
- An `insta` snapshot of human output, and one of `--json` output: `testing::output_report` runs a list of command lines through `run_captured` into one reviewable snapshot.
- A live test in `crates/gea-itest/tests/live_*.rs` with `cover!(porcelain: [..])`, for every leaf.
- A dry-run `Case` (or a `READ_ONLY` entry), and a `SCHEMA` row for a leaf with `--json`.
- A test naming any bug the command's logic exists to prevent.

Golden rule for test names: `merges_with_squash_when_asked`, not `test_merge_2`.
