//! TLS end to end, hermetic: a rustls server on `127.0.0.1:0`, and gitea-core's real transport
//! built from a [`Connection`].
//!
//! The certificates are committed test fixtures in `tests/fixtures/tls/`, made once by
//! `tests/fixtures/tls/gen.sh` (an EC test CA, a server certificate for `localhost` and
//! `127.0.0.1`, and a client certificate, all valid for a century). Their keys protect nothing
//! and are used nowhere else.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gitea_core::config::{HostKey, Insecure, InstanceSettings, MapEnv, PemPath};
use gitea_core::error::{ErrorKind, Phase};
use gitea_core::http::multipart::Part;
use gitea_core::http::{Auth, Body, Client, Connection, ConnectionSpec, Request, Source};
use gitea_core::types::HttpTimeout;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls");

fn fixture(name: &str) -> PemPath {
    PemPath::resolve(Path::new(name), Path::new(FIXTURES)).expect("fixture")
}

/// How the test server answers once the handshake is done.
#[derive(Clone, Copy)]
enum Answer {
    /// `200` with a small JSON body at once.
    Json,
    /// The body one byte every 100 ms.
    Dribble,
    /// The head, then nothing for a second.
    Stall,
    /// `302` to this URL: `{port}` is filled in with the redirecting server's own port.
    Redirect(&'static str),
}

/// Serve HTTPS on a fresh port, asking for a client certificate when `require_client` is set.
async fn serve(require_client: bool, answer: Answer) -> u16 {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(format!("{FIXTURES}/server.pem"))
            .expect("server.pem")
            .collect::<Result<_, _>>()
            .expect("certs");
    let key = PrivateKeyDer::from_pem_file(format!("{FIXTURES}/server.key")).expect("server.key");
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("versions");
    let config = if require_client {
        let mut roots = rustls::RootCertStore::empty();
        for ca in CertificateDer::pem_file_iter(format!("{FIXTURES}/ca.pem")).expect("ca.pem") {
            roots.add(ca.expect("ca")).expect("root");
        }
        let verifier =
            rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .expect("verifier");
        builder.with_client_cert_verifier(verifier).with_single_cert(certs, key)
    } else {
        builder.with_no_client_auth().with_single_cert(certs, key)
    }
    .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { return };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let mut buf = [0u8; 4096];
                let _ = tls.read(&mut buf).await;
                if let Answer::Redirect(to) = answer {
                    let to = to.replace("{port}", &port.to_string());
                    let head = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    );
                    let _ = tls.write_all(head.as_bytes()).await;
                    let _ = tls.shutdown().await;
                    return;
                }
                let body = br#"{"version":"1.0"}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = tls.write_all(head.as_bytes()).await;
                match answer {
                    Answer::Json => {
                        let _ = tls.write_all(body).await;
                    }
                    Answer::Dribble => {
                        for b in body {
                            let _ = tls.write_all(&[*b]).await;
                            let _ = tls.flush().await;
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                    Answer::Redirect(_) => {}
                    Answer::Stall => {
                        let _ = tls.flush().await;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let _ = tls.write_all(body).await;
                    }
                }
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

fn connection(settings: &InstanceSettings, timeout: HttpTimeout) -> Connection {
    let host = HostKey::parse("localhost").expect("host");
    let spec = ConnectionSpec {
        host: Some(&host),
        flag_insecure: false,
        settings: Some(settings),
        timeout,
    };
    Connection::resolve(spec, &MapEnv::new()).expect("connection").0
}

async fn version(port: u16, conn: Connection) -> gitea_core::Result<serde_json::Value> {
    let client = Client::builder(&format!("https://localhost:{port}"), Auth::None)
        .connection(conn)
        .retry(gitea_core::http::RetryPolicy::none())
        .build()?;
    client.value(Request::get("/version")).await
}

#[tokio::test]
async fn an_untrusted_server_fails_without_ca_file_and_works_with_it() {
    let port = serve(false, Answer::Json).await;
    let e = version(port, connection(&InstanceSettings::default(), HttpTimeout::NONE))
        .await
        .expect_err("untrusted");
    match e.kind() {
        ErrorKind::Tls { problem, .. } => {
            assert_eq!(*problem, gitea_core::error::TlsProblem::UntrustedIssuer, "{e:?}");
        }
        other => panic!("{other:?}"),
    }
    let settings = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    let v = version(port, connection(&settings, HttpTimeout::NONE)).await.expect("trusted");
    assert_eq!(v["version"], "1.0");
}

#[tokio::test]
async fn a_server_requiring_a_client_cert_fails_without_it_and_works_with_it() {
    let port = serve(true, Answer::Json).await;
    let trusted = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    let e = version(port, connection(&trusted, HttpTimeout::NONE)).await.expect_err("no cert");
    match e.kind() {
        ErrorKind::Tls { problem, .. } => {
            assert_eq!(*problem, gitea_core::error::TlsProblem::ClientCertificateRequired, "{e:?}");
        }
        other => panic!("{other:?}"),
    }
    let with_cert = InstanceSettings {
        client_cert: Some(fixture("client.pem")),
        client_key: Some(fixture("client.key")),
        ..trusted
    };
    let v = version(port, connection(&with_cert, HttpTimeout::NONE)).await.expect("with cert");
    assert_eq!(v["version"], "1.0");
}

#[tokio::test]
async fn insecure_skips_verification() {
    let port = serve(false, Answer::Json).await;
    let settings = InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
    let v = version(port, connection(&settings, HttpTimeout::NONE)).await.expect("unverified");
    assert_eq!(v["version"], "1.0");
}

#[tokio::test]
async fn read_timeout_cuts_a_stalled_response_but_not_a_slow_steady_one() {
    let trusted = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    let timeout = HttpTimeout::after(Duration::from_millis(300));

    let port = serve(false, Answer::Dribble).await;
    let v = version(port, connection(&trusted, timeout)).await.expect("steady bytes");
    assert_eq!(v["version"], "1.0");

    let port = serve(false, Answer::Stall).await;
    let e = version(port, connection(&trusted, timeout)).await.expect_err("stalled");
    assert!(matches!(e.kind(), ErrorKind::Timeout { .. }), "{e:?}");
}

/// A plain HTTP server on a fresh port that takes a request's body `per_step` bytes every
/// 16 ms, until `body` of them came, and then answers after `think`; `None` for never.
async fn slow_reader(body: usize, per_step: usize, think: Option<Duration>) -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    // So that the body waits in the client rather than in the system's buffers.
    socket.set_recv_buffer_size(128 * 1024).expect("buffer");
    socket.bind("127.0.0.1:0".parse().expect("addr")).expect("bind");
    let listener = socket.listen(8).expect("listen");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; per_step];
                let mut read = 0;
                while read < body {
                    let Ok(n @ 1..) = tcp.read(&mut buf).await else { return };
                    read += n;
                    tokio::time::sleep(Duration::from_millis(16)).await;
                }
                match think {
                    Some(think) => tokio::time::sleep(think).await,
                    None => std::future::pending().await,
                }
                let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                              Content-Length: 2\r\n\r\n{}";
                let _ = tcp.write_all(answer.as_bytes()).await;
                let _ = tcp.read(&mut buf).await;
            });
        }
    });
    port
}

