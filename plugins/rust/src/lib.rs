use async_trait::async_trait;
use ran_core::options::{opt_str, opt_string_list, opt_usize, resolve_env_map};
use ran_core::{
    BuildOutcome, DevPlugin, HookContext, RanError, ReloadOutcome, ResolvedTargetContribution,
    Result, Tone, interpolate, log_line, matching_processes, process_alive, run_command_for_target,
    run_shell_for_target, signal_process, stop_matching_processes, terminate_matching_processes,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Convenience constructor for `ran_dev::App::new().plugin(ran_plugin_rust::rust_hotswap())`.
pub fn rust_hotswap() -> RustHotswapPlugin {
    RustHotswapPlugin
}

/// Builds a standalone Rust `dylib` + thin launcher outside `.app` bundles into atomic
/// generation directories (`gen-<ts>-<pid>/` + `current` symlink) and hot-swaps running
/// helper processes without restarting the host desktop application.
pub struct RustHotswapPlugin;

impl RustHotswapPlugin {
    fn staging_root(ctx: &HookContext) -> PathBuf {
        let rel = opt_str(ctx, "staging_dir").unwrap_or(".ran/dev-runtime");
        let expanded = interpolate(rel, &ctx.workspace_root, &ctx.artifacts);
        let path = PathBuf::from(&expanded);
        if path.is_absolute() {
            path
        } else {
            ctx.workspace_root.join(path)
        }
    }

    fn binary_name(ctx: &HookContext) -> String {
        opt_str(ctx, "binary_name")
            .or_else(|| opt_str(ctx, "package"))
            .unwrap_or("runtime-host")
            .to_string()
    }

    fn current_link(ctx: &HookContext) -> PathBuf {
        Self::staging_root(ctx)
            .join("current")
            .join(Self::binary_name(ctx))
    }

    fn resolve_cargo_target_dir(manifest_path: &Path, workspace_root: &Path) -> PathBuf {
        if let Ok(explicit) = std::env::var("CARGO_TARGET_DIR") {
            let p = PathBuf::from(explicit);
            return if p.is_absolute() {
                p
            } else {
                workspace_root.join(p)
            };
        }

        if let Ok(output) = std::process::Command::new("cargo")
            .args([
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--manifest-path",
            ])
            .arg(manifest_path)
            .current_dir(workspace_root)
            .output()
            && output.status.success()
            && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            && let Some(dir) = json.get("target_directory").and_then(|v| v.as_str())
        {
            return PathBuf::from(dir);
        }

        workspace_root.join("target")
    }

    fn prune_old_generations(staging_root: &Path, keep: usize) {
        let Ok(entries) = std::fs::read_dir(staging_root) else {
            return;
        };
        let mut gens: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("gen-"))
            })
            .collect();
        gens.sort();
        gens.reverse();
        for old in gens.into_iter().skip(keep) {
            let _ = std::fs::remove_dir_all(old);
        }
    }
}

/// Retires the previous generation's long-lived helpers without cutting their work short:
/// each gets `signal` and exits once it is idle, and its host starts the new generation.
/// Short-lived commands of that generation are left to finish on their own.
struct RetirePlan {
    signal: String,
    matches: Vec<String>,
    timeout: std::time::Duration,
}

