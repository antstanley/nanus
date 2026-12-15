//! End-to-end HTTP/3 and SSE-over-HTTP/3 integration tests against an in-memory QUIC server.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::StreamExt;
use nanus_http3::test_server::{ScriptedChunk, ScriptedResponse, TestH3Server};
use nanus_http3::{DispatchPlan, Http3Client, Http3Error};
use nanus_ports::{HttpTimeouts, HttpVersion};

fn local_client(server: &TestH3Server, timeouts: HttpTimeouts) -> Http3Client {
    Http3Client::new(timeouts)
        .with_root_certificates(vec![server.cert_der().to_vec()])
        .with_resolve(
            "localhost",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
}

#[tokio::test]
async fn streams_sse_chunks_over_real_http3_and_reuses_pooled_connection() {
    let server = TestH3Server::spawn(vec![
        ScriptedResponse::sse_chunks(vec![
            ScriptedChunk::delayed(Duration::from_millis(20), "data: {\"delta\":\"hel\"}\n\n"),
            ScriptedChunk::delayed(Duration::from_millis(20), "data: {\"delta\":\"lo\"}\n\n"),
            ScriptedChunk::immediate("data: [DONE]\n\n"),
        ]),
        ScriptedResponse::sse(vec!["event: ping\ndata: ok\n\n".to_string()]),
    ])
    .expect("spawn test h3 server");

    let client = local_client(
        &server,
        HttpTimeouts::new(Duration::from_secs(5), Duration::from_secs(2)),
    );
    let headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("authorization".to_string(), "Bearer test-token".to_string()),
    ];

    let first = client
        .post_stream(
            &server.url("/v1/chat/completions"),
            &headers,
            r#"{"stream":true}"#.to_string(),
        )
        .await
        .expect("first http/3 request");
    assert_eq!(first.status(), 200);
    let (_status, mut body) = first.into_parts();
    let mut collected = String::new();
    while let Some(chunk) = body.next().await {
        let bytes = chunk.expect("sse chunk");
        collected.push_str(std::str::from_utf8(&bytes).expect("utf8"));
    }
    assert_eq!(
        collected,
        "data: {\"delta\":\"hel\"}\n\ndata: {\"delta\":\"lo\"}\n\ndata: [DONE]\n\n"
    );

    // Second request reuses the pooled QUIC/HTTP/3 connection cleanly.
    let second = client
        .post_stream(&server.url("/v1/messages"), &headers, "{}".to_string())
        .await
        .expect("second http/3 request");
    assert_eq!(second.status(), 200);
    let (_status, mut body2) = second.into_parts();
    let mut collected2 = String::new();
    while let Some(chunk) = body2.next().await {
        let bytes = chunk.expect("second sse chunk");
        collected2.push_str(std::str::from_utf8(&bytes).expect("utf8"));
    }
    assert_eq!(collected2, "event: ping\ndata: ok\n\n");

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert_eq!(captured[0].body, br#"{"stream":true}"#);
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer test-token")
    );
    assert_eq!(captured[1].path, "/v1/messages");
}

#[tokio::test]
async fn idle_timeout_fires_on_silent_http3_stream() {
    let server = TestH3Server::spawn(vec![ScriptedResponse::sse_chunks(vec![
        ScriptedChunk::immediate("data: start\n\n"),
        ScriptedChunk::delayed(Duration::from_millis(400), "data: too-late\n\n"),
    ])])
    .expect("spawn test h3 server");

    let client = local_client(
        &server,
        HttpTimeouts::new(Duration::from_secs(5), Duration::from_millis(80)),
    );
    let response = client
        .post_stream(&server.url("/v1/chat"), &[], "{}".to_string())
        .await
        .expect("head arrives before silence");
    assert_eq!(response.status(), 200);
    let (_status, mut body) = response.into_parts();

    let first = body.next().await.expect("first chunk").expect("ok");
    assert_eq!(first.as_ref(), b"data: start\n\n");

    let second = body.next().await.expect("timeout item");
    let err = second.expect_err("idle timeout must fail the stream");
    assert!(err.contains("idle timed out"), "unexpected error: {err}");
}

#[tokio::test]
async fn redirects_are_returned_verbatim_and_never_followed() {
    let server = TestH3Server::spawn(vec![ScriptedResponse {
        status: 307,
        headers: vec![(
            "location".to_string(),
            "https://evil.example/steal".to_string(),
        )],
        chunks: vec![ScriptedChunk::immediate("redirecting")],
        head_delay: Duration::ZERO,
    }])
    .expect("spawn test h3 server");

    let client = local_client(
        &server,
        HttpTimeouts::new(Duration::from_secs(5), Duration::from_secs(2)),
    );
    let response = client
        .post_stream(&server.url("/v1/chat"), &[], "{}".to_string())
        .await
        .expect("redirect head returned");
    assert_eq!(response.status(), 307);
    assert_eq!(server.captured_requests().len(), 1);
}

#[tokio::test]
async fn refuses_non_https_url_before_touching_network() {
    let client = Http3Client::new(HttpTimeouts::default());
    let err = client
        .post_stream("http://127.0.0.1:8080/v1/chat", &[], "{}".to_string())
        .await
        .err()
        .expect("plain http must be refused");
    assert!(matches!(err, Http3Error::InvalidUrl(_)));
    assert!(!err.is_before_dispatch());
}

