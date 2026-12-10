use crate::error::{RanError, Result};
use crate::log::{Tone, log_line, log_output_block, print_scoped_line};
use crate::process_group::ProcessGroup;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, watch};
use tokio::time::Duration;

/// The shell ran runs `build` and `run` scripts with, when `[dev] shell` is set.
static SHELL: std::sync::RwLock<Option<Vec<String>>> = std::sync::RwLock::new(None);

/// The platform's shell: `/bin/sh -c` on Unix, `cmd /D /S /C` on Windows.
pub fn default_shell() -> Vec<String> {
    let shell: &[&str] = if cfg!(windows) {
        &["cmd", "/D", "/S", "/C"]
    } else {
        &["/bin/sh", "-c"]
    };
    shell.iter().map(|part| part.to_string()).collect()
}

/// Sets the shell for scripts (program, then arguments; the script follows them), or
/// goes back to [`default_shell`] with `None`.
pub fn set_shell(shell: Option<Vec<String>>) {
    *SHELL
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = shell.filter(|parts| !parts.is_empty());
}

/// The shell scripts run with: `[dev] shell` when set, else [`default_shell`].
pub fn shell() -> Vec<String> {
    SHELL
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_else(default_shell)
}

/// The program and arguments that run `script` in the [`shell`].
pub fn shell_command(script: &str) -> (PathBuf, Vec<String>) {
    let mut parts = shell();
    let program = PathBuf::from(parts.remove(0));
    parts.push(script.to_string());
    (program, parts)
}

/// Adds `args` to `cmd`. `cmd.exe` does not parse its command line the way other programs
/// do, so a script after `/C` goes to it as written (`/S` and one pair of quotes around
/// it) instead of quoted by the usual Windows rules, which would garble the script's
/// own quotes.
fn add_args(cmd: &mut Command, program: &Path, args: &[String]) {
    #[cfg(windows)]
    if program
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cmd"))
        && let Some(at) = args
            .iter()
            .position(|arg| arg.eq_ignore_ascii_case("/C") || arg.eq_ignore_ascii_case("/K"))
        && at + 1 < args.len()
    {
        let mut switches = args[..at].to_vec();
        if !switches.iter().any(|arg| arg.eq_ignore_ascii_case("/S")) {
            switches.push("/S".to_string());
        }
        cmd.args(&switches).arg(&args[at]);
        cmd.raw_arg(format!("\"{}\"", args[at + 1..].join(" ")));
        return;
    }
    let _ = program;
    cmd.args(args);
}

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
    add_args(&mut cmd, Path::new(program), args);
    cmd.current_dir(cwd)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    ProcessGroup::prepare(&mut cmd);

    let mut child = cmd.spawn()?;
    // If ran stops waiting (a shutdown signal arrives mid-build), the build and
    // everything it started stop too instead of running on unattended.
    let mut abandoned = StopGroupOnDrop(ProcessGroup::of(&child));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));

    let out_buf = Arc::clone(&captured);
    let out_scope = target_id.to_string();
    let out_task = tokio::spawn(async move {
        if let Some(stream) = stdout {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if verbose {
                    print_scoped_line(&out_scope, &line);
                } else {
                    out_buf.lock().await.push(line);
                }
            }
        }
    });

    let err_buf = Arc::clone(&captured);
    let err_scope = target_id.to_string();
    let err_task = tokio::spawn(async move {
        if let Some(stream) = stderr {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if verbose {
                    print_scoped_line(&err_scope, &line);
                } else {
                    err_buf.lock().await.push(line);
                }
            }
        }
    });

    let status = child.wait().await?;
    abandoned.release();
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

