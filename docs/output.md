# Output

`gea` copies `gh`'s output contract deliberately, because that contract is what makes a CLI scriptable and because a great many people already have it in their fingers. This document records the contract, and — more importantly — the three places we **deliberately differ**, so those differences do not later look like bugs. Divergences that are about *flags* rather than about output live in [gh-differences.md](gh-differences.md).

## The pipeline

```
Value ─> project (--json: keep requested top-level keys)
       ─> jq   (--jq: jaq, in-process)
       ─> render (--template | JSON | Table/TSV)
```

Projection happens **before** jq, matching `gh`. So `--json state --jq '.[].number'` yields nulls: `number` was projected away before jq ran. That is surprising exactly once, and it is `gh`'s behaviour, so we keep it.

## Terminal versus pipe

| | terminal | piped |
| --- | --- | --- |
| Table | space-padded columns, dim underlined header, `Showing N of M` banner | **TAB-separated, no header, no padding, no truncation, empty cells preserved** |
| JSON | pretty-printed | compact |
| Colour | on unless disabled | off unless forced |
| Pager | used | never |

The piped form is a stable interface. `gea pr list | cut -f2` works, and empty cells stay empty rather than collapsing, so column positions never shift.

A file named by `--output` gets the piped form, whatever the terminal and whatever `--color`, `CLICOLOR_FORCE` or `GEA_FORCE_TTY` say: it is read by a program, so `gea pr diff 5 --output fix.patch` is a patch `git apply` takes and `gea pr list --output prs.tsv` is the TSV above. Notes and prompts still go to the terminal on stderr.

Environment:

- `NO_COLOR` (any non-empty value) or `CLICOLOR=0` disables colour.
- `CLICOLOR_FORCE` (set and not `0`) forces it even when piped.
- `GEA_FORCE_TTY`: an integer is an absolute width; a value ending in `%` is a percentage of the real width; any other non-empty value forces terminal behaviour with no width override.
- `GEA_PAGER` → `PAGER` → `gea config get pager`. Skipped when not a terminal, when the variable that answers is set but empty (`PAGER=` turns paging off rather than falling through to the config), or when the command is literally `cat`. `LESS=FRX` is injected only if `LESS` is unset; an empty `LESS=` is kept.
- `GEA_NO_COMPAT_NOTES=1` silences the "your server sent a value this build does not know" note.

## Divergence 1: field names are snake_case

`gh` uses camelCase (`headRefName`, `isDraft`). We use snake_case (`head_branch`, `draft`).

This looks like we broke compatibility, and it is worth being precise about why we did not. `gh`'s camelCase is not a style choice — it is fidelity to GitHub's **GraphQL** schema, which is camelCase. `gh`'s actual rule is *"field names are exactly the API's field names."* Gitea's REST API is snake_case. Applying `gh`'s rule to Gitea therefore yields snake_case; copying `gh`'s *output* instead would be cargo-culting.

Two concrete payoffs:

1. **One expression works at every layer.** These are the same filter, and all three work:
   ```bash
   gea api repos/{owner}/{repo}/pulls --jq '.[].head.ref'
   gea raw repo list-pull-requests o r --jq '.[].head.ref'
   gea pr list --json head --jq '.[].head.ref'
   ```
   Under camelCase, layer 1 passes the API through untouched (`head_repo`) while the other two would say `headRepo` — a permanent trap.
2. **Gitea's own API documentation is directly usable.** Every snippet a user copies from the Gitea docs or Swagger UI refers to snake_case names.

And a translation layer would have to be *bijective* for `--json` to round-trip. `html_url` → `htmlUrl` or `htmlURL`? `ssh_url`, `avatar_url`, `oid` all have contested camelizations. Zero translation means zero of those bugs.

There is deliberately **no `--json-case` flag**. If you need camelCase:

