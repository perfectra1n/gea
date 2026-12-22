//! A host's own TLS settings and an `https://` proxy, through every client built from a
//! [`Connection`]. The one test in its own binary, so the proxy it sets in the environment is
//! read by nothing else.

use gitea_core::config::{HostKey, Insecure, InstanceSettings, MapEnv};
use gitea_core::http::{Auth, Client, Connection, ConnectionSpec};
use gitea_core::types::HttpTimeout;
use gitea_core::web::WebClient;

/// Bug this prevents: the web client (a password login, a web session) built from the same
/// connection as the API client without the check, handing the host's client certificate to an
/// `https://` proxy, or trusting the proxy without checking it.
#[test]
fn no_client_of_a_host_with_tls_settings_goes_through_an_https_proxy() {
    // SAFETY: this binary runs this one test, on its own; nothing else reads the environment
    // while it is changed.
    unsafe {
        std::env::set_var("HTTPS_PROXY", "https://proxy.example:3128");
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }
    let host = HostKey::parse("git.example.org").expect("host");
    let settings = InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
    let spec = ConnectionSpec {
        host: Some(&host),
        flag_insecure: false,
        settings: Some(&settings),
        timeout: HttpTimeout::NONE,
    };
    let conn = Connection::resolve(spec, &MapEnv::new()).expect("connection").0;
    let base = "https://git.example.org";

    let Err(e) = WebClient::with_connection(base, "gea/test", &conn) else {
        panic!("the web client went through the proxy");
    };
    assert!(e.to_string().contains("https proxy"), "{e}");
    let Err(e) = Client::builder(base, Auth::None).connection(conn.clone()).build() else {
        panic!("the API client went through the proxy");
    };
    assert!(e.to_string().contains("https proxy"), "{e}");

    let plain = Connection::default();
    WebClient::with_connection(base, "gea/test", &plain).expect("nothing of the host's own");

    // Bug this prevents: the login's https probe checked against the proxy of no host in
    // particular, so `NO_PROXY` naming the instance was not read, and a refusal was taken for
    // "the instance did not move", leaving the login to go on over plain http.
    let (base, to) = moved_to_https();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    let refused = rt.block_on(gitea_core::http::https_address(&base, "gea/test", &conn));
    let e = refused.expect_err("the https address goes through the proxy");
    assert!(e.to_string().contains("https proxy"), "{e}");
    // SAFETY: as above.
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    let found = rt.block_on(gitea_core::http::https_address(&base, "gea/test", &conn));
    assert_eq!(found.expect("NO_PROXY names it").as_deref(), Some(to.as_str()));
}

/// A loopback `http://` instance answering every request with a 301 to the same address over
/// https; its address, and the https one.
fn moved_to_https() -> (String, String) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("an address");
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Ok(clone) = stream.try_clone() else { continue };
            let mut reader = BufReader::new(clone);
            let mut path = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if path.is_empty() {
                    path = line.split(' ').nth(1).unwrap_or("/").to_owned();
                }
            }
            let _ = write!(
                stream,
                "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{addr}{path}\r\n\
                 Connection: close\r\nContent-Length: 0\r\n\r\n"
            );
        }
    });
    (format!("http://{addr}"), format!("https://{addr}"))
}
