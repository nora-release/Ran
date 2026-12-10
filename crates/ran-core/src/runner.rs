use crate::config::{RanConfig, ReloadStrategy, RestartPolicy, TargetConfig};
use crate::error::Result;
use crate::external_plugin::ExternalPlugin;
use crate::graph::{PathMatcher, TargetGraph};
use crate::log::{Tone, clear_screen, log_line, log_status, paint, print_blank, print_raw_line};
use crate::plugin::{DevPlugin, HookContext, PluginRegistry};
use crate::process::ProcessSupervisor;
use crate::ready::wait_until_ready;
use crate::signing::resolve_debug_sign_identity;
use crate::watcher::WorkspaceWatcher;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub config_path: PathBuf,
    pub only: Option<Vec<String>>,
    pub once: bool,
    pub launch: bool,
    pub quiet_app: bool,
    pub verbose: bool,
}

#[derive(Debug, Clone)]
pub enum ControlCommand {
    TriggerTargets {
        targets: Vec<String>,
        reason: String,
    },
    TriggerAll {
        reason: String,
    },
    RelaunchApps,
    ClearScreen,
    Shutdown,
}

struct CompiledTarget {
    id: String,
    config: TargetConfig,
    plugin: Arc<dyn DevPlugin>,
    watch_matcher: PathMatcher,
    ignore_matcher: PathMatcher,
    watch_patterns: Vec<String>,
}

#[derive(Default)]
struct PendingChanges {
    targets: BTreeSet<String>,
    files_by_target: BTreeMap<String, BTreeSet<String>>,
    flags_by_target: BTreeMap<String, BTreeMap<String, String>>,
    summary_files: Vec<String>,
    /// Targets rebuilt from a hotkey: these restart even with `restart = "never"`.
    manual: BTreeSet<String>,
}

impl PendingChanges {
    fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    fn record(&mut self, target_id: &str, file: &str, flags: BTreeMap<String, String>) {
        self.targets.insert(target_id.to_string());
        self.files_by_target
            .entry(target_id.to_string())
            .or_default()
            .insert(file.to_string());
        let target_flags = self
            .flags_by_target
            .entry(target_id.to_string())
            .or_default();
        for (k, v) in flags {
            target_flags.insert(k, v);
        }
        if !self.summary_files.iter().any(|existing| existing == file) {
            self.summary_files.push(file.to_string());
        }
    }

