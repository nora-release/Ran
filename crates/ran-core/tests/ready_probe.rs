//! A `ready` probe holds back the targets that depend on it until it passes.
#![cfg(unix)]

use ran_core::{CommandPlugin, PluginRegistry, RanSession, SessionOptions};
use std::fs;
use std::path::Path;

async fn session(root: &Path) -> RanSession {
    let mut registry = PluginRegistry::new();
    registry.register(CommandPlugin);
    RanSession::initialize(
        SessionOptions {
            config_path: root.join("ran.toml"),
            only: None,
            once: false,
            launch: true,
            quiet_app: true,
            verbose: false,
        },
        registry,
    )
    .await
    .expect("session")
}

fn write_config(root: &Path, api_run: &str) {
    fs::write(
        root.join("ran.toml"),
        format!(
            r#"version = 1

[targets.api]
uses = "command"
run = "{api_run}"
ready = {{ log = "listening", timeout_ms = 5000, interval_ms = 20 }}

[targets.web]
uses = "command"
depends_on = ["api"]
run = "if [ -f api.up ]; then echo yes > web.saw; else echo no > web.saw; fi; exec sleep 60"
"#
        ),
    )
    .expect("ran.toml");
}

#[tokio::test]
async fn dependents_start_only_after_the_probe_passes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("root");
    write_config(
        &root,
        "sleep 0.5; touch api.up; echo listening; exec sleep 60",
    );

    let mut session = session(&root).await;
    assert!(session.run_initial_build().await, "startup succeeds");
    for _ in 0..50 {
        if root.join("web.saw").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        fs::read_to_string(root.join("web.saw"))
            .unwrap_or_default()
            .trim(),
        "yes",
        "web started before api was ready"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn a_dependency_that_never_gets_ready_keeps_dependents_from_starting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("root");
    write_config(&root, "sleep 0.2; exit 1");

    let mut session = session(&root).await;
    assert!(!session.run_initial_build().await, "startup fails");
    assert!(!root.join("web.saw").exists(), "web must not start");
    session.shutdown().await;
}

#[test]
fn ready_needs_exactly_one_kind_of_check() {
    let parse = |ready: &str| {
        ran_core::RanConfig::parse(
            &format!("version = 1\n[targets.a]\nuses = \"command\"\nready = {ready}\n"),
            Path::new("ran.toml"),
        )
    };
    assert!(parse(r#"{ http = "http://localhost:8080/health" }"#).is_ok());
    assert!(parse(r#"{ tcp = "127.0.0.1:5432", timeout_ms = 1000 }"#).is_ok());
    assert!(parse(r#"{ log = "ready" }"#).is_ok());
    assert!(parse("{ timeout_ms = 1000 }").is_err());
    assert!(parse(r#"{ tcp = "a:1", log = "x" }"#).is_err());
    assert!(parse(r#"{ http = "https://localhost/" }"#).is_err());
    assert!(parse(r#"{ tcp = "localhost" }"#).is_err());
    assert!(parse(r#"{ htp = "http://x/" }"#).is_err());
}
