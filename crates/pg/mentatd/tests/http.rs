//! What the server does without a database behind it.

mod helpers;
use helpers::TestServer;
use reqwest::Method;

/// A server whose database doesn't exist.
async fn server(adjust: impl FnOnce(&mut mentatd::config::Config)) -> TestServer {
    TestServer::start_with(|c| {
        c.database.connection_string = "postgresql://nobody@127.0.0.1:1/none".to_string();
        adjust(c);
    })
    .await
}

async fn post(server: &TestServer, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut request = server.client.request(Method::POST, "/");
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let reply = request.body(body.to_string()).send().await.unwrap();
    (reply.status().as_u16(), reply.text().await.unwrap())
}

const EDN: (&str, &str) = ("content-type", "application/edn");

#[tokio::test]
async fn every_api_route_needs_the_key() {
    let server = server(|c| c.server.api_key = Some("sekrit".into())).await;
    for path in ["/", "/api/query", "/api/transact", "/stream/query"] {
        let request = server.client.request(Method::POST, path);
        assert_eq!(request.send().await.unwrap().status(), 401, "{path}");
    }
    assert_eq!(post(&server, &[EDN], "{:op :health}").await.0, 401);
    let key = ("authorization", "Bearer sekrit");
    let healthy = (200, "{:result \"healthy\"}".to_string());
    assert_eq!(post(&server, &[EDN, key], "{:op :health}").await, healthy);
    let metrics = server.client.request(Method::GET, "/metrics");
    assert_eq!(metrics.send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn other_web_pages_are_refused() {
    let origin = ("origin", "https://app.example");
    let closed = server(|_| ()).await;
    assert_eq!(post(&closed, &[EDN, origin], "{:op :health}").await.0, 403);

    let open = server(|c| {
        c.server.allowed_origins = vec!["https://app.example".into()];
        c.server.api_key = Some("sekrit".into());
    })
    .await;
    // The browser's preflight request can't carry the key.
    let preflight = open.client.request(Method::OPTIONS, "/");
    let preflight = preflight
        .header(origin.0, origin.1)
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "authorization")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 200);
    let allowed = &preflight.headers()["access-control-allow-origin"];
    assert_eq!(allowed, "https://app.example");
    let evil = ("origin", "https://evil.example");
    let key = ("authorization", "Bearer sekrit");
    let status = post(&open, &[EDN, evil, key], "{:op :health}").await.0;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn an_unreachable_database_is_reported() {
    let server = server(|c| c.circuit_breaker.error_threshold = 1).await;
    let health = server.client.request(Method::GET, "/health");
    assert_eq!(health.send().await.unwrap().status(), 503);
    for code in ["unavailable", "unavailable", "circuit-breaker-open"] {
        let (status, body) = post(&server, &[EDN], "{:op :list-dbs}").await;
        assert_eq!(status, 200);
        assert!(body.contains(&format!(":db.error/{code}")), "{body}");
        assert!(body.contains(":cognitect.anomalies/unavailable"), "{body}");
    }
}

#[tokio::test]
async fn formats_follow_the_headers() {
    let server = server(|_| ()).await;
    let transit = ("content-type", "application/transit+json");
    let health = r#"["^ ","~:op","~:health"]"#;
    let transit_reply = r#"["^ ","~:result","healthy"]"#.to_string();
    let reply = post(&server, &[transit], health).await;
    assert_eq!(reply, (200, transit_reply.clone()));
    let reply = post(&server, &[EDN, ("accept", transit.1)], "{:op :health}").await;
    assert_eq!(reply, (200, transit_reply));

    let id = post(&server, &[EDN], "{:op :health :request-id \"a\\\"b\"}").await;
    let expected = r#"{:result "healthy" :request-id "a\"b"}"#;
    assert_eq!(id.1, expected);
    for bad in ["", "not a map", "{:foo 1}", "{:op :nope}", "{:op :filter}"] {
        let (_, body) = post(&server, &[EDN], bad).await;
        assert!(body.contains(":cognitect.anomalies/incorrect"), "{bad}");
    }
}

#[test]
fn the_log_has_no_password() {
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_mentatd"))
        .env(
            "DATABASE_URL",
            "postgresql://nobody:s3kr1t@127.0.0.1:1/none",
        )
        .env("RUST_LOG", "debug")
        .output()
        .unwrap();
    let log = String::from_utf8([run.stdout, run.stderr].concat()).unwrap();
    assert!(log.contains("Database: none at"), "{log}");
    assert!(!log.contains("s3kr1t"), "{log}");
}
