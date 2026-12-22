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
}