```bash
gea pr list --json number,head_branch \
  --jq 'map(with_entries(.key |= (split("_") | .[0] + (.[1:] | map(. | ascii_upcase[0:1] + .[1:]) | join(""))))) '
```

## Divergence 2: bare `--json` prints to stdout and exits 0

`gh pr list --json` prints the valid field names to **stderr** and exits **1**. `gea` prints them to **stdout** and exits **0**.

The reasoning: the user asked what fields exist and received a correct, complete answer. That is success, not failure. Treating it as an error makes the most natural discovery workflow impossible:

```bash
gea pr list --json | fzf --multi | paste -sd,     # pick fields interactively
gea pr list --json | grep -i url                  # what URL fields are there?
```

On a terminal the listing gains aligned type and description columns; piped, it is bare names, one per line, so the pipelines above work.

Field discovery also **short-circuits before any HTTP request**, so it needs neither authentication nor network. Asking what fields exist should not require a working token.

Every command with `--json` answers a bare `--json` this way. `project list` and `project view` did not until they gained field tables: a bare `--json` on them printed the whole document, and now lists their fields like every other command.

## Divergence 3: no `comfy-table`, and no box drawing

Output is space-padded columns with no borders, which is `gh`'s look. There is exactly one `Table` implementation, shared by the default human renderer and the `tablerender` template helper — two width algorithms would inevitably drift, and then `--template` output would not line up with default output for the same data.

Widths are computed with `unicode-width`, so CJK text and emoji align correctly rather than being counted as one column each.

## `--template`

Go `text/template` syntax, with `gh`'s helper functions: `tablerow`, `tablerender`, `timeago`, `timefmt`, `truncate`, `color`, `autocolor`, `join`, `pluck`, `hyperlink`.

```bash
gea pr list --json number,title,head_branch,updated_at --template \
  '{{range .}}{{tablerow (printf "#%v" .number | autocolor "green") .title .head_branch (timeago .updated_at)}}{{end}}'
```

`tablerender` flushes the buffered rows. **If you forget it, `gea` flushes automatically at the end of the template** — that omission is the single most common template mistake, and `gh` auto-flushes for the same reason.

A missing field evaluates to the empty string rather than erroring. Forgiving is correct here: a template is a display concern, and failing a whole command because one row lacked one field would be worse than printing a gap.

`timefmt` accepts a documented subset of Go layouts — `2006-01-02`, `2006-01-02 15:04:05`, `15:04`, and the names `RFC3339`, `RFC1123`, `Kitchen`, `DateOnly`, `TimeOnly`. Anything else is an error naming the supported set; full Go layout parsing is not attempted.

## `--jq`

`jaq` runs in-process, so **no `jq` binary is required**. Output rules match `jq`: a string result prints raw and unquoted, everything else prints as JSON, and multiple results print one per line. The filter is compiled once and reused across `--paginate` pages.

## Several targets, one document

This is the contract for a command that accepts several targets. Under `--json` it prints **one** JSON array: each target's document, in the order the targets were given, once the last is done. `--jq`, `--template` and `--csv` see that array, as they see a list's, so `--jq '.[].number'` and `--jq length` work as they do on `list`. A script reads one document rather than one per target.

With **one** target typed the output is that target's document, not an array of one, and a failure is that target's own error with its own exit code. Two names for the same target (`1 '#1'`) are acted on once but are still several typed, so they print an array. With several:

- Every target is checked before any is changed. When a check fails nothing is changed, and the error lists each failed check and says to run the whole command again.
- A target that fails while acting has no entry in the array: the array holds what succeeded, and the error then lists each failure, once, and says to run the command again for only those targets. When every target failed, nothing is printed on stdout.
- The exit code is the one the failures share (several targets not found exit 5, as one does), or 1 when they differ.
- A failure every later target would meet too stops the rest: the token refused or short of a scope (or a credential store or session that needs attention), the instance not reached (DNS, connection, TLS, timeout, proxy, a refused redirect), a gateway before it failing (502, 503, 504), the rate limit, or Ctrl-C. What was done is printed, the targets not tried are named on stderr, and the command exits with that failure's own code (4, 6, 7, 8, 130). A 403 or another 5xx does not stop the rest, since either can be about the one object a target named (an issue you may not delete, one the server cannot handle): it is listed with the other failures. `gea ci rerun` stops at a 403 and at every 5xx too, because the permission to rerun is the repository's, not one run's.
- Under `--dry-run`, when any target's write was withheld no array is printed: the dry-run report is the output.

