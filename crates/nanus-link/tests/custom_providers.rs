//! Served-agent tests for custom `openai-chat-completions` instances and free-form model switching.

#![cfg(feature = "server")]
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use nanus_adapter_config::{CustomProviderConfig, CustomProviderKind, NanusConfig};
use nanus_bundle::compose::compose;
use nanus_bundle::{LastSelection, MAX_MODEL_ID_BYTES};
use nanus_link::protocol::{Frame, MAX_OFFERED_MODELS, Request};
use nanus_link::server::Agent;
use nanus_link::{Client, bind, serve};

fn endpoint(dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        dir.join("agent.sock")
    }
    #[cfg(windows)]
    {
        let base = nanus_link::paths::attached_endpoint(dir, std::process::id()).expect("SID");
        PathBuf::from(format!("{}-{}", base.display(), uuid::Uuid::new_v4()))
    }
}

fn instance(base_url: &str, model: &str, models: &[&str]) -> CustomProviderConfig {
    CustomProviderConfig {
        kind: CustomProviderKind::OpenAiChatCompletions,
        base_url: base_url.to_owned(),
        model: Some(model.to_owned()),
        models: models.iter().map(|m| (*m).to_owned()).collect(),
        max_tokens: None,
        context_budget: None,
        reasoning_effort: None,
        stream_usage: true,
        headers: BTreeMap::new(),
        http_version: None,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nanus-link-custom-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn test_config(workspace: &Path, home: &Path) -> NanusConfig {
    let mut config = NanusConfig {
        provider: Some(String::from("deepseek")),
        workspace_root: Some(workspace.to_path_buf()),
        home: Some(home.to_path_buf()),
        credential_service: Some(String::from("nanus-link-custom-test")),
        ..NanusConfig::default()
    };
    config.providers.insert(
        String::from("ollama"),
        instance(
            "http://127.0.0.1:11434/v1",
            "qwen2.5-coder:32b",
            &["qwen2.5-coder:32b", "llama3.3:70b"],
        ),
    );
    config.providers.insert(
        String::from("openrouter"),
        instance("https://openrouter.ai/api/v1", "openai/gpt-4o", &[]),
    );
    config
}

/// Removes the key this test files for `openrouter`, reporting whether one was there.
///
/// The home is a scratch directory, but the first store in the shipped chain is not: on macOS
/// the agent files a key in the login keychain, which is the developer's own and outlives the
/// test. The service name keeps it apart from a real `nanus` credential, and this takes it
/// back out, so a run leaves nothing behind in a store it does not own.
fn forget_stored_key(config: &NanusConfig) -> bool {
    let secrets = nanus_bundle::compose::open_secrets(config).expect("the stores open");
    nanus_kernel::runtime::block_on(secrets.clear("openrouter")).expect("the stores answer")
}

fn assert_catalogue(info: &nanus_link::AgentInfo) {
    assert!(!info.allow_custom_models, "built-in starts strict");
    let names: Vec<&str> = info.providers.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "deepseek",
            "zai",
            "anthropic",
            "openai",
            "inception",
            "ollama",
            "openrouter",
        ]
    );
    let ollama_info = info
        .providers
        .iter()
        .find(|p| p.name == "ollama")
        .expect("ollama in catalogue");
    assert_eq!(ollama_info.credential_env, "OLLAMA_API_KEY");
    assert_eq!(ollama_info.plans.len(), 1);
    assert_eq!(ollama_info.plans[0].name, "api");
    assert_eq!(
        ollama_info.plans[0].model.as_deref(),
        Some("qwen2.5-coder:32b")
    );
}

async fn next_reply(reader: &mut nanus_link::client::ClientReader) -> Frame {
    reader.next().await.expect("read").expect("frame")
}

/// Reads until a `Frame::Refused` arrives, skipping the initial attachment state burst.
async fn next_refused_after_attach(reader: &mut nanus_link::client::ClientReader) -> Frame {
    loop {
        let frame = next_reply(reader).await;
        if matches!(
            frame,
            Frame::ApprovalChanged { .. }
                | Frame::ApprovedToolsChanged { .. }
                | Frame::ModelChanged { .. }
                | Frame::EffortChanged { .. }
        ) {
            continue;
        }
        return frame;
    }
}

async fn exercise_freeform_models(
    agent: &Rc<Agent>,
    home: &Path,
    reader: &mut nanus_link::client::ClientReader,
    sender: &mut nanus_link::client::ClientSender,
) {
    let oversized = "x".repeat(MAX_MODEL_ID_BYTES.saturating_add(1));
    for bad in ["", "  ", " padded", "bad\nid", oversized.as_str()] {
        sender
            .send(&Request::SetModel {
                model: bad.to_owned(),
            })
            .await
            .expect("send");
        let frame = next_reply(reader).await;
        assert!(
            matches!(frame, Frame::Refused { .. }),
            "bad model {bad:?} must be refused: {frame:?}"
        );
    }

    for i in 0..70usize {
        let id = format!("custom/model-{i}");
        sender
            .send(&Request::SetModel { model: id.clone() })
            .await
            .expect("send");
        let frame = next_reply(reader).await;
        assert_eq!(frame, Frame::ModelChanged { model: id });
    }
    let offered = agent.models();
    assert_eq!(offered.len(), MAX_OFFERED_MODELS);
    assert_eq!(offered[0], "qwen2.5-coder:32b");
    assert_eq!(offered[1], "llama3.3:70b");
    assert!(offered.iter().any(|m| m == "custom/model-69"));
    assert!(
        !offered.iter().any(|m| m == "custom/model-0"),
        "oldest dynamic model must have been evicted"
    );
    let saved = LastSelection::load(home).expect("selection saved");
    assert_eq!(saved.model.as_deref(), Some("custom/model-69"));
}