/// Runs a shell script in the [`shell`] with clean capture-on-success / dump-on-error behavior.
pub async fn run_shell_for_target(
    target_id: &str,
    script: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    verbose: bool,
) -> Result<i32> {
    let (program, args) = shell_command(script);
    run_command_for_target(
        target_id,
        &program.to_string_lossy(),
        &args,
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
    matching_processes(match_prefix, keep_substring)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

/// The process ID and command line of each process whose command line contains
/// `match_prefix`, leaving out this process and any matching `keep_substring`.
pub fn matching_processes(match_prefix: &str, keep_substring: Option<&str>) -> Vec<(u32, String)> {
    // `-l` lists the full command line with `-f` on macOS/BSD, but only the process
    // name on Linux, where `-a` lists the command line (and means something else on BSD).
    let list_flag = if cfg!(target_os = "linux") {
        "-fa"
    } else {
        "-fl"
    };
    let output = match std::process::Command::new("pgrep")
        .args([list_flag, match_prefix])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return Vec::new(),
    };

    let current_pid = std::process::id();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut processes = Vec::new();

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
        processes.push((pid, cmdline.to_string()));
    }

    processes
}

/// Sends `signal` (a name `kill` accepts, such as `TERM` or `USR2`) to `pid`.
pub fn signal_process(pid: u32, signal: &str) -> bool {
    std::process::Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether a process with this ID still exists.
pub fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0".to_string(), pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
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

/// Whether a supervised process's output line reaches the console.
pub fn shows_line(line: &str, ignore: &[String]) -> bool {
    !line.trim().is_empty() && !ignore.iter().any(|pattern| line.contains(pattern.as_str()))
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
    /// The launched process's group, which outlives the process itself when the process
    /// exits on its own but leaves children behind.
    group: Option<ProcessGroup>,
    /// Turns true once this launch's output contains the target's `ready.log` text.
    log_ready: Option<watch::Receiver<bool>>,
    intentional_stop: bool,
}

/// Tracks long-running supervised processes (desktop apps or daemons) keyed by target ID.
#[derive(Clone, Default)]
pub struct ProcessSupervisor {
    entries: Arc<Mutex<BTreeMap<String, ManagedEntry>>>,
    log_ignore: Arc<BTreeMap<String, Vec<String>>>,
    ready_log: Arc<BTreeMap<String, String>>,
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    /// A supervisor that leaves out each target's output lines containing one of its patterns.
    pub fn with_log_ignore(log_ignore: BTreeMap<String, Vec<String>>) -> Self {
        Self {
            entries: Arc::default(),
            log_ignore: Arc::new(log_ignore),
            ready_log: Arc::default(),
        }
    }

    /// Watches each listed target's output for its text, for `ready = { log = "..." }`.
    pub fn with_ready_log(mut self, ready_log: BTreeMap<String, String>) -> Self {
        self.ready_log = Arc::new(ready_log);
        self
    }

    /// Prints a target's output lines (unless `quiet`) and flags `ready` once a line
    /// contains the target's ready text.
    fn forward_lines<R>(
        &self,
        target_id: &str,
        reader: R,
        quiet: bool,
        ready: Option<Arc<watch::Sender<bool>>>,
    ) where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let tag = target_id.to_string();
        let ignore = self.log_ignore.get(target_id).cloned().unwrap_or_default();
        let ready_text = self.ready_log.get(target_id).cloned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let (Some(sender), Some(text)) = (&ready, &ready_text)
                    && !*sender.borrow()
                    && line.contains(text.as_str())
                {
                    sender.send_replace(true);
                }
                if !quiet && shows_line(&line, &ignore) {
                    log_line(&tag, Tone::Dim, line);
                }
            }
        });
    }

    pub async fn launch(&self, target_id: &str, spec: LaunchSpec) -> Result<u32> {
        self.stop(target_id).await;

        // A bare name (`cmd`, `pwsh`, `node`) is looked up on PATH when spawned.
        let has_dir = spec.executable.components().count() > 1;
        if has_dir && !spec.executable.exists() {
            return Err(RanError::Plugin {
                plugin: target_id.to_string(),
                message: format!("executable not found: {}", spec.executable.display()),
            });
        }

        let mut cmd = Command::new(&spec.executable);
        add_args(&mut cmd, &spec.executable, &spec.args);
        cmd.current_dir(&spec.cwd)
            .envs(&spec.env)
            .kill_on_drop(true)
            .stdin(Stdio::null());
        ProcessGroup::prepare(&mut cmd);

        // A quiet process's output is still read when its readiness shows up in it.
        let watches_log = self.ready_log.contains_key(target_id);
        if spec.quiet && !watches_log {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        }

        let mut child = cmd.spawn()?;
        let pid = child.id().unwrap_or(0);
        let group = ProcessGroup::of(&child);

        let (log_ready, ready_sender) = if watches_log {
            let (sender, receiver) = watch::channel(false);
            (Some(receiver), Some(Arc::new(sender)))
        } else {
            (None, None)
        };
        if let Some(stdout) = child.stdout.take() {
            self.forward_lines(target_id, stdout, spec.quiet, ready_sender.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            self.forward_lines(target_id, stderr, spec.quiet, ready_sender);
        }

        let mut map = self.entries.lock().await;
        map.insert(
            target_id.to_string(),
            ManagedEntry {
                spec,
                child: Some(child),
                group: group.clone(),
                log_ready,
                intentional_stop: false,
            },
        );
        drop(map);
        self.watch_exit(target_id, pid, group);
        Ok(pid)
    }

    /// Says so when a launched process ends without ran stopping it (quit, crashed, or killed by
    /// another build), so the panel never shows a dead app as running.
    fn watch_exit(&self, target_id: &str, pid: u32, group: Option<ProcessGroup>) {
        let entries = Arc::clone(&self.entries);
        let tag = target_id.to_string();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let mut map = entries.lock().await;
                let Some(entry) = map.get_mut(&tag) else {
                    return;
                };
                let Some(child) = entry.child.as_mut() else {
                    return;
                };
                if child.id() != Some(pid) || entry.intentional_stop {
                    return;
                }
                let Ok(Some(status)) = child.try_wait() else {
                    continue;
                };
                entry.child = None;
                drop(map);
                log_line(&tag, Tone::Yellow, exit_message(pid, status));
                if let Some(group) = group {
                    forget_group_once_empty(&entries, &tag, group).await;
                }
                return;
            }
        });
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

    /// The process ID of the target's process, while it is running.
    pub async fn running_pid(&self, target_id: &str) -> Option<u32> {
        let mut map = self.entries.lock().await;
        let child = map.get_mut(target_id)?.child.as_mut()?;
        match child.try_wait() {
            Ok(None) => child.id(),
            _ => None,
        }
    }

    /// For a target with `ready = { log = "..." }`: turns true once the current launch's
    /// output contains the text.
    pub async fn log_ready(&self, target_id: &str) -> Option<watch::Receiver<bool>> {
        let map = self.entries.lock().await;
        map.get(target_id)?.log_ready.clone()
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
            (entry.child.take(), entry.group.take())
        };

        terminate(child.0, child.1).await;
    }

    pub async fn stop_all(&self) {
        let running: Vec<(Option<Child>, Option<ProcessGroup>)> = {
            let mut map = self.entries.lock().await;
            map.values_mut()
                .map(|entry| {
                    entry.intentional_stop = true;
                    (entry.child.take(), entry.group.take())
                })
                .collect()
        };

        for (child, group) in running {
            terminate(child, group).await;
        }
    }
}

