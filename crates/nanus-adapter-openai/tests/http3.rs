//! End-to-end HTTP/3 and SSE-over-HTTP/3 tests for the `OpenAI`-compatible adapter
//! (covering both Chat Completions and the Responses API).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::StreamExt as _;
use nanus_adapter_openai::{OpenAiConfig, OpenAiLlm, Vendor};
use nanus_domain::Message;
use nanus_http3::test_server::{ScriptedChunk, ScriptedResponse, TestH3Server};
use nanus_ports::{ChatRequest, FinishReason, HttpTimeouts, HttpVersion, LlmEvent, LlmPort};

#[tokio::test]
async fn streams_chat_completions_sse_over_http3_with_custom_headers() {
    let server = TestH3Server::spawn(vec![ScriptedResponse::sse_chunks(vec![
        ScriptedChunk::delayed(
            Duration::from_millis(10),
            "data: {\"choices\":[{\"delta\":{\"content\":\"Chat \"}}]}\n\n",
        ),
        ScriptedChunk::immediate(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"HTTP/3\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )),
    ])])
    .expect("spawn h3 server");

    let mut config = OpenAiConfig::with_base_url(
        Vendor::Compatible,
        "custom-model",
        "sk-compat-h3",
        server.url("/v1"),
    );
    config
        .set_extra_headers([("x-custom-trace".to_string(), "trace-42".to_string())])
        .expect("extra headers");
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

    let llm = OpenAiLlm::new(config).expect("adapter");
    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new("custom-model", vec![Message::user("hi")]))
        .collect()
        .await;

    assert!(matches!(events.first(), Some(LlmEvent::ResponseHead)));
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Chat HTTP/3");
    assert!(events.iter().any(|e| matches!(
        e,
        LlmEvent::Finished {
            reason: FinishReason::Stop,
            ..
        }
    )));

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer sk-compat-h3")
    );
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-custom-trace" && v == "trace-42")
    );
}

#[tokio::test]
async fn streams_responses_api_sse_over_http3() {
    let server = TestH3Server::spawn(vec![ScriptedResponse::sse_chunks(vec![
        ScriptedChunk::delayed(
            Duration::from_millis(10),
            concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Responses \"}\n\n"
            ),
        ),
        ScriptedChunk::immediate(concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"HTTP/3!\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":8,\"output_tokens\":3,\"total_tokens\":11}}}\n\n"
        )),
    ])])
    .expect("spawn h3 server");

    let mut config = OpenAiConfig::with_base_url(
        Vendor::OpenAi,
        "gpt-6.3-astra",
        "sk-openai-h3",
        server.url("/v1"),
    );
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

    let llm = OpenAiLlm::new(config).expect("adapter");
    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new(
            "gpt-6.3-astra",
            vec![Message::user("hello")],
        ))
        .collect()
        .await;

    assert!(matches!(events.first(), Some(LlmEvent::ResponseHead)));
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Responses HTTP/3!");
    assert!(events.iter().any(|e| matches!(
        e,
        LlmEvent::Finished {
            reason: FinishReason::Stop,
            ..
        }
    )));

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/responses");
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer sk-openai-h3")
    );
}

#[tokio::test]
async fn oauth_bearer_source_and_account_header_travel_over_http3_and_large_error_body_is_bounded()
{
    use std::rc::Rc;

    use nanus_adapter_openai::{Bearer, BearerSource};
    use nanus_ports::LocalBoxFuture;

    struct StaticBearer;
    impl BearerSource for StaticBearer {
        fn bearer(&self) -> LocalBoxFuture<'_, Result<Bearer, String>> {
            Box::pin(async {
                Ok(Bearer::new(
                    "oauth-live-token",
                    Some("acct-h3-99".to_string()),
                ))
            })
        }
    }

    let huge_error = "E".repeat(128 * 1024);
    let server = TestH3Server::spawn(vec![
        ScriptedResponse::sse(vec![concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"oauth-ok\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"status\":\"completed\"}}\n\n"
        )
        .to_owned()]),
        ScriptedResponse {
            status: 502,
            headers: vec![("content-type".to_string(), "text/plain".to_string())],
            chunks: vec![ScriptedChunk::immediate(huge_error)],
            head_delay: Duration::ZERO,
        },
    ])
    .expect("spawn h3 server");

    let mut config = OpenAiConfig::with_base_url(
        Vendor::OpenAi,
        "gpt-6.2-sol",
        "stale-config-key",
        server.url("/v1"),
    );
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

    let llm = OpenAiLlm::new(config)
        .expect("adapter")
        .with_bearer_source(Rc::new(StaticBearer));

    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new("gpt-6.2-sol", vec![Message::user("hi")]))
        .collect()
        .await;
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "oauth-ok");

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer oauth-live-token")
    );
    assert!(
        captured[0]
            .headers
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "acct-h3-99")
    );

    // Oversized 502 error body with no ResponseLimits is bounded and truncated cleanly.
    let err_events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new("gpt-6.2-sol", vec![Message::user("err")]))
        .collect()
        .await;
    let err = err_events
        .iter()
        .find_map(|e| match e {
            LlmEvent::Error(msg) => Some(msg.as_str()),
            _ => None,
        })
        .expect("error event");
    assert!(err.contains("502"), "{err}");
    assert!(
        err.len() < 4_096,
        "error snippet was not bounded: {}",
        err.len()
    );
}
