//! Tests for the generic `openai-chat-completions` vendor ([`Vendor::Compatible`]).

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::time::Duration;

use futures::StreamExt as _;
use nanus_domain::{ContentBlock, Message, ToolName, ToolSchema};
use nanus_ports::{
    ChatRequest, ImageInputSupport, LlmEvent, LlmPort as _, ManagedRequest, ManagedSupport,
    ModelCapabilities, PromptCacheRetention, ReasoningEffort, ToolCallSupport,
};
use serde_json::json;

use crate::{
    MAX_EXTRA_HEADERS, OpenAiConfig, OpenAiError, OpenAiLlm, Protocol, ProtocolPreference,
    SystemCarrier, TailCarrier, Vendor, attach_extra_headers, is_forbidden_extra_header,
    valid_base_url,
};

fn compatible_config(model: &str, api_key: &str, base_url: &str) -> OpenAiConfig {
    OpenAiConfig::with_base_url(Vendor::Compatible, model, api_key, base_url)
}

fn spawn_capture_server(
    status_line: &'static str,
    response_body: &'static str,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let addr = listener.local_addr().expect("local addr");
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match socket.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header_text = String::from_utf8_lossy(&raw[..end]);
                        let content_len = header_text
                            .lines()
                            .find_map(|line| {
                                let (name, val) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| val.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if raw.len() >= end.saturating_add(4).saturating_add(content_len) {
                            break;
                        }
                    }
                }
            }
        }
        let reply = format!(
            "{status_line}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{response_body}"
        );
        socket.write_all(reply.as_bytes()).expect("write reply");
        String::from_utf8_lossy(&raw).into_owned()
    });
    (format!("http://{addr}/v1"), handle)
}

#[test]
fn compatible_vendor_metadata_and_defaults_match_contract() {
    assert_eq!(Vendor::Compatible.as_str(), "openai-chat-completions");
    assert_eq!(
        Vendor::parse("openai-chat-completions"),
        Some(Vendor::Compatible)
    );
    assert_eq!(
        Vendor::Compatible.env_var(),
        "OPENAI_CHAT_COMPLETIONS_API_KEY"
    );
    assert_eq!(Vendor::Compatible.default_base_url(), "");
    assert!(Vendor::Compatible.models().is_empty());
    assert_eq!(Vendor::Compatible.output_token_field(), "max_tokens");
    assert!(Vendor::Compatible.effort_levels("any-model").is_empty());
    assert_eq!(Vendor::Compatible.max_output_tokens(), u32::MAX);
}

#[test]
fn compatible_allows_empty_key_but_refuses_missing_or_malformed_base_url() {
    let valid = compatible_config("qwen3-coder", "", "http://127.0.0.1:11434/v1");
    assert!(OpenAiConfig::validate(&valid).is_ok());
    assert!(OpenAiLlm::new(valid).is_ok());

    for bad_url in [
        "",
        "   ",
        "127.0.0.1:11434/v1",
        "ftp://example.com/v1",
        "http:///v1",
        "https://",
        "http://example.com/v1 ",
        "http://example.com/\nv1",
    ] {
        let cfg = compatible_config("qwen3-coder", "", bad_url);
        assert!(
            matches!(
                OpenAiConfig::validate(&cfg),
                Err(OpenAiError::InvalidConfig {
                    field: "base_url",
                    ..
                })
            ),
            "validate must refuse {bad_url:?}"
        );
        assert!(
            matches!(
                OpenAiLlm::new(cfg),
                Err(OpenAiError::InvalidConfig {
                    field: "base_url",
                    ..
                })
            ),
            "new must refuse {bad_url:?}"
        );
    }

    // Built-in vendors still refuse empty keys.
    for vendor in [Vendor::OpenAi, Vendor::Zai, Vendor::Inception] {
        let cfg = OpenAiConfig::new(vendor, "some-model", "");
        assert!(matches!(
            OpenAiConfig::validate(&cfg),
            Err(OpenAiError::MissingCredential { .. })
        ));
    }
}

#[test]
fn with_base_url_preserves_unset_reasoning_effort_and_omits_optional_wire_fields() {
    let config = compatible_config("gpt-6-astra", "", "http://127.0.0.1:11434/v1/");
    assert_eq!(config.configured_reasoning_effort(), None);
    let llm = OpenAiLlm::new(config).expect("build");
    assert_eq!(
        llm.endpoint_for("gpt-6-astra"),
        "http://127.0.0.1:11434/v1/chat/completions",
        "compatible never auto-routes gpt-5.6+ to responses"
    );
    assert_eq!(llm.reasoning_effort("gpt-6-astra"), None);
    assert!(llm.effort_levels("gpt-6-astra").is_empty());

    let request = ChatRequest::new("gpt-6-astra", vec![Message::user("hi")])
        .with_tools(vec![ToolSchema {
            name: ToolName::new("read").expect("name"),
            description: "read a file".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }])
        .with_prompt_cache(PromptCacheRetention::Short)
        .with_prompt_cache_key("sess-1");
    let body = llm.encode(&request);
    assert!(body.get("max_tokens").is_none(), "{body}");
    assert!(body.get("max_completion_tokens").is_none(), "{body}");
    assert!(body.get("reasoning_effort").is_none(), "{body}");
    assert!(body.get("prompt_cache_key").is_none(), "{body}");
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert!(body["tools"][0]["function"].get("strict").is_none());
}

