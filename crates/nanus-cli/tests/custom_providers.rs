//! End-to-end CLI tests for `nanus config` and `nanus auth` with custom provider instances.

#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::{Command, Output};

fn nanus(config: &Path, home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nanus"))
        .arg("--config")
        .arg(config)
        .args(args)
        .current_dir(cwd)
        .env("NANUS_HOME", home)
        .env_remove("NANUS_CONFIG")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OLLAMA_API_KEY")
        .output()
        .unwrap()
}

fn write_custom_config(scratch: &Path, home: &Path) -> std::path::PathBuf {
    let config_path = scratch.join("config.toml");
    let config_toml = format!(
        r#"config_version = 1
provider = "openrouter"
home = {:?}
credential_service = "nanus-test-cli-custom"
remember_selection = false

[providers.openrouter]
type = "openai-chat-completions"
base_url = "https://openrouter.ai/api/v1"
model = "openai/gpt-4o"
context_budget = 32000
stream_usage = false

[providers.openrouter.headers]
HTTP-Referer = "https://hidden-referer-value.example"
X-Title = "hidden-title-value"

[providers.ollama]
type = "openai-chat-completions"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:32b"
"#,
        home.display().to_string()
    );
    std::fs::write(&config_path, config_toml).unwrap();
    config_path
}

#[test]
fn cli_config_prints_custom_instance_and_redacts_header_values() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config_path = write_custom_config(scratch.path(), &home);

    let out = nanus(&config_path, &home, scratch.path(), &["config"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("provider: openrouter (plan api, type openai-chat-completions)"),
        "{stdout}"
    );
    assert!(stdout.contains("model: openai/gpt-4o"), "{stdout}");
    assert!(
        stdout.contains("endpoint: https://openrouter.ai/api/v1"),
        "{stdout}"
    );
    assert!(
        stdout.contains("max tokens: unset (provider default; not sent)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("reasoning effort: unset (not sent to openrouter)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("stream usage: off (stream_options omitted)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("headers: HTTP-Referer, X-Title"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("hidden-referer-value") && !stdout.contains("hidden-title-value"),
        "header values must never appear in `nanus config`:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "context budget: 32000 estimated tokens (provider instance; older turns are dropped past it)"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("for openrouter (optional; fallback OPENROUTER_API_KEY)"),
        "{stdout}"
    );
}

#[test]
fn cli_auth_supports_custom_instances_and_refuses_login_or_unknown() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config_path = write_custom_config(scratch.path(), &home);

    // `nanus auth status` lists both custom instances with optional fallback env vars.
    let out = nanus(&config_path, &home, scratch.path(), &["auth", "status"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("ollama: not set  (optional; fallback OLLAMA_API_KEY)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("openrouter: not set  (optional; fallback OPENROUTER_API_KEY)"),
        "{stdout}"
    );

    // `nanus auth clear <custom>` names `<NAME>_API_KEY` when no credential is stored.
    let out = nanus(
        &config_path,
        &home,
        scratch.path(),
        &["auth", "clear", "openrouter"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("no stored credential for openrouter")
            && stdout.contains("OPENROUTER_API_KEY"),
        "{stdout}"
    );

    // `nanus auth login <custom>` is refused with guidance to use `nanus auth set`.
    let out = nanus(
        &config_path,
        &home,
        scratch.path(),
        &["auth", "login", "openrouter"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "login must refuse custom instance");
    assert!(stderr.contains("nanus auth set openrouter"), "{stderr}");

    // Unknown provider names are refused listing both built-ins and configured custom instances.
    let out = nanus(
        &config_path,
        &home,
        scratch.path(),
        &["auth", "clear", "nonexistent"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("deepseek") && stderr.contains("ollama") && stderr.contains("openrouter"),
        "{stderr}"
    );
}