impl RetirePlan {
    /// How long an idle helper is given to exit before the swap is reported as waiting.
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);

    fn retires(&self, cmdline: &str) -> bool {
        self.matches.is_empty() || self.matches.iter().any(|m| cmdline.contains(m.as_str()))
    }

    async fn run(&self, target_id: &str, match_prefix: &str, keep: Option<&str>) -> Option<String> {
        let helpers: Vec<u32> = matching_processes(match_prefix, keep)
            .into_iter()
            .filter(|(_, cmdline)| self.retires(cmdline))
            .filter(|(pid, _)| signal_process(*pid, &self.signal))
            .map(|(pid, _)| pid)
            .collect();
        if helpers.is_empty() {
            return None;
        }
        let started = std::time::Instant::now();
        while started.elapsed() < Self::SETTLE {
            if !helpers.iter().any(|pid| process_alive(*pid)) {
                return Some(format!(
                    "hot-swapped ({} helper cycled · app stayed open)",
                    helpers.len()
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let busy = helpers.iter().filter(|pid| process_alive(**pid)).count();
        let tag = target_id.to_string();
        let timeout = self.timeout;
        tokio::spawn(async move {
            while started.elapsed() < timeout {
                if !helpers.iter().any(|pid| process_alive(*pid)) {
                    log_line(
                        &tag,
                        Tone::Green,
                        format!(
                            "hot-swapped once runs finished ({:.0}s)",
                            started.elapsed().as_secs_f64()
                        ),
                    );
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            for pid in helpers.iter().filter(|pid| process_alive(**pid)) {
                signal_process(*pid, "TERM");
            }
            log_line(
                &tag,
                Tone::Yellow,
                "helpers stayed busy; stopped them to swap",
            );
        });
        Some(format!(
            "swap queued · {busy} helper finishing its run, app stayed open"
        ))
    }
}

#[async_trait]
impl DevPlugin for RustHotswapPlugin {
    fn name(&self) -> &str {
        "rust-hotswap"
    }

    fn description(&self) -> &str {
        "Build Cargo runtime dylib into atomic generation dirs and hot-swap running helpers"
    }

    async fn resolve_config(&self, ctx: &HookContext) -> Result<ResolvedTargetContribution> {
        Ok(ResolvedTargetContribution {
            default_artifact: Some(Self::current_link(ctx).to_string_lossy().into_owned()),
            ..Default::default()
        })
    }

    async fn build(&self, ctx: &HookContext) -> Result<BuildOutcome> {
        let env = resolve_env_map(ctx, &ctx.target.build_env);

        if let Some(script) = opt_str(ctx, "build_script") {
            let script = interpolate(script, &ctx.workspace_root, &ctx.artifacts);
            let code = run_shell_for_target(
                &ctx.target_id,
                &script,
                &ctx.workspace_root,
                &env,
                ctx.verbose,
            )
            .await?;
            if code != 0 {
                return Err(RanError::Plugin {
                    plugin: self.name().to_string(),
                    message: format!("rust build script exited with code {code}"),
                });
            }
            let link = Self::current_link(ctx);
            return Ok(BuildOutcome {
                artifact: Some(link.to_string_lossy().into_owned()),
                summary: Some("hot-swap ready".to_string()),
                ..Default::default()
            });
        }

        let package = opt_str(ctx, "package").ok_or_else(|| RanError::Plugin {
            plugin: self.name().to_string(),
            message: "rust-hotswap target requires `package` or `build_script`".to_string(),
        })?;
        let manifest_rel = opt_str(ctx, "manifest_path").unwrap_or("Cargo.toml");
        let manifest_path = ctx.workspace_root.join(manifest_rel);

        let cargo_args = vec![
            "build".to_string(),
            "--manifest-path".to_string(),
            manifest_path.to_string_lossy().into_owned(),
            "-p".to_string(),
            package.to_string(),
            "--lib".to_string(),
        ];
        let code = run_command_for_target(
            &ctx.target_id,
            "cargo",
            &cargo_args,
            &ctx.workspace_root,
            &env,
            ctx.verbose,
        )
        .await?;
        if code != 0 {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: format!("cargo build exited with code {code}"),
            });
        }

        let target_dir = Self::resolve_cargo_target_dir(&manifest_path, &ctx.workspace_root);
        let crate_stem = opt_str(ctx, "lib_name")
            .map(String::from)
            .unwrap_or_else(|| package.replace('-', "_"));
        let dylib_name = format!("lib{crate_stem}.dylib");
        let built_dylib = target_dir.join("debug").join(&dylib_name);
        if !built_dylib.is_file() {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: format!("expected dylib not found: {}", built_dylib.display()),
            });
        }

        let staging_root = Self::staging_root(ctx);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let gen_name = format!("gen-{ts}-{}", std::process::id());
        let gen_dir = staging_root.join(&gen_name);
        std::fs::create_dir_all(&gen_dir)?;

        let staged_dylib = gen_dir.join(&dylib_name);
        std::fs::copy(&built_dylib, &staged_dylib)?;

        let id_status = run_command_for_target(
            &ctx.target_id,
            "install_name_tool",
            &[
                "-id".to_string(),
                format!("@rpath/{dylib_name}"),
                staged_dylib.to_string_lossy().into_owned(),
            ],
            &ctx.workspace_root,
            &BTreeMap::new(),
            ctx.verbose,
        )
        .await?;
        if id_status != 0 {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: "install_name_tool failed".to_string(),
            });
        }

        let bin_name = Self::binary_name(ctx);
        let staged_bin = gen_dir.join(&bin_name);
        if let Some(launcher_rel) = opt_str(ctx, "launcher") {
            let launcher_src = ctx.workspace_root.join(launcher_rel);
            let deployment = opt_str(ctx, "deployment_target").unwrap_or("14.0");
            let clang_args = vec![
                "clang".to_string(),
                "-O2".to_string(),
                format!("-mmacosx-version-min={deployment}"),
                "-o".to_string(),
                staged_bin.to_string_lossy().into_owned(),
                launcher_src.to_string_lossy().into_owned(),
                format!("-L{}", gen_dir.display()),
                format!("-l{crate_stem}"),
                "-Wl,-rpath,@executable_path".to_string(),
            ];
            let cc_code = run_command_for_target(
                &ctx.target_id,
                "xcrun",
                &clang_args,
                &ctx.workspace_root,
                &env,
                ctx.verbose,
            )
            .await?;
            if cc_code != 0 {
                return Err(RanError::Plugin {
                    plugin: self.name().to_string(),
                    message: format!("launcher compilation failed (exit {cc_code})"),
                });
            }
        }

        for file in [&staged_dylib, &staged_bin] {
            if !file.exists() {
                continue;
            }
            let sign_code = run_command_for_target(
                &ctx.target_id,
                "codesign",
                &[
                    "--force".to_string(),
                    "--sign".to_string(),
                    ctx.sign_identity.clone(),
                    "--timestamp=none".to_string(),
                    file.to_string_lossy().into_owned(),
                ],
                &ctx.workspace_root,
                &BTreeMap::new(),
                ctx.verbose,
            )
            .await?;
            if sign_code != 0 {
                return Err(RanError::Plugin {
                    plugin: self.name().to_string(),
                    message: format!("codesign failed for {}", file.display()),
                });
            }
        }

        let tmp_link = staging_root.join(format!("current.tmp.{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp_link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&gen_name, &tmp_link)?;
        let mv_code = run_command_for_target(
            &ctx.target_id,
            "mv",
            &[
                "-hf".to_string(),
                tmp_link.to_string_lossy().into_owned(),
                staging_root.join("current").to_string_lossy().into_owned(),
            ],
            &ctx.workspace_root,
            &BTreeMap::new(),
            ctx.verbose,
        )
        .await?;
        if mv_code != 0 {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: "atomic symlink swap failed".to_string(),
            });
        }

        let keep = opt_usize(ctx, "keep_generations", 3).max(2);
        Self::prune_old_generations(&staging_root, keep);

        let link = Self::current_link(ctx);
        Ok(BuildOutcome {
            artifact: Some(link.to_string_lossy().into_owned()),
            summary: Some("hot-swap ready".to_string()),
            ..Default::default()
        })
    }

    async fn reload(&self, ctx: &HookContext, _outcome: &BuildOutcome) -> Result<ReloadOutcome> {
        let staging_root = Self::staging_root(ctx);
        let link = Self::current_link(ctx);
        let keep_real = std::fs::canonicalize(&link)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let match_prefix = format!("{}/gen-", staging_root.display());
        if let Some(signal) = opt_str(ctx, "retire_signal") {
            let retire = RetirePlan {
                signal: signal.to_string(),
                matches: opt_string_list(ctx, "retire_match"),
                timeout: std::time::Duration::from_secs(
                    opt_usize(ctx, "retire_timeout_secs", 900) as u64
                ),
            };
            let summary = retire
                .run(&ctx.target_id, &match_prefix, keep_real.as_deref())
                .await;
            return Ok(ReloadOutcome { summary });
        }
        let cycled = stop_matching_processes(&match_prefix, keep_real.as_deref());
        let summary = if cycled > 0 {
            Some(format!(
                "hot-swapped ({cycled} helper cycled · app stayed open)"
            ))
        } else {
            None
        };
        Ok(ReloadOutcome { summary })
    }

    async fn teardown(&self, ctx: &HookContext) -> Result<()> {
        let match_prefix = format!("{}/gen-", Self::staging_root(ctx).display());
        let _ = terminate_matching_processes(&match_prefix, None);
        Ok(())
    }
}