    fn record_manual(&mut self, target_id: &str, reason: &str) {
        self.record(target_id, reason, BTreeMap::new());
        self.manual.insert(target_id.to_string());
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

pub struct RanSession {
    workspace_root: PathBuf,
    config: RanConfig,
    options: SessionOptions,
    graph: TargetGraph,
    global_ignore: PathMatcher,
    targets: BTreeMap<String, CompiledTarget>,
    sign_identity: String,
    supervisor: ProcessSupervisor,
    artifacts: BTreeMap<String, String>,
}

impl RanSession {
    pub async fn initialize(options: SessionOptions, mut registry: PluginRegistry) -> Result<Self> {
        let config_path = options
            .config_path
            .canonicalize()
            .unwrap_or_else(|_| options.config_path.clone());
        let workspace_root = config_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let config = RanConfig::load(&config_path)?;

        for (name, spec) in &config.plugins {
            registry.register_arc(
                name.clone(),
                Arc::new(ExternalPlugin::new(name.clone(), spec.clone())),
            );
        }

        crate::process::set_shell(config.dev.shell.clone());
        let graph = TargetGraph::build(&config, options.only.as_deref())?;
        let global_ignore = PathMatcher::compile(&config.dev.ignore)?;
        let sign_identity = resolve_debug_sign_identity();
        let supervisor = ProcessSupervisor::with_log_ignore(
            graph
                .active_targets()
                .iter()
                .filter_map(|id| {
                    let patterns = &config.targets.get(id.as_str())?.log_ignore;
                    (!patterns.is_empty()).then(|| (id.to_string(), patterns.clone()))
                })
                .collect(),
        )
        .with_ready_log(
            graph
                .active_targets()
                .iter()
                .filter_map(|id| {
                    let text = config
                        .targets
                        .get(id.as_str())?
                        .ready
                        .as_ref()?
                        .log
                        .clone()?;
                    Some((id.to_string(), text))
                })
                .collect(),
        );
        let mut artifacts = BTreeMap::new();
        let mut targets = BTreeMap::new();

        for id in graph.active_targets() {
            let target_cfg = config.targets.get(id).expect("validated target").clone();
            let plugin = registry.get(&target_cfg.uses)?;

            let ctx = HookContext {
                workspace_root: workspace_root.clone(),
                target_id: id.clone(),
                target: target_cfg.clone(),
                sign_identity: sign_identity.clone(),
                artifacts: artifacts.clone(),
                launch_enabled: options.launch,
                quiet_app: options.quiet_app,
                verbose: options.verbose,
                changed_files: Vec::new(),
                change_flags: BTreeMap::new(),
                supervisor: supervisor.clone(),
            };

            let contribution = plugin.resolve_config(&ctx).await?;
            if let Some(default_artifact) = contribution.default_artifact {
                artifacts.insert(id.clone(), default_artifact);
            }

            let mut watch_patterns = target_cfg.watch.clone();
            watch_patterns.extend(contribution.extra_watch);

            let mut ignore_patterns = target_cfg.ignore.clone();
            ignore_patterns.extend(contribution.extra_ignore);

            let watch_matcher = PathMatcher::compile(&watch_patterns)?;
            let ignore_matcher = PathMatcher::compile(&ignore_patterns)?;

            targets.insert(
                id.clone(),
                CompiledTarget {
                    id: id.clone(),
                    config: target_cfg,
                    plugin,
                    watch_matcher,
                    ignore_matcher,
                    watch_patterns,
                },
            );
        }

        Ok(Self {
            workspace_root,
            config,
            options,
            graph,
            global_ignore,
            targets,
            sign_identity,
            supervisor,
            artifacts,
        })
    }

    pub fn hotkeys(&self) -> Vec<(char, String)> {
        let mut keys = Vec::new();
        for id in self.graph.active_targets() {
            if let Some(target) = self.targets.get(id)
                && let Some(hk) = &target.config.hotkey
                && let Some(ch) = hk.chars().next()
            {
                keys.push((ch, id.clone()));
            }
        }
        keys
    }

    /// The targets this session runs, in startup order.
    pub fn target_ids(&self) -> Vec<String> {
        self.graph
            .startup_waves()
            .iter()
            .flatten()
            .filter(|id| self.targets.contains_key(id.as_str()))
            .cloned()
            .collect()
    }

    /// Runs the initial startup waves before entering watch mode.
    /// Returns `false` if any wave fails or a termination signal arrives mid-build.
    pub async fn run_initial_build(&mut self) -> bool {
        self.run_initial_build_until(std::future::pending::<()>())
            .await
    }

    /// Like [`Self::run_initial_build`], but also gives up (returning `false`) once `cancel`
    /// completes, e.g. when the user quits from a raw-mode terminal where Ctrl+C is a key.
    pub async fn run_initial_build_until(
        &mut self,
        cancel: impl std::future::Future<Output = ()>,
    ) -> bool {
        let start = Instant::now();
        let active_list = self.graph.active_targets().join(" · ");
        print_blank();
        print_raw_line(&format!(
            "  {}  {}  {}",
            paint(Tone::BoldGreen, "RAN"),
            paint(Tone::Dim, concat!("v", env!("CARGO_PKG_VERSION"))),
            paint(Tone::Dim, &format!("building {active_list}...")),
        ));
        print_blank();

        let waves = self.graph.startup_waves().to_vec();
        let empty = PendingChanges::default();
        let ok = tokio::select! {
            ok = self.run_waves(waves, &empty, true) => ok,
            sig = wait_for_shutdown_signal() => {
                print_blank();
                log_line("ran", Tone::Dim, format!("received {sig}, shutting down..."));
                false
            }
            () = cancel => {
                print_blank();
                log_line("ran", Tone::Dim, "shutting down...");
                false
            }
        };
        if !ok {
            return false;
        }

        print_blank();
        print_raw_line(&format!(
            "  {}  {}",
            paint(Tone::BoldGreen, "ready"),
            paint(
                Tone::Dim,
                &format!("in {:.1}s", start.elapsed().as_secs_f64()),
            ),
        ));
        true
    }

    pub async fn run_watch_loop(
        &mut self,
        mut control_rx: mpsc::UnboundedReceiver<ControlCommand>,
    ) -> Result<i32> {
        let all_patterns: Vec<String> = self
            .targets
            .values()
            .flat_map(|t| t.watch_patterns.iter().cloned())
            .collect();
        let (_watcher, mut fs_rx) =
            WorkspaceWatcher::start(self.workspace_root.clone(), &all_patterns)?;

        self.print_ready_footer();

        let debounce = Duration::from_millis(self.config.dev.debounce_ms);
        let mut pending = PendingChanges::default();
        let mut debounce_deadline: Option<tokio::time::Instant> = None;

        loop {
            let sleep_fut = async {
                match debounce_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                Some(rel_path) = fs_rx.recv() => {
                    if self.route_file_change(&rel_path, &mut pending) {
                        debounce_deadline = Some(tokio::time::Instant::now() + debounce);
                    }
                }
                Some(cmd) = control_rx.recv() => {
                    match cmd {
                        ControlCommand::Shutdown => {
                            print_blank();
                            log_line("ran", Tone::Dim, "shutting down...");
                            break;
                        }
                        ControlCommand::ClearScreen => {
                            clear_screen();
                            self.print_ready_footer();
                        }
                        ControlCommand::RelaunchApps => {
                            self.relaunch_stopped_apps().await;
                        }
                        ControlCommand::TriggerAll { reason } => {
                            for id in self.graph.active_targets() {
                                pending.record_manual(id, &reason);
                            }
                            debounce_deadline = None;
                            let batch = pending.take();
                            self.execute_batch(batch).await;
                            self.drain_queued_fs(&mut fs_rx, &mut pending, &mut debounce_deadline, debounce);
                        }
                        ControlCommand::TriggerTargets { targets, reason } => {
                            for id in targets {
                                if self.targets.contains_key(&id) {
                                    pending.record_manual(&id, &reason);
                                }
                            }
                            debounce_deadline = None;
                            let batch = pending.take();
                            self.execute_batch(batch).await;
                            self.drain_queued_fs(&mut fs_rx, &mut pending, &mut debounce_deadline, debounce);
                        }
                    }
                }
                _ = sleep_fut => {
                    debounce_deadline = None;
                    if !pending.is_empty() {
                        let batch = pending.take();
                        self.execute_batch(batch).await;
                        self.drain_queued_fs(&mut fs_rx, &mut pending, &mut debounce_deadline, debounce);
                    }
                }
                sig = wait_for_shutdown_signal() => {
                    print_blank();
                    log_line("ran", Tone::Dim, format!("received {sig}, shutting down..."));
                    break;
                }
            }
        }

        self.shutdown().await;
        Ok(0)
    }

    fn drain_queued_fs(
        &self,
        fs_rx: &mut mpsc::UnboundedReceiver<String>,
        pending: &mut PendingChanges,
        deadline: &mut Option<tokio::time::Instant>,
        debounce: Duration,
    ) {
        while let Ok(rel_path) = fs_rx.try_recv() {
            if self.route_file_change(&rel_path, pending) {
                *deadline = Some(tokio::time::Instant::now() + debounce);
            }
        }
    }

    fn route_file_change(&self, rel_path: &str, pending: &mut PendingChanges) -> bool {
        if self.global_ignore.is_match(rel_path) {
            return false;
        }
        let mut matched_any = false;
        for target in self.targets.values() {
            if target.ignore_matcher.is_match(rel_path) {
                continue;
            }
            if !target.watch_matcher.is_match(rel_path) {
                continue;
            }
            let hint = target.plugin.classify_change(rel_path, &target.config);
            if hint.matched {
                pending.record(&target.id, rel_path, hint.flags);
                matched_any = true;
            }
        }
        matched_any
    }

    async fn execute_batch(&mut self, batch: PendingChanges) {
        if batch.is_empty() {
            return;
        }
        let preview = batch
            .summary_files
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let extra = if batch.summary_files.len() > 2 {
            format!(" (+{} more)", batch.summary_files.len() - 2)
        } else {
            String::new()
        };
        log_line("watch", Tone::Yellow, format!("{preview}{extra}"));

        let waves = self.graph.waves_for_subset(&batch.targets);
        let _ = self.run_waves(waves, &batch, false).await;
    }

    async fn run_waves(
        &mut self,
        waves: Vec<Vec<String>>,
        batch: &PendingChanges,
        is_startup: bool,
    ) -> bool {
        for wave in waves {
            let mut join_set = JoinSet::new();
            for target_id in wave {
                let Some(compiled) = self.targets.get(&target_id) else {
                    continue;
                };
                let plugin = Arc::clone(&compiled.plugin);
                let changed_files = batch
                    .files_by_target
                    .get(&target_id)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();
                let change_flags = batch
                    .flags_by_target
                    .get(&target_id)
                    .cloned()
                    .unwrap_or_default();
                let ctx = HookContext {
                    workspace_root: self.workspace_root.clone(),
                    target_id: target_id.clone(),
                    target: compiled.config.clone(),
                    sign_identity: self.sign_identity.clone(),
                    artifacts: self.artifacts.clone(),
                    launch_enabled: self.options.launch,
                    quiet_app: self.options.quiet_app,
                    verbose: self.options.verbose,
                    changed_files,
                    change_flags,
                    supervisor: self.supervisor.clone(),
                };
                let reload_strategy = compiled.config.reload;
                let keep_running = !is_startup
                    && compiled.config.restart == RestartPolicy::Never
                    && !batch.manual.contains(&target_id);
                let ready = compiled.config.ready.clone();

                join_set.spawn(async move {
                    let started = Instant::now();
                    if let Err(err) = plugin.before_build(&ctx).await {
                        return (target_id, Err(err), started.elapsed());
                    }
                    let outcome = match plugin.build(&ctx).await {
                        Ok(o) => o,
                        Err(err) => return (target_id, Err(err), started.elapsed()),
                    };
                    let running = if keep_running {
                        ctx.supervisor.running_pid(&target_id).await
                    } else {
                        None
                    };
                    let reload_summary = if let Some(pid) = running {
                        Some(format!("rebuilt · still running · pid {pid}"))
                    } else if reload_strategy != ReloadStrategy::None {
                        let summary = match plugin.reload(&ctx, &outcome).await {
                            Ok(r) => r.summary,
                            Err(err) => return (target_id, Err(err), started.elapsed()),
                        };
                        // Dependents in later waves start only once a probed target is ready.
                        match ready.filter(|_| ctx.launch_enabled) {
                            Some(probe) => {
                                match wait_until_ready(&target_id, &probe, &ctx.supervisor).await {
                                    Ok(took) => Some(format!(
                                        "{} · ready in {:.1}s",
                                        summary.unwrap_or_else(|| "started".to_string()),
                                        took.as_secs_f64()
                                    )),
                                    Err(err) => {
                                        return (target_id, Err(err), started.elapsed());
                                    }
                                }
                            }
                            None => summary,
                        }
                    } else {
                        None
                    };
                    (target_id, Ok((outcome, reload_summary)), started.elapsed())
                });
            }

            let mut wave_ok = true;
            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((target_id, Ok((outcome, reload_summary)), elapsed)) => {
                        if let Some(artifact) = outcome.artifact {
                            self.artifacts.insert(target_id.clone(), artifact);
                        }
                        let detail = reload_summary
                            .or(outcome.summary)
                            .unwrap_or_else(|| "ready".to_string());
                        if is_startup {
                            log_status(
                                "➜",
                                Tone::Green,
                                &target_id,
                                &detail,
                                Some(elapsed.as_secs_f64()),
                            );
                        } else {
                            log_line(
                                &target_id,
                                Tone::Green,
                                format!(
                                    "{detail}  {}",
                                    paint(Tone::Dim, &format!("{:.1}s", elapsed.as_secs_f64()))
                                ),
                            );
                        }
                    }
                    Ok((target_id, Err(err), _)) => {
                        wave_ok = false;
                        if is_startup {
                            log_status("✗", Tone::Red, &target_id, &err.to_string(), None);
                        } else {
                            log_line(
                                &target_id,
                                Tone::Red,
                                format!("{err} (fix and save to retry)"),
                            );
                        }
                    }
                    Err(join_err) => {
                        wave_ok = false;
                        log_line("ran", Tone::Red, format!("task failed: {join_err}"));
                    }
                }
            }

            if !wave_ok {
                return false;
            }
        }
        true
    }

