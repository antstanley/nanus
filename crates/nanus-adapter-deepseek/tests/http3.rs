//! End-to-end HTTP/3 and SSE-over-HTTP/3 tests for the `DeepSeek` adapter.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::StreamExt as _;
use nanus_adapter_deepseek::{DeepSeekConfig, DeepSeekLlm, MODEL_FLASH};
use nanus_domain::Message;
use nanus_http3::test_server::{ScriptedChunk, ScriptedResponse, TestH3Server};
use nanus_ports::{ChatRequest, FinishReason, HttpTimeouts, HttpVersion, LlmEvent, LlmPort};

#[tokio::test]
async fn streams_reasoning_text_and_tool_call_over_http3_sse() {
    let server = TestH3Server::spawn(vec![ScriptedResponse::sse_chunks(vec![
        ScriptedChunk::delayed(
            Duration::from_millis(10),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking...\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n"
            ),
        ),
        ScriptedChunk::delayed(
            Duration::from_millis(10),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"HTTP/3!\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n"
            ),
        ),
        ScriptedChunk::immediate(concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        )),
    ])])
    .expect("spawn h3 server");

    let mut config = DeepSeekConfig::with_base_url(MODEL_FLASH, "sk-ds-h3-key", server.url(""));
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

    let llm = DeepSeekLlm::new(config).expect("adapter");
    let request = ChatRequest::new(MODEL_FLASH, vec![Message::user("hi")]);
    let events: Vec<LlmEvent> = llm.stream_chat(request).collect().await;

    assert!(matches!(events.first(), Some(LlmEvent::ResponseHead)));
    let reasoning: String = events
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
    assert_eq!(reasoning, "thinking...");
    assert_eq!(text, "Hello HTTP/3!");
    assert!(events.iter().any(|e| matches!(
        e,
        LlmEvent::ToolCallDelta { name: Some(name), .. } if name.as_str() == "read"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        LlmEvent::Finished {
            reason: FinishReason::ToolCalls,
            ..
        }
    )));

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/chat/completions");
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer sk-ds-h3-key")
    );
}

#[tokio::test]
async fn http3_only_refuses_plain_http_endpoint_and_redacts_error_secrets() {
    let mut plain = DeepSeekConfig::with_base_url(MODEL_FLASH, "sk-plain", "http://127.0.0.1:1");
    plain.set_http_version(HttpVersion::Http3Only);
    let llm = DeepSeekLlm::new(plain).expect("adapter");
    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new(MODEL_FLASH, vec![Message::user("hi")]))
        .collect()
        .await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        LlmEvent::Error(msg) => assert!(msg.contains("https://"), "unexpected error: {msg}"),
        other => panic!("expected Error, got {other:?}"),
    }

    // Secret echoed in an HTTP/3 error body is redacted before reaching callers.
    let secret = "sk-ds-very-secret-token";
    let server = TestH3Server::spawn(vec![ScriptedResponse {
        status: 401,
        headers: vec![("content-type".to_string(), "text/plain".to_string())],
        chunks: vec![ScriptedChunk::immediate(format!("bad key {secret}"))],
        head_delay: Duration::ZERO,
    }])
    .expect("spawn h3 server");

    let mut cfg = DeepSeekConfig::with_base_url(MODEL_FLASH, secret, server.url(""));
    cfg.set_http_version(HttpVersion::Http3Only);
    cfg.set_http3_root_certificates(vec![server.cert_der().to_vec()]);
    cfg.set_http3_resolve(
        "localhost",
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    );
    let llm = DeepSeekLlm::new(cfg).expect("adapter");
    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new(MODEL_FLASH, vec![Message::user("hi")]))
        .collect()
        .await;
    let err = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::Error(msg) => Some(msg.as_str()),
            _ => None,
        })
        .expect("error event");
    assert!(err.contains("401"), "expected status 401: {err}");
    assert!(!err.contains(secret), "secret leaked: {err}");
}