#[test]
fn explicit_max_tokens_effort_and_stream_usage_opt_out_are_honoured() {
    let mut config = compatible_config("custom-model", "", "http://127.0.0.1:11434/v1");
    config.set_max_tokens(200_000).expect("set_max_tokens");
    config.set_reasoning_effort(ReasoningEffort::High);
    config.set_stream_usage(false);

    let llm = OpenAiLlm::new(config).expect("build");
    assert_eq!(
        llm.reasoning_effort("custom-model"),
        Some(ReasoningEffort::High)
    );
    assert_eq!(
        llm.effort_levels("custom-model"),
        &[
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ]
    );

    let body = llm.encode(&ChatRequest::new("custom-model", vec![Message::user("hi")]));
    assert_eq!(body["max_tokens"], json!(200_000));
    assert!(body.get("max_completion_tokens").is_none());
    assert_eq!(body["reasoning_effort"], json!("high"));
    assert!(body.get("stream_options").is_none(), "{body}");
}

#[test]
fn compatible_refuses_responses_protocol_managed_context_images_and_function_strictness() {
    let mut config = compatible_config("gpt-6-astra", "", "http://127.0.0.1:11434/v1");
    assert!(
        config
            .set_protocol_preference(ProtocolPreference::Exact(Protocol::Responses))
            .is_err()
    );
    config.set_protocol(Protocol::Responses);
    let fallback_err = config
        .resolve_protocol("gpt-6-astra")
        .expect_err("responses fallback refused");
    assert!(
        fallback_err
            .to_string()
            .contains("openai-chat-completions has no Responses API"),
        "{fallback_err}"
    );

    config.set_protocol(Protocol::ChatCompletions);
    assert_eq!(
        config.capabilities("gpt-6-astra"),
        ModelCapabilities::default()
    );
    assert_eq!(
        config.capabilities("gpt-6-astra").image_input,
        ImageInputSupport::Unknown
    );
    let path = config.cache_path(Protocol::ChatCompletions);
    assert_eq!(path.system_carrier, SystemCarrier::System);
    assert_eq!(path.tail_carrier, TailCarrier::Appended);
    assert!(!path.cache_key);
    assert!(!path.session_header);

    let llm = OpenAiLlm::new(config.clone()).expect("build");
    assert_eq!(
        llm.tool_call_support("gpt-6-astra", None),
        ToolCallSupport::Unknown
    );
    assert_eq!(
        llm.managed_support("gpt-6-astra"),
        ManagedSupport::Unsupported
    );

    let managed = ManagedRequest {
        request: ChatRequest::new("gpt-6-astra", vec![Message::user("hi")]).with_max_tokens(1024),
        selection_epoch: 0,
    };
    let Err(managed_err) = llm.prepare_managed(managed) else {
        panic!("managed must be refused");
    };
    assert!(
        managed_err.to_string().contains("unsupported_mode"),
        "{managed_err}"
    );

    let mut strict = config;
    strict.set_function_strictness(Some(false));
    let strict_llm = OpenAiLlm::new(strict).expect("build");
    let strict_err = strict_llm
        .estimate_request(&ChatRequest::new("gpt-6-astra", vec![Message::user("hi")]))
        .expect_err("strictness refused");
    assert!(
        strict_err.to_string().contains("function-schema policy"),
        "{strict_err}"
    );

    let image_req = ChatRequest::new(
        "gpt-6-astra",
        vec![
            Message::user_with_content(vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".into(),
            }])
            .expect("image user message"),
        ],
    );
    assert!(llm.estimate_request(&image_req).is_err());
}

