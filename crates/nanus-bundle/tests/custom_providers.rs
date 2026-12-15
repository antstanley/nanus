//! End-to-end and validation tests for custom `openai-chat-completions` provider instances.

#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]
#![cfg(feature = "stock-compose")]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nanus_adapter_config::{
    CustomProviderConfig, CustomProviderKind, NanusConfig, ReasoningEffort as ConfigEffort,
};
use nanus_adapter_secret::{FileBackend, SecretBackend as _};
use nanus_bundle::compose::{audit_routes, compose};
use nanus_bundle::{
    BundleError, LastSelection, MAX_CONFIGURED_MODELS, MAX_MODEL_ID_BYTES, ProviderId, Selection,
};
use nanus_domain::{Session, SessionId};

type CapturedRequest = Arc<Mutex<Option<(String, String)>>>;

/// Captures one HTTP request and replies with a single Chat Completions SSE answer.
fn spawn_sse_server(answer: &str) -> (String, CapturedRequest, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let captured = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&captured);
    let sse = format!(
        "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\
         \"delta\":{{\"content\":{}}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\
         \"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n",
        serde_json::to_string(answer).expect("json string")
    );
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos.saturating_add(4));
                        }
                    }
                }
            };
            if let Some(end) = header_end {
                let headers = String::from_utf8_lossy(&raw[..end]).into_owned();
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut body = raw[end..].to_vec();
                while body.len() < content_len {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => body.extend_from_slice(&buf[..n]),
                    }
                }
                *seen.lock().expect("lock") =
                    Some((headers, String::from_utf8_lossy(&body).into_owned()));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        }
    });
    (format!("http://{addr}/v1"), captured, handle)
}

