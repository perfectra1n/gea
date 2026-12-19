# Deliberate divergences from `gh`

`gea` is shaped like `gh` on purpose: transferable muscle memory is most of the value of copying a tool's UX. So every place the two differ is a decision, and every decision has a reason. They are collected here so that none of them later looks like a bug.

If you are coming from `tea` rather than `gh`, jump to [`-R` means something else in `tea`](#-r-means-something-else-in-tea).

## Summary

| Topic | `gh` | `gea` | Short reason |
| --- | --- | --- | --- |
| `--json` field case | `headRefName` | `head_branch` | `gh`'s rule is *the API's own names*; Gitea's REST API is snake_case |
| bare `--json` | stderr, exit 1 | stdout, exit 0, no request sent | It is a successful answer to a question |
| `-R/--repo` | `owner/name` | `owner/name` | Same as `gh`. `tea` uses `-R` for `--remote`; we do not |
| template repo flag | `--template` | `--as-template` / `--from-template` | `--template` is the global output formatter |
| `--title` short | `-t` | none | `-t` is `--template` |
| list cap | `-L/--limit` | `-L` short, `--limit` global | Same two spellings, different ownership |
| tables | padded columns | padded columns | Same, and deliberately no box drawing |
| exit codes | 0–4 | 0, 1, 2, 4 identical, plus 3 and 5–8 | More failure modes deserve distinct codes |
| self-update | none (use the package manager) | `gea upgrade` | `gea` is installed by a script, so there is no package manager to ask |
| dry run | per command (`--dry-run` on a few) | global `--dry-run` | Withheld at the transport, so every write command has it |
| `--page`, `--csv`, `--no-input`, `--cwd` | not in `gh` | global flags | From the official Gitea CLI (`gt`); see 9 below |
| editor | `GH_EDITOR` → config → `GIT_EDITOR` → `VISUAL` → `EDITOR` → `nano` | `GEA_EDITOR` → config → `GIT_EDITOR` → `core.editor` → `VISUAL` → `EDITOR` → `vi` | git's own order after gea's settings; see 10 below |
| `--paginate` | `gh api` only | every list too | One way to say "all of it"; see 11 below |
| `--web` in a pipe | opens a browser | prints the URL | A script has no browser; see 11 below |
| accounts, teams, keys | none | `admin user`, `team`, `user gpg-key verify` | Edits merge, the owners team is guarded, passwords come from files; see 12 below |
| package upload | none | `gea package upload`, generic registry only | Other registries have their own clients; see 13 below |
| webhook URLs | none | redacted for humans, `--reveal-url` shows them | A receiver's URL is often its credential; see 13 below |
| `ssh_host`, `config path`, `--show-source` | not in `gh` | instance setting, `config` leaf, `config get` flag | Where settings live and come from, and SSH host aliases; see 16 below |
| import credentials | `--auth-password`/`--auth-token` values (`gt`) | files, stdin or a prompt only | Argv lands in shell history; see 17 below |
| `issue close`, `reopen`, `delete` | one issue | one or more | Checked together before any is changed; see 18 below |
| `issue list --kind`, `--no-assignee`; `issue timeline` | not in `gh` | added | Gitea lists pull requests through the issue route; see 19 below |
| `issue attachment`, `pr attachment` | not in `gh` | added | Gitea stores files on issues and comments; see 21 below |
| `doctor` | not in `gh` | added; exits 1 when a check fails, `--json` or not | One command that says what is wrong with this setup; see 24 below |
| completion of values | flags and some values, through cobra | every value gea can name, from the configuration and the instance; `--static` for a script that never runs gea | One table keyed on argument types; see 25 below |
| pull requests | `gh pr` | the same flags where they exist, plus `pr review submit/dismiss`, `checks --watch --required`, `update-branch`, `clean`, `backport`, `pin`, `delete` | Gitea has routes for them; see 14 and 15 below |

Details below. Divergences 1–3 are also covered in [output.md](output.md), which owns the full output contract; this document adds the flag-level ones.

## 1. `--json` field names are snake_case

`gh` prints `headRefName`, `isDraft`, `createdAt`. `gea` prints `head_branch`, `draft`, `created_at`.

This looks like broken compatibility, and it is worth being precise about why it is not. `gh`'s camelCase is not a style choice — it is fidelity to GitHub's **GraphQL** schema, which is camelCase. `gh`'s actual rule is *"field names are exactly the API's field names."* Gitea's REST API is snake_case. Applying `gh`'s rule to Gitea yields snake_case; copying `gh`'s *output* instead would be cargo-culting the surface while abandoning the principle.

Two concrete payoffs:

**One expression works at every layer.** These are the same filter, and all three work:

```bash
gea api 'repos/{owner}/{repo}/pulls' --jq '.[].head.ref'
gea raw repo list-pull-requests myorg myrepo --jq '.[].head.ref'
gea pr list --json head --jq '.[].head.ref'
```

Under camelCase, layer 1 would pass the API through untouched (`head_repo`) while layers 2 and 3 said `headRepo`. That trap would be permanent and would fire in exactly the situation where someone is debugging.

**Gitea's own documentation is directly usable.** Every snippet copied from Gitea's docs or its Swagger UI refers to snake_case names.

And a translation layer would have to be **bijective** for `--json` to round-trip. Is `html_url` `htmlUrl` or `htmlURL`? `ssh_url`? `oid`? Every contested camelization is a bug waiting to be filed. Zero translation means zero of those bugs.

There is deliberately no `--json-case` flag. If you need camelCase, `--jq 'with_entries(...)'` is the documented route — see [output.md](output.md).

## 2. Bare `--json` prints to stdout and exits 0

`gh pr list --json` prints the valid field names to **stderr** and exits **1**. `gea` prints them to **stdout** and exits **0**.

The user asked what fields exist and received a correct, complete answer. That is success. And treating it as failure makes the most natural discovery workflow impossible:

```bash
gea pr list --json | fzf --multi | paste -sd,   # pick fields interactively
gea pr list --json | grep -i url                # which URL fields are there?
```

It also **short-circuits before the HTTP request**, so discovery needs neither authentication nor a network:

```console
$ gea pr list --json | head -4
additions
allow_maintainer_edit
assignee
assignees
```

On a terminal the listing gains aligned type and description columns; piped, it is bare names one per line, so the pipelines above work. An unknown field gets a Levenshtein-1 "did you mean" plus the full list, and exits 2.

## 3. `-R` means something else in `tea`

`gea` follows `gh`: `-R/--repo` takes `owner/name` (and also `host/owner/name` or a full URL).

```bash
gea pr list -R myorg/myrepo
gea pr list -R git.example.org/myorg/myrepo
gea pr list -R https://git.example.org/myorg/myrepo
```

`tea` spells `-R` as `--remote` and gives it a git remote *name*. Those two meanings are close enough to be dangerous: `gea pr list -R origin` is a repository named `origin` with no owner, not the `origin` remote.

So `--remote` is answered, not ignored. Typing it anywhere gets an explanation naming `-R owner/name` and `gea repo set-default`, instead of clap's generic "a similar argument exists: `--repo`". It is hidden, and it is deliberately **not** a global flag: every global is propagated into every subcommand, clap answers a duplicate long name with a *panic*, and `--remote` already exists with its real meaning on `pr create`, `repo create` (also `-r`) and `repo fork`. A global copy would crash all three. Instead there is a non-global copy on the root, which catches `gea --remote origin pr list`, plus a check that recognises clap's own unknown-argument refusal, which catches `gea pr list --remote origin` — where a `tea` user actually puts it. Neither path can reach a command that has a real `--remote`, because clap accepts it there and never errors. See `crates/gea/src/main.rs`.

`--hostname` **is** accepted as a hidden alias of `--host`, so `gh`'s spelling works.

The hidden `tea` command aliases exist too: `pull` → `pr`, `labels` → `label`, `ms` → `milestone`, `login` → `auth login`, `whoami` → `auth status`. They are hidden in the strict sense — they work, and they appear in no `--help`, no completion, and no `gea alias list`; `gh`'s names remain the only names the tool advertises. They live in one table, `gea::cmd::alias::BUILTIN`, and are applied by the same argv rewrite that expands your own aliases, which is why two of them can expand to two words. Your own alias of the same name wins:

```bash
gea alias set whoami 'api user --jq .login'   # replaces the built-in
```

## 4. Three flags renamed because a global owns the name

clap answers a duplicate long name with a **panic**, not an error. A command declaring a flag a global already owns would therefore crash on an ordinary command line instead of printing a usage message — which is how these were found, by a test that walks the whole command tree through clap's own consistency checks.

| Command | Spelling | Instead of | Because |
| --- | --- | --- | --- |
| `repo edit` | `--as-template` | `--template` | `-t/--template` is the global Go-template output formatter |
| `admin repo create` | `--as-template` | `--template` | same |
| `repo create` | `--from-template <owner/name>` | `--template` | same |

```bash
gea repo edit myorg/myrepo --as-template
gea repo create myorg/newrepo --from-template myorg/template-repo
```

The fix is deliberately a per-command rename rather than suppressing the global for that subtree: clap's `global` suppression is tree-wide, so one command declaring `--limit` would delete the global `--limit` everywhere else in the tool.

Three short flags are reserved by globals for the same reason:

- **no `-t` for `--title`** anywhere. `-t` is `--template`. `gea pr create --title x`, `gea issue create --title x`.
- **`-L` has no long form** on list commands. `gea pr list -L 50`. The long spelling is the global `--limit`, which means the same thing, so both work: `gea pr list --limit 50`.
- **`-f` has no long form** on `repo sync`. `gea repo sync -f` resets a diverged local branch; the global `--force` means "allow binary output to a terminal", which is a different thing.
- **`repo list` and `search repos` take filters `gh` lacks**, beside `gh`'s own, with the same meanings on both: `--no-mirrors` leaves pull mirrors out (`--source --no-mirrors` is "neither a fork nor a mirror"), `--mirror` keeps only them, and `--visibility public|private|internal` keeps exactly one visibility. `--source` means "not a fork" and `--public` means "not private" (internal repositories included), as in `gh`.

`gea upgrade --force` is the global `--force`, read by that one command as "reinstall even if this version is already installed". `upgrade` writes no response body, so the flag's usual meaning has nothing to apply to there, and `--force` is the word every self-updating tool uses for it. `gea upgrade --help` says so, because the global's own help line still describes binary output.

## 5. `gea reaction add -1` is a reaction, not a flag

`-1` is one of the two most common values `gea reaction add` takes — Gitea's thumbs-down — and clap read it as a flag. It is parsed as a value.

```bash
gea reaction add --issue 42 +1
gea reaction add --issue 42 -1
```

## 6. No box-drawing, one table implementation

Output is space-padded columns with no borders, which is `gh`'s look. There is exactly one `Table` implementation, shared by the default human renderer and the `tablerender` template helper — two width algorithms would inevitably drift, and `--template` output would stop lining up with default output for the same data. Widths use `unicode-width`, so CJK and emoji align.

## 7. Exit codes 0, 1, 2 and 4 match `gh`; 3 and 5–8 are additions

| code | meaning |
| --- | --- |
| 0 | success — **including an empty result set** |
| 1 | generic failure |
| 2 | usage error |
| 3 | a newer release is available (`gea upgrade --check`) |
| 4 | authentication or authorization required |
| 5 | not found |
| 6 | network or transport failure |
| 7 | server error (5xx) |
| 8 | rate limited |
| 130 | interrupted |

An empty list is success, exactly as in `gh`: `gea pr list --json number` on a repository with no open pull requests prints `[]` and exits 0, so `if gea pr list ...` tests reachability rather than emptiness.

`gh` gives 3 no meaning, so using it disturbs nothing ported from `gh`. It is not a failure: see [output.md](output.md#exit-codes) for why "an update is available" needs a code that no failure shares.

## 8. Seven things `gh` has no equivalent of

- **`gea raw`** — a complete, generated command for every one of the 482 API operations. `gh` has `gh api` and nothing between it and the porcelain. See [layers.md](layers.md).
- **`gea admin`** — instance administration. `gh` has no admin surface at all, because GitHub Enterprise administration is not in the API `gh` targets.

- **`gea ci`** — CI for a pull request, branch or commit (or the branch you are on), keyed by the commit rather than by run id: `gea ci`, `gea ci logs`, `gea ci watch`, `gea ci rerun`. `gh` splits this between `gh pr checks` and `gh run`, which works on GitHub because a pull request's runs carry its branch. Gitea leaves `head_branch` empty on `pull_request` runs, so finding them by branch silently misses them; `gea ci` resolves every target to a SHA and lists runs by `head_sha`. It exits 1 when a run failed and 8 while one is running, like `gh pr checks`. A run passes on `success`, `skipped` or `neutral` only; one that finished with no conclusion, or one gea does not know, fails after a stderr note naming it, the same rule `gea run view|watch --exit-status` exits by.

- **`gea commit`** — commits: `list`, `view`, `diff`, `compare`, `status` and `pr` (the pull request that merged a commit). `gh` has no commit group. Without a REF each verb acts on the commit `gea ci` would report on: the server's tip of the branch you are on, or the default branch outside a checkout. `gea commit status` prints the same table as `gea pr checks` and exits the same way: 1 when a check failed, 8 while one is pending. `gea commit compare` takes `BASE...HEAD` and refuses `BASE..HEAD`, because Gitea always compares from the merge base.

- **`gea branch` and `gea tag`** — branches and tags on the server, and their protection rules. `gh` has neither group. A rule is named by the branch or pattern it protects (`gea branch protect main`, `gea branch protect --pattern 'release/*'`, `gea tag protect 'v*'`), never by the id Gitea's tag-protection routes take; a rule for one branch escapes the glob characters in its name, because Gitea reads every rule name as a glob. Allow-lists and required checks change through `--add-pusher`/`--remove-pusher`, `--add-status-check`/`--remove-status-check` and `--add-allowed`/`--remove-allowed`, applied to the rule's current lists, where `gt` replaces a list (`--allow-push X`) and so drops whatever another admin added. On an existing rule only the settings a flag names change; a **new** branch rule follows `gt` rather than Gitea and requires one approval with no direct pushes unless the flags say otherwise, and a new tag rule must allow somebody, because one that allows nobody blocks every matching tag. `gea tag create --message` has no `-m`, which means milestone everywhere in `gea`. `delete` and `unprotect` take several names and check them all before changing any.

- **`gea pr threads`, `reply`, `resolve`, `unresolve`**, and `pr review --line PATH:LINE=TEXT` — the inline half of a review. `gh` has none of these: replying to a review comment is a raw `gh api …/comments/{id}/replies`, and resolving a thread is a GraphQL `resolveReviewThread` mutation. Gitea has REST routes for both, but resolving a *reply* through them leaves the conversation open, because only the thread's first comment carries its state. `gea` maps any comment id or comment URL to its thread first. They keep `gh`'s shape: the positional is the pull request (`[<number> | <url> | <branch>]`, inferred when left out), and the comment is a flag, `--to` on `reply` and a repeatable `--comment` on `resolve` and `unresolve`. A comment URL pasted from the web UI names both, so `gea pr resolve https://…/pulls/42#issuecomment-7` works on its own.

- **`gea activity` and `gea repo activity`** — the activity feed of you, a user, an organization (`gea activity acme`), a team (`--team acme/core`) or a repository, one line per event in words ("pushed to", "opened issue") with what it touched ("2 commits to main: Fix x", "#12 Crash on start"). `gh` has no feed command; GitHub's events API is reached through `gh api`. `--date` keeps one calendar day in the server's time zone, because that is what the routes filter by; `--json` passes the server's own `Activity` objects through.

- **`--select` on `repo list`** — pick one row from the list on a terminal (typing filters), see it, and choose what to do next: clone it, fork it, open it in the browser. `gh` has no picker. The follow-ups are ordinary `gea` command lines (`gea repo view o/r`, `gea repo clone o/r`) that gea runs for you once the list has finished, with the list's instance and every identity or transport global (`--login`, `--sudo`, `--cwd`, `--color`, `--debug`, the retry and TLS flags; not `--otp`, a one-time code a follow-up asks for itself), so they behave exactly as if you had typed them. It needs a person: `--json`, `--csv`, `--jq`, `--template`, `--web`, `--paginate`, `--dry-run` and `--no-input` are refused with it, and so are `--output` and a pipe.
- **`gea pr review list`, `view`, `submit`, `delete`, `dismiss`, `undismiss`**, `pr review --pending` and `pr review --in-editor` — the life of a review after it is written. `gh` has none of these verbs: its `gh pr review` only submits. A pending review (`--pending`) is a draft only its author sees, finished with `gea pr review submit`, which finds your pending review by itself (two pending reviews are listed by id, never guessed). `--in-editor` opens the diff in your editor, with the comments already on it shown as `###` lines; a comment written as `# ` lines under a diff line lands on that line, and a changed diff line is refused before anything is sent (what was written is kept in a private file the error names). `--comments-file` takes the same comments as JSON in the API's own field names. `pr review` still reviews when given no verb, so a branch named like a verb is reviewed after `--`: `gea pr review -a -- list`. A review is named by `--review ID`, beside the optional pull request positional, as `pr reply --to` names a comment; `pr threads --review ID` lists one review's comments.

- **`gea upgrade`** — replaces the running binary with a release from GitHub: the newest, or a version you name, including an older one. `gh` is installed by a package manager and leaves updating to it; `gea` is installed by `install.sh` into `~/.local/bin`, where nothing else would ever update it. It runs only when asked — no background check, no notice under other commands — sends no token, and refuses where something else does own the binary (`cargo install`, the container image, a directory you cannot write). `gea upgrade --check` exits 3 when a newer release exists.

## 9. Global flags `gh` does not have

These come from the official Gitea CLI (`gt`), so a script written for it carries over.

- **`--dry-run` is global and stops at the first write.** `gh` has `--dry-run` on a handful of commands, each implemented separately. In `gea` the API client and the `git` runner withhold every write, so any command can be previewed; the command stops at its first write, because the steps after it usually depend on the server's answer (the number of the pull request it would have created). The report is printed and the exit code is 0. Commands whose effect is local — `config set`, `auth login`, `upgrade`, `release download`, `run download`, `browse` — refuse `--dry-run` rather than pretending, and so does a `--follow`, which waits on something the dry run does not change. For a single `gea raw` operation, `--dry-run` describes the request and sends nothing at all, reads included.
- **`--page N`** shows the Nth slice of `--limit` items, counted by items rather than by the server's pages (Gitea clamps page sizes, so its page 3 is not the same items on every instance). The lists that take it: `issue list`, `issue timeline`, `label list`, `milestone list`, `milestone issues`, `release list`, `org list`, `org member list`, `pr list`, `pr timeline`, `repo list`, `webhook list`, `package versions`, `deploy-key list`, `block list`, `reaction list`, `activity`, `repo activity`, `repo license list`, `repo gitignore list`, `repo label-set list`, and `admin user list`, `admin user key list`, `admin org list`, `admin email search`, `admin cron list`, `admin adopt list`, `run list`, `run runners`, `run artifacts`, `runner list`, `admin runner list`. `pr list` and `repo list` count their pages in the rows that pass their client-side filters, so `--page 1` is what the list shows without `--page`. Lists that do not support it refuse it.
- **`--dry-run` is global and stops at the first write.** `gh` has `--dry-run` on a handful of commands, each implemented separately. In `gea` the API client and the `git` runner withhold every write, so any command can be previewed; the command stops at its first write, because the steps after it usually depend on the server's answer (the number of the pull request it would have created). The report is printed and the exit code is 0. Commands whose effect is local — `config set`, `auth login`, `upgrade`, `release download`, `browse` — refuse `--dry-run` rather than pretending. For a single `gea raw` operation, `--dry-run` describes the request and sends nothing at all, reads included.
- **`--page N`** shows the Nth slice of `--limit` items, counted by items rather than by the server's pages (Gitea clamps page sizes, so its page 3 is not the same items on every instance). The lists that take it: `issue list`, `label list`, `milestone list`, `milestone issues`, `release list`, `org list`, `org member list`, `pr list`, `pr review list`, `repo list`, `webhook list`, `package versions`, `deploy-key list`, `block list`, `reaction list`, and `admin user list`, `admin user key list`, `admin org list`, `admin email search`, `admin cron list`, `admin adopt list`. `pr list` and `repo list` count their pages in the rows that pass their client-side filters, so `--page 1` is what the list shows without `--page`. Lists that do not support it refuse it.
- **`--csv FIELDS`** writes the `--json` fields as CSV.
- **`--no-input`** never prompts and never opens an editor; a missing value is a usage error naming its flag. `GEA_PROMPT_DISABLED` does the same from the environment.
- **`--cwd DIR`** runs git in DIR: the checkout is found there, and a path that names a checkout (the directory `repo clone` or `repo fork --clone` clones into, `pr checkout --worktree`, `repo create --source`) is relative to it. Files a command reads or writes (`-F file`, `--output`) stay relative to the shell's directory.
- **`GEA_ERROR_FORMAT=json`** reports a failure as one line of JSON on stderr, and the variables whose meaning `gt` shares (`GEA_HOST`, `GEA_REPO`, `GEA_USER`, `GEA_EDITOR`, `GEA_PAGER`, `GEA_ERROR_FORMAT`) may also be spelled with `gt`'s `GITEA_CLI_` prefix. `GITEA_INSTANCE_URL`, and inside Gitea Actions `GITEA_SERVER_URL`, name the instance as a last resort, when nothing else does: `GEA_HOST`/`GITEA_HOST`, the checkout's remote and `hosts.toml` all win over them. See `gea help environment`.

## 10. The editor follows git's order, `core.editor` included

`gea` opens the first of `GEA_EDITOR` → `editor` in `config.toml` → `GIT_EDITOR` → `git config core.editor` → `VISUAL` → `EDITOR` → `vi` (`notepad` on Windows). `gh` reads `GH_EDITOR`, its config, then `GIT_EDITOR`, `VISUAL` and `EDITOR`, and falls back to `nano`; it never reads `core.editor`. `gea` works on git checkouts and opens the editor for text that often ends up in a commit or a pull request, so after its own two settings it follows git's documented order exactly (`git help var`), and an editor configured once for git is the one `gea` opens. The last resort is git's too: `vi`.

And several groups have no GitHub counterpart to copy from, so their shape is `gea`'s own following the same verbs: `times`, `stopwatch`, `wiki`, `mirror`, `package`, `transfer`, `nodeinfo`, `block`.

`gea pr merge` also takes two styles `gh pr merge` has no counterpart for: `-s fast-forward-only`, and `-s manually-merged --commit <SHA>`, which records a pull request whose change already reached the base branch outside Gitea as merged by that commit. The repository has to allow manual merges first (`gea repo edit --allow-merge-style manually-merged`), and `--commit` takes a commit id, full or abbreviated (`git rev-parse origin/main`), not a branch name. `gea` expands an abbreviated id to the full one before sending it, because Gitea up to 1.26 accepts only a full id there. Gitea's manual path skips the usual checks and the auto-merge schedule and deletes no branch, so `--auto`, `--subject`, `--body` and `-d` are refused with it. Delete the head branch yourself once anything based on it is retargeted: `git push origin --delete <head>`.
`gea pr merge` also takes two styles `gh pr merge` has no counterpart for: `-s fast-forward-only`, and `-s manually-merged --commit <SHA>`, which records a pull request whose change already reached the base branch outside Gitea as merged by that commit. The repository has to allow manual merges first (`gea raw repo edit --allow-manual-merge`), and `--commit` takes a commit id, full or abbreviated (`git rev-parse origin/main`), not a branch name. `gea` expands an abbreviated id to the full one before sending it, because Gitea up to 1.26 accepts only a full id there. Gitea's manual path skips the usual checks and the auto-merge schedule and deletes no branch, so `--auto`, `--admin`, `--match-head-commit`, `--subject`, the body flags (`-b`, `-F`, `-e`) and `-d` are refused with it. Delete the head branch yourself once anything based on it is retargeted: `git push origin --delete <head>`.

`--insecure-skip-tls-verify` is a global flag with no `gh` counterpart: it turns certificate verification off for one command, for an instance behind a self-signed certificate. It covers the API, the web session, and git's own clone, fetch and push of that instance's repositories. For git that means two roots, each `scheme://host[:port]/path-prefix/` with no credentials in it: the configured instance URL, and the root of the instance's own `ROOT_URL`, which gea derives from a clone URL the API returned and which can name another host. That second root adds no trust: it came over the API connection the flag already left unverified. git matches these roots by URL prefix, so every repository on the instance is covered, whichever remote names it. Nothing on any other host is covered, such as a GitHub upstream, a submodule or a storage redirect. It also does not reach the `gea` credential helper: git runs that, not gea, so an OAuth session renewal there uses only the host's stored settings. If the renewal fails on the certificate, the helper says so and hands git the old token; trust the CA (below), or log in with a token instead of OAuth. It warns on stderr every time it is used, and `gea upgrade`, which downloads from GitHub, always verifies. The flag is never stored: `auth login` with it says how to keep skipping checks for that host, and suggests `--ca-file` instead.

`gh` has no password login. `gea auth login --with-password` signs in to Gitea's web routes, and with `--create-token` it instead mints an API token from the password (plus `--otp` on a two-factor account) and stores it like a pasted one: verified with `GET /user`, filed under the server's login, and with its scopes recorded. `--scope`/`--scopes` choose them (default: write on every area but `admin`, said on stderr), `--token-name` its name (default `gea-<hostname>-<timestamp>`). The token value is never printed. This is how a CI job with only a bot's password gets a scoped token without opening a browser.

`gea auth setup-git` takes `--all` (every host with a login, like `gh auth setup-git` with no `--hostname`), and two flags `gh` lacks: `--local` writes the checkout's `.git/config` (the one `--cwd` names) instead of the global file, and `--keep-helpers` keeps the host's other credential helpers and adds gea's after them, where `gh` always replaces them. It also writes the host's `ca_file` and client certificate into git's configuration for that host, but never `sslVerify=false`, even for a host set to `insecure`.

`gea auth login --ssh-key FILE` and `--ssh-agent-key [FINGERPRINT]` log in without a token at all: every API request is signed with an SSH key registered on the account (an HTTP signature, which Gitea checks against the account's SSH keys; `tea` and `gt` offer the same). `gh` has nothing like it. A key file must be ed25519 (an encrypted one asks for its passphrase); ECDSA keys are refused because Gitea cannot verify them, and RSA keys sign through ssh-agent only. A signed request carries the account's full rights, so `--scopes` does not apply, and such a login has no token for `gea auth token` or git over HTTPS: `auth token` refuses, the git credential helper answers nothing, and `auth setup-git` skips the host. Each signature covers the method, path, query and `Host` and lasts about twenty seconds (Gitea does not check the body against the signed digest), so a reverse proxy in front of Gitea must pass `Host` through unchanged. SSH certificates are not supported yet.

Per-host connection settings have no `gh` counterpart either. `gea auth login --ca-file`, `--client-cert`, `--client-key` and `--header`, or `gea config set ca_file|client_cert|client_key|headers|insecure VALUE --host H`, store how to reach one instance on its entry in `hosts.toml`: a CA to trust on top of the system's, a client certificate for an instance that requires one, headers an access proxy in front of it wants (a `$NAME` value is read from the environment each run), and `insecure = true` to skip certificate checks for that host alone. They apply to the API, the web session and git (`http.<root>.sslCAInfo`, `sslCert`, `sslKey`; git trusts `ca_file` alone, in place of the system's CAs, so for git it must hold every CA the instance needs), and each host gets its own: `auth status` checking two hosts sends each only its own certificate and headers. Headers never reach git, and a redirect to another origin, such as a release asset served from object storage, is followed without them and without the token, `Sudo`, `X-Gitea-OTP` or any other credential header, and is reached with the system's CAs alone and no client certificate. A write is never followed off the instance's API as a `GET` (the redirect is reported instead), and a write the server answers with `303` to its result, if that result cannot be read, is reported as possibly done rather than failed. Names gea sets itself (`Authorization`, `Cookie`, `Sudo`, `X-Gitea-OTP`, `Host`, `Content-Type`, `Content-Length`, `Origin`, `Sec-Fetch-*`, `Signature`, `Digest`) are refused. `http_timeout` in `config.toml` bounds how long a connection may stall, not how long a request may take, so a large upload that keeps moving is never cut off. `gea config get --json` and `config list --json` report a value's `source`: `host`, `config`, `instance` or `default`.

## 11. Lists take `--paginate`, and `--web` in a pipe prints the address

`gh` has `--paginate` on `gh api` only; its lists take `-L` and nothing else. In `gea`, `--paginate` and `--limit` are global and every porcelain list honours them, so `gea issue list --paginate` shows the whole collection and `--limit N` stops after N, exactly as they do for `gea api`.

`-w/--web` (and `gea browse`) opens a browser only when stdout is a terminal, and then detached, so `gea` returns at once. In a pipe it prints the URL instead: `gea pr view 42 --web | pbcopy` copies the address, and a script never starts a browser nobody is looking at.

## 12. Accounts, teams and keys: what `gea` asks and refuses

`gh` has no account administration, teams or GPG verification commands; these are `gea`'s own, and where they differ from what the API would let you do, it is on purpose:

- **Verbs.** Another account's SSH keys are `gea admin user key list|add|delete`, matching `gea user ssh-key`. Badges are attached and detached, so `gea admin user badge list|add|remove`, like `org member add|remove`. A badge cannot be created through the API; `add` with an unknown slug keeps Gitea's error and says badges are made in the site administration UI. A badge the account already wears (slugs compared ignoring case) is skipped with a note rather than sent, since Gitea answers a second attach with a server error.
- **`admin user rename` asks first** (`--yes` off a terminal): the account's repositories move with it, and the confirmation says how many.
- **Passwords from a file.** `admin user create` and `edit` take `--password-file FILE`, of which only the first line is the password, so a file written by `echo` works; `--password-file -` reads one line of stdin. `--password` still works but lands in shell history, and says so. `create` with neither asks twice on a terminal, and off one refuses, naming `--password-file`: stdin is read only when `--password-file -` asks for it.
- **`team edit --unit` merges.** `--unit repo.code=write` changes that unit and leaves the others at their levels; `--unit repo.wiki=none` takes one away. A bare `--unit repo.code` takes `--permission`'s level. Units are checked before anything is sent: an unknown unit, `admin` as a unit's level (it is `--permission admin`), or `write` on an external tracker or wiki (they can at most be read) is a usage error.
- **The owners team is guarded.** Changing its permission, units, repository access or name, deleting it, and `team repo remove` on it are refused before any request, with no override: Gitea ignores access changes to that team and finds it by name, so the alternatives are a silent no-op or an organization without owners. Its description can be edited.
- **`org member publicize|conceal`** default to your own membership. Only the member, an owner of the organization or a site administrator may change it, and a refusal says so.
- **Keys are viewed by id or by name**: `user ssh-key view` takes an id or a title, `user gpg-key view` an id or the GPG key id, matched ignoring case with an exact match winning.
- **`user gpg-key token` and `verify`** prove a GPG key is yours in one pipe: `gea user gpg-key token | gpg -a --default-key KEY-ID --detach-sig | gea user gpg-key verify KEY-ID -`.

## 13. Packages: generic upload only; webhooks: redacted URLs and no secret on edit

`gh` has neither a package registry nor webhook commands, so these follow Gitea and `gt`:

- **`gea package upload NAME VERSION FILE…` uploads to the generic registry only.** Every other registry type has its own client (`cargo publish`, `npm publish`, `docker push`), and `gea` does not wrap them. The generic registry is a plain HTTP `PUT` with no client of its own, so `gea` is that client. A version cannot change once a file is in it: a file name the version already holds (compared ignoring case, as Gitea does) with other content is refused before anything is sent, and one it holds with the same size and SHA-256 is skipped as already stored. Names the generic registry refuses (a package name beyond ASCII letters, digits and `-_+.`, a file name beyond those, spaces and `=:;()[]{}~!@#$%^&`, a leading or trailing space, and a name or version starting with `-`, which every command `gea` prints naming it would read as a flag) are refused before any request, so an upload never stops halfway on one. `--sudo` is refused for `upload`: Gitea reads `Sudo` only on `/api/v1`, so the registry would store the file as the token's own user. Each file is one `PUT`, sent once and never retried, and any failure is checked against the version's listing; if one fails after others are stored (a network error, a full disk), the error lists what the version now holds and the command that uploads the rest, which converges when run again. Upload a new version instead, or delete the old one with `gea package delete NAME VERSION`. `gea package delete NAME --all` deletes every version at once, and asks you to type `OWNER/NAME` unless `--yes` is given. A dry run of `upload` takes each file's size from its metadata and never opens it, so a file of the same name and size already in the version is previewed as sent; the real run compares SHA-256.
- **Webhook delivery URLs are redacted in human output.** A receiver's URL is often its credential, so `webhook list`, `webhook view`, and the hook printed after `create` and `edit` show a URL on any other host than the instance as `scheme://host/<redacted>`, whatever the hook's type, because its path or query may be the credential; a URL on the instance itself loses any `user:password@` and shows a query as `?…`. `gea webhook view ID --reveal-url` shows the URL whole. `--json` is the API's document and keeps the URL as the server sent it.
- **`gea webhook edit` refuses a new signing secret.** Gitea reads a hook's secret only when the hook is created, and an edit's `secret` is ignored without a word. `webhook edit --secret-file`, and `-f secret=…` on edit, are therefore usage errors that say to delete and recreate the hook. `webhook create --secret-file FILE` and `--authorization-header-file FILE` read those values from a file (`-` reads stdin, at most one `-` per command) so they stay out of your shell history, and `webhook edit --authorization-header-file FILE` is a third way to answer edit's Authorization-header question. `--name` names a hook; on edit, leaving `--name` out keeps the name and `--name ""` removes it.

## 14. Releases: several at once, the latest by default, assets renamed

- **`gea release delete v1 v2` and `gea release delete-asset v1 a.tgz b.tgz`** take several targets; `gh release delete` and `delete-asset` take one. Every target is checked before anything is deleted, so a typo in the second tag deletes nothing; then one confirmation names them all; then each is deleted in turn, and the command fails naming each one that did, with the exit code those failures share (a missing release exits 5, as for one) or 1 when they differ. Under `--json` several targets print one array. With one target the output and exit code are what they always were. With `--cleanup-tag`, a release deleted whose git tag could not be is reported as deleted (and is in the array), a warning gives the `gea raw repo delete-tag` command, and the command fails, listing the tag and the command that deletes it, with the failed tag delete's exit code (1 when that was a usage refusal; see docs/output.md). A draft has a tag only if it was published before (Gitea makes the tag on publishing), so for a draft `gea` first asks whether the tag exists: it is deleted when it does, and the release is reported as having had none when it does not.
- **`gea release view` and `gea release download` without a tag** use the latest published release (not a draft, not a prerelease), as `gh` does, and also say which on stderr. `upload`, `edit` and `delete` still need a tag.
- **`gea release download -p`** takes a glob (`*`, `?`, matched as written) or, with no wildcard, an asset name, matched ignoring case with an exact match winning, as `delete-asset` and `edit-asset` match names; `gh release download -p` takes globs only. Several `-p` download what they pick together, and fail only when together they pick nothing; a name that several assets answer to is refused, naming them (and, for assets of the very same name, the commands that rename or delete one by id).
- **`gea release edit-asset <TAG> <NAME> --name NEW`** renames an asset; `gh` has no rename. A new name another asset already has is refused, because Gitea would accept the duplicate.
- **`gea release list --order asc|desc`** reads every release and sorts by publish date before `-L` cuts the list. `gh release list --order` does the same for GitHub.
- **`gea release edit --target REF`** sets the commit a draft's tag will be made from. A published release's tag already exists, so Gitea ignores it, and `gea` says so.

## 15. Labels and boards: files, several at once, and no silent duplicates

- **`gea label export` and `gea label import FILE`** write and read a label file, one label per line: `#rrggbb name ; description ; exclusive,archived`, the format of the official Gitea CLI's (`gt`) `label import`. Its first two fields are the legacy format of Gitea's own label templates and of `tea labels create --file`, so their files import here, and an export of labels with neither flag is a file they read. The flags field and `#` comments are `gt`'s additions; Gitea's template parser and `tea` would read a flags field as part of the description. `gh` has `gh label clone` only. Every row is checked before the first label is written, and an error names the line, as does a name given twice. Re-running an import leaves existing labels alone; `--update-existing` updates them instead, in the fields each row sets.
- **`--update-existing`** is `gea`'s upsert flag, on `label create`, `label import`, `label clone` (which used to call it `--overwrite`, still accepted) and `project create`. Without it, `label create` and `project create` refuse a name or title the scope already has, ignoring case. Gitea would accept the duplicate, and `gea` addresses labels and boards by name. `gh label create --force` updates in the same way; `--force` is a global flag in `gea`.
- **`gea label list -S/--search TEXT --sort created|name --order asc|desc -w`** filter and sort on the client, because Gitea's label routes take neither. `gh label list` has `--search`, `--sort` and `--order` as well.
- **`gea label delete a b`, `gea project close|reopen|delete A B`** take several targets. All of them are checked before anything changes, as `release delete` does (see 14).
- **`gea project edit`, `gea project card remove`, `--card-type`** cover Gitea's kanban boards, which have no `gh` counterpart (`gh project` is GitHub's Projects v2, a different model).

## 16. `config` and `alias` next to `gh`'s

- **`git_protocol`** is `gh`'s key with `gh`'s values (`https`, `ssh`; per host with `--host`). It chooses the URL of the remotes `repo clone`, `repo fork` and `repo create` add, and `--ssh` or `--https` on those commands overrides it for one run. `gh` has no `--https`; `gea` keeps its older `--ssh` and adds the way back.
- **`ssh_host`** has no `gh` counterpart, because GitHub's SSH host is fixed. A Gitea instance is often reached over SSH through an `~/.ssh/config` alias (`git@work-forge:o/r.git`), which no URL parser can map to an instance. `gea config set ssh_host work-forge --host git.example.org` names it: such remotes then resolve to that host, and the SSH remotes gea writes use the alias too, on the instance's advertised SSH port unless `ssh_host` names one (`work-forge:22`), since that port, written in the remote, outranks a `Port` in `~/.ssh/config`. `~/.ssh/config` itself is not read.
- **`gea config path`** prints where `config.toml` and `hosts.toml` live, and **`gea config get KEY --show-source`** prints the value in effect and where it came from (`host`, `config`, `instance` or `default`). `gh` has neither. Bare `config get` still prints the stored value only, so an unset key is an empty line.
- **`gea alias set`** refuses to replace an alias that expands to something else unless `--clobber` is given, as `gh alias set` does. Setting the same expansion again succeeds quietly. **`gea alias delete`** takes several names, checking all of them before deleting any, or `--all` (with `--yes` when there is no terminal to ask), as `gh alias delete --all` does.
## 17. `repo migrate` takes source credentials from a file, stdin or a prompt, never a value

`gh` has no import command; the official Gitea CLI (`gt repo migrate`) takes the source's password and token as `--auth-password` and `--auth-token` values, with a note to prefer the file forms. `gea repo migrate` has only the safe forms: `--auth-user USER` with the password from `--auth-password-file FILE`, a hidden prompt, or the first line of a pipe; and a token from `--auth-token-file FILE` or `--with-token` (a hidden prompt, or a pipe). A file flag takes `-` for stdin, so `pass show gh | gea repo migrate URL --service github --auth-token-file - --private` works. A value on the command line lands in shell history and in the process list, and an import is exactly the moment someone pastes a long-lived token for another forge. An address with credentials in it (`https://user:pass@host/…`) is refused for the same reason, and because Gitea would store it with the repository. So is any address with an unencoded `@` anywhere in it, for `repo migrate`, `repo create --mirror-from` and `--lfs-endpoint` alike: parsers disagree about which `@` ends a username or token (`https://user:1234/56/78@host/…` is a host and a path to one, a password to another), so none is guessed at. A literal `@` in a path is written `%40` (`https://host/team/lib%40v2.git`), which Gitea decodes. `mirror add` stores the address it is given, so it warns instead whenever the address has an `@`, except an ssh address whose `@` ends a bare login (`git@host:o/r`, `ssh://git@host/o/r`). Under `--dry-run` nothing is read and the report shows the mask where the secret would travel.

Visibility follows `gea repo create`: `--public` or `--private`, or the prompt, never a default.

## 18. `issue close`, `reopen` and `delete`, and `pr close` and `reopen`, take several targets

`gh issue close` takes one issue. `gea issue close 4 5 6` (and `reopen`, and `delete`) takes several, the way the official Gitea CLI does, with one rule `gt` does not have: **every number is checked before any issue is changed.** A typo in the third number is reported, with exit 1, and the first two are left as they were, rather than closed with the user left to work out which. When every check passes, each issue is changed in turn; one that then fails is reported on stderr, the rest still run, and the command exits 1. `delete` asks once, naming every issue.

With one number nothing differs from `gh`: the same output, and the same exit code (a missing issue is 5). With several, `--json` prints one array of the issues that changed rather than one document per issue. An issue already in the state asked for is left alone with a note on stderr and counts as done, and a number that is a pull request is refused before anything is written, naming `gea pr close N`: Gitea's issue routes accept pull requests, so without the check `gea issue close 7` would close pull request 7.

`gea pr close 42 43` and `gea pr reopen 42 43` follow the same rule: every pull request named (by number, URL or branch) is found, and a merged one refused, before any is changed. With none named, the branch you are on picks the one pull request, as before; `-c` and `-d` apply to each. A pull request already closed (or, for `reopen`, open) is left alone with a note, its comment not posted, and counts as done; `-d` still deletes its head branch, unless the branch has moved past the pull request since (past `refs/pull/N/head`, which Gitea leaves where the pull request was). Whichever the state, `-d` keeps a head branch that another open pull request uses as head or base, since Gitea closes a pull request whose base branch is deleted, and, in a fork, one that an open pull request into the parent repository comes from (or every branch, when the parent's pull requests cannot be read); a kept branch is said in a note with the reason.

## 19. `issue list --kind` and `--no-assignee`, and `issue timeline`

Gitea's issue route lists pull requests too. `gea issue list` asks for issues only, as `gh issue list` shows, and `--kind pulls` or `--kind all` asks for the others; with `all` a `KIND` column says which row is which, and a note on stderr reminds you that `gea issue close` refuses a pull request (`gea pr close` is the verb for those). `--no-assignee` has no server filter behind it, so `gea` filters while it reads: `-L 5 --no-assignee` is five unassigned issues. `gh` spells both as search qualifiers (`is:pr`, `no:assignee`), which Gitea's search does not have. `--since` and `--until` filter on the time an issue was last updated, because that is the only time Gitea's filter reads; a bare date given to `--until` includes that day, as it does for `gea times list`.

`gea issue timeline N` (and `gea pr timeline N`) lists everything that happened on an issue or pull request (comments, labels, state changes, references, locks, due dates), one row per event, oldest first; `--json` gives Gitea's own event documents. `gh` shows a summary of the same under `gh issue view`, and has no list of its own.

## 20. Due dates, refs, boards and dependencies on `create` and `edit`

`issue create` and `issue edit` (and `pr create`, `pr edit`) take the Gitea fields `gh` has no counterpart for. `--deadline DATE` sets the due date, which is a day: a bare `YYYY-MM-DD`, or an RFC 3339 timestamp whose date is taken as written, in its own offset (`2026-12-31T22:00:00-05:00` is the 31st). It is sent as 23:59:59 at UTC+13 (10:59:59 UTC), which is that day in every zone from UTC-10 to UTC+13, so the server shows the day you gave whatever its own zone (a server east of UTC+13, at UTC+13:45 or UTC+14, shows the next day, and one at UTC-11 or UTC-12 the day before); an edit writes it in that offset, where Gitea leaves an edited due date at the end of the day it was written for, so a date set on create reads back the same as one set on edit, and `--remove-deadline` clears it. `gea` shows a due date as its UTC day, so one set in Gitea's web UI from a zone west of UTC can show a day later. `--ref` names the branch or tag an issue refers to (issues only: a pull request's ref is its head). `-p/--project TITLE` on create and `--add-project`/`--remove-project` on edit put the issue on a project board by title, matched ignoring case, or by `id:N`, in the board's default column (bare digits are a title first and an id only when no title has them; both at once are refused). Both the repository's boards and its owner's are searched: a title on both is the one whose case matches too, and otherwise, or for two boards with one title, is refused with the ids listed rather than guessed (pass `id:N` instead), as is one board given on both `--add-project` and `--remove-project`, and a side whose boards you cannot read counts as having none; `gh`'s `--project` names a GitHub project instead. `--blocked-by N`/`--blocks N` on `issue create`, and `--add-blocked-by`, `--remove-blocked-by`, `--add-blocks`, `--remove-blocks` on `issue edit` and `pr edit`, record dependencies, the same as `gea issue depends`. Another user's boards are never picked, since only that user can change them. Every board and every other issue is looked up before anything is written (before the editor opens, too), so a typo creates or changes nothing. Once the issue exists, each board and each dependency is a step of its own: a failed one does not stop the rest, and the command then fails (with the first failed step's exit code, 1 for a refusal) listing what was done, what failed and why, and the commands that finish only what is left, naming each board by id (with `--host` and `-R` when the command was given either or named another repository than the checkout's, so they run as printed from anywhere). An edit treats the boards and dependencies it writes after its `PATCH` the same way, and `pr create` its reviewer request. A dependency that is already recorded is left alone with a note. `issue create --recover` restores the boards (saved by id, so a renamed board is still found), dependencies and `--attachment` files a failed create was given; one that has gone since is skipped with a warning naming it, rather than refusing the recover.

## 21. Comments by id or your last, and attachments

`gh issue comment` and `gh pr comment` take `--edit-last` and `--delete-last`, and so do `gea issue comment` and `gea pr comment`, with the same meaning: your own newest comment there. `gea` adds `--edit <COMMENT-ID>` and `--delete <COMMENT-ID>` for any comment, because Gitea shows comment ids (`gea issue view --comments` and `gea pr view --comments` print them). A comment id is a database id shared by every issue on the instance, not an issue number, so a comment named by id is checked to be on the issue or pull request the command named before it is changed. Deleting asks for confirmation, or `--yes`. `-e` may come with `-b` or `-F`, whose text the editor then starts from; an edit with `-e` alone starts from the comment as it is.

Gitea stores files on issues, pull requests and comments; GitHub has no API for that, so `gh` has no counterpart. `gea issue attachment` and `gea pr attachment` have `list`, `upload`, `download`, `edit` (rename) and `delete`, each with `--comment <COMMENT-ID>` to act on one comment's files instead. Attachments are named by file name; Gitea allows two with one name, so an ambiguous name is refused with the ids listed and `--id` picks one. A `download` that would fetch two with one name (all of them, a pattern, or the name itself) is refused the same way before anything is fetched, since both would be written to one file. `--attachment FILE` on `issue create`, `issue comment` and `pr comment` attaches files to what was just written. With `--edit` or `--edit-last` and no text flag, the files go onto that comment and it is not edited. `upload` of several files tries every one, replacing a same-named file (`--clobber`) only once the new one is up; a failure stops nothing, and the command then reports what went up and the commands that finish the rest. Downloads take `release download`'s `-D`, `-O`, `-p`, `--clobber` and `--skip-existing`. The `pr attachment` leaves need the pull request named, since files and names follow it.

## 22. Actions runs: cancelling, downloading, and reading logs

- **`gea run cancel --hard`** marks a run cancelled at once (Gitea's force-cancel), for a runner that went away and will never acknowledge a normal cancel. `gh run cancel` has no such flag, and `gt`'s `--force` is the global `--force` here. A run that already finished is refused before anything is sent.
- **`gea run download --logs`** writes the run's log archive (`run-<id>-logs.zip`, every job's log). `gh run download` downloads artifacts only, and `gt` puts the archive on `run logs --output`; `--output` is a global here, and keeping every write to disk in one leaf lets `--dry-run` refuse it as a whole. Artifacts are unpacked into `<dir>/<name>/` as `gh` does; `--zip` keeps each archive.
- **Log timestamps are stripped.** Gitea starts every log line with an RFC 3339 instant; `run logs`, `run view --log` and `ci logs` drop it unless `--timestamps` keeps it. `run logs --failed` prints only the failed steps' lines of each failed job, and names the steps on stderr.
- **`run list -W/--workflow`** takes a workflow file or its display `name:`, and `-s` takes several statuses (`-s failure,cancelled`). `-w` stays `--web`, as on every other command. `--commit` takes a short SHA or a revision (`HEAD`), which is expanded before the query; Gitea compares the whole id.
- **A RUN may be left out** of `view`, `logs`, `jobs`, `watch`, `rerun`, `cancel` and `download`: on a terminal the newest runs are offered to pick from, and in a script it is a usage error naming `gea run list`. `run delete` always needs its RUN: picking something to destroy from a menu is too easy to get wrong.
- **`run watch --timeout` and `run logs --follow --timeout`** exit 8 (still pending) with the command that resumes the wait, and `run watch --expect-head REV` exits 1 when the run is of another commit, before any wait.

## 23. Runners, workflows, secrets and variables

- **`gea runner`** — runners at the scope they are registered at: this repository's, `--org`, `--user` (Gitea's per-user runners) or `--admin` (the instance's): `list`, `view`, `enable`, `disable`, `delete` and `token`. `gh` has no runner group. A runner is named by its id or its exact name; a name two runners share is refused with both ids, and told apart by id or by deleting one (Gitea cannot rename a runner). Bare digits are read as either, and refused when they are one runner's id and another's name; `id:12` or `name:12` says which. Only bare digits count, matched as a name as typed (`007` is not runner 7's name). When the listing that makes that check fails, `view`, `enable` and `disable` use the id with a warning, and `delete` reads it once more and then refuses, naming `id:N` to skip the check; `admin runner delete 12` keeps its id meaning, reading the runner by id alone and falling back to the name only when no runner has the id. `gea runner token` prints a registration token alone on stdout, for `act_runner register --token "$(gea runner token)"`. `gea run runners` and `gea admin runner list|delete` stay, and print the same thing: `admin runner list` now has `gea run runners`'s columns (`ID NAME STATUS LABELS BUSY DISABLED`, labels joined by `, `), so a script that cut its sixth column for the labels reads the fourth instead; `--json` is unchanged.
- **A workflow is named by its file or its display `name:`** on `workflow view`, `run`, `enable`, `disable` and `run list -W`, exactly or ignoring case; two workflows with the same name are refused with their files listed.
- **`workflow run --follow`** prints the run's logs as they arrive and exits as `run watch --exit-status` does (1 when the run failed, 8 at `--timeout`). `gh workflow run` returns at once. Inputs the command line did not give are asked for on a terminal (a choice is picked, a boolean is yes or no), except those the workflow gives a default, which are left out so the server applies it; a required input with a default is not missing; a disabled workflow is refused before anything is sent. `workflow view --web` opens the workflow's runs, and the human view lists the five newest.
- **`secret set` and `variable set` take `-f/--env-file`** (every `NAME=value` of a dotenv file, all names checked before any is set) **and `-d/--description`**, which is kept as it was when left out, where Gitea would clear it (except a `--user` secret's: Gitea cannot list user secrets, so it is cleared, as `-d`'s help says). `gea variable view` shows a variable's value and description.
## 24. `gea doctor`