#[test]
fn extra_headers_validation_redaction_and_refusals() {
    let mut config = compatible_config("m", "", "http://127.0.0.1:11434/v1");
    config
        .set_extra_headers([
            ("HTTP-Referer".into(), "https://example.com".into()),
            ("X-Title".into(), "my-secret-tag".into()),
        ])
        .expect("valid headers");
    let rendered = format!("{config:?}");
    assert!(rendered.contains("HTTP-Referer"), "{rendered}");
    assert!(rendered.contains("X-Title"), "{rendered}");
    assert!(!rendered.contains("https://example.com"), "{rendered}");
    assert!(!rendered.contains("my-secret-tag"), "{rendered}");

    // Forbidden auth and transport headers.
    for forbidden in [
        "Authorization",
        "authorization",
        "Proxy-Authorization",
        "Cookie",
        "Host",
        "Content-Type",
        "Content-Length",
        "Accept",
        "Transfer-Encoding",
        "Connection",
        "ChatGPT-Account-Id",
        "Session-Id",
    ] {
        let mut cfg = compatible_config("m", "", "http://127.0.0.1:11434/v1");
        assert!(
            cfg.set_extra_headers([(forbidden.into(), "v".into())])
                .is_err(),
            "{forbidden} must be refused"
        );
    }

    // Case-insensitive duplicate.
    let mut dup = compatible_config("m", "", "http://127.0.0.1:11434/v1");
    assert!(
        dup.set_extra_headers([
            ("X-Title".into(), "one".into()),
            ("x-title".into(), "two".into()),
        ])
        .is_err()
    );

    // Too many headers.
    let mut many = compatible_config("m", "", "http://127.0.0.1:11434/v1");
    let over: Vec<(String, String)> = (0..=MAX_EXTRA_HEADERS)
        .map(|i| (format!("X-H-{i}"), "v".into()))
        .collect();
    assert!(many.set_extra_headers(over).is_err());

    // Invalid syntax / oversized name or value.
    let mut bad_val = compatible_config("m", "", "http://127.0.0.1:11434/v1");
    assert!(
        bad_val
            .set_extra_headers([("X-Test".into(), "a\r\nb".into())])
            .is_err()
    );
    assert!(
        bad_val
            .set_extra_headers([("X-Test".into(), "x".repeat(1025))])
            .is_err()
    );
    assert!(
        bad_val
            .set_extra_headers([("x".repeat(129), "v".into())])
            .is_err()
    );

    // Built-in vendors refuse custom headers.
    for vendor in [Vendor::OpenAi, Vendor::Zai, Vendor::Inception] {
        let mut cfg = OpenAiConfig::new(vendor, "m", "key");
        assert!(
            cfg.set_extra_headers([("X-Title".into(), "nanus".into())])
                .is_err(),
            "{vendor} must refuse custom headers"
        );
    }
}

#[tokio::test]
async fn keyless_compatible_omits_authorization_and_sends_custom_headers_and_label() {
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (base, server) = spawn_capture_server("HTTP/1.1 200 OK", sse);
    let mut config = compatible_config("qwen3-coder", "", &base);
    config.set_provider_label("ollama").expect("label");
    config.set_stream_usage(false);
    config
        .set_extra_headers([
            ("HTTP-Referer".into(), "https://nanus.local".into()),
            ("X-Title".into(), "nanus".into()),
        ])
        .expect("headers");
    let llm = OpenAiLlm::new(config).expect("build");
    let events: Vec<LlmEvent> = llm
        .stream_chat(ChatRequest::new("qwen3-coder", vec![Message::user("hi")]))
        .collect()
        .await;
    let raw_request = server.join().expect("server");
    let lower = raw_request.to_ascii_lowercase();
    assert!(
        !lower.contains("\r\nauthorization:"),
        "keyless request must omit Authorization header:\n{raw_request}"
    );
    assert!(
        lower.contains("http-referer: https://nanus.local"),
        "{raw_request}"
    );
    assert!(lower.contains("x-title: nanus"), "{raw_request}");
    assert!(!raw_request.contains("stream_options"), "{raw_request}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, LlmEvent::TextDelta(t) if t == "ok"))
    );

    // With a key and a 500 error echoing the key: sends Bearer, redacts key, and names the instance.
    let (err_base, err_server) = spawn_capture_server(
        "HTTP/1.1 500 Internal Server Error",
        r#"{"error":{"message":"bad token sk-live-secret-999"}}"#,
    );
    let mut keyed = compatible_config("qwen/qwen3-coder", "sk-live-secret-999", &err_base);
    keyed.set_provider_label("openrouter").expect("label");
    let keyed_llm = OpenAiLlm::new(keyed).expect("build");
    let err_events: Vec<LlmEvent> = keyed_llm
        .stream_chat(ChatRequest::new(
            "qwen/qwen3-coder",
            vec![Message::user("hi")],
        ))
        .collect()
        .await;
    let keyed_raw = err_server.join().expect("server");
    assert!(
        keyed_raw
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-live-secret-999"),
        "{keyed_raw}"
    );
    let err_msg = err_events
        .iter()
        .find_map(|e| match e {
            LlmEvent::Error(msg) => Some(msg.as_str()),
            _ => None,
        })
        .expect("error event");
    assert!(
        err_msg.contains("openrouter returned HTTP 500"),
        "{err_msg}"
    );
    assert!(!err_msg.contains("sk-live-secret-999"), "{err_msg}");
    assert!(err_msg.contains("<redacted>"), "{err_msg}");
}

