//! `gea user` — the authenticated user and other people: keys, tokens, follows, stars, watches.
//!
//! # `token create` is the one endpoint that refuses your token
//!
//! `POST /users/{username}/tokens` (and, on Gitea, the sibling list and delete routes) is gated
//! behind `reqBasicAuth()` on the server: a Bearer token is **not** accepted, no matter its scopes.
//! That is deliberate on Gitea's side — a token must not be able to mint another token — and it
//! shapes this module:
//!
//! * a second [`gitea_core::http::Client`] is built with HTTP Basic credentials for those three
//!   routes only, at the same base URL, with the same user agent and retry policy;
//! * the password is **never** a flag. It comes from a hidden prompt, or from stdin when there is
//!   no terminal (`printf '%s' "$PASS" | gea user token create ci`), so it cannot land in shell
//!   history, in `ps` output, or in a CI log;
//! * `--otp` (global) is passed through, because an account with 2FA enabled needs it here.
//!
//! `list` and `delete` try the ordinary token first and fall back to Basic **only** if the server
//! refuses — so on an instance that does allow a token, no password is ever asked for.
//!
//! # The `sha1` is shown once, and only once
//!
//! Gitea returns the token's plaintext exactly once, in the creation response; there is no route
//! that can ever show it again. So `token create` prints it as its *result* on stdout, the token
//! alone (exact bytes into a pipe, so `TOKEN=$(gea user token create ci)` works, as does
//! `--jq .sha1`), and says on stderr that this was the only chance, with its name, id and scopes. It is never written to a log, a config file, or a keyring by this command:
//! storing it is `gea auth login`'s job, and doing it in two places would mean two places to leak
//! from.

mod keys;

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_client::{Api, query};
use gitea_core::error::{ErrorKind, Result};
use gitea_core::http::Client;
use gitea_core::types::{RepoSlug, Scope};
use gitea_model::{
    AccessToken, CreateGpgKeyOption, CreateKeyOption, GpgKey, PublicKey, Repository, User,
};

use crate::args::{DefaultOwner, RepoArg, UserArg, YesArg};
use crate::cmd::auth::mint::{self, PasswordAsk, Then, TokenName, needs_basic_auth};
use crate::cmd::support;
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::output::table::{defang_line, defang_prose_line};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Show a user; defaults to you
    View(ViewArgs),
    /// Search the instance's users
    List(ListArgs),
    /// SSH keys
    #[command(name = "ssh-key", subcommand)]
    SshKey(KeyCmd),
    /// GPG keys
    #[command(name = "gpg-key", subcommand)]
    GpgKey(GpgCmd),
    /// Access tokens (password authentication required)
    #[command(subcommand)]
    Token(TokenCmd),
    /// Follow a user
    Follow(UserArgs),
    /// Stop following a user
    Unfollow(UserArgs),
    /// Star a repository
    Star(RepoArgs),
    /// Unstar a repository
    Unstar(RepoArgs),
    /// List starred repositories
    Stars(StarsArgs),
    /// Watch a repository
    Watch(RepoArgs),
    /// Stop watching a repository
    Unwatch(RepoArgs),
}

#[derive(Debug, Subcommand)]
pub enum KeyCmd {
    /// List SSH keys
    List(KeyListArgs),
    /// Add an SSH key from a file, or from stdin with `-`
    Add(KeyAddArgs),
    /// Show one of your SSH keys, by id or title
    View(keys::KeyViewArgs),
    /// Delete an SSH key by id
    Delete(KeyDeleteArgs),
}

#[derive(Debug, Subcommand)]
pub enum GpgCmd {
    /// List GPG keys
    List(KeyListArgs),
    /// Add an armoured GPG public key from a file, or from stdin with `-`
    Add(GpgAddArgs),
    /// Show one of your GPG keys, by id or key id
    View(keys::GpgViewArgs),
    /// Print the token to sign with your key, to prove it is yours
    ///
    /// Sign and verify in one pipe:
    ///   gea user gpg-key token | gpg -a --default-key KEY-ID --detach-sig | gea user gpg-key verify KEY-ID -
    Token,
    /// Mark a GPG key verified, with a signature of the token
    Verify(keys::GpgVerifyArgs),
    /// Delete a GPG key by id
    Delete(KeyDeleteArgs),
}

