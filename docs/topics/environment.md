# Environment variables and global flags

Every global flag works with every command, before or after the command name:
`gea --repo o/r pr list` and `gea pr list --repo o/r` are the same command.

## Global flags

    --host HOST            the Gitea instance (also --hostname)
    --login USER           the account on that instance
    -R, --repo OWNER/NAME  the repository: owner/name, host/owner/name, or a URL
    --cwd DIR              run git in DIR: find the checkout there, and resolve a clone,
                           worktree or --source directory against it
    --json [FIELDS]        machine output; bare --json lists the fields
    --csv [FIELDS]         the same fields as CSV; bare --csv lists them
    -q, --jq EXPR          filter the JSON with a jq expression
    -t, --template TMPL    format the JSON with a Go template
    --limit N              at most N items, across pages
    --page N               page N of a list, --limit items to a page
    --paginate             follow pagination to the last page
    --dry-run              show the writes the command would make, and make none
    --no-input             never prompt or open an editor; fail with what to pass instead
    --output FILE          write the output to FILE
    --color WHEN           auto, always or never
    --sudo USER            act as another user (administrators)
    --otp CODE             a two-factor code, sent as X-GITEA-OTP
    --no-retry             send each request once
    --max-retries N        retry a retryable failure at most N times
    --insecure-skip-tls-verify
                           do not verify the server's TLS certificate, for this command
    --debug                print context and request details to stderr
    --force                allow binary output on a terminal

`--dry-run` sends the requests that only read and stops at the first one that would
change something, printing it instead (see `gea help formatting`). An expiring OAuth
token is still refreshed, and a lapsed web session still signed in, because the dry
run's own reads need them; nothing else is sent. Apart from storing such a renewed
credential, a dry run writes nothing to config.toml or hosts.toml.

## Environment variables

A few variables can also be spelled the way the official Gitea CLI (`gt`) spells them,
where the two tools mean the same thing by the name. These, and no others:

    GITEA_CLI_HOST           GEA_HOST
    GITEA_CLI_REPO           GEA_REPO
    GITEA_CLI_USER           GEA_USER
    GITEA_CLI_EDITOR         GEA_EDITOR
    GITEA_CLI_PAGER          GEA_PAGER
    GITEA_CLI_ERROR_FORMAT   GEA_ERROR_FORMAT

The `GEA_` name wins when both are set, and messages name the variable that was
actually used. `gt`'s other variables (`GITEA_CLI_CONFIG_DIR`, `GITEA_CLI_DATA_DIR`,
`GITEA_CLI_DOWNLOAD_URL`, …) name its own files and downloads, and gea ignores them.

An empty variable counts as unset, so an empty `GEA_HOST` falls through to
`GITEA_CLI_HOST`.
Two kinds of variable are the exception, because for them empty is an answer:

- The three switches, `GEA_PROMPT_DISABLED`, `GEA_NO_COMPAT_NOTES` and `GEA_CONTAINER`,
  are on when set to anything but `0`, the empty string included.
- The pager variables. An empty `GEA_PAGER` or `PAGER` means "no pager", deliberately,
  the same rule git uses: paging is off, and neither the next variable nor config.toml
  is consulted. An empty `LESS` (or `LV`) is a choice of no options, and is kept rather
  than replaced with gea's `FRX`.

    GEA_HOST, GITEA_HOST     the instance, overriding the checkout and hosts.toml
    GITEA_INSTANCE_URL       a last resort: the instance when no flag, GEA_HOST/GITEA_HOST,
                             checkout remote or hosts.toml entry names one
    GITEA_SERVER_URL         the same last resort after GITEA_INSTANCE_URL, inside Gitea
                             Actions (GITEA_ACTIONS=true) only: the instance the job runs on
    GEA_TOKEN, GITEA_TOKEN   an access token, used instead of stored credentials; see
                             "Which instance an environment token is for" below
    GEA_USER, GITEA_USER     the account, like --login
    GEA_REPO, GITEA_REPO     the repository, like --repo
    GEA_CONFIG_DIR           where config.toml and hosts.toml live
    GEA_CREDENTIAL_STORE     where tokens are kept: keyring, file or env
    GEA_WEB_SESSION          a web session exported with `gea auth export --web`, for CI
    GEA_EDITOR               the editor, overriding everything below
    GEA_PAGER                the pager, overriding PAGER and config.toml; empty: no pager
    GEA_PROMPT_DISABLED      switch: never prompt, like --no-input
    GEA_FORCE_TTY            format for a terminal even when piped; a number sets the width
    GEA_ERROR_FORMAT         how failures are reported on stderr: text or json
    GEA_NO_COMPAT_NOTES      switch: hide notes about values newer than this build
    GEA_CONTAINER            switch, set by the container image: `gea upgrade` says to pull
    GEA_COMPLETE             set by the scripts `gea completion` prints, to ask gea for the
                             completions of a command line; not for setting by hand
    XDG_CONFIG_HOME          the configuration directory's parent, when GEA_CONFIG_DIR is unset
    XDG_DATA_HOME            where `gea upgrade` installs shell completions
    NO_COLOR                 no colour
    CLICOLOR_FORCE           colour even when piped; CLICOLOR=0 turns automatic colour off
    COLUMNS                  the terminal width, when it cannot be measured
    GIT_EDITOR, VISUAL, EDITOR
                             the editor, in git's order; see "The editor" below
    PAGER                    the pager, when GEA_PAGER is unset; empty: no pager
    BROWSER                  the browser for --web, when config.toml names none
    SSH_AUTH_SOCK            the ssh-agent a login made with --ssh-agent-key signs through

