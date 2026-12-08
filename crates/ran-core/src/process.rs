use crate::error::{RanError, Result};
use crate::log::{Tone, log_line, log_output_block, print_raw_line};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{Duration, timeout};

/// Runs a build/helper command.
///
/// In default quiet mode (`verbose == false`), stdout and stderr are captured and only
/// printed if the command fails, keeping the dev console clean like Vite.
/// In verbose mode (`verbose == true`), lines are streamed live with CRLF-safe formatting.
pub async fn run_command_for_target(
    target_id: &str,
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    verbose: bool,
) -> Result<i32> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));

    let out_buf = Arc::clone(&captured);
    let out_task = tokio::spawn(async move {
        if let Some(stream) = stdout {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if verbose {
                    print_raw_line(&format!("  │ {line}"));
                } else {
                    out_buf.lock().await.push(line);
                }
            }
        }
    });

    let err_buf = Arc::clone(&captured);
    let err_task = tokio::spawn(async move {
        if let Some(stream) = stderr {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if verbose {
                    print_raw_line(&format!("  │ {line}"));
                } else {
                    err_buf.lock().await.push(line);
                }
            }
        }
    });

    let status = child.wait().await?;
    let _ = out_task.await;
    let _ = err_task.await;

    let code = status.code().unwrap_or(1);
    if code != 0 && !verbose {
        let lines = captured.lock().await;
        if !lines.is_empty() {
            // Show the most relevant tail (up to 80 lines) so huge logs don't flood the screen.
            let start = lines.len().saturating_sub(80);
            let joined = lines[start..].join("\n");
            log_output_block(target_id, &joined);
        }
    }
    Ok(code)
}

/// Runs a shell script via `/bin/sh -c` with clean capture-on-success / dump-on-error behavior.
pub async fn run_shell_for_target(
    target_id: &str,
    script: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    verbose: bool,
) -> Result<i32> {
    run_command_for_target(
        target_id,
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        cwd,
        env,
        verbose,
    )
    .await
}

/// Stops any running helper processes whose command line contains `match_prefix`,
/// skipping any process matching `keep_substring`. Sends `SIGTERM` first; when
/// `force_after_grace` is true, escalates any survivors to `SIGKILL` after a brief wait.
pub fn stop_matching_processes(match_prefix: &str, keep_substring: Option<&str>) -> usize {
    stop_matching_processes_inner(match_prefix, keep_substring, false)
}

/// Stops matching processes with `SIGTERM`, escalating survivors to `SIGKILL` after a short grace period.
pub fn terminate_matching_processes(match_prefix: &str, keep_substring: Option<&str>) -> usize {
    stop_matching_processes_inner(match_prefix, keep_substring, true)
}

fn find_matching_pids(match_prefix: &str, keep_substring: Option<&str>) -> Vec<u32> {
    let output = match std::process::Command::new("pgrep")
        .args(["-fl", match_prefix])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return Vec::new(),
    };

    let current_pid = std::process::id();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut pids = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((pid_str, cmdline)) = trimmed.split_once(' ') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == current_pid {
            continue;
        }
        if let Some(keep) = keep_substring
            && cmdline.contains(keep)
        {
            continue;
        }
        pids.push(pid);
    }

    pids
}

fn stop_matching_processes_inner(
    match_prefix: &str,
    keep_substring: Option<&str>,
    force_after_grace: bool,
) -> usize {
    let pids = find_matching_pids(match_prefix, keep_substring);
    if pids.is_empty() {
        return 0;
    }

    let mut signaled = 0;
    for pid in &pids {
        if std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
        {
            signaled += 1;
        }
    }

    if force_after_grace {
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let remaining = find_matching_pids(match_prefix, keep_substring);
            if remaining.is_empty() {
                return signaled;
            }
        }
        for pid in find_matching_pids(match_prefix, keep_substring) {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }

    signaled
}

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub quiet: bool,
}

struct ManagedEntry {
    spec: LaunchSpec,
    child: Option<Child>,
    intentional_stop: bool,
}

/// Tracks long-running supervised processes (desktop apps or daemons) keyed by target ID.
#[derive(Clone, Default)]
pub struct ProcessSupervisor {
    entries: Arc<Mutex<BTreeMap<String, ManagedEntry>>>,
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn launch(&self, target_id: &str, spec: LaunchSpec) -> Result<u32> {
        self.stop(target_id).await;

        if !spec.executable.exists() {
            return Err(RanError::Plugin {
                plugin: target_id.to_string(),
                message: format!("executable not found: {}", spec.executable.display()),
            });
        }

        let mut cmd = Command::new(&spec.executable);
        cmd.args(&spec.args)
            .current_dir(&spec.cwd)
            .envs(&spec.env)
            .kill_on_drop(true)
            .stdin(Stdio::null());

        if spec.quiet {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        }

        let mut child = cmd.spawn()?;
        let pid = child.id().unwrap_or(0);

        if !spec.quiet {
            if let Some(stdout) = child.stdout.take() {
                let tag = target_id.to_string();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if !line.trim().is_empty() {
                            log_line(&tag, Tone::Dim, line);
                        }
                    }
                });
            }
            if let Some(stderr) = child.stderr.take() {
                let tag = target_id.to_string();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if !line.trim().is_empty() {
                            log_line(&tag, Tone::Dim, line);
                        }
                    }
                });
            }
        }

        let mut map = self.entries.lock().await;
        map.insert(
            target_id.to_string(),
            ManagedEntry {
                spec,
                child: Some(child),
                intentional_stop: false,
            },
        );
        Ok(pid)
    }

    pub async fn is_running(&self, target_id: &str) -> bool {
        let mut map = self.entries.lock().await;
        let Some(entry) = map.get_mut(target_id) else {
            return false;
        };
        let Some(child) = entry.child.as_mut() else {
            return false;
        };
        matches!(child.try_wait(), Ok(None))
    }

    pub async fn relaunch_last(&self, target_id: &str) -> Result<Option<u32>> {
        let spec = {
            let map = self.entries.lock().await;
            map.get(target_id).map(|e| e.spec.clone())
        };
        match spec {
            Some(spec) => Ok(Some(self.launch(target_id, spec).await?)),
            None => Ok(None),
        }
    }

    pub async fn managed_ids(&self) -> Vec<String> {
        let map = self.entries.lock().await;
        map.keys().cloned().collect()
    }

    pub async fn stop(&self, target_id: &str) {
        let child = {
            let mut map = self.entries.lock().await;
            let Some(entry) = map.get_mut(target_id) else {
                return;
            };
            entry.intentional_stop = true;
            entry.child.take()
        };

        if let Some(mut child) = child {
            terminate_child(&mut child).await;
        }
    }

    pub async fn stop_all(&self) {
        let children: Vec<Child> = {
            let mut map = self.entries.lock().await;
            let mut list = Vec::new();
            for entry in map.values_mut() {
                entry.intentional_stop = true;
                if let Some(child) = entry.child.take() {
                    list.push(child);
                }
            }
            list
        };

        for mut child in children {
            terminate_child(&mut child).await;
        }
    }
}

async fn terminate_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }

    if let Some(pid) = child.id() {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }

    if timeout(Duration::from_millis(2500), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}