    async fn relaunch_stopped_apps(&self) {
        let ids = self.supervisor.managed_ids().await;
        if ids.is_empty() {
            log_line("ran", Tone::Dim, "no supervised app targets to reopen");
            return;
        }
        for id in ids {
            if self.supervisor.is_running(&id).await {
                log_line(&id, Tone::Dim, "already running");
                continue;
            }
            match self.supervisor.relaunch_last(&id).await {
                Ok(Some(pid)) => log_line(&id, Tone::Green, format!("reopened (pid {pid})")),
                Ok(None) => {}
                Err(err) => log_line(&id, Tone::Red, format!("could not reopen: {err}")),
            }
        }
    }

    pub async fn shutdown(&self) {
        // Stop supervised host apps/daemons FIRST so they cannot auto-respawn helper
        // subprocesses while downstream plugins run teardown.
        self.supervisor.stop_all().await;

        // Run plugin teardown in reverse wave order (dependents before dependencies).
        for wave in self.graph.startup_waves().iter().rev() {
            for target_id in wave {
                let Some(target) = self.targets.get(target_id) else {
                    continue;
                };
                let ctx = HookContext {
                    workspace_root: self.workspace_root.clone(),
                    target_id: target.id.clone(),
                    target: target.config.clone(),
                    sign_identity: self.sign_identity.clone(),
                    artifacts: self.artifacts.clone(),
                    launch_enabled: self.options.launch,
                    quiet_app: self.options.quiet_app,
                    verbose: self.options.verbose,
                    changed_files: Vec::new(),
                    change_flags: BTreeMap::new(),
                    supervisor: self.supervisor.clone(),
                };
                let _ = target.plugin.teardown(&ctx).await;
            }
        }
    }