#[test]
fn base_url_rejects_userinfo_query_fragment_and_malformed_authorities() {
    let invalid = [
        "https://user:sk-leaked@example.com/v1",
        "https://user@example.com/v1",
        "http://:8080/v1",
        "http://?x=1",
        "http://#frag",
        "http://@",
        "http://[::1/v1",
        "http://host:99999/v1",
        "http://\\evil.com/v1",
        "https://example.com/v1?api-version=2024",
        "https://example.com/v1#frag",
    ];
    for url in invalid {
        assert!(!valid_base_url(url), "must refuse invalid base_url: {url}");
        let mut cfg = compatible_config("m", "", "http://127.0.0.1:11434/v1");
        assert!(
            cfg.set_base_url(url).is_err(),
            "set_base_url must refuse: {url}"
        );
        assert!(
            OpenAiConfig::validate(&compatible_config("m", "", url)).is_err(),
            "validate must refuse: {url}"
        );
    }

    let valid = [
        "http://127.0.0.1:11434/v1",
        "http://[::1]:11434/v1",
        "https://openrouter.ai/api/v1/",
        "http://localhost:8000",
    ];
    for url in valid {
        assert!(valid_base_url(url), "must accept valid base_url: {url}");
        let mut cfg = compatible_config("m", "", "http://127.0.0.1:11434/v1");
        cfg.set_base_url(url).expect("valid base_url accepted");
    }
}

#[test]
fn extra_headers_reject_non_ascii_obs_text_and_http2_framing_headers() {
    let mut cfg = compatible_config("m", "", "http://127.0.0.1:11434/v1");
    for bad_value in ["nanus\u{0085}next", "ok\u{009b}31m", "rtl\u{202e}x", "café"] {
        assert!(
            cfg.set_extra_headers([("X-Title".into(), bad_value.into())])
                .is_err(),
            "must reject non-ASCII/obs-text header value: {bad_value:?}"
        );
    }
    for forbidden in [
        "Upgrade",
        "Keep-Alive",
        "Proxy-Connection",
        "TE",
        "Content-Encoding",
        "Accept-Encoding",
        "Expect",
        "Trailer",
    ] {
        assert!(
            is_forbidden_extra_header(forbidden),
            "{forbidden} must be forbidden"
        );
        assert!(
            cfg.set_extra_headers([(forbidden.into(), "value".into())])
                .is_err(),
            "{forbidden} must be refused by set_extra_headers"
        );
    }
    // Empty and tabbed printable ASCII values remain accepted.
    cfg.set_extra_headers([("X-Title".into(), "\tnanus-1.0".into())])
        .expect("tab + visible ASCII accepted");
    cfg.set_extra_headers([("X-Empty".into(), String::new())])
        .expect("empty value accepted");
}

#[test]
fn attach_extra_headers_marks_custom_header_values_sensitive() {
    let client = reqwest::Client::new();
    let builder = attach_extra_headers(
        client.post("http://127.0.0.1:11434/v1/chat/completions"),
        &[("X-Title".into(), "sentinel-header-val".into())],
    )
    .expect("attach");
    let request = builder.build().expect("build request");
    let header = request.headers().get("x-title").expect("x-title present");
    assert!(
        header.is_sensitive(),
        "custom header must be marked sensitive"
    );
    let debug = format!("{:?}", request.headers());
    assert!(
        !debug.contains("sentinel-header-val"),
        "HeaderMap Debug must redact custom header values: {debug}"
    );
}

#[test]
fn provider_label_rejects_empty_padded_or_control_and_borrows_builtin_vendor() {
    let mut cfg = compatible_config("m", "", "http://127.0.0.1:11434/v1");
    for bad in [
        "",
        "   ",
        " ollama",
        "ollama ",
        "bad\nlabel",
        "bad\u{009b}label",
    ] {
        assert!(
            cfg.set_provider_label(bad).is_err(),
            "must refuse provider label {bad:?}"
        );
    }
    assert_eq!(cfg.provider_label(), "openai-chat-completions");
    assert!(matches!(
        cfg.provider_label_cow(),
        std::borrow::Cow::Borrowed("openai-chat-completions")
    ));
    cfg.set_provider_label("ollama").expect("valid label");
    assert_eq!(cfg.provider_label(), "ollama");
    assert!(matches!(
        cfg.provider_label_cow(),
        std::borrow::Cow::Owned(ref label) if label == "ollama"
    ));

    let builtin = OpenAiConfig::new(Vendor::OpenAi, "gpt-5.4", "sk-test");
    assert!(matches!(
        builtin.provider_label_cow(),
        std::borrow::Cow::Borrowed("openai")
    ));
    assert_eq!(builtin.reasoning_effort(), ReasoningEffort::Medium);
}