/// After a launched process exits on its own, keeps its group (and any children still in
/// it) stoppable until the group is empty, then forgets it: an empty group's ID can be
/// handed to an unrelated process, which a later stop must never signal.
async fn forget_group_once_empty(
    entries: &Mutex<BTreeMap<String, ManagedEntry>>,
    target_id: &str,
    group: ProcessGroup,
) {
    loop {
        let empty = !group.is_alive();
        {
            let mut map = entries.lock().await;
            let Some(entry) = map.get_mut(target_id) else {
                return;
            };
            if entry.group.as_ref() != Some(&group) {
                return;
            }
            if empty {
                entry.group = None;
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Stops a process group when dropped while armed: disarm with [`release`](Self::release).
struct StopGroupOnDrop(Option<ProcessGroup>);

impl StopGroupOnDrop {
    /// The command finished: leave what it left running alone.
    fn release(&mut self) {
        if let Some(group) = self.0.take() {
            group.release();
        }
    }
}

impl Drop for StopGroupOnDrop {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            group.stop_blocking();
        }
    }
}

/// Stops a supervised process and everything in its group: asked first, then killed
/// after the grace period.
async fn terminate(mut child: Option<Child>, group: Option<ProcessGroup>) {
    if let Some(group) = group {
        group.stop(child.as_mut()).await;
        return;
    }
    let Some(child) = child.as_mut() else {
        return;
    };
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        signal_process(pid, "TERM");
        let _ = tokio::time::timeout(crate::process_group::STOP_GRACE, child.wait()).await;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(test)]
mod log_filter_tests {
    use super::shows_line;

    #[test]
    fn ignored_and_blank_lines_stay_out_of_the_console() {
        let ignore = vec!["TSM AdjustCapsLock".to_string(), "IMKCFRunLoop".to_string()];
        assert!(!shows_line(
            "2026-12-08 Nora[1:2] TSM AdjustCapsLockLEDForKeyTransitionHandling",
            &ignore
        ));
        assert!(!shows_line(
            "error messaging the mach port for IMKCFRunLoopWakeUpReliable",
            &ignore
        ));
        assert!(!shows_line("   ", &ignore));
        assert!(shows_line("Nora: plugin host failed to start", &ignore));
        assert!(shows_line("anything", &[]));
    }
}

fn exit_message(pid: u32, status: std::process::ExitStatus) -> String {
    let how = match status.code() {
        Some(code) => format!("exited with code {code}"),
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map_or_else(
                    || "exited".to_string(),
                    |signal| format!("was stopped by signal {signal}"),
                )
            }
            #[cfg(not(unix))]
            {
                "exited".to_string()
            }
        }
    };
    format!("pid {pid} {how} · press o to reopen or b to rebuild")
}