// Retiring helpers signals them (USR2) and finds them with pgrep: Unix only.
#[cfg(all(test, unix))]
mod retire_tests {
    use super::RetirePlan;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    /// Kills the helper if the test ends before it does, so no shell outlives the test.
    struct Helper(Child);

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn helper(marker: &str, role: &str, on_retire: &str) -> Helper {
        let script =
            format!("trap '{on_retire}' USR2; while :; do sleep 0.05; done # {marker} {role}");
        Helper(
            Command::new("sh")
                .args(["-c", &script])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn a_retired_helper_exits_once_idle_and_one_shot_commands_are_left_alone() {
        let marker = format!("ran-retire-test-{}", std::process::id());
        let mut serving = helper(&marker, "serve", "sleep 0.2; exit 0");
        let one_shot = helper(&marker, "list", "exit 9");
        let serving_pid = serving.0.id();
        // The host reaps its helpers as they exit; here the test plays the host.
        let (exited, exit) = mpsc::channel();
        let waiting = std::thread::spawn(move || {
            let _ = exited.send(serving.0.wait().map(|status| status.success()));
            serving
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let plan = RetirePlan {
            signal: "USR2".to_string(),
            matches: vec!["serve".to_string()],
            timeout: Duration::from_secs(5),
        };

        let summary = plan.run("runtime", &marker, None).await;

        assert_eq!(
            summary.as_deref(),
            Some("hot-swapped (1 helper cycled · app stayed open)")
        );
        let exited = exit.recv_timeout(Duration::from_secs(2));
        if exited.is_err() {
            super::signal_process(serving_pid, "KILL");
        }
        drop(waiting.join());
        assert!(exited.unwrap().unwrap());
        let mut one_shot = one_shot;
        assert!(one_shot.0.try_wait().unwrap().is_none());
    }
}
