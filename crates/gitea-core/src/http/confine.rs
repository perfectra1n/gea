//! The one check between a URL the server handed us and a request that carries our credentials.
//!
//! A Gitea response names URLs: a release asset's `browser_download_url`, a `Link: rel="next"`
//! page, an OpenID discovery document's endpoints. Each is server-controlled data, and an
//! external attachment's URL is whatever its uploader typed. Sending one of them with this
//! instance's token is safe only when it is *on* this instance — and on a subpath install, under
//! its subpath, since another application on the same host is not the instance either.
//!
//! [`confine`] decides that once, for every such URL. It reads the URL with [`url::Url`], the
//! WHATWG parser `reqwest` sends with, so the URL checked is the URL sent: a `\` is a `/`, a tab
//! or line break inside it is dropped, and `.`, `..`, `%2e` and `.%2e` segments are resolved
//! before the comparison rather than after it. A prefix compared as text is not enough —
//! `https://forge.test` prefixes `https://forge.test.evil.example`, and `https://h/gitea/../x`
//! starts with `https://h/gitea/`.

use url::Url;

use crate::error::{Result, usage};

/// `url`, normalised as it will be sent, when it is on the same instance as `base`: the same
/// scheme, host and port, and a path that is `base`'s path or continues it past a `/`.
/// Anything else is refused.
///
/// The caller sends the returned [`Url`], never `url` itself, so nothing can differ between
/// what was checked and what goes on the wire.
///
/// `url` must be absolute. A server names an endpoint, an asset or a page in full, and an empty
/// or relative one resolved against `base` would send the credential to whatever path of the
/// instance it happened to reach (`""` is the web root itself). A scheme-relative URL
/// (`//host/x`) names its host, so it counts as absolute: it takes `base`'s scheme and is then
/// judged like any other. A relative reference the server is entitled to send — a `Link`
/// target — goes through [`confine_reference`] instead.
///
/// Also refused: a URL with userinfo (the request would carry a second credential the user
/// never gave), and one whose path below `base` holds a segment that some proxy on the way
/// reads as `.` or `..` (`a%2F..%2F..%2Fadmin`, `%252e%252e`, `..;`): the same
/// `encode::is_dot_segment` judgement `encode::refuse_dots` makes of a path gea builds.
///
/// # Errors
///
/// A usage error quoting `url` masked, for a URL that does not parse, is not absolute, or is
/// not under `base`.
pub fn confine(url: &str, base: &Url) -> Result<Url> {
    let parsed = match Url::parse(url) {
        Ok(u) => u,
        Err(url::ParseError::RelativeUrlWithoutBase) if is_scheme_relative(url) => Url::options()
            .base_url(Some(base))
            .parse(url)
            .map_err(|_| refusal(url, base, "it is not a URL"))?,
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            return Err(refusal(url, base, "it is not an absolute URL"));
        }
        Err(_) => return Err(refusal(url, base, "it is not a URL")),
    };
    within(url, parsed, base)
}

/// `reference`, a `Link` target or similar the server is entitled to write relative,
/// resolved against `request` — the URL that was requested, as RFC 8288 §3.2 says — and then
/// confined to `base` like [`confine`]. `<?page=2>` is the requested endpoint with `page=2`,
/// not `base` with `page=2`.
///
/// # Errors
///
/// As [`confine`], for a reference that does not resolve to a URL under `base`.
pub fn confine_reference(reference: &str, request: &Url, base: &Url) -> Result<Url> {
    let resolved =
        request.join(reference).map_err(|_| refusal(reference, base, "it is not a URL"))?;
    within(reference, resolved, base)
}

/// Whether `url` begins, as the WHATWG parser reads it, with two slashes (a `\` counts as `/`
/// for an `http` or `https` base): a URL that names its host and borrows only the scheme.
fn is_scheme_relative(url: &str) -> bool {
    let mut chars = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'));
    let slash = |c: Option<char>| matches!(c, Some('/' | '\\'));
    slash(chars.next()) && slash(chars.next())
}

/// The usage error for `url` refused under `base` because of `why`, both masked.
fn refusal(url: &str, base: &Url, why: &str) -> crate::Error {
    usage(format!(
        "{} is outside {}: {why}. gea sends this instance's credentials only to URLs under it; \
         fetch this one separately, with curl or a browser",
        crate::http::redact::url(url),
        crate::http::redact::url(base.as_str()),
    ))
}

/// `parsed` (the parse of `url`, which errors quote) when it is under `base`.
fn within(url: &str, parsed: Url, base: &Url) -> Result<Url> {
    match outside(&parsed, base) {
        None => Ok(parsed),
        Some(why) => Err(refusal(url, base, why)),
    }
}

/// Whether `url` is on the instance at `base`, as [`confine`] judges a URL it has parsed: the
/// same scheme, host and port, no userinfo, and a path at or under `base`'s at a `/` boundary
/// with no segment a proxy reads as `.` or `..`. The one definition of "on the instance" for
/// a URL gea did not build; a followed redirect is judged by it too.
pub(crate) fn is_within(url: &Url, base: &Url) -> bool {
    outside(url, base).is_none()
}