#[cfg(test)]
mod exit_tests {
    use super::*;

    #[tokio::test]
    async fn a_process_that_ends_by_itself_is_no_longer_running() {
        let supervisor = ProcessSupervisor::new();
        let (executable, args) = shell_command("exit 3");
        let spec = LaunchSpec {
            executable,
            args,
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            quiet: true,
        };
        supervisor.launch("app", spec).await.expect("launched");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!supervisor.is_running("app").await);
        assert_eq!(supervisor.managed_ids().await, ["app"]);
    }
}

#[cfg(all(test, unix))]
mod process_group_tests {
    use super::*;

    /// A supervised `sh` that starts `sleep` in the background and writes its pid.
    fn spec_with_background_sleep(pid_file: &Path, then: &str) -> LaunchSpec {
        LaunchSpec {
            executable: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".into(),
                format!("sleep 300 & echo $! > '{}'; {then}", pid_file.display()),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            quiet: true,
        }
    }

    async fn read_pid(path: &Path) -> u32 {
        for _ in 0..100 {
            if let Ok(raw) = std::fs::read_to_string(path)
                && let Ok(pid) = raw.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no pid in {}", path.display());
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

    #[tokio::test]
    async fn stopping_a_target_stops_its_background_children() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("sleep.pid");
        let supervisor = ProcessSupervisor::new();
        supervisor
            .launch("svc", spec_with_background_sleep(&pid_file, "wait"))
            .await
            .expect("launched");
        let sleep_pid = read_pid(&pid_file).await;
        assert!(alive(sleep_pid));

        supervisor.stop("svc").await;
        assert!(
            !alive(sleep_pid),
            "background sleep {sleep_pid} survived stop"
        );
    }

    #[tokio::test]
    async fn relaunching_a_target_stops_the_previous_children() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("sleep.pid");
        let supervisor = ProcessSupervisor::new();
        let spec = spec_with_background_sleep(&pid_file, "wait");
        supervisor
            .launch("svc", spec.clone())
            .await
            .expect("launched");
        let first = read_pid(&pid_file).await;
        std::fs::remove_file(&pid_file).expect("clear pid file");

        supervisor.launch("svc", spec).await.expect("relaunched");
        let second = read_pid(&pid_file).await;
        assert!(
            !alive(first),
            "previous sleep {first} survived the relaunch"
        );
        assert!(alive(second));
        supervisor.stop_all().await;
        assert!(!alive(second));
    }

