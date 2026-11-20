//! STARTTLS integration tests with a self-contained, in-process server.
//!
//! GreenMail cannot speak STARTTLS (greenmail-mail-test/greenmail#135, open
//! since 2016), which is why the old version of this suite was permanently
//! `#[ignore]`d and its CI job non-blocking. This suite instead runs a tiny
//! protocol server that implements exactly the upgrade path under test. It
//! **rejects authentication before STARTTLS**, so a successful login proves
//! the client really upgraded the connection rather than falling back to
//! plaintext.
//!
//! The server certificate is signed by the test CA in `fixtures/`, which is
//! trusted through `SSL_CERT_FILE` — the same mechanism the implicit-TLS
//! integration suite uses. The certificate and its private key are test-only
//! fixtures and are not used by the application.
//!
//! Full mail semantics (sync, send, flags, bodies) are covered by `imap_it`
//! (plaintext) and `imap_it_tls` (implicit TLS). This suite proves the
//! transport upgrade for both IMAP and SMTP.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

const SERVER_CERT: &str = include_str!("fixtures/starttls-server.crt");
const SERVER_KEY: &str = include_str!("fixtures/starttls-server.key");
const CA_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/starttls-ca.crt"
);

const USERNAME: &str = "ada";
const PASSWORD: &str = "correct-horse";
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Decode the body of a PEM block without adding a PEM-parsing dependency.
fn pem_der(pem: &str) -> Vec<u8> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    STANDARD.decode(body.trim()).expect("valid PEM body")
}

/// Point the platform verifier at the test CA before any client config is
/// built. Edition 2024 made `set_var` unsafe; this is test-only process setup
/// and every caller sets the same value.
fn trust_test_ca() {
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("SSL_CERT_FILE", CA_PATH);
    }
}

fn tls_acceptor() -> TlsAcceptor {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = CertificateDer::from(pem_der(SERVER_CERT));
    let key = PrivateKeyDer::Pkcs8(pem_der(SERVER_KEY).into());
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("build test server TLS config");
    TlsAcceptor::from(Arc::new(config))
}

/// Read one CRLF-terminated command line without buffering past it, so the
/// same helper works before and after the TLS upgrade on one connection.
async fn read_line<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        let byte = stream.read_u8().await.ok()?;
        bytes.push(byte);
        if byte == b'\n' {
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
}

fn first_token(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

struct TestServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
    /// Set once the plaintext-to-TLS upgrade completed on the server side.
    upgraded: Arc<AtomicBool>,
    /// Set when credentials arrived over the encrypted stream.
    authenticated_over_tls: Arc<AtomicBool>,
}

impl TestServer {
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Minimal IMAP server: greeting, CAPABILITY, STARTTLS, then LOGIN and
/// CAPABILITY over TLS followed by LOGOUT. Anything else before the upgrade
/// is rejected, so a plaintext login cannot accidentally pass.
async fn start_imap_server() -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind IMAP");
    let addr = listener.local_addr().expect("IMAP address");
    let acceptor = tls_acceptor();
    let upgraded = Arc::new(AtomicBool::new(false));
    let authenticated = Arc::new(AtomicBool::new(false));
    let upgraded_for_task = Arc::clone(&upgraded);
    let authenticated_for_task = Arc::clone(&authenticated);

    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept IMAP");
        stream
            .write_all(b"* OK [CAPABILITY IMAP4rev1 STARTTLS] localhost ready\r\n")
            .await
            .expect("IMAP greeting");

        loop {
            let Some(line) = read_line(&mut stream).await else {
                return;
            };
            let upper = line.to_ascii_uppercase();
            let tag = first_token(&line).to_owned();
            if upper.contains(" STARTTLS") {
                stream
                    .write_all(format!("{tag} OK Begin TLS negotiation\r\n").as_bytes())
                    .await
                    .expect("STARTTLS OK");
                break;
            } else if upper.contains(" CAPABILITY") {
                stream
                    .write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\n")
                    .await
                    .expect("capability");
                stream
                    .write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes())
                    .await
                    .expect("capability OK");
            } else {
                stream
                    .write_all(format!("{tag} BAD authentication requires STARTTLS\r\n").as_bytes())
                    .await
                    .expect("reject plaintext command");
            }
        }

        let mut tls = acceptor.accept(stream).await.expect("IMAP TLS upgrade");
        upgraded_for_task.store(true, Ordering::SeqCst);

        loop {
            let Some(line) = read_line(&mut tls).await else {
                return;
            };
            let upper = line.to_ascii_uppercase();
            let tag = first_token(&line).to_owned();
            if upper.contains(" LOGIN") || upper.contains(" AUTHENTICATE") {
                authenticated_for_task.store(true, Ordering::SeqCst);
                tls.write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                    .await
                    .expect("login OK");
            } else if upper.contains(" CAPABILITY") {
                tls.write_all(b"* CAPABILITY IMAP4rev1 IDLE\r\n")
                    .await
                    .expect("capability over TLS");
                tls.write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes())
                    .await
                    .expect("capability OK over TLS");
            } else if upper.contains(" LOGOUT") {
                tls.write_all(b"* BYE logging out\r\n").await.expect("bye");
                tls.write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes())
                    .await
                    .expect("logout OK");
                return;
            } else {
                tls.write_all(format!("{tag} BAD unexpected command\r\n").as_bytes())
                    .await
                    .expect("reject unexpected command");
            }
        }
    });

    TestServer {
        addr,
        task,
        upgraded,
        authenticated_over_tls: authenticated,
    }
}