#[derive(Debug, Subcommand)]
pub enum TokenCmd {
    /// List your access tokens
    List(TokenListArgs),
    /// Create an access token and print it once
    Create(TokenCreateArgs),
    /// Delete an access token by name or id
    Delete(TokenDeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The user, or `@me`
    #[arg(value_name = "USER")]
    pub user: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Match logins, names and emails against this text
    #[arg(value_name = "QUERY")]
    pub query: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct KeyListArgs {
    /// Whose keys to list; defaults to you
    #[arg(value_name = "USER")]
    pub user: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
pub struct KeyAddArgs {
    /// A file containing one public key; `-` reads stdin
    #[arg(value_name = "FILE")]
    pub file: support::FileArg,
    /// A label for the key; defaults to the key's own comment
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct GpgAddArgs {
    /// A file containing an armoured public key; `-` reads stdin
    #[arg(value_name = "FILE")]
    pub file: support::FileArg,
    /// An armoured signature, when the instance asks you to prove the key is yours
    #[arg(long, value_name = "FILE")]
    pub signature: Option<support::FileArg>,
}

#[derive(Debug, ClapArgs)]
pub struct KeyDeleteArgs {
    /// The key's id, as printed by `list`
    #[arg(value_name = "ID")]
    pub id: i64,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct TokenListArgs {
    /// Whose tokens; defaults to you
    #[arg(long, value_name = "USER")]
    pub username: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
pub struct TokenCreateArgs {
    /// A name for the token, so you can recognise it later
    #[arg(value_name = "NAME")]
    pub name: TokenName,
    /// A scope, e.g. `read:repository`, `write:issue`, or `all`; repeatable
    #[arg(long = "scope", value_name = "SCOPE")]
    pub scopes: Vec<String>,
    /// Whose account to create it on; defaults to you
    #[arg(long, value_name = "USER")]
    pub username: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
pub struct TokenDeleteArgs {
    /// The token's name or id, as printed by `list`
    #[arg(value_name = "NAME | ID")]
    pub token: String,
    /// Whose account; defaults to you
    #[arg(long, value_name = "USER")]
    pub username: Option<UserArg>,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct UserArgs {
    /// The user
    #[arg(value_name = "USER")]
    pub user: UserArg,
}

#[derive(Debug, ClapArgs)]
pub struct RepoArgs {
    /// The repository as `owner/name`; defaults to the one you are in
    #[arg(value_name = "REPO")]
    pub repo: Option<RepoArg>,
}

#[derive(Debug, ClapArgs)]
pub struct StarsArgs {
    /// Whose stars; defaults to you
    #[arg(value_name = "USER")]
    pub user: Option<UserArg>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    // `token create` prints the token's value: `--output`'s file keeps it from other users.
    let creates_token = matches!(args.command, Cmd::Token(TokenCmd::Create(_)));
    let emit = if creates_token { emit.secret() } else { emit };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::View(a) => view(emit, &api, a).await,
            Cmd::List(a) => list(emit, globals, &api, a).await,

            Cmd::SshKey(KeyCmd::List(a)) => ssh_list(emit, globals, &api, a).await,
            Cmd::SshKey(KeyCmd::Add(a)) => ssh_add(rt, emit, &api, a).await,
            Cmd::SshKey(KeyCmd::View(a)) => {
                keys::ssh_view(emit, &api, a, support::Reach::of(globals)).await
            }
            Cmd::SshKey(KeyCmd::Delete(a)) => ssh_delete(rt, &api, a).await,

            Cmd::GpgKey(GpgCmd::List(a)) => gpg_list(emit, globals, &api, a).await,
            Cmd::GpgKey(GpgCmd::Add(a)) => gpg_add(rt, emit, &api, a).await,
            Cmd::GpgKey(GpgCmd::View(a)) => {
                keys::gpg_view(emit, &api, a, support::Reach::of(globals)).await
            }
            Cmd::GpgKey(GpgCmd::Token) => keys::gpg_token(emit, &api).await,
            Cmd::GpgKey(GpgCmd::Verify(a)) => {
                keys::gpg_verify(emit, &api, a, support::Reach::of(globals)).await
            }
            Cmd::GpgKey(GpgCmd::Delete(a)) => gpg_delete(rt, &api, a).await,

            Cmd::Token(TokenCmd::List(a)) => token_list(rt, emit, globals, &api, a).await,
            Cmd::Token(TokenCmd::Create(a)) => token_create(rt, emit, globals, &api, a).await,
            Cmd::Token(TokenCmd::Delete(a)) => token_delete(rt, globals, &api, a).await,

            Cmd::Follow(a) => follow(rt, &api, a, true).await,
            Cmd::Unfollow(a) => follow(rt, &api, a, false).await,

            Cmd::Star(a) => star(rt, globals, &api, a, true).await,
            Cmd::Unstar(a) => star(rt, globals, &api, a, false).await,
            Cmd::Stars(a) => stars(emit, globals, &api, a).await,

            Cmd::Watch(a) => watch(rt, globals, &api, a, true).await,
            Cmd::Unwatch(a) => watch(rt, globals, &api, a, false).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::View(_) | Cmd::List(_) => FieldTable::Op("userGet"),
        Cmd::SshKey(KeyCmd::List(_) | KeyCmd::Add(_) | KeyCmd::View(_)) => {
            FieldTable::Op("userCurrentListKeys")
        }
        Cmd::GpgKey(GpgCmd::List(_) | GpgCmd::Add(_) | GpgCmd::View(_) | GpgCmd::Verify(_)) => {
            FieldTable::Op("userCurrentListGPGKeys")
        }
        Cmd::GpgKey(GpgCmd::Token) => {
            FieldTable::Prose("this command prints the token alone, ready to pipe into gpg")
        }
        Cmd::Token(TokenCmd::List(_)) => FieldTable::Op("userGetTokens"),
        Cmd::Token(TokenCmd::Create(_)) => FieldTable::Op("userCreateToken"),
        Cmd::Stars(_) => FieldTable::Op("userCurrentListStarred"),
        Cmd::SshKey(KeyCmd::Delete(_))
        | Cmd::GpgKey(GpgCmd::Delete(_))
        | Cmd::Token(TokenCmd::Delete(_))
        | Cmd::Follow(_)
        | Cmd::Unfollow(_)
        | Cmd::Star(_)
        | Cmd::Unstar(_)
        | Cmd::Watch(_)
        | Cmd::Unwatch(_) => FieldTable::Prose(
            "this command reports what it changed on stderr and prints no document",
        ),
    }
}

// ------------------------------------------------------------------------------ view / list

async fn view(emit: &mut Emit, api: &Api, args: &ViewArgs) -> Result<()> {
    let user = match args.user.as_ref().and_then(UserArg::login) {
        Some(u) => api.user().get(u).await?,
        _ => api.user().get_current().await?,
    };
    emit.detail(
        support::to_value(&user)?,
        vec![
            ("login".to_owned(), Cell::name(user.login.clone())),
            ("name".to_owned(), Cell::prose(user.full_name.clone())),
            ("id".to_owned(), Cell::name(user.id.to_string())),
            ("email".to_owned(), Cell::name(user.email.clone())),
            ("bio".to_owned(), Cell::prose(user.description.clone())),
            ("location".to_owned(), Cell::prose(user.location.clone())),
            ("website".to_owned(), Cell::name(user.website.clone())),
            ("followers".to_owned(), Cell::name(user.followers_count.to_string())),
            ("following".to_owned(), Cell::name(user.following_count.to_string())),
            ("starred".to_owned(), Cell::name(user.starred_repos_count.to_string())),
            (
                "admin".to_owned(),
                Cell::name(support::render::yes_no(user.is_admin, YesNo::YesBlank)),
            ),
            ("visibility".to_owned(), Cell::name(user.visibility.to_string())),
            (
                "created".to_owned(),
                Cell::name(support::render::ago(user.created.as_ref(), Blank::Empty)),
            ),
            (
                "last login".to_owned(),
                Cell::name(support::render::ago(user.last_login.as_ref(), Blank::Empty)),
            ),
            ("url".to_owned(), Cell::name(user.html_url.clone())),
        ],
    )
}

async fn list(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &ListArgs) -> Result<()> {
    let (users, _): (Vec<User>, _) = support::pages(globals, async |page, size| {
        let q = query::UserSearchQuery {
            q: args.query.clone(),
            page: Some(page),
            limit: Some(size),
            ..Default::default()
        };
        Ok((api.user().search(&q).await?.data, None))
    })
    .await?;

    emit.list_value(support::to_value(&users)?, users.len(), Shown::truncated("users"), |t| {
        t.headers(["LOGIN", "NAME", "EMAIL", "ADMIN", "CREATED"]);
        for u in &users {
            t.row([
                Cell::name(u.login.clone()),
                Cell::prose(u.full_name.clone()),
                Cell::name(u.email.clone()),
                Cell::name(support::render::yes_no(u.is_admin, YesNo::YesBlank).to_owned()),
                Cell::name(support::render::ago(u.created.as_ref(), Blank::Empty)),
            ]);
        }
    })
}

// -------------------------------------------------------------------------------- ssh keys

async fn ssh_list(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &KeyListArgs,
) -> Result<()> {
    let window = support::Window::new(None, globals);
    let keys: Vec<PublicKey> = match args.user.as_ref().and_then(UserArg::login) {
        // Another user's keys are public information and need no token; your own come from
        // `/user/keys`, which also reports keys you have not made public.
        Some(u) => {
            let q = query::UserListKeysQuery::default();
            window.drain(api.user().list_keys(u, &q)).await?
        }
        None => {
            let q = query::UserCurrentListKeysQuery::default();
            window.drain(api.user().current_list_keys(&q)).await?
        }
    };

    emit.list_value(support::to_value(&keys)?, keys.len(), Shown::truncated("SSH keys"), |t| {
        ssh_key_table(t, &keys);
    })
}

/// The SSH key listing, shared with `admin user key list`.
pub(crate) fn ssh_key_table(t: &mut crate::output::Table, keys: &[PublicKey]) {
    t.headers(["ID", "TITLE", "TYPE", "FINGERPRINT", "ADDED"]);
    for k in keys {
        t.row([
            Cell::name(k.id.to_string()),
            Cell::prose(k.title.as_str()),
            Cell::name(key_type(&k.key)),
            Cell::name(k.fingerprint.as_str()),
            Cell::name(support::render::ago(k.created_at.as_ref(), Blank::Empty)),
        ]);
    }
}

async fn ssh_add(rt: &Runtime, emit: &mut Emit, api: &Api, args: &KeyAddArgs) -> Result<()> {
    let material = support::value_file::read_value("<FILE>", &args.file, support::Shape::Verbatim)?;
    let key = ssh_key_body(&material, args.title.as_deref())?;
    let created = api.user().current_post_key(&key).await?;
    support::note(
        rt.term(),
        &format!("added SSH key {} ({})", created.id, defang_prose_line(&created.title)),
    );
    emit.detail(
        support::to_value(&created)?,
        vec![
            ("id".to_owned(), Cell::name(created.id.to_string())),
            ("title".to_owned(), Cell::prose(created.title.to_string())),
            ("fingerprint".to_owned(), Cell::name(created.fingerprint.to_string())),
        ],
    )
}

/// Build the request body, deriving a title when none was given.
///
/// An OpenSSH public key is `<type> <base64> [comment]`, and the comment is almost always
/// `user@host` — a better label than anything a tool could invent, and the one the web UI shows
/// when you paste the same key. Only when there is no comment does this fall back.
pub(crate) fn ssh_key_body(material: &str, title: Option<&str>) -> Result<CreateKeyOption> {
    let key = material.trim();
    if key.is_empty() {
        return Err(support::usage(
            "no key material: pass a path to a `.pub` file, or `-` to read one from stdin"
                .to_owned(),
        ));
    }
    // The private-key check comes **first**, and the order is the point: a PEM file is also
    // multi-line, so checking line count first would answer "that looks like more than one key"
    // to someone who just tried to upload their private key — a message that hides the real
    // problem behind a plausible one.
    if key.starts_with("-----BEGIN") {
        return Err(support::usage(
            "this is a private key; nothing was sent. Use the matching .pub file.".to_owned(),
        ));
    }
    if key.lines().count() > 1 {
        return Err(support::usage(
            "that looks like more than one key: a public key is one line, \
             `ssh-ed25519 AAAA… you@host`. Add keys one at a time"
                .to_owned(),
        ));
    }
    let mut parts = key.split_whitespace();
    let kind = parts.next().unwrap_or_default();
    if !kind.starts_with("ssh-") && !kind.starts_with("ecdsa-") && !kind.starts_with("sk-") {
        return Err(support::usage(format!(
            "{kind:?} is not an SSH key type; a public key line starts with ssh-ed25519, \
             ssh-rsa, ecdsa-sha2-nistp256, or sk-ssh-ed25519@openssh.com"
        )));
    }
    let comment = parts.nth(1).unwrap_or_default();
    Ok(CreateKeyOption {
        key: key.to_owned(),
        title: match title {
            Some(t) => t.to_owned(),
            None if !comment.is_empty() => comment.to_owned(),
            None => "added by gea".to_owned(),
        },
        // Only meaningful for deploy keys; a user key is never read-only.
        read_only: Some(false),
    })
}

async fn ssh_delete(rt: &Runtime, api: &Api, args: &KeyDeleteArgs) -> Result<()> {
    support::confirm(args.yes, support::Action::Fragment(&format!("delete SSH key {}", args.id)))?;
    api.user().current_delete_key(args.id).await?;
    support::note(rt.term(), &format!("deleted SSH key {}", args.id));
    Ok(())
}

// -------------------------------------------------------------------------------- gpg keys

async fn gpg_list(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &KeyListArgs,
) -> Result<()> {
    let window = support::Window::new(None, globals);
    let keys: Vec<GpgKey> = match args.user.as_ref().and_then(UserArg::login) {
        Some(u) => {
            let q = query::UserListGpgKeysQuery::default();
            window.drain(api.user().list_gpg_keys(u, &q)).await?
        }
        None => {
            let q = query::UserCurrentListGpgKeysQuery::default();
            window.drain(api.user().current_list_gpg_keys(&q)).await?
        }
    };

    emit.list_value(support::to_value(&keys)?, keys.len(), Shown::truncated("GPG keys"), |t| {
        t.headers(["ID", "KEY ID", "EMAILS", "CAN SIGN", "VERIFIED", "EXPIRES"]);
        for k in &keys {
            t.row([
                Cell::name(k.id.to_string()),
                Cell::name(k.key_id.clone()),
                Cell::name(k.emails.iter().map(|e| e.email.clone()).collect::<Vec<_>>().join(", ")),
                Cell::name(support::render::yes_no(k.can_sign, YesNo::YesBlank).to_owned()),
                Cell::name(support::render::yes_no(k.verified, YesNo::YesBlank).to_owned()),
                Cell::name(support::render::ago(k.expires_at.as_ref(), Blank::Empty)),
            ]);
        }
    })
}

async fn gpg_add(rt: &Runtime, emit: &mut Emit, api: &Api, args: &GpgAddArgs) -> Result<()> {
    support::value_file::one_stdin(&[
        ("<FILE>", Some(&args.file)),
        ("--signature", args.signature.as_ref()),
    ])?;
    let armored = support::value_file::read_value("<FILE>", &args.file, support::Shape::Verbatim)?;
    if !armored.contains("BEGIN PGP PUBLIC KEY BLOCK") {
        return Err(support::usage(
            "that does not look like an armoured PGP public key; export one with \
             `gpg --armor --export KEY-ID`"
                .to_owned(),
        ));
    }
    let signature = match &args.signature {
        Some(file) => {
            support::value_file::read_value("--signature", file, support::Shape::Verbatim)?
        }
        None => String::new(),
    };
    let created = api
        .user()
        .current_post_gpg_key(&CreateGpgKeyOption {
            armored_public_key: armored,
            armored_signature: Some(signature),
        })
        .await?;
    support::note(
        rt.term(),
        &format!("added GPG key {} ({})", created.id, defang_line(&created.key_id)),
    );
    emit.detail(
        support::to_value(&created)?,
        vec![
            ("id".to_owned(), Cell::name(created.id.to_string())),
            ("key id".to_owned(), Cell::name(created.key_id.to_string())),
            (
                "verified".to_owned(),
                Cell::name(support::render::yes_no(created.verified, YesNo::YesBlank)),
            ),
        ],
    )
}

async fn gpg_delete(rt: &Runtime, api: &Api, args: &KeyDeleteArgs) -> Result<()> {
    support::confirm(args.yes, support::Action::Fragment(&format!("delete GPG key {}", args.id)))?;
    api.user().current_delete_gpg_key(args.id).await?;
    support::note(rt.term(), &format!("deleted GPG key {}", args.id));
    Ok(())
}

// ---------------------------------------------------------------------------------- tokens

async fn token_list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &TokenListArgs,
) -> Result<()> {
    let username = UserArg::resolve_or_me(args.username.as_ref(), api).await?;
    let window = support::Window::new(None, globals);
    let q = query::UserGetTokensQuery::default();

    // The token first: if this instance allows it, nobody is asked for a password.
    let attempt: Result<Vec<AccessToken>> =
        window.drain(api.user().get_tokens(&username, &q)).await;
    let tokens = match attempt {
        Ok(t) => t,
        Err(e) if needs_basic_auth(&e) => {
            support::note(
                rt.term(),
                "this instance requires a password for the token routes (a token is not accepted \
                 there, by design)",
            );
            let basic = basic_api(rt, globals, &username, Then::Read)?;
            window.drain(basic.user().get_tokens(&username, &q)).await?
        }
        Err(e) => return Err(e),
    };

    emit.list_value(support::to_value(&tokens)?, tokens.len(), Shown::truncated("tokens"), |t| {
        t.headers(["ID", "NAME", "SCOPES", "LAST EIGHT", "CREATED"]);
        for tok in &tokens {
            t.row([
                Cell::name(tok.id.to_string()),
                Cell::name(tok.name.clone()),
                Cell::name(tok.scopes.join(", ")),
                // The last eight characters are all Gitea keeps of the value, and they are what
                // lets you tell two tokens apart. Not a secret: they cannot be used to authenticate.
                Cell::name(tok.token_last_eight.clone()),
                Cell::name(support::render::ago(tok.created_at.as_ref(), Blank::Empty)),
            ]);
        }
    })
}

async fn token_create(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &TokenCreateArgs,
) -> Result<()> {
    // Ask who we are *before* prompting for a password, so the prompt can name the account.
    // `@me`, like leaving --username out, is resolved with the token; creating one is how you
    // get a working token, so there may be none, and the password prompt needs the account.
    let username = match args.username.as_ref().and_then(UserArg::login) {
        Some(u) => u.to_owned(),
        None => UserArg::Me.resolve(api).await.map_err(|e| {
            if needs_basic_auth(&e) || matches!(e.kind(), ErrorKind::NotAuthenticated { .. }) {
                support::usage(
                    "creating a token needs the account's name, and there is no working token to \
                     ask the server who @me is; pass --username <user>"
                        .to_owned(),
                )
            } else {
                e
            }
        })?,
    };

    let basic = basic_client(rt, globals, &username, Then::Write)?;
    let scopes: Vec<Scope> = args.scopes.iter().map(|s| Scope::from(s.as_str())).collect();
    // The token exists once it is minted, and is shown only now: its destination first.
    emit.open_now()?;
    let created = mint::mint(&basic, &username, &args.name, &scopes).await?;

    announce(&created, emit.machine());
    print_created(emit, &created)
}

/// What is said beside the token, on stderr whenever that is a terminal ([`support::aside`]),
/// so `TOKEN=$(gea user token create ci)` still tells the person it is the only chance to see
/// it: that, a missing scope, and (unless `machine`, whose record carries them) the token's
/// name, id and scopes.
fn announce(created: &AccessToken, machine: bool) {
    support::aside("save this token now; Gitea will not show it again");
    if created.scopes.is_empty() {
        support::aside(
            "note: no --scope was specified. Token access is limited, and scopes cannot be changed later.",
        );
    }
    if !machine {
        support::aside(&format!(
            "created token {} (id {}) with scopes {}",
            crate::output::table::defang_line(&created.name),
            created.id,
            crate::output::table::defang_line(&support::render::dash(&created.scopes.join(", "))),
        ));
    }
}

/// The created token as the command's output: with `--json`, `--jq` or `--template` the whole
/// record; otherwise the token alone, through the one credential printer (exact bytes into a
/// pipe or `--output`, a line on a terminal), as `auth token` and `runner token` print theirs.
fn print_created(emit: &mut Emit, created: &AccessToken) -> Result<()> {
    if emit.machine() {
        return emit.detail_names(support::to_value(created)?, vec![]);
    }
    emit.credential(&created.sha1)
}

async fn token_delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &TokenDeleteArgs,
) -> Result<()> {
    let username = UserArg::resolve_or_me(args.username.as_ref(), api).await?;
    support::confirm(
        args.yes,
        support::Action::Fragment(&format!(
            "delete the token {} from {}'s account",
            args.token, username
        )),
    )?;
    // Same fallback as `list`: the route may or may not accept a token depending on the instance.
    match api.user().delete_access_token(&username, &args.token).await {
        Ok(()) => {}
        Err(e) if needs_basic_auth(&e) => {
            basic_api(rt, globals, &username, Then::Write)?
                .user()
                .delete_access_token(&username, &args.token)
                .await?;
        }
        Err(e) => return Err(e),
    }
    support::note(rt.term(), &format!("deleted the token {}", args.token));
    Ok(())
}

/// A second client, authenticated with a password, for the three token routes.
///
/// Same base URL, same connection — only the credential differs. The password is read here and
/// dropped with the client: it is never stored, never logged, and never passed as an argument (so
/// it cannot appear in `ps` or in shell history).
fn basic_client(rt: &Runtime, globals: &GlobalOpts, username: &str, then: Then) -> Result<Client> {
    let missing = format!(
        "this endpoint needs {username}'s password (a token is refused there by design), and gea \
         cannot ask for it here; pipe it in: printf '%s' \"$PASS\" | {}",
        support::Reach::of(globals).command("user token …"),
    );
    let ask =
        PasswordAsk { user: username, may_prompt: support::can_prompt(rt), missing: &missing };
    let password = mint::password(&ask, then)?;
    mint::basic_client(
        rt.client().web_base(),
        rt.connection(),
        username,
        &password,
        globals.otp.as_deref(),
    )
}

fn basic_api(rt: &Runtime, globals: &GlobalOpts, username: &str, then: Then) -> Result<Api> {
    basic_client(rt, globals, username, then).map(Api::new)
}

// ------------------------------------------------------------------- follow / star / watch

async fn follow(rt: &Runtime, api: &Api, args: &UserArgs, add: bool) -> Result<()> {
    let user = args.user.resolve(api).await?;
    if add {
        api.user().current_put_follow(&user).await?;
        support::note(rt.term(), &format!("following {user}"));
    } else {
        api.user().current_delete_follow(&user).await?;
        support::note(rt.term(), &format!("no longer following {user}"));
    }
    Ok(())
}

async fn star(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &RepoArgs,
    add: bool,
) -> Result<()> {
    let slug = target_repo(rt, globals, api, args).await?;
    if add {
        api.user().current_put_star(&slug.owner, &slug.name).await?;
        support::note(rt.term(), &format!("starred {slug}"));
    } else {
        api.user().current_delete_star(&slug.owner, &slug.name).await?;
        support::note(rt.term(), &format!("unstarred {slug}"));
    }
    Ok(())
}

async fn stars(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &StarsArgs) -> Result<()> {
    let window = support::Window::new(None, globals);
    let repos: Vec<Repository> = match args.user.as_ref().and_then(UserArg::login) {
        Some(u) => {
            let q = query::UserListStarredQuery::default();
            window.drain(api.user().list_starred(u, &q)).await?
        }
        None => {
            let q = query::UserCurrentListStarredQuery::default();
            window.drain(api.user().current_list_starred(&q)).await?
        }
    };

    emit.list_value(
        support::to_value(&repos)?,
        repos.len(),
        Shown::truncated("starred repositories"),
        |t| {
            t.headers(["REPOSITORY", "STARS", "DESCRIPTION", "UPDATED"]);
            for r in &repos {
                t.row([
                    Cell::name(r.full_name.clone()),
                    Cell::name(r.stars_count.to_string()),
                    Cell::prose(r.description.clone()),
                    Cell::name(support::render::ago(r.updated_at.as_ref(), Blank::Empty)),
                ]);
            }
        },
    )
}

async fn watch(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &RepoArgs,
    add: bool,
) -> Result<()> {
    let slug = target_repo(rt, globals, api, args).await?;
    if add {
        let info = api.user().current_put_subscription(&slug.owner, &slug.name).await?;
        support::note(
            rt.term(),
            &format!(
                "watching {slug}{}",
                if info.subscribed {
                    String::new()
                } else {
                    " (the server reports otherwise)".to_owned()
                }
            ),
        );
    } else {
        api.user().current_delete_subscription(&slug.owner, &slug.name).await?;
        support::note(rt.term(), &format!("no longer watching {slug}"));
    }
    Ok(())
}

/// The repository a star/watch acts on: the argument, then `-R`, then the checkout.
async fn target_repo(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &RepoArgs,
) -> Result<RepoSlug> {
    match &args.repo {
        Some(r) => r.complete(rt.certain_host(globals, r.host())?, api, DefaultOwner::Me).await,
        None => Ok(rt.repo(globals)?.slug.clone()),
    }
}

/// The type prefix of an OpenSSH public key, for the listing's TYPE column.
fn key_type(key: &str) -> String {
    key.split_whitespace().next().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use gitea_core::error::Error;

    use super::*;
    use crate::output::Term;

    /// Bug this prevents: `user token list --dry-run` on an instance that wants a password for
    /// the token routes sending a real `GET` with an empty one. Only a write, which the dry run
    /// withholds anyway, may skip the password; a read still needs it, and with no terminal and
    /// nothing on stdin that is a usage error rather than a wrong request.
    #[test]
    fn a_dry_run_skips_the_password_only_for_a_write() {
        use crate::runtime::testing;
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "[]")));
        testing::install(testing::Seam {
            transport: fake.clone(),
            git: gitea_core::context::git::FakeGit::repo,
        });
        let globals = GlobalOpts { dry_run: true, ..GlobalOpts::default() };
        crate::session::begin(&globals);
        let rt = Runtime::new(&globals).expect("a seam runtime");

        assert!(basic_api(&rt, &globals, "tester", Then::Write).is_ok());
        let e =
            basic_api(&rt, &globals, "tester", Then::Read).expect_err("a read needs the password");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert_eq!(fake.call_count(), 0);

        testing::clear();
        crate::session::begin(&GlobalOpts::default());
    }
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use gitea_core::types::ids::KeyId;
    use std::sync::Arc;

    /// Bug this prevents — and the reason this check is worth the lines: pointing `ssh-key add` at
    /// `~/.ssh/id_ed25519` instead of `id_ed25519.pub` and uploading a **private** key.
    #[test]
    fn a_private_key_is_refused_and_never_sent() {
        let e = ssh_key_body("-----BEGIN OPENSSH PRIVATE KEY-----\nb3Blb…\n", None).unwrap_err();
        assert!(e.to_string().contains("private key"), "{e}");
        assert!(e.to_string().contains("nothing was sent"), "{e}");
    }

    /// The title defaults to the key's own comment, which is what the web UI shows for the same
    /// paste — and is more useful than a generated label.
    #[test]
    fn a_key_title_defaults_to_the_keys_comment() {
        let body = ssh_key_body("ssh-ed25519 AAAAC3Nz ada@thinkpad", None).unwrap();
        assert_eq!(body.title, "ada@thinkpad");
        assert_eq!(body.read_only, Some(false));

        let body = ssh_key_body("ssh-ed25519 AAAAC3Nz ada@thinkpad", Some("laptop")).unwrap();
        assert_eq!(body.title, "laptop");

        // No comment at all still produces something recognisable.
        let body = ssh_key_body("ssh-rsa AAAAB3Nz", None).unwrap();
        assert_eq!(body.title, "added by gea");
    }

    #[test]
    fn a_file_with_several_keys_or_no_key_is_refused() {
        assert!(ssh_key_body("", None).is_err());
        assert!(ssh_key_body("ssh-ed25519 A a\nssh-ed25519 B b\n", None).is_err());
        let e = ssh_key_body("hello world", None).unwrap_err();
        assert!(e.to_string().contains("not an SSH key type"), "{e}");
    }

    /// The token routes are the one place a Bearer token is refused. Bug this prevents: prompting
    /// for a password on a 404 (the user does not exist) or on a rate limit, neither of which a
    /// password would fix.
    #[test]
    fn only_an_auth_refusal_triggers_the_password_fallback() {
        assert!(needs_basic_auth(&Error::new(ErrorKind::Forbidden {
            server_message: "Only signed in user is allowed to call APIs".to_owned(),
        })));
        assert!(needs_basic_auth(&Error::new(ErrorKind::NotAuthenticated {
            host: "git.example.org".to_owned(),
        })));
        // A missing user, or a rate limit, is not something a password fixes.
        assert!(!needs_basic_auth(&Error::new(ErrorKind::ResourceNotFound {
            kind: gitea_core::error::Resource::Token,
            id: "ci".to_owned(),
            slug: None,
            org: None,
            // Discovered locally: there was no server reply to quote.
            server_message: None,
        })));
        assert!(!needs_basic_auth(&Error::new(ErrorKind::RateLimited {
            host: "git.example.org".to_owned(),
            retry_after: None,
        })));
    }

    /// `token create` prints the value once and says so. Bug this prevents: the `sha1` being
    /// dropped from the output (Gitea can never show it again), or being written to stderr where
    /// `$(…)` cannot capture it; and, into a pipe or `--output`, a `name<TAB>…` table instead of
    /// the token, so `TOKEN=$(gea user token create ci)` held four rows. The token is the
    /// output, through the one credential printer, exact bytes into a pipe.
    #[tokio::test]
    async fn a_created_token_reports_its_value_on_stdout() {
        let created = AccessToken {
            id: 3,
            name: "ci".into(),
            sha1: "0123456789abcdef".into(),
            token_last_eight: "89abcdef".into(),
            scopes: vec!["write:repository".into()],
            ..Default::default()
        };
        let out = crate::cmd::support::testing::emitted(
            &GlobalOpts::default(),
            FieldTable::Op("userCreateToken"),
            &Term::piped(),
            |e| print_created(e, &created),
        );
        assert_eq!(out, "0123456789abcdef");
        let out = crate::cmd::support::testing::emitted(
            &GlobalOpts::default(),
            FieldTable::Op("userCreateToken"),
            &crate::cmd::support::testing::plain_tty(),
            |e| print_created(e, &created),
        );
        assert_eq!(out, "0123456789abcdef\n");
        // And `--jq .sha1` is the scriptable form, which requires the field to survive projection.
        let out = crate::cmd::support::testing::emitted(
            &GlobalOpts { jq: Some(".sha1".into()), ..Default::default() },
            FieldTable::Op("userCreateToken"),
            &Term::piped(),
            |e| print_created(e, &created),
        );
        assert_eq!(out, "0123456789abcdef\n");
    }

    /// Bug this prevents: `TOKEN=$(gea user token create ci)` showing nothing on the terminal,
    /// not even that this is the only time the token can be seen, because the notes were gated
    /// on stdout being a terminal. They go to stderr whenever stderr is one, whatever stdout is.
    #[test]
    fn the_token_notes_do_not_depend_on_stdout() {
        let created = AccessToken { id: 3, name: "ci".into(), ..Default::default() };
        let said = crate::cmd::support::testing::asides(|| announce(&created, false));
        assert!(said.iter().any(|l| l.contains("save this token now")), "{said:?}");
        assert!(said.iter().any(|l| l.contains("created token ci (id 3)")), "{said:?}");
        assert!(said.iter().any(|l| l.contains("no --scope")), "{said:?}");
    }

    #[test]
    fn ssh_key_list_output_goldens() {
        let keys = vec![
            PublicKey {
                id: KeyId::new(4),
                title: "ada@thinkpad".into(),
                key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 ada@thinkpad".into(),
                fingerprint: "SHA256:abcdef".into(),
                ..Default::default()
            },
            PublicKey {
                id: KeyId::new(9),
                title: "ci".into(),
                key: "ssh-rsa AAAAB3NzaC1yc2E".into(),
                fingerprint: "SHA256:123456".into(),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(90), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("id,title,fingerprint".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("userCurrentListKeys"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&keys).unwrap(),
                        keys.len(),
                        Shown::truncated("SSH keys"),
                        |t| {
                            t.headers(["ID", "TITLE", "TYPE", "FINGERPRINT", "ADDED"]);
                            for k in &keys {
                                t.row([
                                    Cell::name(k.id.to_string()),
                                    Cell::prose(k.title.clone()),
                                    Cell::name(key_type(&k.key)),
                                    Cell::name(k.fingerprint.clone()),
                                    Cell::name(String::new()),
                                ]);
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const ADA: &str = r#"{"id":1,"login":"ada","full_name":"Ada L","email":"ada@forge.test","description":"","location":"London","website":"","followers_count":2,"following_count":3,"starred_repos_count":4,"is_admin":false,"visibility":"public","html_url":"https://forge.test/ada"}"#;
    const KEYS: &str = r#"[{"id":5,"title":"laptop","key":"ssh-ed25519 AAAA ada@laptop","fingerprint":"SHA256:abc"}]"#;
    const GPG: &str = r#"[{"id":6,"key_id":"ABCDEF","emails":[{"email":"ada@forge.test","verified":true}],"can_sign":true,"verified":true}]"#;
    const TOKENS: &str =
        r#"[{"id":8,"name":"ci","scopes":["read:repository"],"token_last_eight":"deadbeef"}]"#;
    const STARRED: &str = r#"[{"id":9,"full_name":"o/r","stars_count":12,"description":"A repo"}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, ADA));
        let fake = t::on(fake, "GET", "/api/v1/users/ada", Canned::json(200, ADA));
        let found = format!(r#"{{"ok":true,"data":[{ADA}]}}"#);
        let fake = t::on_fn(fake, "GET", "/api/v1/users/search", move |c| {
            t::numbered(c, &found, r#"{"ok":true,"data":[]}"#)
        });
        let fake = t::on(fake, "GET", "/api/v1/user/keys", t::one_page(KEYS));
        let fake = t::on(fake, "GET", "/api/v1/users/bob/keys", t::one_page("[]"));
        let fake = t::on(fake, "DELETE", "/api/v1/user/keys/5", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/user/gpg_keys", t::one_page(GPG));
        let fake = t::on(fake, "GET", "/api/v1/users/ada/tokens", t::one_page(TOKENS));
        let fake = t::on(fake, "GET", "/api/v1/user/starred", t::one_page(STARRED));
        let fake = t::on(fake, "PUT", "/api/v1/user/following/bob", t::empty());

        let runs: [&[&str]; 22] = [
            &["user", "view"],
            &["user", "view", "ada", "--json", "login,email"],
            &["user", "view", "--jq", ".location"],
            &["user", "view", "--json"],
            &["user", "list", "ad"],
            &["user", "list", "ad", "--json", "login"],
            &["user", "ssh-key", "list"],
            &["user", "ssh-key", "list", "--json", "id,title"],
            &["user", "ssh-key", "list", "bob"],
            &["user", "ssh-key", "list", "bob", "--json", "id"],
            &["user", "ssh-key", "delete", "5", "--yes"],
            &["user", "ssh-key", "delete", "5", "--yes", "--json", "id"],
            &["user", "gpg-key", "list"],
            &["user", "gpg-key", "list", "--jq", ".[].key_id"],
            &["user", "token", "list", "--username", "ada"],
            &["user", "token", "list", "--username", "ada", "--json", "name"],
            &["user", "stars"],
            &["user", "stars", "--json", "full_name"],
            &["user", "follow", "bob"],
            &["user", "follow", "bob", "--json"],
            &["user", "follow", "bob", "--jq", "."],
            &["user", "stars", "--json"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