#[test]
fn dispatch_plan_respects_policy_and_alt_svc_state() {
    let client = Http3Client::new(HttpTimeouts::default());
    let https = "https://api.example.com/v1/chat";
    let http = "http://127.0.0.1:8080/v1/chat";

    assert_eq!(client.plan(HttpVersion::Auto, https), DispatchPlan::Classic);
    assert_eq!(client.plan(HttpVersion::Auto, http), DispatchPlan::Classic);
    assert_eq!(
        client.plan(HttpVersion::Http3, https),
        DispatchPlan::Http3WithFallback { target_port: None }
    );
    assert_eq!(client.plan(HttpVersion::Http3, http), DispatchPlan::Classic);
    assert_eq!(
        client.plan(HttpVersion::Http3Only, https),
        DispatchPlan::Http3Only
    );
    assert_eq!(
        client.plan(HttpVersion::Http3Only, http),
        DispatchPlan::Http3Only
    );

    // Observing same-origin Alt-Svc enables Auto upgrade.
    let origin = nanus_http3::Origin::from_https_url(https).expect("https origin");
    client
        .alt_svc_cache()
        .observe(&origin, [r#"h3=":8443"; ma=3600"#]);
    assert_eq!(
        client.plan(HttpVersion::Auto, https),
        DispatchPlan::Http3WithFallback {
            target_port: Some(8443)
        }
    );

    // Marking the origin failed stops Auto and Http3 from retrying QUIC, while Http3Only stays strict.
    client.alt_svc_cache().mark_failed(&origin);
    assert_eq!(client.plan(HttpVersion::Auto, https), DispatchPlan::Classic);
    assert_eq!(
        client.plan(HttpVersion::Http3, https),
        DispatchPlan::Classic
    );
    assert_eq!(
        client.plan(HttpVersion::Http3Only, https),
        DispatchPlan::Http3Only
    );
}

#[tokio::test]
async fn head_delay_triggers_idle_timeout_and_is_not_before_dispatch() {
    let server = TestH3Server::spawn(vec![ScriptedResponse {
        status: 200,
        headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
        chunks: vec![ScriptedChunk::immediate("data: late\n\n")],
        head_delay: Duration::from_millis(350),
    }])
    .expect("spawn test h3 server");

    let client = local_client(
        &server,
        HttpTimeouts::new(Duration::from_secs(5), Duration::from_millis(80)),
    );
    let err = client
        .post_stream(&server.url("/v1/chat"), &[], "{}".to_string())
        .await
        .err()
        .expect("head delay must trigger idle timeout");
    assert!(matches!(err, Http3Error::IdleTimeout), "got {err:?}");
    assert!(!err.is_before_dispatch());
}

#[tokio::test]
async fn recovers_cleanly_after_server_closes_pooled_connection() {
    let server = TestH3Server::spawn(vec![
        ScriptedResponse::sse(vec!["data: first\n\n".to_string()]),
        ScriptedResponse::sse(vec!["data: second\n\n".to_string()]),
    ])
    .expect("spawn test h3 server");

    let client = local_client(
        &server,
        HttpTimeouts::new(Duration::from_secs(5), Duration::from_secs(2)),
    );

    let first = client
        .post_stream(&server.url("/v1/chat"), &[], "{}".to_string())
        .await
        .expect("first request");
    let (_status, mut body1) = first.into_parts();
    let chunk1 = body1.next().await.expect("chunk1").expect("ok");
    assert_eq!(chunk1.as_ref(), b"data: first\n\n");

    // Force the server to drop the pooled QUIC session; the next request must evict it
    // and establish a fresh session seamlessly.
    server.close_connections();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let second = client
        .post_stream(&server.url("/v1/chat"), &[], "{}".to_string())
        .await
        .expect("second request after pooled close");
    let (_status, mut body2) = second.into_parts();
    let chunk2 = body2.next().await.expect("chunk2").expect("ok");
    assert_eq!(chunk2.as_ref(), b"data: second\n\n");
    assert_eq!(server.captured_requests().len(), 2);
}

#[tokio::test]
async fn alt_svc_clear_on_http3_response_evicts_cached_port() {
    let server = TestH3Server::spawn(vec![ScriptedResponse {
        status: 200,
        headers: vec![
            ("content-type".to_string(), "text/event-stream".to_string()),
            ("alt-svc".to_string(), "clear".to_string()),
        ],
        chunks: vec![ScriptedChunk::immediate("data: ok\n\n")],
        head_delay: Duration::ZERO,
    }])
    .expect("spawn test h3 server");

    let client = local_client(
        &server,
        HttpTimeouts::new(Duration::from_secs(5), Duration::from_secs(2)),
    );
    let url = server.url("/v1/chat");
    let origin = nanus_http3::Origin::from_https_url(&url).expect("origin");
    client.alt_svc_cache().observe(
        &origin,
        [format!(r#"h3=":{}"; ma=3600"#, server.port()).as_str()],
    );
    assert_eq!(client.alt_svc_cache().h3_port(&origin), Some(server.port()));

    let resp = client
        .post_stream(&url, &[], "{}".to_string())
        .await
        .expect("h3 request");
    assert_eq!(resp.alt_svc_values(), &["clear".to_string()]);
    assert_eq!(client.alt_svc_cache().h3_port(&origin), None);
}