fn instance(base_url: &str, model: Option<&str>) -> CustomProviderConfig {
    CustomProviderConfig {
        kind: CustomProviderKind::OpenAiChatCompletions,
        base_url: base_url.to_owned(),
        model: model.map(str::to_owned),
        models: Vec::new(),
        max_tokens: None,
        context_budget: None,
        reasoning_effort: None,
        stream_usage: true,
        headers: BTreeMap::new(),
        http_version: None,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nanus-custom-providers-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn multiple_named_custom_instances_resolve_independently() {
    let mut ollama = instance("http://127.0.0.1:11434/v1/", Some("qwen2.5-coder:32b"));
    ollama.models = vec![
        String::from("qwen2.5-coder:32b"),
        String::from("llama3.3:70b"),
    ];
    ollama.stream_usage = false;
    ollama.context_budget = Some(32_000);

    let mut openrouter = instance("https://openrouter.ai/api/v1", Some("openai/gpt-4o"));
    openrouter.max_tokens = Some(4096);
    openrouter.reasoning_effort = Some(ConfigEffort::Medium);
    openrouter
        .headers
        .insert(String::from("X-Title"), String::from("nanus"));

    let mut config = NanusConfig {
        provider: Some(String::from("ollama")),
        ..NanusConfig::default()
    };
    config.providers.insert(String::from("ollama"), ollama);
    config
        .providers
        .insert(String::from("openrouter"), openrouter);

    let first = Selection::resolve(&config).expect("ollama resolves");
    assert_eq!(
        *first.provider(),
        ProviderId::Custom(String::from("ollama"))
    );
    assert_eq!(first.plan_name(), "api");
    assert_eq!(first.endpoint(), "http://127.0.0.1:11434/v1/");
    assert_eq!(first.model(), "qwen2.5-coder:32b");
    assert_eq!(first.models().len(), 2);
    assert!(first.allows_custom_models());
    assert!(!first.requires_credential());
    assert_eq!(first.credential_account(), "ollama");
    assert_eq!(first.credential_env().as_deref(), Some("OLLAMA_API_KEY"));
    assert!(!first.stream_usage());
    assert_eq!(first.instance_context_budget(), Some(32_000));
    assert_eq!(first.optional_effort(None), None);
    assert!(first.headers().is_empty());

    config.provider = Some(String::from("openrouter"));
    let second = Selection::resolve(&config).expect("openrouter resolves");
    assert_eq!(
        *second.provider(),
        ProviderId::Custom(String::from("openrouter"))
    );
    assert_eq!(second.endpoint(), "https://openrouter.ai/api/v1");
    assert_eq!(second.model(), "openai/gpt-4o");
    assert_eq!(second.configured_max_tokens(None), Some(4096));
    assert_eq!(
        second.optional_effort(None),
        Some(nanus_ports::ReasoningEffort::Medium)
    );
    assert!(second.stream_usage());
    assert_eq!(
        second.headers().get("X-Title").map(String::as_str),
        Some("nanus")
    );
}

#[test]
fn invalid_custom_provider_names_and_env_collisions_are_refused() {
    let bad_names = [
        String::new(),
        String::from("Ollama"),
        String::from("foo:bar"),
        String::from("foo.bar"),
        String::from("foo/bar"),
        String::from("-leading-dash"),
        "a".repeat(65),
        String::from("deepseek"),
        String::from("zai"),
        String::from("anthropic"),
        String::from("openai"),
        String::from("inception"),
        // Collides with built-in ZAI_CODING_API_KEY.
        String::from("zai-coding"),
    ];
    for name in bad_names {
        let mut config = NanusConfig::default();
        config.providers.insert(
            name.clone(),
            instance("http://127.0.0.1:8000/v1", Some("m")),
        );
        let err = Selection::resolve(&config).expect_err(&format!("must refuse {name:?}"));
        assert!(matches!(err, BundleError::Config(_)), "{name:?}: {err}");
    }

    // Sibling env-var collision: my-vllm and my_vllm both map to MY_VLLM_API_KEY.
    let mut sibling = NanusConfig::default();
    sibling.providers.insert(
        String::from("my-vllm"),
        instance("http://127.0.0.1:8000/v1", Some("m")),
    );
    sibling.providers.insert(
        String::from("my_vllm"),
        instance("http://127.0.0.1:8001/v1", Some("m")),
    );
    let err = Selection::resolve(&sibling).expect_err("sibling env collision refused");
    assert!(err.to_string().contains("MY_VLLM_API_KEY"), "{err}");
}

#[test]
fn invalid_custom_provider_fields_are_refused() {
    let check_refused = |label: &str, mut cfg: NanusConfig| {
        cfg.provider = Some(String::from("local"));
        let err = Selection::resolve(&cfg).expect_err(label);
        assert!(matches!(err, BundleError::Config(_)), "{label}: {err}");
    };

    // Relative / empty-host base_url.
    for bad_url in ["", "v1", "http:///v1", "http:// ", "ftp://example.com/v1"] {
        let mut cfg = NanusConfig::default();
        cfg.providers
            .insert(String::from("local"), instance(bad_url, Some("m")));
        check_refused(bad_url, cfg);
    }

    // Blank / padded / control-char / oversized model id.
    let oversized = "m".repeat(MAX_MODEL_ID_BYTES.saturating_add(1));
    for bad_model in ["", "   ", " m", "m ", "m\nx", oversized.as_str()] {
        let mut cfg = NanusConfig::default();
        cfg.providers.insert(
            String::from("local"),
            instance("http://127.0.0.1:8000/v1", Some(bad_model)),
        );
        check_refused("bad model", cfg);
    }

    // Too many configured models (> 32).
    let mut too_many = instance("http://127.0.0.1:8000/v1", Some("m0"));
    too_many.models = (0..=MAX_CONFIGURED_MODELS)
        .map(|i| format!("m{i}"))
        .collect();
    let mut cfg = NanusConfig::default();
    cfg.providers.insert(String::from("local"), too_many);
    check_refused("too many models", cfg);

    // Zero max_tokens and zero context_budget.
    let mut zero_max = instance("http://127.0.0.1:8000/v1", Some("m"));
    zero_max.max_tokens = Some(0);
    let mut cfg = NanusConfig::default();
    cfg.providers.insert(String::from("local"), zero_max);
    check_refused("zero max_tokens", cfg);

    let mut zero_budget = instance("http://127.0.0.1:8000/v1", Some("m"));
    zero_budget.context_budget = Some(0);
    let mut cfg = NanusConfig::default();
    cfg.providers.insert(String::from("local"), zero_budget);
    check_refused("zero context_budget", cfg);

    // Forbidden header.
    let mut forbidden_hdr = instance("http://127.0.0.1:8000/v1", Some("m"));
    forbidden_hdr
        .headers
        .insert(String::from("Authorization"), String::from("Bearer x"));
    let mut cfg = NanusConfig::default();
    cfg.providers.insert(String::from("local"), forbidden_hdr);
    check_refused("forbidden header", cfg);

    // Unknown plan.
    let mut cfg = NanusConfig {
        plan: Some(String::from("coding")),
        ..NanusConfig::default()
    };
    cfg.providers.insert(
        String::from("local"),
        instance("http://127.0.0.1:8000/v1", Some("m")),
    );
    check_refused("unknown plan", cfg);

    // No resolvable model.
    let mut cfg = NanusConfig::default();
    cfg.providers.insert(
        String::from("local"),
        instance("http://127.0.0.1:8000/v1", None),
    );
    check_refused("missing model", cfg);
}

#[test]
fn keyless_custom_instance_composes_and_runs_end_to_end_turn() {
    let dir = temp_dir("keyless-e2e");
    let workspace = dir.join("workspace");
    let home = dir.join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");

    let (base_url, captured, server) = spawn_sse_server("hello from local");

    let mut ollama = instance(&base_url, Some("qwen2.5-coder:32b"));
    ollama.stream_usage = false;
    ollama
        .headers
        .insert(String::from("X-Title"), String::from("nanus-test"));

    let mut config = NanusConfig {
        provider: Some(String::from("ollama_test_keyless")),
        workspace_root: Some(workspace.clone()),
        home: Some(home),
        credential_service: Some(String::from("nanus-test-keyless")),
        remember_selection: false,
        ..NanusConfig::default()
    };
    config
        .providers
        .insert(String::from("ollama_test_keyless"), ollama);

    let pending = nanus_kernel::runtime::block_on(compose(&config)).expect("keyless compose");
    assert!(
        pending.configured(),
        "keyless custom instance is configured"
    );
    let harness = pending.start().expect("start harness");
    assert!(harness.configured());
    let mut session = harness.new_session(&workspace);
    assert_eq!(session.origin().and_then(|o| o.effort.as_deref()), None);
    let mut progress = nanus_bundle::Silent;
    let outcome = nanus_kernel::runtime::block_on(harness.runner.run_turn(
        &mut session,
        "hi",
        &mut progress,
        None,
    ))
    .expect("turn succeeds");
    assert_eq!(outcome.answer, "hello from local");

    harness.shutdown().expect("shutdown");
    server.join().expect("server thread");

    let (headers, body) = captured
        .lock()
        .expect("lock")
        .clone()
        .expect("captured HTTP request");
    let lower_headers = headers.to_ascii_lowercase();
    assert!(
        headers.starts_with("POST /v1/chat/completions HTTP/1.1"),
        "{headers}"
    );
    assert!(
        !lower_headers.contains("\r\nauthorization:"),
        "keyless instance must not send Authorization header:\n{headers}"
    );
    assert!(
        lower_headers.contains("\r\nx-title: nanus-test\r\n"),
        "custom header missing:\n{headers}"
    );

    let json: serde_json::Value = serde_json::from_str(&body).expect("JSON body");
    assert_eq!(json["model"], "qwen2.5-coder:32b");
    assert!(json.get("stream_options").is_none(), "{json}");
    assert!(json.get("max_tokens").is_none(), "{json}");
    assert!(json.get("max_completion_tokens").is_none(), "{json}");
    assert!(json.get("reasoning_effort").is_none(), "{json}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keyed_custom_instance_sends_bearer_token_from_file_store() {
    let dir = temp_dir("keyed-e2e");
    let workspace = dir.join("workspace");
    let home = dir.join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");

    let service = "nanus-test-keyed";
    let account = "openrouter_test_keyed";
    nanus_kernel::runtime::block_on(FileBackend::new(&home).set(
        service,
        account,
        "sk-custom-token-42",
    ))
    .expect("store key in file backend");

    let (base_url, captured, server) = spawn_sse_server("hello from gateway");

    let mut config = NanusConfig {
        provider: Some(account.to_owned()),
        workspace_root: Some(workspace.clone()),
        home: Some(home),
        credential_service: Some(service.to_owned()),
        remember_selection: false,
        ..NanusConfig::default()
    };
    config.providers.insert(
        account.to_owned(),
        instance(&base_url, Some("openai/gpt-4o")),
    );

    let pending = nanus_kernel::runtime::block_on(compose(&config)).expect("keyed compose");
    assert!(pending.configured());
    let harness = pending.start().expect("start harness");

    let mut session = harness.new_session(&workspace);
    let mut progress = nanus_bundle::Silent;
    let outcome = nanus_kernel::runtime::block_on(harness.runner.run_turn(
        &mut session,
        "hi",
        &mut progress,
        None,
    ))
    .expect("turn succeeds");
    assert_eq!(outcome.answer, "hello from gateway");

    harness.shutdown().expect("shutdown");
    server.join().expect("server thread");

    let (headers, _) = captured
        .lock()
        .expect("lock")
        .clone()
        .expect("captured HTTP request");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("\r\nauthorization: bearer sk-custom-token-42\r\n"),
        "stored key must be sent as Bearer:\n{headers}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn last_selection_round_trips_custom_instance_drops_base_url_and_refuses_removed_instance() {
    let dir = temp_dir("last-selection");
    let saved = LastSelection {
        provider: Some(String::from("openrouter")),
        plan: Some(String::from("api")),
        model: Some(String::from("anthropic/claude-sonnet-4")),
        effort: None,
    };
    saved.save(&dir).expect("save");
    let loaded = LastSelection::load(&dir).expect("load");
    assert_eq!(loaded, saved);

    // Applying a remembered custom instance drops a top-level base_url that belonged to another
    // provider.
    let mut config = NanusConfig {
        provider: Some(String::from("openai")),
        base_url: Some(String::from("https://gateway.example/v1")),
        ..NanusConfig::default()
    };
    config.providers.insert(
        String::from("openrouter"),
        instance("https://openrouter.ai/api/v1", Some("openai/gpt-4o")),
    );
    loaded.apply(&mut config);
    assert_eq!(config.base_url, None);
    let selection =
        Selection::resolve(&config).expect("custom instance resolves with free-form model");
    assert_eq!(selection.provider_name(), "openrouter");
    assert_eq!(selection.model(), "anthropic/claude-sonnet-4");
    assert_eq!(selection.endpoint(), "https://openrouter.ai/api/v1");

    // Removing the remembered custom instance from config.toml refuses cleanly.
    config.providers.remove("openrouter");
    let err = Selection::resolve(&config).expect_err("removed instance must be refused");
    assert!(err.to_string().contains("openrouter"), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cache_audit_resolves_legacy_session_recorded_on_custom_provider() {
    use nanus_bundle::cache_audit::AuditRoutes as _;

    let mut ollama = instance("http://127.0.0.1:11434/v1", Some("qwen2.5-coder:32b"));
    ollama.context_budget = Some(48_000);
    let mut config = NanusConfig {
        provider: Some(String::from("ollama")),
        ..NanusConfig::default()
    };
    config.providers.insert(String::from("ollama"), ollama);

    let session = Session::new(SessionId::new("custom-audit-session"), 0, "/workspace");
    let routes = audit_routes(&config, &session).expect("audit routes");

    let resolved = routes
        .legacy(Some("qwen2.5-coder:32b"))
        .expect("configured custom model resolves");
    assert!(!resolved.is_empty());
    assert_eq!(resolved[0].model(), "qwen2.5-coder:32b");
    assert_eq!(resolved[0].context_budget(), 48_000);

    // Free-form model ids fall back to the configured custom provider.
    let freeform = routes
        .legacy(Some("custom/freeform-model"))
        .expect("free-form model resolves on configured custom provider");
    assert!(!freeform.is_empty());
    assert_eq!(freeform[0].model(), "custom/freeform-model");

    // Managed context stays unsupported for custom instances.
    let managed_id = nanus_domain::context::managed::SelectionIdentity {
        provider: String::from("ollama"),
        endpoint_digest: nanus_domain::context::managed::Digest::of(b"http://127.0.0.1:11434/v1"),
        protocol: String::from("chat-completions"),
        model: String::from("qwen2.5-coder:32b"),
        effort: None,
        epoch: 0,
    };
    let managed = routes
        .managed(&managed_id)
        .expect("custom route builds for managed audit");
    assert!(!managed.is_empty());
    assert_eq!(
        managed[0].llm().managed_support("qwen2.5-coder:32b"),
        nanus_ports::ManagedSupport::Unsupported
    );
}