    fn print_ready_footer(&self) {
        // A full-screen viewer shows its own key bar.
        if crate::log::log_sink_active() {
            return;
        }
        let mut keys: Vec<String> = self
            .hotkeys()
            .into_iter()
            .map(|(ch, id)| {
                format!(
                    "{} {}",
                    paint(Tone::Bold, &ch.to_string()),
                    paint(Tone::Dim, &id)
                )
            })
            .collect();
        keys.push(format!(
            "{} {}",
            paint(Tone::Bold, "f"),
            paint(Tone::Dim, "full")
        ));
        keys.push(format!(
            "{} {}",
            paint(Tone::Bold, "o"),
            paint(Tone::Dim, "reopen")
        ));
        keys.push(format!(
            "{} {}",
            paint(Tone::Bold, "c"),
            paint(Tone::Dim, "clear")
        ));
        keys.push(format!(
            "{} {}",
            paint(Tone::Bold, "q"),
            paint(Tone::Dim, "quit")
        ));

        print_raw_line(&format!(
            "  {}  {}",
            paint(Tone::Dim, "keys"),
            keys.join(&paint(Tone::Dim, "  ·  ")),
        ));
        print_blank();
    }
}

async fn wait_for_shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();

        let term_fut = async {
            match sigterm.as_mut() {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let hup_fut = async {
            match sighup.as_mut() {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            _ = term_fut => "SIGTERM",
            _ = hup_fut => "SIGHUP",
        }
    }

    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        async fn wait<S>(signal: std::io::Result<S>, recv: impl AsyncFnOnce(S)) {
            match signal {
                Ok(signal) => recv(signal).await,
                Err(_) => std::future::pending::<()>().await,
            }
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "Ctrl+C",
            _ = wait(ctrl_break(), async |mut s| { s.recv().await; }) => "Ctrl+Break",
            _ = wait(ctrl_close(), async |mut s| { s.recv().await; }) => "console close",
            _ = wait(ctrl_shutdown(), async |mut s| { s.recv().await; }) => "system shutdown",
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}