## Which instance an environment token is for

A token from GEA_TOKEN or GITEA_TOKEN (and a session from GEA_WEB_SESSION) is for the
instance the environment names, when it names one, and is never sent to another:

- GEA_HOST or GITEA_HOST pairs the token with that instance outright. This is the way to
  say which instance a token is for: GEA_HOST=git.example.org GEA_TOKEN=… gea …
- Failing those, GITEA_INSTANCE_URL, or inside Gitea Actions GITEA_SERVER_URL, names the
  instance, and the token goes nowhere else: a job on a runner whose hosts.toml saves a
  different instance cannot hand that instance its token. The one exception is your own
  token: with GEA_TOKEN (not GITEA_TOKEN, which a CI platform may set for you), an
  instance you type on the command line, with --host or in -R host/owner/name, gets it,
  since you paired the two yourself.
- When the environment names no instance, the token is for whichever one the command uses.

A token held back is never dropped silently: gea warns, naming the variable, the instance
it is for and the variable that named it, and how to pair it with the host you meant. The
host itself then gets its own saved credential, or none; an unsaved --host is reported as
not configured. An instance known only from the environment (a job's GITEA_SERVER_URL)
has no login: `gea auth token` prints its environment token, `gea auth status` reports it
beside the saved instances, and `gea auth export --web` says there is no session filed
for it.

The git credential helper `gea auth setup-git` installs is stricter, since git runs it for
any host it is configured for: it answers with an environment token only for the instance
the environment names, never for one named only by --host. There it answers for an instance
with no saved login, and for a saved login whose own stores hold no token, as their
fallback; never for a --login it cannot find, nor for several logins with none active. In a job with only GITEA_SERVER_URL and GITEA_TOKEN, `gea auth setup-git`
configures the helper for the job's instance, and the helper gives git the token while it
is set in git's environment. A bare GEA_TOKEN, naming no instance, is never given to git.

## Instance settings

How to reach an instance is kept on its entry in hosts.toml and used by every command
that talks to it (the API, the web session, and git's clone, fetch and push of its
repositories). Set them at login (`gea auth login --ca-file … --client-cert …
--client-key … --header …`) or later with `gea config set KEY VALUE --host HOST`:

    ca_file        PEM CA certificate(s) to trust, on top of the system's (git: alone)
    client_cert    PEM client certificate, for an instance that requires one
    client_key     its unencrypted PEM key, when not inside client_cert
    headers        "Name: value" sent with every API and web request (never to git)
    insecure       true: skip certificate checks for this instance (prefer ca_file)

git takes `ca_file` differently from gea: as its whole CA bundle for the instance
(`http.<root>.sslCAInfo`, for the git gea runs and in what `gea auth setup-git` writes),
in place of the system's CAs rather than beside them. A file holding only a private CA is
enough for gea's own requests, but for git it must hold every CA the instance's certificate
chains to. `gea config set ca_file` and `gea auth setup-git` say so when they set it.

A header value written `$NAME` (or `${NAME}`) is read from the environment variable
NAME each time gea runs, so the secret need not be stored; an unset variable drops the
header with a warning. `http_timeout` in config.toml (globally or per host) is how long
a request may go with nothing moving in either direction before it fails: `30s`, `2m`, or
`0` for no limit. An upload or download that keeps moving is never cut off; the wait for the
answer, which starts when the whole request is sent, is.

## The editor

`-e/--editor`, and every other editor gea opens, runs the first of:

    GEA_EDITOR → editor in config.toml → GIT_EDITOR → git config core.editor
      → VISUAL → EDITOR → vi (notepad on Windows)

gea's own two settings come first; the rest is git's documented order, so an editor set
up for commit messages is the one gea opens too. An empty variable is skipped.

It runs on the terminal even when stdout is a pipe. With no terminal at all, an editor
chosen with GEA_EDITOR, config.toml, GIT_EDITOR or core.editor still runs (it may be one
that needs none, such as `code --wait`); VISUAL, EDITOR and the `vi` fallback do not,
since CI images export the first two as a matter of course: gea asks for -b/--body or
-F/--body-file instead.

## Errors as JSON

With `GEA_ERROR_FORMAT=json` a failure prints one line of JSON on stderr instead of
text. The exit code does not change (see `gea help exit-codes`), and stdout is untouched:

    {"error":{"code":4,"kind":"authentication","message":"…","status":401,"request":"GET /api/v1/user","detail":"…"}}

`kind` is one of failure, usage, update_available, authentication, not_found, network,
server, pending and cancelled, one per exit code. `status` and `request` are present
when the failure was an answer from Gitea. `detail` is the full text report, including
what to do. Any other value is ignored: gea warns about it once, on stderr, and reports
the failure as text with its usual exit code.