`gh` has no doctor; `gt` has one, and `gea doctor` follows it in checking the instance, the account and the repository, and adds the rest of `gea`'s setup: `config.toml` and `hosts.toml`, the environment, which host a command here would use and why, that host's connection settings (`ca_file`, `client_cert`, `headers`, `insecure`, `http_timeout`), git and whether gea is its credential helper for the host, where SSH remotes connect (`ssh_host`), and whether the installed completion scripts came from this version. Each check that is not ok names a command that fixes it.

It checks only the host a command here would use, chosen as every command chooses it (`--host`, `GEA_HOST`, `-R`, the checkout's remote, `hosts.toml`); `gea auth status` checks every saved login. It writes nothing: an OAuth session is reported, never renewed, `hosts.toml` is not rewritten, and nothing is asked. `gt`'s doctor also looks for a newer release; `gea doctor` contacts nothing but the host, and `gea upgrade --check` answers that.

The report is a list of checks (`name`, `status`, `detail`, `fix`), so `--json`, `--csv`, `--jq` and `--template` work on it as on any list. It exits 1 when a check failed, with `--json` too, as `gea pr checks` does; `gea auth status --json` exits 0 instead because it copies `gh auth status`, and `gh` has no doctor to copy.

## 25. Shell completion asks gea, and the instance

`gh completion` prints a script that calls back into `gh` (cobra's `__complete`), and a few commands complete values. `gea completion` does the same with clap's engine, and completes values everywhere it can tell what an argument names: commands and flags, `gea raw` operations and their flags (built for the one group on the line), hosts, logins and aliases from the configuration, git remotes and branches, `--json`/`--csv` field names, and from the selected instance issue and pull request numbers, labels, milestones, branches, tags, releases, workflows, runs, secrets, variables, boards, users, organizations and teams. An argument is recognised by its type or its name, so new commands are covered without a list to keep.

Instance lookups use the host a command on that line would use, and only one `hosts.toml` saves (or the environment names, as in CI) with a saved credential; a half-typed `--host` or `-R host/…` is never contacted, and whether to ask at all is settled from the configuration before the keyring is read. `owner/` completes that owner's newest repositories and `owner/na` searches its own for `na`. A repository typed with a saved host first (`-R localhost:3000/o<TAB>`) completes on that host, and the checkout's own repositories are offered as `-R` takes them (`host/owner/name` when on another saved host). Boards come from the repository and its owner (`--owner`'s alone for `gea project --owner`), and an owner from you, your organizations and, once something is typed, matching users. Someone to assign or ask for review comes from the repository's assignees; any other user is searched for by name once something is typed. A user alias that a command added later has the name of (`doctor`) no longer runs, whether typed or reached through another alias: the command does, and each run that reaches the name says how to rename the alias (`gea doctor` lists it too). A team named alone (`repo create --team`, `search issues --team`) completes its name in the organization the line names, or the repository's owner; an `org/team` argument completes organizations, then their teams. Values at another scope come from the scope the line names: an organization's labels, secrets and variables with `--org`, the user's variables with `--user` (user secrets cannot be listed, so they offer nothing), the repository's otherwise. Issues, pull requests, milestones and boards are listed in the state the command acts on (closed ones for `reopen`, open ones for `close` and `merge`, both otherwise). Each lookup is one page of at most 50; the requests go out together, and whatever has answered within a second and a half is offered. Nothing is written (no token is renewed, nothing is cached) and nothing is printed: a failure is simply no candidates. `gea config set api_completion disabled` turns lookups off, globally or with `--host` for one instance.

bash's script hands gea the whole line, so a value bash itself splits at `:`, `=` or `@` (`-R localhost:3000/o/r`, `--json=number`) is read whole, and only the part after the break is inserted. bash and elvish insert a candidate as it is, so one the shell would split or expand (a label with a space, a `$` or a glob character, or one starting with `~` or `#`) is left out there, while names such as `größe` are offered; PowerShell gets such a value in single quotes, and zsh and fish quote what they insert. `gea completion <shell> --static` prints the self-contained script clap generates instead, for a shell that should never run gea while completing: it covers commands, flags and `gea raw` group names only. Every script ends with a `# gea <version> … completion` comment, which `gea doctor` uses to spot one an older gea left behind; From this version on, `gea upgrade` and the doctor's fix regenerate a `--static` script as `--static`, and treat one with no marker (left by an earlier gea, which wrote only self-contained scripts) as static too. An upgrade *to* this version is run by the older gea, which regenerates with plain `gea completion <shell>` and so installs the dynamic script; `gea completion <shell> --static` writes the static one again.

## 26. Pull request flags that match `gh`, and where they differ

These follow `gh`'s spelling and meaning: `pr merge --admin`, `--match-head-commit SHA`, `--disable-auto`, `-F/--body-file` and `-e`; `pr create --no-maintainer-edit` and `--fill-verbose`; `pr create -r ORG/TEAM` and `pr edit --add-reviewer/--remove-reviewer` with `gh`'s team syntax; `pr list -d/--draft`.

Where they differ:

- **`pr list -m/--milestone`, `--no-assignee` and `--sort`** have no `gh pr list` flag (`gh` spells the first two as search qualifiers). The milestone is a title, and on `pr` only, a numeric id is accepted too. `--draft` and `--no-assignee` are filtered while reading, under the same bound as `-a` and `-S`, because Gitea's pull request list has neither filter.
- **`pr merge --match-head-commit`** takes an abbreviated SHA as well as a full one, and is checked against the pull request's head before the merge is asked for, so a head that moved is refused (exit 1) without a request; the server checks it again when it merges. **`--disable-auto`** with nothing scheduled is the same refusal ("no automatic merge is scheduled"), not a missing-repository error. With `-e`, the editor opens on the subject Gitea would write for the merge style, and its first line becomes the subject.
- **`pr edit --maintainer-edit/--no-maintainer-edit`** turns the setting on or off after creation; `gh` can only set it when the pull request is created. `pr create` sends the setting only with `--no-maintainer-edit`, so otherwise the server's default stands.
- **A team reviewer** must be a team of the organization that owns the repository. Any other team, or any team at all on a repository a user owns, is refused before anything is written, so `pr create -r other/team` opens no pull request.
- **`pr checkout` always does what `gt pr checkout --update` does.** Run it again on a pull request whose branch you already have and the branch is fast-forwarded to the new head, the branch you are on included; a branch with commits the pull request does not have is refused unless `-f` resets it (and `-f` on the branch you are on needs a clean working tree). There is no `--update` flag.

## 27. Pull request verbs and flags `gh` does not have

- **`pr checks --required`** keeps the checks the base branch's protection requires, read from `GET /branches/<base>` (no admin rights needed), and shows a required pattern nothing has reported for yet as pending, so it exits 8 until it does. When the base requires no checks at all it notes so and exits **0** with an empty table: the server would merge, so `gea pr checks --required && gea pr merge` stays correct (`gt` errors here). **`--watch`** polls (`-i/--interval`, default 5s; `--timeout`, default 1h, `0` for none) until every check has finished, stops at the first failure, follows the head if it moves, and exits 8 if it times out. A **`warning`** status counts as failed everywhere, because Gitea folds it into `failure` and blocks the merge on it.
- **`pr diff --path`, `--exclude`, `--name-status`, `--stat`** (also on `commit diff`) filter and summarise the diff; `--exclude` has no `-e`, which means `--editor` everywhere in `gea`. `pr diff --web` opens the pull request's files page.
- **`pr update-branch [--rebase]`** brings the head branch up to date with the base on the server (the web UI's "Update branch"); an AGit pull request is refused with how to do it locally.
- **`pr list --local`** lists this clone's branches, each with its pull request (matched by name in this repository, or by head commit for a fork's), its state and its checks, with its own `--json` fields (`gea schema pr list`). It takes no other list filter, no `-R` and no `--page`, and refuses a repository named by `$GEA_REPO`: the branches are matched against the repository this checkout resolves.
- **`pr clean`** deletes a merged or closed pull request's local branch (the head branch by name first, else by its head commit, so a renamed one too, but never the base, the default branch or one tracking the base; `--ignore-sha` looks by name only), then its head branch on the server unless it is in a fork, then a fork's remote no branch tracks, if gea added it (one you added is only named); on the branch, it switches to the base and fast-forwards it. A local branch with commits the pull request does not have is kept, nothing is deleted, and it exits 1. `gh` has no such verb; `gh pr merge -d` does the local half.
- **`pr backport --to BRANCH`** (repeatable) cherry-picks a merged pull request's commits with `-x` onto a new branch from each target, pushes it, and opens "<title> (backport of #N to BRANCH)" with the original's labels and milestone (`-m` for another). A conflict undoes that target and the command exits 1 at the end; `--keep` stops on the backport branch instead (exit 1, after printing the pull requests already opened and naming the targets not reached), and `--continue` finishes it. The branch name flag is `--branch` with no `-b`, which means body. Every exit path returns to the branch it started on, except a kept conflict.

- **`pr pin [--position N]`, `pr unpin` and `pr delete`** act on the pull request through Gitea's issue routes. `pin` and `unpin` leave a pull request already in that state alone, with a note, and exit 0. `pr delete` takes several pull requests: every one is found before any is deleted, one confirmation names them all, and the branches stay; `pr close` is the reversible alternative. `gh` has `pr lock` but none of these three.