/// Why `url` is not under `base`, or `None` when it is.
fn outside(url: &Url, base: &Url) -> Option<&'static str> {
    if url.scheme() != base.scheme()
        || url.host() != base.host()
        || url.port_or_known_default() != base.port_or_known_default()
    {
        return Some("it is on another host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Some("it carries credentials of its own");
    }
    let root = base.path().trim_end_matches('/');
    let below = match url.path().strip_prefix(root) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => return Some("it is on another path of the host"),
    };
    if below.split('/').any(crate::http::encode::is_dot_segment) {
        return Some("a `..` in it, escaped or followed by `;`, would climb out of the instance");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(s: &str) -> Url {
        Url::parse(s).expect("a test base")
    }

    fn ok(url: &str, b: &str) -> String {
        confine(url, &base(b)).unwrap_or_else(|e| panic!("{url} under {b}: {e}")).into()
    }

    fn refused(url: &str, b: &str) -> String {
        match confine(url, &base(b)) {
            Ok(u) => panic!("{url:?} under {b} must be refused, got {u}"),
            Err(e) => {
                assert_eq!(e.exit_code(), 2, "{e}");
                e.to_string()
            }
        }
    }

    #[test]
    fn a_url_on_the_instance_comes_back_normalised() {
        let b = "https://forge.test";
        assert_eq!(ok("https://forge.test/o/r/x.tgz", b), "https://forge.test/o/r/x.tgz");
        assert_eq!(ok("https://forge.test:443/o/r?a=1", b), "https://forge.test/o/r?a=1");
        assert_eq!(ok("https://FORGE.test/o", b), "https://forge.test/o");
        assert_eq!(ok("https://forge.test", b), "https://forge.test/");
        // Dot segments that stay inside are resolved, not refused.
        assert_eq!(ok("https://forge.test/a/../o/r", b), "https://forge.test/o/r");
    }

    /// Bug this prevents: an empty or relative URL resolved against the base, so a server that
    /// named `""` or `o/r` for an endpoint or an asset had gea send its credential to whichever
    /// path of the instance that resolved to. A server-named URL is absolute or refused.
    #[test]
    fn an_empty_or_relative_url_is_refused() {
        for b in ["https://forge.test", "https://h/gitea/"] {
            for url in ["", " ", "/o/r", "o/r", "?page=2", "#top", "../x", "\\o\\r"] {
                let e = refused(url, b);
                assert!(e.contains("not an absolute URL"), "{url:?}: {e}");
            }
        }
    }

    /// A scheme-relative URL names a host, so it is read as absolute: kept when it resolves to
    /// the base's own scheme, host and port, refused otherwise.
    #[test]
    fn a_scheme_relative_url_is_judged_by_the_host_it_names() {
        let b = "https://forge.test/gitea";
        assert_eq!(ok("//forge.test/gitea/o/r", b), "https://forge.test/gitea/o/r");
        assert_eq!(ok("\t//FORGE.test:443/gitea/x", b), "https://forge.test/gitea/x");
        refused("//evil.example/gitea/x", b);
        refused("//forge.test/admin", b);
        refused("\\\\evil.example\\gitea", b);
    }

    #[test]
    fn a_subpath_install_confines_to_its_subpath() {
        for b in ["https://h/gitea", "https://h/gitea/"] {
            assert_eq!(ok("https://h/gitea/o/r", b), "https://h/gitea/o/r");
            assert_eq!(ok("https://h/gitea", b), "https://h/gitea");
            refused("https://h/other", b);
            refused("https://h/gitea-admin/x", b);
            refused("https://h/", b);
            refused("/o/r", b);
        }
        assert_eq!(
            ok("https://h/gitea/api/v1/x?page=2", "https://h/gitea/api/v1"),
            "https://h/gitea/api/v1/x?page=2"
        );
        refused("https://h/gitea/o/r", "https://h/gitea/api/v1");
    }

    /// Every spelling of `..` the WHATWG parser resolves, which `reqwest` would send resolved.
    #[test]
    fn a_dot_segment_in_any_spelling_cannot_climb_out() {
        let b = "https://h/gitea";
        for url in [
            "https://h/gitea/..\\..\\admin",
            "https://h/gitea/../admin",
            "https://h/gitea/%2e%2e/admin",
            "https://h/gitea/%2E%2E/admin",
            "https://h/gitea/.%2e/admin",
            "https://h/gitea/%2e./admin",
            "https://h/gitea/.\t./admin",
            "https://h/gitea/.\n./admin",
            "https://h/gitea/o/r/../../../admin",
            "https://h/gitea/a%2F..%2F..%2Fadmin",
            "https://h/gitea/%252e%252e/admin",
        ] {
            refused(url, b);
        }
    }

    /// What the parser leaves alone but a proxy reads as `..`: a segment decoded twice, or one
    /// whose `;` parameters a servlet-style front end drops.
    #[test]
    fn a_dot_segment_a_proxy_would_read_is_refused() {
        let b = "https://h/gitea";
        for url in [
            "https://h/gitea/..;/admin",
            "https://h/gitea/%2e%2e;x/admin",
            "https://h/gitea/o/.;/x",
            "https://h/gitea/%252e%252e/admin",
            "https://h/gitea/..%3B/admin",
        ] {
            refused(url, b);
        }
    }

    #[test]
    fn another_host_port_or_scheme_is_refused_and_masked() {
        let b = "https://forge.test";
        refused("https://forge.test.evil.example/x", b);
        refused("https://evil.example/forge.test/x", b);
        refused("https://forge.test:8443/x", b);
        refused("http://forge.test/x", b);
        refused("//evil.example/x", b);
        refused("https://user:pw@forge.test/x", b);
        let e = refused("https://evil.example/x?token=s3cret", b);
        assert!(!e.contains("s3cret"), "{e}");
        assert!(e.contains("https://evil.example/x?token=<redacted>"), "{e}");
        refused("not a url\u{0}", "https://forge.test/a");
    }
}
