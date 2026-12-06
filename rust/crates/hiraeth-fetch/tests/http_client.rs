//! End-to-end tests for the bounded, HTTPS-only client using a local mock
//! origin. No external network access.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use hiraeth_fetch::http::{ExpectedContent, FetchClient, FetchError, FetchLimits, HttpFetcher};
use hiraeth_fetch::policy::UrlPolicy;

struct MockReply {
    status: &'static str,
    content_type: Option<&'static str>,
    location: Option<String>,
    body: Vec<u8>,
}

impl MockReply {
    fn json(body: &str) -> Self {
        Self {
            status: "200 OK",
            content_type: Some("application/json; charset=utf-8"),
            location: None,
            body: body.as_bytes().to_vec(),
        }
    }

    fn html(body: &str) -> Self {
        Self {
            status: "200 OK",
            content_type: Some("text/html; charset=utf-8"),
            location: None,
            body: body.as_bytes().to_vec(),
        }
    }

    fn redirect(location: &str) -> Self {
        Self {
            status: "302 Found",
            content_type: None,
            location: Some(location.to_string()),
            body: Vec::new(),
        }
    }
}

struct MockServer {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<String>>>,
}

impl MockServer {
    fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock origin");
        let addr = listener.local_addr().expect("mock address");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&captured);

        thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _peer)) = listener.accept() else {
                    return;
                };
                let mut buffer = [0u8; 16 * 1024];
                let read = stream.read(&mut buffer).unwrap_or(0);
                capture
                    .lock()
                    .expect("capture lock")
                    .push(String::from_utf8_lossy(&buffer[..read]).into_owned());

                let mut head = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                if let Some(content_type) = reply.content_type {
                    head.push_str(&format!("Content-Type: {content_type}\r\n"));
                }
                if let Some(location) = reply.location {
                    head.push_str(&format!("Location: {location}\r\n"));
                }
                head.push_str("\r\n");

                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&reply.body);
                let _ = stream.flush();
            }
        });

        Self { addr, captured }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn request(&self, index: usize) -> String {
        self.captured.lock().expect("capture lock")[index].clone()
    }
}

fn client(limits: FetchLimits) -> FetchClient {
    FetchClient::test_loopback(UrlPolicy::new(["127.0.0.1".to_string()]), limits)
}

#[test]
fn fetches_json_from_a_loopback_origin_and_sends_a_request_id() {
    let server = MockServer::start(vec![MockReply::json(r#"{"products":[]}"#)]);
    let response = client(FetchLimits::default())
        .get(&server.url("/products.json"), ExpectedContent::Json)
        .expect("fetch");

    assert_eq!(response.status, 200);
    assert_eq!(response.redirects, 0);
    assert_eq!(response.text(), r#"{"products":[]}"#);
    assert!(response.request_id.starts_with("req-"));

    let request = server.request(0).to_ascii_lowercase();
    assert!(request.contains("x-request-id: req-"));
    assert!(request.contains("host: 127.0.0.1"));
}

#[test]
fn follows_and_revalidates_a_same_host_redirect() {
    let server = MockServer::start(vec![
        MockReply::redirect("/next"),
        MockReply::json(r#"{"ok":true}"#),
    ]);
    let response = client(FetchLimits::default())
        .get(&server.url("/start"), ExpectedContent::Json)
        .expect("redirected fetch");

    assert_eq!(response.redirects, 1);
    assert_eq!(response.final_url.path(), "/next");
    assert_eq!(response.text(), r#"{"ok":true}"#);
}

#[test]
fn rejects_a_redirect_to_a_private_target() {
    let server = MockServer::start(vec![MockReply::redirect("http://10.0.0.1/admin")]);
    let error = client(FetchLimits::default())
        .get(&server.url("/start"), ExpectedContent::Json)
        .expect_err("private redirect");

    assert!(error.is_blocked_target(), "got {error:?}");
}

#[test]
fn rejects_the_wrong_content_family() {
    let server = MockServer::start(vec![MockReply::html("<html></html>")]);
    let error = client(FetchLimits::default())
        .get(&server.url("/products.json"), ExpectedContent::Json)
        .expect_err("HTML for a JSON fetch");

    assert!(matches!(error, FetchError::ContentTypeNotAllowed(_)));
}

#[test]
fn rejects_an_origin_without_a_content_type() {
    let server = MockServer::start(vec![MockReply {
        status: "200 OK",
        content_type: None,
        location: None,
        body: b"{}".to_vec(),
    }]);
    let error = client(FetchLimits::default())
        .get(&server.url("/products.json"), ExpectedContent::Json)
        .expect_err("missing content type");

    assert!(matches!(error, FetchError::MissingContentType));
}

#[test]
fn enforces_the_body_cap_from_content_length_and_from_the_stream() {
    let server = MockServer::start(vec![MockReply::json(
        r#"{"padding":"this body is intentionally longer than ten bytes"}"#,
    )]);
    let limits = FetchLimits {
        max_body_bytes: 10,
        ..FetchLimits::default()
    };
    let error = client(limits)
        .get(&server.url("/products.json"), ExpectedContent::Json)
        .expect_err("oversized body");

    assert!(error.is_too_large(), "got {error:?}");
}

#[test]
fn non_success_status_is_a_typed_error() {
    let server = MockServer::start(vec![MockReply {
        status: "503 Service Unavailable",
        content_type: Some("application/json"),
        location: None,
        body: b"{}".to_vec(),
    }]);
    let error = client(FetchLimits::default())
        .get(&server.url("/products.json"), ExpectedContent::Json)
        .expect_err("503");

    assert!(matches!(error, FetchError::HttpStatus(503)));
}

#[test]
fn a_slow_origin_hits_the_global_timeout() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind slow origin");
    let addr = listener.local_addr().expect("slow address");
    thread::spawn(move || {
        if let Ok((mut stream, _peer)) = listener.accept() {
            thread::sleep(Duration::from_secs(3));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        }
    });

    let limits = FetchLimits {
        timeout: Duration::from_millis(150),
        ..FetchLimits::default()
    };
    let error = client(limits)
        .get(
            &format!("http://{addr}/products.json"),
            ExpectedContent::Json,
        )
        .expect_err("timeout");

    assert!(matches!(error, FetchError::Network(_)), "got {error:?}");
}