/// Minimal ESMTP server: EHLO advertising STARTTLS, upgrade, then EHLO/AUTH
/// and NOOP. Pre-upgrade AUTH is rejected.
async fn start_smtp_server() -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind SMTP");
    let addr = listener.local_addr().expect("SMTP address");
    let acceptor = tls_acceptor();
    let upgraded = Arc::new(AtomicBool::new(false));
    let authenticated = Arc::new(AtomicBool::new(false));
    let upgraded_for_task = Arc::clone(&upgraded);
    let authenticated_for_task = Arc::clone(&authenticated);

    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept SMTP");
        stream
            .write_all(b"220 localhost ESMTP Mailin test server\r\n")
            .await
            .expect("SMTP greeting");

        loop {
            let Some(line) = read_line(&mut stream).await else {
                return;
            };
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                stream
                    .write_all(
                        b"250-localhost\r\n250-STARTTLS\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n",
                    )
                    .await
                    .expect("EHLO response");
            } else if upper.starts_with("STARTTLS") {
                stream
                    .write_all(b"220 Ready to start TLS\r\n")
                    .await
                    .expect("STARTTLS OK");
                break;
            } else if upper.starts_with("QUIT") {
                stream.write_all(b"221 Bye\r\n").await.expect("bye");
                return;
            } else {
                stream
                    .write_all(b"530 5.7.0 Authentication required\r\n")
                    .await
                    .expect("reject plaintext command");
            }
        }

        let mut tls = acceptor.accept(stream).await.expect("SMTP TLS upgrade");
        upgraded_for_task.store(true, Ordering::SeqCst);

        loop {
            let Some(line) = read_line(&mut tls).await else {
                return;
            };
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                tls.write_all(b"250-localhost\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n")
                    .await
                    .expect("EHLO over TLS");
            } else if upper.starts_with("AUTH") {
                authenticated_for_task.store(true, Ordering::SeqCst);
                if upper.starts_with("AUTH LOGIN") {
                    tls.write_all(b"334 VXNlcm5hbWU6\r\n")
                        .await
                        .expect("username prompt");
                    let _ = read_line(&mut tls).await;
                    tls.write_all(b"334 UGFzc3dvcmQ6\r\n")
                        .await
                        .expect("password prompt");
                    let _ = read_line(&mut tls).await;
                } else {
                    // `AUTH PLAIN <base64>` carries the initial response on
                    // the same line; only prompt when it is missing.
                    let has_initial_response = line.split_whitespace().count() > 2;
                    if !has_initial_response {
                        tls.write_all(b"334 \r\n").await.expect("auth challenge");
                        let _ = read_line(&mut tls).await;
                    }
                }
                tls.write_all(b"235 2.7.0 Authentication successful\r\n")
                    .await
                    .expect("auth OK");
            } else if upper.starts_with("NOOP") {
                tls.write_all(b"250 2.0.0 Ok\r\n").await.expect("NOOP OK");
            } else if upper.starts_with("QUIT") {
                tls.write_all(b"221 Bye\r\n").await.expect("bye");
                return;
            } else {
                tls.write_all(b"500 5.5.2 Command not recognized\r\n")
                    .await
                    .expect("reject unexpected command");
            }
        }
    });

    TestServer {
        addr,
        task,
        upgraded,
        authenticated_over_tls: authenticated,
    }
}

fn settings(host: &str, port: u16) -> mailin_core::ServerSettings {
    mailin_core::ServerSettings {
        host: host.to_owned(),
        port,
        security: mailin_core::Security::StartTls,
        username: USERNAME.to_owned(),
        auth_method: mailin_core::AuthMethod::default(),
        oauth2: Default::default(),
    }
}

#[tokio::test]
async fn imap_upgrades_to_tls_before_authenticating() {
    trust_test_ca();
    let server = start_imap_server().await;
    let port = server.addr.port();

    let result = tokio::time::timeout(TEST_TIMEOUT, async {
        mailin_core::test_imap_connection(&settings("localhost", port), PASSWORD).await
    })
    .await
    .expect("IMAP STARTTLS test timed out");

    assert!(
        server.upgraded.load(Ordering::SeqCst),
        "the server never saw a TLS upgrade"
    );
    assert!(
        server.authenticated_over_tls.load(Ordering::SeqCst),
        "credentials never arrived over the encrypted stream"
    );
    assert!(
        result.is_ok(),
        "IMAP STARTTLS connection failed: {result:?}"
    );
    server.stop().await;
}

#[tokio::test]
async fn smtp_upgrades_to_tls_before_authenticating() {
    trust_test_ca();
    let server = start_smtp_server().await;
    let port = server.addr.port();

    let result = tokio::time::timeout(TEST_TIMEOUT, async {
        mailin_core::test_smtp_connection(&settings("localhost", port), PASSWORD).await
    })
    .await
    .expect("SMTP STARTTLS test timed out");

    assert!(
        server.upgraded.load(Ordering::SeqCst),
        "the server never saw a TLS upgrade"
    );
    assert!(
        server.authenticated_over_tls.load(Ordering::SeqCst),
        "credentials never arrived over the encrypted stream"
    );
    assert!(
        result.is_ok(),
        "SMTP STARTTLS connection failed: {result:?}"
    );
    server.stop().await;
}