The human view is printed per target as each one is done.

## Pagination

`--paginate` follows the collection to its last page; `--limit N` stops after N items in total, across all pages; `--slurp` (layer 1 only) wraps every page in one JSON array instead of printing each page's array in turn.

```bash
gea api 'repos/{owner}/{repo}/issues' --paginate --jq '.[].number'
gea api 'repos/{owner}/{repo}/issues' --paginate --slurp --jq 'length'
gea issue list --limit 500
```

Every porcelain list reads `-L`/`--limit` and `--paginate` the same way: it shows 30 items by default, `-L N` or `--limit N` changes that, and `--paginate` with no limit shows the whole collection. The lists whose routes wrap each page in an object (`search`, the Actions lists) are walked page by page to the same rules. The lists [gh-differences.md](gh-differences.md#9-global-flags-gh-does-not-have) names under `--page` also take `--page N`, and every other command refuses it rather than quietly printing page 1.

Gitea's specification declares **no `Link` header anywhere**, which is the mechanism the live API actually paginates with, so pagination is discovered at runtime and every signal is treated as optional. Iteration stops on the first of six rules:

| | rule |
| --- | --- |
| a | a `Link` header was present but has no `rel="next"` — authoritative |
| b | the page came back empty |
| c | no `Link` header at all, and this page is shorter than the **observed first page** |
| d | `X-Total-Count` is known and we have that many |
| e | the user's `--limit` is reached |
| f | 10,000 pages — a hard ceiling, which **errors** |

Two of those are subtle enough to be worth stating, because each was a real bug:

**Rule (c) compares against the observed first page, never the requested limit.** Gitea clamps `limit` to `max_response_items` (default **50**) silently: no warning, no header, no error. Ask for 100, get 50. The intuitive rule — "a page shorter than what I asked for is the last page" — would see `50 < 100`, conclude it had everything, and stop. `--limit 100` on a repository with 300 issues would print 50 and exit 0, and nobody would notice until a script quietly stopped after the first fifty.

**Rule (f) errors rather than truncating.** Rules (a)–(e) all require the server to cooperate — to send a header, to run out of items, or to honour `?page`. An instance that ignores `?page` and re-serves page 1 forever, behind a proxy that strips both headers, satisfies none of them and the walk never ends. The ceiling exists to stop that of our own accord; it raises an error because quietly returning the first 10,000 pages would be exactly the silent data loss rules (a)–(e) exist to prevent, wearing a safety feature's clothes. If you legitimately need more than half a million items, that is what `--limit` is for, and the error says so.

## Exit codes

| code | meaning |
| --- | --- |
| 0 | success — **including an empty result set**, and a `--dry-run` that stopped at a withheld write |
| 1 | generic failure, including a failed check (`pr checks`, `commit status`, `doctor`), failed CI (`ci`), a run of another commit than `run watch --expect-head` names, or several targets that failed in different ways (failures that share a code exit with it, as a single target does). A command whose main write happened but a step after it did not (`PartlyDone`: it lists what ran, what failed, and the commands that finish the job) exits with the first failed step's code, and with 1 when that step was refused as a usage error: `release delete --cleanup-tag` whose releases were deleted but a git tag was not, for one (the release is still in the `--json` output, and a warning gives the command that deletes the tag). When some releases failed as well, the run fails with those releases as the failed targets, and its hint names each tag left behind with the command that deletes it |
| 2 | usage error |
| 3 | a newer release is available (`upgrade --check`) — nothing failed |
| 4 | authentication or authorization required |
| 5 | not found |
| 6 | network or transport failure |
| 7 | server error (5xx) |
| 8 | rate limited, checks/CI still pending (`pr checks`, `commit status`, `ci`), no CI run appeared before `ci watch --appear-timeout`, or a command that waits with `--timeout` reached it first (`StillPending`) — all mean "no result yet; wait and retry" |
| 130 | interrupted |

A command given several targets ends with the code its failures share, or 1 when they differ; the failures that stop it before the rest are tried (see "Several targets, one document" above: credential, transport, a 502/503/504 gateway error, rate limit, Ctrl-C) end it with their own code instead. A 403 or another 5xx on one target does not stop the others.

0, 1, 2 and 4 match `gh`, which gives 3 no meaning. An empty list is success: `gea pr list --json number` on a repository with no open pull requests prints `[]` and exits 0, so `if gea pr list ...` tests reachability rather than emptiness.

3 is the one code that is neither success nor failure. `gea upgrade --check` exits 0 when the running binary is the newest release and 3 when a newer one exists, and it needs a code of its own for that: 1 is also what an unreadable release list exits with, so a script that took 1 to mean "there is an update" would act on a broken check as though it were an answer. With 3, the three outcomes stay apart:

```bash
gea upgrade --check; case $? in 0) ;; 3) gea upgrade ;; *) echo "could not check" >&2 ;; esac
```

A check that fails keeps the ordinary codes — 6 when github.com could not be reached, 8 when GitHub rate-limited the request, 1 otherwise — and is never reported as "up to date".

The same holds for `gea ci status` on a commit with no Actions runs: it notes that on stderr and exits 0. To gate on CI, use `gea ci watch`, which waits up to `--appear-timeout` for a run to appear and exits 8 (`CiNoRuns`) when none does, so `gea ci watch && gea pr merge` never merges a commit CI did not look at.

`SIGPIPE` is restored to its default disposition at startup, so `gea pr list | head -1` exits 0 silently instead of panicking with "failed printing to stdout".

## `--output`

`--output FILE` writes to FILE whatever the command would have written to stdout — the table, the document, the URL, the log — and nothing reaches stdout. Porcelain commands write there through the one output facade, so a new command honours it without trying. The file is opened once per run, on the first write, so a command that prints several things keeps all of them, and a command that fails before printing leaves an existing file untouched. Notes and warnings still go to stderr. The path is relative to the shell's directory, not to `--cwd`. A serial line with no carrier does not hold the command. A FIFO waits for its reader, as a shell redirect does, so `gea issue list --output p & cat p` works whichever starts first; a credential's FIFO is the exception (below).

A command that prints a credential (`auth token`, `auth export --web`, `runner token`, `user token create`) opens the file before it asks the server for anything, so a path that cannot be written stops it first. Without `--json`, `--jq` or `--template`, each prints the credential alone: its exact bytes into a pipe or a file, and as a line on a terminal. `user token create` names the token, its id and its scopes on stderr when that is a terminal, whatever stdout is; `--json` gives the whole record. A new file is created readable by you alone (mode 0600) and is written even where the filesystem reports another owner for it (CIFS, vfat with `uid=`, NFS with root squash), including the target of a symlink to a file that does not exist yet. An existing file of yours is narrowed to 0600 and written in place, and is emptied only when the credential is written, so a request that fails leaves the old one. On a filesystem that keeps no Unix modes (vfat, CIFS, some FUSE mounts) your file cannot be narrowed, so gea warns and writes it anyway. A file that was already there and is someone else's is refused, whatever kind it is (a FIFO included); a character device is written when the system owns it (`/dev/null`, `/dev/tty`) or it is your own terminal, and refused when it is another user's. A FIFO nobody is reading fails at once rather than waiting. A file gea created for a credential it then did not write is removed. A FIFO of yours, a terminal, `/dev/null`, `/dev/stdout` or `/dev/fd/N` is written to as it is, appended to when the shell opened it that way. Narrowing an existing file in place does not reach a process that already has it open: one that opened it while it was readable can still read what is written. When that matters, write the credential to a new path.

A path that is a terminal (`/dev/tty`, a `/dev/pts/N`) is drawn for as the terminal it is, and is filtered as one.

## `--csv`

`--csv FIELDS` selects fields exactly as `--json FIELDS` does, against the same field table, and writes them as CSV: a header row of the names in the order given, one row per item, RFC 4180 quoting, `\n` line endings, and a leading `'` on any text cell a spreadsheet would run as a formula: one starting with `=`, `@`, a tab, a carriage return or a line feed, or with `+` or `-` followed somewhere by `(`, `=`, `!`, `|` or `@` (`+SUM(A1)`, `-cmd|' /C calc'!A0`). A reaction (`+1`, `-1`), a negative number or a branch called `-fix-branch` is written as it is. A string cell is written as is, a number or boolean as its literal, `null` as an empty cell, and an array or object as compact JSON; a row whose only cell is empty is written `""`, never as a blank line, which many readers skip. Bare `--csv` lists the fields, like bare `--json`. It is an encoding of the one pipeline (`output::Encoding`), so every command with `--json` has it. It cannot be combined with `--json`, `--jq` or `--template`, or with `--dry-run` on a command that can write.

## `--dry-run`

The report of a dry run goes to stdout (or into the `--output` file, like any other output), after the command stops: one `Dry run: would send METHOD URL` block per withheld request with its body indented, and `Dry run: would run git …` per withheld `git` command. With `--json` or `--jq` on a command that can write, it is `{"dry_run":true,"requests":[…]}` instead (each request `{method,url,body}` or `{command}`), filtered by `--jq` when given, and that is then the whole of stdout: it is printed even when nothing was withheld (`"requests":[]`), the `--jq` always runs (so a broken one always fails), and whatever the command itself prints goes to stderr. Whether a command can write is decided per invocation: `notification list` reads, `notification list --mark-read` writes, and `gea api`/`gea web` go by the method they would send. Secret values in bodies, `?token=` and any `user@`/`user:pass@` in URLs are masked, and a URL in a body under a key ending in `url` that points anywhere but the instance shows only its scheme and host — a webhook receiver's secret is its path. `git` reads still run, without optional locks (`GIT_OPTIONAL_LOCKS=0`, as every gea git call has) and with automatic `gc` and `maintenance` turned off; a `fetch` of named refs (not `tag NAME`, and never `src:dst`) adds objects but moves no ref, tag or `FETCH_HEAD`. On git older than 2.29, which lacks `--no-write-fetch-head`, `FETCH_HEAD` is the one thing such a fetch still writes; on git older than 2.1, which lacks `--refmap`, the fetch is withheld instead, and on git older than 2.15, which cannot be stopped from refreshing the index, so is `status`. A dry run that fails before any write (a read that 404s) prints no JSON report: stdout stays empty and the error decides the exit code. One that fails after withholding writes prints them, with `"partial": true`, and the error still decides the exit code. A dry run of a command that only reads is just that command: it prompts, and opens an editor, as it would without the flag. A command that never writes keeps its ordinary output, and its ordinary `--json`. See `gea help formatting`.

## `GEA_ERROR_FORMAT=json`

With `GEA_ERROR_FORMAT=json` (or `GITEA_CLI_ERROR_FORMAT=json`), a failure is one line of JSON on stderr: `{"error":{"code":…,"kind":…,"message":…,"status":…,"request":…,"detail":…}}`. The exit code is unchanged; `kind` names its class (`usage`, `authentication`, `not_found`, …); `status` and `request` appear when the failure was the server's answer; `detail` is the full text report. Success output is never affected. See `gea help environment`.