/// Bug this prevents: `http_timeout` running from the start of the request (reqwest's
/// `read_timeout` is one timer that sending the body does not reset), so a large upload over a
/// slow line was cut off while it moved. Every way a body is sent.
#[tokio::test]
async fn an_upload_that_keeps_moving_is_never_a_stall() {
    const SIZE: usize = 24 * 1024 * 1024;
    const LIMIT: Duration = Duration::from_secs(4);
    let part = Part::bytes("attachment", vec![b'x'; SIZE]);
    let raw = Source::Bytes(vec![b'x'; SIZE]);
    let bodies = [
        Request::post("/x").body(Body::Json("x".repeat(SIZE).into())),
        Request::post("/x").body(Body::Multipart(vec![part])),
        Request::post("/x")
            .body(Body::Octets { mime: "application/octet-stream".into(), src: raw }),
    ];
    let uploads = bodies.map(|request| async move {
        let port = slow_reader(SIZE, 64 * 1024, Some(Duration::from_millis(500))).await;
        let client = Client::builder(&format!("http://127.0.0.1:{port}"), Auth::None)
            .connection(connection(&InstanceSettings::default(), HttpTimeout::after(LIMIT)))
            .retry(gitea_core::http::RetryPolicy::none())
            .build()
            .expect("client");
        let begun = std::time::Instant::now();
        client.value(request).await.expect("it kept moving");
        assert!(begun.elapsed() > LIMIT, "too fast to show anything: {:?}", begun.elapsed());
    });
    futures::future::join_all(uploads).await;
}

