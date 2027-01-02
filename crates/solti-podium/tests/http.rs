//! HTTPS wire tests with a throwaway loopback peer and a private trust anchor.
#![cfg(feature = "http")]

use std::{future::pending, num::NonZeroUsize, sync::Arc, time::Duration};

use serde_json::{Value, json};
use solti_agent::{Agent, Catalog, Phase, Request};
use solti_podium::{
    AgentId, Config, ConnectionError, Http, HttpError, Readiness, Registration, Session,
    SessionError, Transport,
    tls::{ClientTls, Identity},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};

const TOKEN: &str = "test-credential.A_B+123=";

#[derive(Debug)]
struct Post {
    path: String,
    body: Value,
}

async fn peer(responses: Vec<String>) -> (Http, JoinHandle<Vec<Post>>) {
    peer_auth(responses, false).await
}

async fn peer_auth(responses: Vec<String>, mutual: bool) -> (Http, JoinHandle<Vec<Post>>) {
    use tokio_rustls::rustls::{RootCertStore, server::WebPkiClientVerifier};
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("https://{}/agents", listener.local_addr().unwrap());
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let der = identity.cert.der().clone();
    let builder = ServerConfig::builder();
    let (http, builder) = if mutual {
        let client = rcgen::generate_simple_self_signed(vec!["worker.example".into()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(client.cert.der().clone()).unwrap();
        let identity =
            Identity::from_der(client.cert.der(), &client.signing_key.serialize_der()).unwrap();
        let tls = ClientTls::private_der(&der).unwrap().identity(identity);
        let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .unwrap();
        (
            Http::with_tls(&base, TOKEN, tls).unwrap(),
            builder.with_client_cert_verifier(verifier),
        )
    } else {
        (
            Http::with_ca(&base, TOKEN, &der).unwrap(),
            builder.with_no_client_auth(),
        )
    };
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let config = builder.with_single_cert(vec![der], key.into()).unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let task = tokio::spawn(async move {
        let mut posts = Vec::new();
        for response in responses {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(acceptor.accept(socket).await.unwrap());
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let path = request
                .strip_prefix("POST ")
                .unwrap()
                .strip_suffix(" HTTP/1.1\r\n")
                .unwrap();
            let mut length = None;
            let mut authorized = false;
            loop {
                let mut line = String::new();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
                    "authorization" => authorized = value.trim() == format!("Bearer {TOKEN}"),
                    _ => {}
                }
            }
            assert!(authorized);
            let mut body = vec![0; length.unwrap()];
            stream.read_exact(&mut body).await.unwrap();
            posts.push(Post {
                path: path.into(),
                body: serde_json::from_slice(&body).unwrap(),
            });
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        posts
    });
    (http, task)
}

fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn leased_command_report_survives_a_transient_http_error() {
    let command = json!({
        "delivery_id":"one",
        "request":{"type":"run","id":"job","operation":"echo","version":1,"input":"hello"}
    });
    let (http, server) = peer(vec![
        response("200 OK", &command.to_string()),
        response("503 Service Unavailable", "private failure message"),
        response("204 No Content", ""),
        response("401 Unauthorized", "credential expired"),
    ])
    .await;
    let mut catalog = Catalog::new();
    catalog
        .command(
            "echo",
            1,
            |_, text: String| async move { Ok::<_, ()>(text) },
        )
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    let mut session = Session::new(agent.clone(), http);
    let error = timeout(Duration::from_secs(10), session.run_until(pending()))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error,
        SessionError::Transport(HttpError::Status(401))
    ));
    assert!(!format!("{error:?}").contains("credential"));
    let posts = server.await.unwrap();
    assert_eq!(posts[0].path, "/agents/v1alpha/pull");
    assert_eq!(
        posts[0].body,
        json!({
            "capabilities":[{"operation":"echo","kind":"command","version":1}]
        })
    );
    assert_eq!(posts[1].path, "/agents/v1alpha/report");
    assert_eq!(posts[1].body["delivery_id"], "one");
    assert_eq!(posts[1].body["reply"]["status"]["id"], "job");
    assert_eq!(posts[2].path, posts[1].path);
    assert_eq!(posts[2].body, posts[1].body);
    assert_eq!(posts[3].path, posts[0].path);
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_redirects_invalid_payloads_and_oversize_even_when_chunked() {
    let (mut http, server) = peer(vec![
        response("204 No Content", ""),
        "HTTP/1.1 302 Found\r\nLocation: /other\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".into(),
        response("200 OK", "malformed"),
        response("200 OK", r#"{"delivery_id":"x","request":{"key":"\q"}}"#),
        response("200 OK", r#"{"delivery_id":"x","request":{"key":"\uD800"}}"#),
        response("200 OK", r#"["x",{"type":"status","id":"job"}]"#),
        response("200 OK", &"x".repeat(65)),
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n20\r\n{}\r\n21\r\n{}\r\n0\r\n\r\n", "x".repeat(32), "x".repeat(33)),
    ]).await;
    http = http.max_bytes(NonZeroUsize::new(64).unwrap());
    assert!(!format!("{http:?}").contains(TOKEN));
    assert_eq!(http.pull(&[]).await.unwrap(), None);
    assert_eq!(http.pull(&[]).await, Err(HttpError::Status(302)));
    for _ in 0..4 {
        assert_eq!(http.pull(&[]).await, Err(HttpError::Decode));
    }
    assert_eq!(http.pull(&[]).await, Err(HttpError::TooLarge));
    assert_eq!(http.pull(&[]).await, Err(HttpError::TooLarge));
    assert_eq!(server.await.unwrap().len(), 8);

    // Oversize requests are rejected locally before a socket is opened.
    http = http.max_bytes(NonZeroUsize::new(1).unwrap());
    assert_eq!(http.pull(&[]).await, Err(HttpError::TooLarge));
}

#[tokio::test]
async fn interrupted_body_keeps_the_retry_policy_and_hides_private_data() {
    let truncated =
        response("200 OK", "private body").replace("Content-Length: 12", "Content-Length: 32");
    let (mut http, server) = peer(vec![truncated]).await;
    let error = http.pull(&[]).await.unwrap_err();
    assert_eq!(error, HttpError::Connection(ConnectionError::Interrupted));
    assert!(http.retryable(&error) && http.retry_while_serving(&error));
    let diagnostics = format!("{error} {error:?}");
    for private in [TOKEN, "127.0.0.1", "/agents", "private body"] {
        assert!(!diagnostics.contains(private));
    }
    server.await.unwrap();
}

#[test]
fn endpoint_and_bearer_configuration_fail_closed() {
    for endpoint in [
        "http://localhost",
        "https://user:pass@example.com",
        "https://example.com?token=secret",
        "https://example.com#secret",
    ] {
        assert_eq!(Http::new(endpoint, TOKEN).unwrap_err(), HttpError::Endpoint);
    }
    for token in ["", " ", "abc\r\ninjected: yes", "a=b", "="] {
        assert_eq!(
            Http::new("https://example.com", token).unwrap_err(),
            HttpError::Token
        );
    }
    let http = Http::new("https://example.com", TOKEN).unwrap();
    assert!(!format!("{http:?}").contains(TOKEN));
    assert!(http.retryable(&HttpError::Status(429)));
    assert!(!http.retryable(&HttpError::Status(401)));
}

#[tokio::test]
async fn mutual_tls_registers_identity_and_reports_status() {
    let request = json!({"delivery_id":"check", "request":{"type":"status","id":"job-2"}});
    let (http, server) = peer_auth(
        vec![
            response("204 No Content", ""),
            response("200 OK", &request.to_string()),
            response("204 No Content", ""),
            response("401 Unauthorized", ""),
        ],
        true,
    )
    .await;
    let mut catalog = Catalog::new();
    catalog
        .command(
            "echo",
            1,
            |_, text: String| async move { Ok::<_, ()>(text) },
        )
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    agent
        .dispatch_and_wait(Request::Run {
            id: "job-2".into(),
            operation: "echo".into(),
            version: 1,
            input: json!("ok"),
        })
        .await
        .unwrap();
    let registration = Registration::new(AgentId::new("worker-1").unwrap());
    let mut session = Session::new(agent.clone(), http).register(registration);
    let error = timeout(Duration::from_secs(10), session.run_until(pending()))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error,
        SessionError::Transport(HttpError::Status(401))
    ));
    let posts = server.await.unwrap();
    assert_eq!(posts[0].path, "/agents/v1alpha/heartbeat");
    assert_eq!(posts[0].body["agent_id"], "worker-1");
    assert_eq!(posts[0].body["sequence"], 1);
    assert_eq!(posts[0].body["readiness"], "ready");
    assert_eq!(posts[1].path, "/agents/v1alpha/pull");
    assert_eq!(posts[2].body["reply"]["status"]["phase"], "succeeded");
    assert_eq!(posts[2].body["reply"]["status"]["output"], "ok");
    assert_eq!(posts[3].body["session"], posts[0].body["session"]);
    assert_eq!(posts[3].body["sequence"], 2);
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_request_uses_the_same_report_slot_until_explicitly_retired() {
    let (http, server) = peer(vec![
        response(
            "200 OK",
            r#"{"delivery_id":"private","request":{"type":"unknown"}}"#,
        ),
        response("404 Not Found", ""),
        response("409 Conflict", ""),
        response("410 Gone", ""),
        response("410 Gone", ""),
    ])
    .await;
    let agent = Agent::builder(Catalog::new()).build().await.unwrap();
    let mut session = Session::new(agent.clone(), http);
    for status in [404, 409, 410] {
        let result = timeout(Duration::from_secs(5), session.run_until(pending()))
            .await
            .unwrap();
        assert!(
            matches!(result, Err(SessionError::Transport(HttpError::Status(s))) if s == status)
        );
        assert_eq!(session.pending().is_some(), status != 410);
        assert!(!format!("{session:?}").contains("private"));
    }
    let posts = server.await.unwrap();
    for post in &posts[1..4] {
        assert_eq!(post.path, "/agents/v1alpha/report");
        assert_eq!(
            post.body,
            json!({"delivery_id":"private","reply":{"rejected":"invalid_request"}})
        );
    }
    assert_eq!(posts[4].path, "/agents/v1alpha/pull");
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn standalone_agent_keeps_running_through_protocol_errors() {
    let (http, server) = peer(vec![
        response("200 OK", r#"{"delivery_id":"broken","request":"#),
        response(
            "200 OK",
            r#"{"delivery_id":"a","delivery_id":"b","request":null}"#,
        ),
        response(
            "200 OK",
            r#"{"delivery_id":"bad id","request":{"type":"cancel","id":"job"}}"#,
        ),
        response("401 Unauthorized", ""),
        response("403 Forbidden", ""),
        response(
            "200 OK",
            r#"{"delivery_id":"extra","request":{"type":"cancel","id":"job","future":1}}"#,
        ),
        response("404 Not Found", ""),
        response("409 Conflict", ""),
        response("410 Gone", ""),
        response(
            "200 OK",
            r#"{"delivery_id":"check","request":{"type":"status","id":"job"}}"#,
        ),
        response("204 No Content", ""),
        response("204 No Content", ""),
    ])
    .await;
    let mut catalog = Catalog::new();
    catalog
        .command("work", 1, |_, (): ()| pending::<Result<(), ()>>())
        .unwrap();
    let agent = Agent::builder(catalog)
        .grace(Duration::ZERO)
        .build()
        .await
        .unwrap();
    agent
        .dispatch(Request::run("job", "work", 1, ()).unwrap())
        .await
        .unwrap();
    let config = Config {
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(10),
        ..Config::default()
    };
    let session = Session::with_config(agent.clone(), http, config).unwrap();
    let stop = async {
        let posts = server.await.unwrap();
        assert!(posts[..6].iter().all(|p| p.path == "/agents/v1alpha/pull"));
        for post in &posts[6..9] {
            assert_eq!(post.path, "/agents/v1alpha/report");
            assert_eq!(
                post.body,
                json!({"delivery_id":"extra","reply":{"rejected":"invalid_request"}})
            );
        }
        assert_eq!(posts[9].path, "/agents/v1alpha/pull");
        assert_eq!(posts[10].body["delivery_id"], "check");
        assert_eq!(posts[10].body["reply"]["status"]["phase"], "running");
        assert_eq!(agent.status("job").await.unwrap().phase, Phase::Running);
    };
    timeout(Duration::from_secs(10), session.serve_until(stop))
        .await
        .unwrap()
        .unwrap();
    assert!(agent.snapshot().closed);
}

#[tokio::test]
async fn a_rejection_larger_than_the_delivery_keeps_the_agent_alive() {
    let bad = json!({"delivery_id": "a".repeat(64), "request": {}}).to_string();
    let (http, server) = peer(vec![response("200 OK", &bad)]).await;
    let agent = Agent::builder(Catalog::new()).build().await.unwrap();
    let session = Session::new(
        agent.clone(),
        http.max_bytes(NonZeroUsize::new(96).unwrap()),
    );
    let mut state = session.readiness();
    let stop = async {
        state.wait_for(|r| *r == Readiness::Backoff).await.unwrap();
        assert!(agent.is_ready());
        assert_eq!(server.await.unwrap().len(), 1);
    };
    // The final flush still reports the incompatible wire budget.
    assert!(matches!(
        timeout(Duration::from_secs(5), session.serve_until(stop))
            .await
            .unwrap(),
        Err(SessionError::Transport(HttpError::TooLarge))
    ));
}

#[tokio::test]
async fn a_failed_flush_does_not_skip_the_final_heartbeat() {
    let (http, server) = peer(vec![
        response("204 No Content", ""),
        response(
            "200 OK",
            r#"{"delivery_id":"d","request":{"type":"status","id":"x"}}"#,
        ),
        response("404 Not Found", ""),
        response("409 Conflict", ""),
        response("204 No Content", ""),
    ])
    .await;
    let agent = Agent::builder(Catalog::new()).build().await.unwrap();
    let session =
        Session::new(agent, http).register(Registration::new(AgentId::new("worker").unwrap()));
    let mut state = session.readiness();
    let stop = async {
        state.wait_for(|r| *r == Readiness::Backoff).await.unwrap();
    };
    assert!(matches!(
        timeout(Duration::from_secs(5), session.serve_until(stop))
            .await
            .unwrap(),
        Err(SessionError::Transport(HttpError::Status(409)))
    ));
    let posts = timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(posts[2].body, posts[3].body);
    assert_eq!(posts[4].body["readiness"], "offline");
}
