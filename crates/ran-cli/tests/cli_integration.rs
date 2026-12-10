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

#[cfg(unix)]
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

#[cfg(unix)]
#[test]
fn watch_loop_triggers_rebuild_on_file_save() {
    let dir = tempdir().expect("tempdir");
    let src_dir = dir.path().join("packages/runtime/src");
    fs::create_dir_all(&src_dir).expect("mkdir");
    let src_file = src_dir.join("lib.rs");
    fs::write(&src_file, "// v1\n").expect("write lib.rs");
    fs::write(dir.path().join("Cargo.toml"), "[workspace]\n").expect("write Cargo.toml");

    let counter = dir.path().join("count.txt");
    let config_path = dir.path().join("ran.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1

[dev]
debounce_ms = 100

[targets.runtime]
uses = "command"
watch = ["Cargo.toml", "packages/runtime/**"]
build = "printf 'x' >> '{}'"
reload = "none"
"#,
            counter.display()
        ),
    )
    .expect("write ran.toml");

    let mut child = Command::new(ran_bin())
        .args(["--no-launch", "--config"])
        .arg(&config_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ran");

    // Wait for initial build ('x')
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !fs::read_to_string(&counter).unwrap_or_default().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(&counter).unwrap_or_default(),
        "x",
        "initial build should have run"
    );

    // Wait briefly for watcher to settle, then modify file
    std::thread::sleep(std::time::Duration::from_millis(300));
    fs::write(&src_file, "// v2\n").expect("modify lib.rs");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if fs::read_to_string(&counter).unwrap_or_default().len() >= 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let _ = child.kill();
    let out = child.wait_with_output().expect("wait child");
    assert!(
        fs::read_to_string(&counter).unwrap_or_default().len() >= 2,
        "expected rebuild on file save!\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn sigterm_cleanly_stops_supervised_processes() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("daemon.pid");
    let config_path = dir.path().join("ran.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1

[targets.svc]
uses = "command"
run = "echo $$ > '{}' && exec sleep 60"
reload = "restart"
"#,
            pid_file.display()
        ),
    )
    .expect("write ran.toml");

    let mut child = Command::new(ran_bin())
        .args(["--config"])
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ran");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut daemon_pid: Option<u32> = None;
    while std::time::Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(&pid_file)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            daemon_pid = Some(pid);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let daemon_pid = daemon_pid.expect("daemon should have started and written its pid");

    // Send SIGTERM to ran and confirm it exits and cleans up the daemon process.
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let _ = child.wait();

    let alive = Command::new("kill")
        .args(["-0", &daemon_pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        !alive,
        "supervised daemon pid {daemon_pid} should have been terminated on ran exit"
    );
}

/// Waits up to five seconds for `path` to hold a process ID.
#[cfg(unix)]
fn wait_for_pid_file(path: &std::path::Path) -> Option<u32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            return Some(pid);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    None
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // A killed process stays a zombie until its parent (often launchd or init, for an
    // orphan) reaps it, and `kill -0` still finds zombies: they count as gone here.
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| {
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        })
}

/// A `run` command whose real server is a grandchild of ran (like `pnpm dev` → `vite`)
/// must not outlive ran: stopping the shell alone would orphan it.
#[cfg(unix)]
#[test]
fn sigterm_stops_grandchildren_of_supervised_commands() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("server.pid");
    let config_path = dir.path().join("ran.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1

[targets.svc]
uses = "command"
run = "sh -c 'echo $$ > \"{}\"; exec sleep 60' & wait"
reload = "restart"
"#,
            pid_file.display()
        ),
    )
    .expect("write ran.toml");

    let mut child = Command::new(ran_bin())
        .args(["--config"])
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ran");

    let server_pid = wait_for_pid_file(&pid_file).expect("server should have written its pid");

    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let _ = child.wait();

    let still_alive = pid_alive(server_pid);
    if still_alive {
        let _ = Command::new("kill")
            .args(["-KILL", &server_pid.to_string()])
            .status();
    }
    assert!(
        !still_alive,
        "grandchild server pid {server_pid} outlived ran"
    );
}

/// A build still running when ran is told to stop must not keep running on its own.
#[cfg(unix)]
#[test]
fn sigterm_during_initial_build_stops_the_build() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("build.pid");
    let config_path = dir.path().join("ran.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1

[targets.slow]
uses = "command"
build = "sh -c 'echo $$ > \"{}\"; exec sleep 60'"
reload = "none"
"#,
            pid_file.display()
        ),
    )
    .expect("write ran.toml");

    let mut child = Command::new(ran_bin())
        .args(["--no-launch", "--config"])
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ran");

    let build_pid = wait_for_pid_file(&pid_file).expect("build should have written its pid");

    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let _ = child.wait();
    std::thread::sleep(std::time::Duration::from_millis(300));

    let still_alive = pid_alive(build_pid);
    if still_alive {
        let _ = Command::new("kill")
            .args(["-KILL", &build_pid.to_string()])
            .status();
    }
    assert!(!still_alive, "build pid {build_pid} outlived ran");
}

#[cfg(windows)]
#[test]
fn windows_build_and_run_scripts_use_cmd() {
    let dir = tempdir().expect("tempdir");
    let config_path = dir.path().join("ran.toml");
    fs::write(
        &config_path,
        r#"version = 1

[targets.web]
uses = "command"
build = 'echo "built ok"> built.txt'
run = 'echo running> ran.txt'
"#,
    )
    .expect("write ran.toml");

    let output = Command::new(ran_bin())
        .args(["--once", "--config"])
        .arg(&config_path)
        .output()
        .expect("run ran --once");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let built = fs::read_to_string(dir.path().join("built.txt")).expect("built.txt");
    assert_eq!(built.trim(), "\"built ok\"");
}