async fn exercise_credentials(
    harness: &nanus_bundle::Harness,
    reader: &mut nanus_link::client::ClientReader,
    sender: &mut nanus_link::client::ClientSender,
) {
    sender
        .send(&Request::SetCredential {
            provider: String::from("does-not-exist"),
            plan: None,
            key: String::from("sk-123"),
        })
        .await
        .expect("send");
    let frame = next_reply(reader).await;
    assert!(matches!(frame, Frame::Refused { .. }), "{frame:?}");

    sender
        .send(&Request::SetCredential {
            provider: String::from("openrouter"),
            plan: None,
            key: String::from("sk-openrouter-test"),
        })
        .await
        .expect("send");
    sender
        .send(&Request::SetProvider {
            provider: String::from("openrouter"),
            plan: None,
        })
        .await
        .expect("send");
    let frame = next_reply(reader).await;
    assert!(
        matches!(frame, Frame::ProviderChanged { ref provider, allow_custom_models: true, .. } if provider == "openrouter"),
        "{frame:?}"
    );
    let frame = next_reply(reader).await;
    assert_eq!(
        frame,
        Frame::ModelChanged {
            model: String::from("openai/gpt-4o")
        }
    );
    assert!(harness.switch.has_credential("openrouter", None).await);
}

/// Panic-safe guard removing the test credential on drop if an assertion unwinds early.
struct KeyCleanup<'a>(&'a NanusConfig);

impl Drop for KeyCleanup<'_> {
    fn drop(&mut self) {
        let _ = forget_stored_key(self.0);
    }
}

#[test]
fn link_server_supports_custom_catalogue_keyless_switch_freeform_models_and_credentials() {
    let dir = temp_dir("full-flow");
    let workspace = dir.join("workspace");
    let home = dir.join("home");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&home).expect("home");

    let config = test_config(&workspace, &home);
    // What an interrupted run left in the platform store is not this run's starting state.
    let _ = forget_stored_key(&config);
    let cleanup = KeyCleanup(&config);
    let pending = nanus_kernel::runtime::block_on(compose(&config)).expect("compose");
    let harness = pending.start().expect("start");
    let agent = Rc::new(Agent::new(&harness, &workspace));
    let sock = endpoint(&dir);

    nanus_kernel::runtime::block_on_local(async {
        let listener = bind(&sock).await.expect("bind");
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_agent = Rc::clone(&agent);
        let server = tokio::task::spawn_local(async move {
            let _ = serve(listener, server_agent, async {
                let _ = stop_rx.await;
            })
            .await;
        });

        let mut client = Client::connect(&sock).await.expect("connect");
        assert_catalogue(client.info());
        let _attached = client.start(None).await.expect("start session");
        let (mut reader, mut sender) = client.split();

        // Built-in still refuses unknown model ids.
        sender
            .send(&Request::SetModel {
                model: String::from("not-a-deepseek-model"),
            })
            .await
            .expect("send");
        let frame = next_refused_after_attach(&mut reader).await;
        assert!(matches!(frame, Frame::Refused { .. }), "{frame:?}");

        // Switching to keyless custom instance succeeds directly without Frame::NoCredential.
        sender
            .send(&Request::SetProvider {
                provider: String::from("ollama"),
                plan: None,
            })
            .await
            .expect("send");
        let first = next_reply(&mut reader).await;
        assert!(
            matches!(
                first,
                Frame::ProviderChanged {
                    ref provider,
                    ref plan,
                    allow_custom_models: true,
                    ..
                } if provider == "ollama" && plan == "api"
            ),
            "expected ProviderChanged without NoCredential, got {first:?}"
        );
        let second = next_reply(&mut reader).await;
        assert_eq!(
            second,
            Frame::ModelChanged {
                model: String::from("qwen2.5-coder:32b")
            }
        );
        let saved = LastSelection::load(&home).expect("selection saved");
        assert_eq!(saved.provider.as_deref(), Some("ollama"));

        exercise_freeform_models(&agent, &home, &mut reader, &mut sender).await;

        // A second client connecting after dynamic free-form switches learns the exact
        // configured_models boundary (2) rather than mistaking all 64 entries for configured.
        let second_client = Client::connect(&sock).await.expect("second client connect");
        assert!(second_client.info().allow_custom_models);
        assert_eq!(second_client.info().models.len(), MAX_OFFERED_MODELS);
        assert_eq!(second_client.info().configured_models, Some(2));
        drop(second_client);

        exercise_credentials(&harness, &mut reader, &mut sender).await;

        let _ = stop.send(());
        drop(sender);
        drop(reader);
        let _ = server.await;
    });

    harness.shutdown().expect("shutdown");
    // The key the agent filed is taken back out of whichever store took it, and the second
    // attempt finds nothing: the test leaves no credential behind it. Disarm the panic-safe
    // drop guard only after asserting explicit cleanup.
    std::mem::forget(cleanup);
    assert!(forget_stored_key(&config), "the filed key is removed");
    assert!(!forget_stored_key(&config), "and nothing is left to remove");
    let _ = std::fs::remove_dir_all(&dir);
}
