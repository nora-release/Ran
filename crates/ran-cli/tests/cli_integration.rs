use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tempfile::tempdir;

fn ran_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ran"))
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn plugins_subcommand_lists_core_command_plugin() {
    let output = Command::new(ran_bin())
        .arg("plugins")
        .output()
        .expect("run ran plugins");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("command"));
    // Core ran-dev stays language-agnostic; ecosystem plugins are opt-in crates.
    assert!(!stdout.contains("xcode-macos"));
    assert!(!stdout.contains("rust-hotswap"));
    assert!(!stdout.contains("swift-cli"));
}

#[test]
fn graph_subcommand_resolves_nora_example_waves() {
    let config = workspace_root().join("examples/nora/ran.toml");
    let output = Command::new(ran_bin())
        .args(["graph", "--config"])
        .arg(&config)
        .output()
        .expect("run ran graph");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("wave 1: ghostty (command), runtime (rust-hotswap)"));
    assert!(stdout.contains("wave 2: macos (xcode-macos), cli (swift-cli)"));
}

#[test]
fn executes_external_json_rpc_plugin_and_propagates_artifacts() {
    let dir = tempdir().expect("tempdir");
    let plugin_script = dir.path().join("echo_plugin.py");
    fs::write(
        &plugin_script,
        r#"import json, sys
req = json.loads(sys.stdin.readline())
hook = req["hook"]
if hook == "build":
    out = {"ok": True, "payload": {"artifact": "/virtual/built.dylib", "summary": "external ok"}}
else:
    out = {"ok": True, "payload": {}}
print(json.dumps(out))
"#,
    )
    .expect("write plugin script");

    let marker = dir.path().join("received.txt");
    let config_path = dir.path().join("ran.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1

[plugins.demo-ext]
command = "python3"
args = ["{}"]

[targets.producer]
uses = "demo-ext"
watch = ["src/**"]

[targets.consumer]
uses = "command"
depends_on = ["producer"]
build = "printf '%s' '${{targets.producer.artifact}}' > '{}'"
reload = "none"
"#,
            plugin_script.display(),
            marker.display(),
        ),
    )
    .expect("write ran.toml");

    let output = Command::new(ran_bin())
        .args(["--once", "--no-launch", "--config"])
        .arg(&config_path)
        .output()
        .expect("run ran --once");

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let received = fs::read_to_string(&marker).expect("read marker");
    assert_eq!(received, "/virtual/built.dylib");
}