    #[tokio::test]
    async fn children_left_behind_by_an_exited_process_still_stop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("sleep.pid");
        let supervisor = ProcessSupervisor::new();
        supervisor
            .launch("svc", spec_with_background_sleep(&pid_file, "exit 0"))
            .await
            .expect("launched");
        let sleep_pid = read_pid(&pid_file).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !supervisor.is_running("svc").await,
            "the shell itself has exited"
        );
        assert!(alive(sleep_pid));

        supervisor.stop_all().await;
        assert!(
            !alive(sleep_pid),
            "orphaned sleep {sleep_pid} survived stop_all"
        );
    }

    #[tokio::test]
    async fn an_abandoned_build_stops_with_its_children() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("sleep.pid");
        let script = format!("sleep 300 & echo $! > '{}'; wait", pid_file.display());
        let env = BTreeMap::new();
        let build = run_shell_for_target("build", &script, dir.path(), &env, false);
        let finished = tokio::time::timeout(Duration::from_millis(500), build).await;
        assert!(finished.is_err(), "the build should still be running");
        let sleep_pid = read_pid(&pid_file).await;
        assert!(
            !alive(sleep_pid),
            "abandoned build left {sleep_pid} running"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[tokio::test]
    async fn cmd_scripts_keep_their_quotes_and_operators() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = r#"echo "a b" & echo fifty > "out file.txt" && echo second>> "out file.txt""#;
        let code = run_shell_for_target("t", script, dir.path(), &BTreeMap::new(), false)
            .await
            .expect("ran");
        assert_eq!(code, 0);
        let out = std::fs::read_to_string(dir.path().join("out file.txt")).expect("out file");
        assert_eq!(
            out.lines().map(str::trim).collect::<Vec<_>>(),
            ["fifty", "second"]
        );
    }

    #[tokio::test]
    async fn a_configured_shell_runs_scripts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (program, mut args) = (
            "powershell",
            vec!["-NoProfile".to_string(), "-Command".to_string()],
        );
        args.push("Set-Content -Path 'ps.txt' -Value ('p' + 's')".to_string());
        let code = run_command_for_target("t", program, &args, dir.path(), &BTreeMap::new(), false)
            .await
            .expect("ran");
        assert_eq!(code, 0);
        let out = std::fs::read_to_string(dir.path().join("ps.txt")).expect("ps.txt");
        assert_eq!(out.trim(), "ps");
    }

    /// `cmd` running `ping` for a minute: two processes in one group.
    fn long_running() -> LaunchSpec {
        let (executable, args) = shell_command("ping -n 60 127.0.0.1 > nul");
        LaunchSpec {
            executable,
            args,
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            quiet: true,
        }
    }

    async fn group_of(supervisor: &ProcessSupervisor, target: &str) -> ProcessGroup {
        let map = supervisor.entries.lock().await;
        map.get(target)
            .and_then(|entry| entry.group.clone())
            .expect("a job for the target")
    }

    #[tokio::test]
    async fn stopping_a_target_stops_the_processes_its_shell_started() {
        let supervisor = ProcessSupervisor::new();
        supervisor
            .launch("svc", long_running())
            .await
            .expect("launched");
        let group = group_of(&supervisor, "svc").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(group.is_alive());

        supervisor.stop("svc").await;
        assert!(!group.is_alive(), "ping outlived the stop");
    }

    #[tokio::test]
    async fn relaunching_a_target_replaces_its_processes() {
        let supervisor = ProcessSupervisor::new();
        supervisor
            .launch("svc", long_running())
            .await
            .expect("launched");
        let first = group_of(&supervisor, "svc").await;
        supervisor
            .launch("svc", long_running())
            .await
            .expect("relaunched");
        let second = group_of(&supervisor, "svc").await;
        assert!(!first.is_alive());
        assert!(second.is_alive());
        supervisor.stop_all().await;
        assert!(!second.is_alive());
    }

    #[tokio::test]
    async fn an_abandoned_build_stops_with_its_children() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = BTreeMap::new();
        let build = run_shell_for_target(
            "build",
            "echo started> started.txt & ping -n 60 127.0.0.1 > nul",
            dir.path(),
            &env,
            false,
        );
        let finished = tokio::time::timeout(Duration::from_millis(1500), build).await;
        assert!(finished.is_err(), "the build should still be running");
        assert!(dir.path().join("started.txt").exists());
        // The temp dir can only be removed once nothing runs in it any more.
        dir.close()
            .expect("no process left in the build's directory");
    }
}
