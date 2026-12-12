//! `restart = "never"` keeps a running server across rebuilds; a manual reload still restarts it.
#![cfg(unix)]

use ran_core::{CommandPlugin, ControlCommand, PluginRegistry, RanSession, SessionOptions};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

struct Workspace {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Workspace {
    /// A workspace with one `svc` target: each build appends `x` to `builds`, each
    /// launch appends its pid to `pids`.
    fn new(restart: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::write(root.join("src/main.txt"), "v1").expect("source");
        let restart = restart.map_or(String::new(), |r| format!("restart = \"{r}\"\n"));
        fs::write(
            root.join("ran.toml"),
            format!(
                r#"version = 1

[dev]
debounce_ms = 100

[targets.svc]
uses = "command"
watch = ["src/**"]
build = "printf x >> builds"
run = "echo $$ >> pids; exec sleep 60"
{restart}"#
            ),
        )
        .expect("ran.toml");
        Self { _dir: dir, root }
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    fn pids(&self) -> Vec<u32> {
        self.read("pids")
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    async fn wait_until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..100 {
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "timed out waiting for {what}: builds={:?} pids={:?}",
            self.read("builds"),
            self.pids()
        );
    }

    async fn start(
        &self,
    ) -> (
        mpsc::UnboundedSender<ControlCommand>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut registry = PluginRegistry::new();
        registry.register(CommandPlugin);
        let mut session = RanSession::initialize(
            SessionOptions {
                config_path: self.root.join("ran.toml"),
                only: None,
                once: false,
                launch: true,
                quiet_app: true,
                verbose: false,
            },
            registry,
        )
        .await
        .expect("session");
        assert!(session.run_initial_build().await, "initial build");
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            session.run_watch_loop(rx).await.expect("watch loop");
        });
        // Let the watcher settle before touching files.
        tokio::time::sleep(Duration::from_millis(400)).await;
        (tx, task)
    }

    fn edit_source(&self, text: &str) {
        fs::write(self.root.join("src/main.txt"), text).expect("edit source");
    }
}

fn alive(pid: u32) -> bool {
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

async fn stop(tx: mpsc::UnboundedSender<ControlCommand>, task: tokio::task::JoinHandle<()>) {
    let _ = tx.send(ControlCommand::Shutdown);
    task.await.expect("watch loop ended");
}

#[tokio::test]
async fn never_rebuilds_on_change_but_keeps_the_running_process() {
    let ws = Workspace::new(Some("never"));
    let (tx, task) = ws.start().await;
    ws.wait_until("first launch", |ws| ws.pids().len() == 1)
        .await;
    let first = ws.pids()[0];

    ws.edit_source("v2");
    ws.wait_until("rebuild", |ws| ws.read("builds") == "xx")
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        ws.pids(),
        [first],
        "a file change must not restart the process"
    );
    assert!(alive(first));

    let _ = tx.send(ControlCommand::TriggerTargets {
        targets: vec!["svc".into()],
        reason: "manual rebuild (svc)".into(),
    });
    ws.wait_until("manual restart", |ws| ws.pids().len() == 2)
        .await;
    assert!(!alive(first), "the manual reload replaces the old process");

    let second = ws.pids()[1];
    stop(tx, task).await;
    assert!(!alive(second));
}

#[tokio::test]
async fn never_starts_the_process_again_when_it_is_not_running() {
    let ws = Workspace::new(Some("never"));
    let (tx, task) = ws.start().await;
    ws.wait_until("first launch", |ws| ws.pids().len() == 1)
        .await;
    let first = ws.pids()[0];
    std::process::Command::new("kill")
        .args(["-KILL", &first.to_string()])
        .status()
        .expect("kill");
    tokio::time::sleep(Duration::from_millis(200)).await;

    ws.edit_source("v2");
    ws.wait_until("relaunch after rebuild", |ws| ws.pids().len() == 2)
        .await;
    let second = ws.pids()[1];
    stop(tx, task).await;
    assert!(!alive(second));
}

#[tokio::test]
async fn on_change_is_the_default_and_restarts_on_change() {
    let ws = Workspace::new(None);
    let (tx, task) = ws.start().await;
    ws.wait_until("first launch", |ws| ws.pids().len() == 1)
        .await;
    let first = ws.pids()[0];

    ws.edit_source("v2");
    ws.wait_until("restart on change", |ws| ws.pids().len() == 2)
        .await;
    assert!(!alive(first));
    let second = ws.pids()[1];
    stop(tx, task).await;
    assert!(!alive(second));
}

#[test]
fn restart_accepts_only_known_policies() {
    let parse = |restart: &str| {
        ran_core::RanConfig::parse(
            &format!("version = 1\n[targets.a]\nuses = \"command\"\nrestart = \"{restart}\"\n"),
            Path::new("ran.toml"),
        )
    };
    assert!(parse("never").is_ok());
    assert!(parse("on-change").is_ok());
    assert!(parse("sometimes").is_err());
}
