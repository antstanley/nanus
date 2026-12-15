//! End-to-end HTTP/3 and SSE-over-HTTP/3 tests for the Anthropic adapter.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::StreamExt as _;
use nanus_adapter_anthropic::{API_VERSION, AnthropicConfig, AnthropicLlm};
use nanus_domain::Message;
use nanus_http3::test_server::{ScriptedChunk, ScriptedResponse, TestH3Server};
use nanus_ports::{ChatRequest, FinishReason, HttpTimeouts, HttpVersion, LlmEvent, LlmPort};

#[tokio::test]
async fn streams_anthropic_sse_events_over_http3_and_verifies_headers() {
    let server = TestH3Server::spawn(vec![ScriptedResponse::sse_chunks(vec![
        ScriptedChunk::delayed(
            Duration::from_millis(10),
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"pondering\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_h3_123\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
            ),
        ),
        ScriptedChunk::delayed(
            Duration::from_millis(10),
            concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello over QUIC!\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n"
            ),
        ),
        ScriptedChunk::immediate(concat!(
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )),
    ])])
    .expect("spawn h3 server");

    let mut config =
        AnthropicConfig::with_base_url("claude-sonnet-5-5", "sk-ant-h3-key", server.url("/v1"));
    config.set_timeouts(HttpTimeouts::new(
        Duration::from_secs(5),
        Duration::from_secs(2),
    ));
    config.set_http_version(HttpVersion::Http3Only);
    config.set_http3_root_certificates(vec![server.cert_der().to_vec()]);
    config.set_http3_resolve(
        "localhost",
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    );

    let llm = AnthropicLlm::new(config).expect("adapter");
    let request = ChatRequest::new("claude-sonnet-5-5", vec![Message::user("hello")]);
    let events: Vec<LlmEvent> = llm.stream_chat(request).collect().await;

    assert!(matches!(events.first(), Some(LlmEvent::ResponseHead)));
    let thinking: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ReasoningDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking, "pondering");
    assert_eq!(text, "Hello over QUIC!");
    assert!(events.iter().any(|e| matches!(
        e,
        LlmEvent::Finished {
            reason: FinishReason::Stop,
            ..
        }
    )));

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/messages");
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "sk-ant-h3-key")
    );
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-version" && v == API_VERSION)
    );
}

#[tokio::test]
async fn redacts_api_key_in_http3_error_body() {
    let secret = "sk-ant-secret-h3-value";
    let server = TestH3Server::spawn(vec![ScriptedResponse {
        status: 401,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        chunks: vec![ScriptedChunk::immediate(format!(
            "{{\"error\":\"invalid x-api-key {secret}\"}}"
        ))],
        head_delay: Duration::ZERO,
    }])
    .expect("spawn h3 server");

    let mut config = AnthropicConfig::with_base_url("claude-sonnet-5-5", secret, server.url("/v1"));
    config.set_http_version(HttpVersion::Http3Only);
    config.set_http3_root_certificates(vec![server.cert_der().to_vec()]);
    config.set_http3_resolve(
        "localhost",
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    );

    let llm = AnthropicLlm::new(config).expect("adapter");
    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new(
            "claude-sonnet-5-5",
            vec![Message::user("hi")],
        ))
        .collect()
        .await;
    let err = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::Error(msg) => Some(msg.as_str()),
            _ => None,
        })
        .expect("error event");
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(secret), "secret leaked: {err}");
}
