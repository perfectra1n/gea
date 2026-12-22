# gea

A command-line interface for [Gitea](https://about.gitea.com), with commands similar to `gh`.

Use `gea pr`, `gea issue`, and `gea repo` for common tasks. For other API operations, use `gea raw` or `gea api`. The generated `raw` commands cover all 537 operations in the bundled Gitea 28.4.0 API specification, and 532 of them are driven against a real Gitea by the integration suite.

## Install

### Linux and macOS

```bash
curl -fsSL https://raw.githubusercontent.com/perfectra1n/gea/main/install.sh | sh
```

Installs to `~/.local/bin` (never needs `sudo`), verifies the published SHA-256, and installs shell completions (`gea completion --help`: they call `gea` back on each TAB, so issue numbers, labels, branches and other values complete from your instance; `gea config set api_completion disabled` turns that off). It probes your system to choose between the glibc and the statically linked musl build, so older distributions get a binary that actually runs. Set `GEA_INSTALL_DIR` to install elsewhere, or `GEA_VERSION` to pin a release.

### Windows

```powershell
irm https://raw.githubusercontent.com/perfectra1n/gea/main/install.ps1 | iex
```

### Container

```bash
docker run --rm -v "$PWD:/workspace" -e GEA_TOKEN ghcr.io/perfectra1n/gea pr list
```

Images are published to `ghcr.io/perfectra1n/gea` for `linux/amd64` and `linux/arm64`, tagged `latest`, `X.Y` and `X.Y.Z`. The image contains `git`, because `gea` reads the checkout to work out which server and repository a command is for. Authenticate with `GEA_TOKEN`: a container has no keyring for `gea auth login` to write to.

### Manual download

Archives for every supported target are attached to each [release](https://github.com/perfectra1n/gea/releases), each with a `.sha256` beside it and shell completions inside. v0.2.3 and v0.2.4 are the exception: they were published from the [fjo repository](https://github.com/perfectra1n/fjo/releases?q=gea-v), as `gea-v0.2.3` and `gea-v0.2.4`, and the install scripts fetch them from there. Releases after v0.2.5 also attach each target's binary on its own, which is what `gea upgrade` downloads.

Pick `-gnu` on Ubuntu 22.04+, Debian 12+, or Fedora 36+. Pick the statically linked `-musl` on anything older, on Alpine, and on RHEL/Rocky/Alma 9 and Amazon Linux 2023 — those ship glibc 2.34, just below what the `-gnu` build needs. `install.sh` makes this choice for you.

### From source

```bash
cargo install --git https://github.com/perfectra1n/gea --locked gea
```

Requires Rust 1.95 or newer. The trailing `gea` names the package to install: the workspace root is a virtual manifest, so cargo needs to be told which one. `--locked` builds against the committed `Cargo.lock` rather than re-resolving.

Then log in to your Gitea server:

```bash
gea auth login --host git.example.org
```

Run the commands below from a repository checkout, or pass `-R owner/repo` to select a repository.

```bash
gea pr list
gea pr create --fill                     # use the branch's commits for the title and body
gea issue list --label bug --state all -L 50
gea release create v0.1.0 ./dist/*        # create a release and upload its assets
gea ci                                   # CI for the branch you are on; exit 1 red, 8 running
gea ci logs 42                           # logs of the failed jobs in pull request 42's CI
gea commit status main                   # a commit's checks; exit 1 failed, 8 pending
sha=$(gea pr checks 42 --watch --required --json sha --jq .sha) &&
  gea pr merge 42 --match-head-commit "$sha"   # merge the commit whose required checks passed
gea run watch 1234 --exit-status         # wait for an Actions run to finish
```

Use `gea --help` to list command groups, or add `--help` to any command.

## Updating

```bash
gea upgrade              # install the newest release, if it is newer than this one
gea upgrade --check      # only report: exit 0 if current, 3 if a newer release exists
gea upgrade v0.2.6       # install exactly that version; an older one rolls back
gea upgrade --force      # reinstall even if that version is already installed
```

`gea upgrade` downloads the build for the platform the running binary was compiled for (a glibc build stays glibc, a musl build stays musl), checks its SHA-256, runs it once to confirm it starts and reports the right version, and then renames it over the installed binary. If anything fails, the installed binary is left as it was. Completion scripts that `install.sh` installed are regenerated; none are created. A binary you run through a symlink is replaced where the link points.

It only happens when you run it. `gea` never checks for updates in the background, no other command prints an update notice, and nothing else contacts github.com. The requests are unauthenticated: no Gitea token and no GitHub token is sent. If the release list cannot be read (GitHub allows 60 unauthenticated API requests an hour per address), that is reported as an error, never as "up to date"; `gea upgrade v<version>` does not use the API.

The checksum is published in the same release as the binary, so it detects a corrupted or truncated download, not a compromised release. What is trusted is HTTPS to github.com, the same as `install.sh`.

`gea upgrade` refuses, and says what to do instead, when:

- the binary was installed with `cargo install` (it is under `$CARGO_HOME/bin` or `~/.cargo/bin`): update it with `cargo install`;
- it is running in the container image, which sets `GEA_CONTAINER=1`: pull a newer image tag;
- its directory is not writable by you: whatever installed it there should update it. `gea upgrade` never asks for `sudo`.

Releases up to v0.2.5 have no standalone binary, so `gea upgrade v0.2.5` prints the `install.sh` command (with `GEA_VERSION`) that installs that version instead. `gea upgrade --check` works everywhere, including where upgrading is refused.

## Status

`gea` is under active development. Coverage is measured rather than described:

| Plane | Surface | Covered |
| --- | --- | --- |
| Request contract (hermetic) | generated operations | 537 / 537 |
| Against a real Gitea | generated operations | 532 / 537 |
| Against a real Gitea | porcelain commands | 240 / 240 |

The contract plane checks that every generated command composes the request its metadata declares — method, path substitution, per-parameter encoding, query keys, body types. It runs in the ordinary test suite and needs no Docker.

The live plane boots a throwaway Gitea 28.4.0 and drives real lifecycles against it. It is the only thing that can show the server disagreeing with its own published specification, and it regularly does.

No operation is exempted in [`spec/live-coverage.toml`](spec/live-coverage.toml). Five are not yet driven live: cheap routes whose tests are simply not written yet. `.mise/config.toml` names each one, and the budget only goes down.

```bash
mise run test             # hermetic: contract plane included, no Docker
mise run itest            # the live plane (needs Docker)
mise run coverage-check   # both, then the ratchet that prints the table above
```

See [`crates/gea-itest/tests/`](crates/gea-itest/tests/) for the cases covered.

One known limitation: permission advice for `gea api` infers the required token scope from the URL. It can differ from the scope recorded for the equivalent generated command.

## API access

### Common commands

Commands such as `gea pr`, `gea repo`, and `gea issue` infer repository context, prompt for missing values, and format results as tables. Some combine several API requests. These hand-written commands are called *porcelain* in the contributor documentation.

### Generated commands: `gea raw`

`gea raw` provides typed flags for every operation in the bundled API specification. Each command's help shows its HTTP method and path. Path parameters can be positional arguments or flags.

```bash
gea raw --help
gea raw search pull request
gea raw repo list-git-hooks myorg myrepo
gea raw repo get-contents myorg myrepo src/main.rs
```

Use `--dry-run` to inspect a request without sending it:

```console
$ gea raw repo create-pull-request myorg myrepo \
    --title "Fix typo" --head fix --base main --dry-run
Dry run: would send POST https://gitea.example.com/api/v1/repos/myorg/myrepo/pulls
  {
    "base": "main",
    "head": "fix",
    "title": "Fix typo"
  }
```

`--body-file -` reads a JSON body from stdin. Individual field flags override values in that body. If an operation has its own `--repo` parameter, use `-R` for the global repository option.

### Direct requests: `gea api`

Use `gea api` for a specific path under `/api/v1`, including endpoints newer than the bundled specification. `{owner}`, `{repo}`, and `{branch}` use the resolved repository context.

```bash
gea api version
gea api user --jq .login
gea api 'repos/{owner}/{repo}/pulls' --paginate --jq '.[].number'
gea api -X POST -f title=hi 'repos/{owner}/{repo}/issues'
gea api -i repos/myorg/myrepo             # include the status line and headers
```

`-f` sends string values. `-F` accepts JSON types or reads a file when the value starts with `@`; `@-` reads stdin.

## Output

Tables use aligned columns in a terminal and tab-separated values when piped. Piped tables have no headers or padding and preserve empty cells. Progress and warnings go to stderr.

```bash
gea pr list
gea pr list | cut -f2
gea pr list --json number,title,head_branch
gea pr list --json number --jq '.[].number'
gea pr list --json                       # list available fields without a network request
gea pr list --json number,title,updated_at \
  --template '{{range .}}{{tablerow .number .title (timeago .updated_at)}}{{end}}'
```

JSON field names match the API, usually in `snake_case`. `--jq` runs in-process; no separate `jq` installation is needed. `--template` supports Go-style templates and table helpers.

Use `--paginate` to fetch all pages, `--limit N` to cap the total number of items, or `--page N` for the Nth slice of a list. `--csv number,title` writes the same fields as CSV, and `gea schema` lists the fields of every command as JSON. See [Output](docs/output.md) for formatting rules, pagination, and exit codes.

Any command that changes something can be previewed with `--dry-run`: it reads what it needs, stops at its first write, and prints that request (or `git` command) instead of sending it. `--no-input` turns every prompt into an error naming the flag to pass instead, and `GEA_ERROR_FORMAT=json` reports failures as one line of JSON. `gea help environment`, `gea help exit-codes` and `gea help formatting` cover the rest, and `gea man` prints man pages.

## Differences from `gh`

| Option | `gea` behavior |
| --- | --- |
| `--json` fields | API names such as `head_branch`, not `headRefName` |
| `--json` without fields | Lists available fields on stdout and exits successfully, without a request |
| `-R/--repo` | Selects `owner/repo`, not a Git remote name |
| `--template` | Formats output; use `repo edit --as-template` or `repo create --from-template` for template repositories |
| `--limit` | Caps result counts |

`-t` is reserved for output templates, so titles use `--title`. The local limit option on `pr list` is `-L`; `repo sync` uses `-f` to force a sync. See [Differences from gh](docs/gh-differences.md) for details.

## Accounts and authentication

You can configure multiple servers and multiple accounts per server:

```bash
gea auth login --host gitea.com               # paste a token
gea auth login --host gitea.com --web         # or log in through your browser
gea auth status
gea auth switch --host gitea.com
gea pr list --host git.example.org
```

Which server a command talks to is decided in this order: `--host` (or `$GEA_HOST`/`$GITEA_HOST`), then a host named inside `-R host/owner/name`, then the current checkout's git remote, and only then the `active` host. So `gea pr list` inside a clone of `code.example/them/proj` talks to `code.example` no matter which host `gea auth switch` selected last, and `gea repo set-default` settles a checkout with several plausible remotes. `--debug` prints the host and the repository it was chosen for, so you can always see why.

`--web` uses Gitea's own OAuth2 provider: your browser opens, you click Authorize, and no secret crosses the clipboard. The session renews itself and lapses after about 30 days, so CI should keep using a token, which does not expire. Over SSH, add `--no-browser`. See [OAuth login](docs/oauth.md).

Tokens are stored in the OS keyring when available. Without a keyring, use `GITEA_TOKEN` or explicitly choose file storage. Token files use `0600` permissions.

An instance behind a private CA, one that requires a client certificate, or one behind an access proxy that wants headers is set up once, and every later command (API, web and git) uses the settings:

```bash
gea auth login --host git.internal --ca-file corp-ca.pem --with-token < token.txt
gea config set client_cert ~/me.pem --host git.internal
gea config set headers 'CF-Access-Client-Secret: $CF_SECRET' --host git.example.org
```

Instead of a token, a login can sign every API request with an SSH key already on your account: `gea auth login --host git.example.org --ssh-key ~/.ssh/id_ed25519`, or `--ssh-agent-key` to let ssh-agent sign (RSA keys included).

`gea auth setup-git` registers a Git credential helper so Git can use your saved token. The helper ignores Git's credential-removal requests, so a rejected push does not remove your `gea` login. `--all` configures every host you have a login for, `--local` writes the current repository's `.git/config` instead of your global one, and `--keep-helpers` keeps other helpers for the host (a password manager's, say) and adds gea's after them.

## Gitea features

```bash
gea pr create --agit --topic fix-typo
gea times add 42 1h25m
gea stopwatch start 42
gea wiki list
gea mirror add https://github.com/example/repo --interval 8h
gea package list myorg --type cargo
gea transfer start newowner
gea admin user list
gea branch protect main --required-approvals 2 --add-status-check ci/build
gea tag protect 'v*' --add-allowed myorg/release
gea commit compare main...feature
gea pr backport 42 --to release/1.2
gea pr clean 42
```

AGit creates a pull request by pushing to `refs/for/<branch>/<topic>`, without a fork or new branch. Push the same topic to update the request. Use `--force-push` after rewriting the commits.

Repository Git hooks are available through `gea git-hook list`, `view`, `edit`, and `disable`. Disabling a hook clears its script; it does not remove the hook from Gitea's fixed set.

## Errors

Errors include a description, relevant details, and suggested commands. Server error messages are preserved, with secrets redacted.

When something does not work and the error does not say why, run `gea doctor`. It checks the host a command in this directory would use (its connection settings, whether it answers, whether your credential works, the repository), git and its credential helper, SSH remotes and the installed completion scripts, and prints the command that fixes each problem it finds. It contacts only that host and changes nothing; `gea auth status` checks every saved login.

For repository-related 404 responses, `gea` checks whether the repository is accessible before reporting a missing resource. If the repository itself is inaccessible, the error lists possible causes rather than assuming it was deleted.

## Limitations

- `~/.ssh/config` is not read, so an SSH `Host` alias in a remote (`git@work-forge:o/r.git`) resolves only once the instance's `ssh_host` names it: `gea config set ssh_host work-forge --host git.example.org`. `gea repo set-default` also selects the repository without parsing the remote.
- No third-party extension commands or TUI.
- No translated messages.
- No persistent cache of GET responses. Instance capabilities are cached for the current process.
- `--sudo` is a global option, not a separate per-command option.

## Development

[mise](https://mise.jdx.dev) installs the pinned toolchain and tools from `.mise/config.toml`. Local checks and CI use the same tasks:

```bash
mise run build-release
mise run test             # unit and snapshot tests; no Docker required
mise run test-doc
mise run codegen-check    # check generated code against the bundled specification
mise run itest            # integration tests; requires Docker
mise run ci               # all CI checks
```

`mise tasks` lists available tasks. To run Cargo directly:

```bash
cargo build --release
cargo nextest run --workspace --locked
cargo test --workspace --doc --locked
cargo xtask codegen --check
cargo xtask itest
```

`rust-toolchain.toml` pins the Rust version for Cargo users. The nextest configuration excludes Docker integration tests from the default run; `cargo xtask itest` builds the CLI and runs them against a temporary Gitea instance.

CI also checks code-quality counts, startup time, and binary size. When a count drops, lower its budget in the same change. See [Ratchets](docs/ratchets.md).

## Project layout

| Crate | Contents |
| --- | --- |
| `gitea-core` | HTTP, authentication, pagination, errors, configuration, and Git context |
| `gitea-model` | Generated API types and deserializers |
| `gitea-client` | Generated client methods and metadata |
| `gea-raw` | Generated-command CLI built from metadata |
| `gea` | CLI commands and output formatting |
| `xtask` | Code generation and development tasks |
| `gea-itest` | Integration tests against Gitea |

`gitea-core`, `gitea-model`, and `gitea-client` can also be used as a Rust SDK.

## Documentation

- [API layers](docs/layers.md)
- [OAuth login](docs/oauth.md)
- [Output and exit codes](docs/output.md)
- [Differences from gh](docs/gh-differences.md)
- [Command conventions](docs/porcelain-conventions.md)
- [CI budgets](docs/ratchets.md)
- [Contributing](CONTRIBUTING.md)

## Related tools

- [`tea`](https://gitea.com/gitea/tea): Gitea's official CLI.
- [`fjo`](https://github.com/perfectra1n/fjo): the Forgejo CLI `gea` was ported from, with the same architecture and command set.

## License

AGPL-3.0-only. See [LICENSE](LICENSE).