/// A server that takes the request and never answers is given up on once the limit passes
/// after the body, and an upload the server stops reading is a timeout while sending.
#[tokio::test]
async fn a_silent_server_and_a_stopped_upload_are_told_apart() {
    let limit = Duration::from_millis(400);
    let client = |port: u16| {
        Client::builder(&format!("http://127.0.0.1:{port}"), Auth::None)
            .connection(connection(&InstanceSettings::default(), HttpTimeout::after(limit)))
            .retry(gitea_core::http::RetryPolicy::none())
            .build()
            .expect("client")
    };
    let port = slow_reader(1, 4096, None).await;
    let e = client(port).value(Request::get("/version")).await.expect_err("never answered");
    let ErrorKind::Timeout { phase, .. } = e.kind() else { panic!("{e:?}") };
    assert_eq!(*phase, Phase::Headers);

    let port = slow_reader(1, 4096, None).await;
    let body = Body::Json("x".repeat(32 * 1024 * 1024).into());
    let e = client(port).value(Request::post("/x").body(body)).await.expect_err("never read");
    let ErrorKind::Timeout { phase, .. } = e.kind() else { panic!("{e:?}") };
    assert_eq!(*phase, Phase::Send);
}

/// A connect that never completes (a TLS handshake the server never answers) is the connect
/// failing, `Phase::Connect`, whatever the stall limit: nothing was sent, which is what
/// `repo migrate` and a retry of a write rely on. (A body the server stops reading is
/// `Phase::Send`: [`a_silent_server_and_a_stopped_upload_are_told_apart`].)
#[tokio::test]
async fn a_connect_that_never_completes_is_a_connect_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            held.push(tcp);
        }
    });
    let trusted = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    // With a stall limit far shorter than the connect's own: the connect still fails as itself.
    let timeout = HttpTimeout::after(Duration::from_millis(300));
    let e = version(port, connection(&trusted, timeout)).await.expect_err("never connected");
    let ErrorKind::Timeout { phase, .. } = e.kind() else { panic!("{e:?}") };
    assert_eq!(*phase, Phase::Connect, "{e:?}");
}

/// A download from `https://localhost:{instance}`, which redirects to `location`, with the
/// instance's CA and a client certificate configured.
async fn download_through(location: &'static str) -> gitea_core::Result<()> {
    let instance = serve(false, Answer::Redirect(location)).await;
    let settings = InstanceSettings {
        ca_file: Some(fixture("ca.pem")),
        client_cert: Some(fixture("client.pem")),
        client_key: Some(fixture("client.key")),
        ..Default::default()
    };
    let client = Client::builder(&format!("https://localhost:{instance}"), Auth::token("t"))
        .connection(connection(&settings, HttpTimeout::NONE))
        .retry(gitea_core::http::RetryPolicy::none())
        .build()?;
    client.bytes(Request::get("/repos/o/r/releases/assets/1")).await.map(|_| ())
}

/// Bug this prevents: a download redirected to object storage reached with the instance's
/// client certificate and its private CA, so a server there could ask for and receive the
/// user's identity, and a certificate the private CA issued was trusted for a host the user
/// never configured. The storage host (here signed by that same CA) is reached with the
/// system's roots alone, and its failure is its own, not the instance's settings'.
#[tokio::test]
async fn a_hop_off_the_instance_gets_neither_its_ca_nor_its_client_certificate() {
    let storage = serve(true, Answer::Json).await;
    let location: &'static str = Box::leak(
        format!("https://127.0.0.1:{storage}/bucket/asset?X-Amz-Signature=s3cret").into(),
    );
    let e = download_through(location).await.expect_err("storage is not trusted");
    let ErrorKind::TlsElsewhere { host, cause, problem } = e.kind() else {
        panic!("{:?}", e.kind())
    };
    assert_eq!(host, &format!("127.0.0.1:{storage}"));
    assert_eq!(*problem, gitea_core::error::TlsProblem::UntrustedIssuer, "{e:?}");
    assert!(!cause.contains("s3cret"), "a presigned URL's signature in the error: {cause}");
    assert_eq!(e.ctx.host.as_deref(), Some(format!("127.0.0.1:{storage}").as_str()));
}

/// Bug this prevents: a download redirected from the instance's `https` down to a plain
/// `http` address elsewhere, followed, so anything on the path could read or change it.
#[tokio::test]
async fn a_redirect_down_to_plain_http_off_the_instance_is_refused() {
    let e = download_through("http://127.0.0.1:9/bucket/asset").await.expect_err("refused");
    assert!(
        matches!(
            e.kind(),
            ErrorKind::RedirectRefused {
                reason: gitea_core::error::RedirectRefusal::Downgrade,
                ..
            }
        ),
        "{e:?}"
    );
}

/// A server on one port that answers plain http with a redirect to `location` (`{port}` filled
/// in), and https (the same port) with `200`; and every plain request's head, for what it sent.
async fn moved_to_https(location: &'static str) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(format!("{FIXTURES}/server.pem"))
            .expect("server.pem")
            .collect::<Result<_, _>>()
            .expect("certs");
    let key = PrivateKeyDer::from_pem_file(format!("{FIXTURES}/server.key")).expect("server.key");
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { return };
            let (acceptor, seen) = (acceptor.clone(), Arc::clone(&seen));
            tokio::spawn(async move {
                let mut first = [0u8; 1];
                if tcp.peek(&mut first).await.is_err() {
                    return;
                }
                if first[0] == 0x16 {
                    let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                    let mut buf = [0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let body = br#"{"version":"1.0"}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = tls.write_all(head.as_bytes()).await;
                    let _ = tls.write_all(body).await;
                    let _ = tls.shutdown().await;
                    return;
                }
                let mut tcp = tcp;
                let mut buf = vec![0u8; 4096];
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                seen.lock().expect("heads").push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let to = location.replace("{port}", &port.to_string());
                let reply = format!(
                    "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = tcp.write_all(reply.as_bytes()).await;
            });
        }
    });
    (port, heads)
}

/// Bug this prevents: a login at an `http://` address the instance moves to `https://` sending
/// its credential over plain http first, and saving the http address for every later request.
/// The address is asked for first, with no credential and none of the host's configured headers
/// (an access proxy's secret), and the https one taken when the instance moves there itself.
#[tokio::test]
async fn an_instance_that_moved_to_https_is_found_there_first() {
    let mut settings = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    settings.headers.set("X-Proxy-Secret: s3cret".parse().expect("header"));
    let conn = connection(&settings, HttpTimeout::NONE);
    let (port, heads) = moved_to_https("https://localhost:{port}/api/v1/version").await;
    let found = gitea_core::http::https_address(&format!("http://localhost:{port}"), "t", &conn)
        .await
        .expect("no proxy");
    assert_eq!(found.as_deref(), Some(format!("https://localhost:{port}").as_str()));
    let heads = heads.lock().expect("heads").clone();
    assert!(heads.iter().all(|h| !h.to_ascii_lowercase().contains("s3cret")), "{heads:?}");
    // Another port, or another path, is another instance: not taken.
    for other in ["https://localhost:1/api/v1/version", "https://localhost:{port}/elsewhere"] {
        let (port, _) = moved_to_https(other).await;
        let found =
            gitea_core::http::https_address(&format!("http://localhost:{port}"), "t", &conn)
                .await
                .expect("no proxy");
        assert_eq!(found, None, "{other}");
    }
}
