use async_trait::async_trait;
use ran_core::options::{opt_str, opt_string_list, resolve_env_map};
use ran_core::{
    BuildOutcome, ChangeHint, DevPlugin, HookContext, RanError, ResolvedTargetContribution, Result,
    TargetConfig, interpolate, run_command_for_target, run_shell_for_target,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Convenience constructor for `ran_dev::App::new().plugin(ran_plugin_swift::swift_cli())`.
pub fn swift_cli() -> SwiftCliPlugin {
    SwiftCliPlugin
}

/// Fast incremental SwiftPM CLI plugin (`uses = "swift-cli"`).
/// Handles inode-safe binary replacement (avoiding macOS codesign cache SIGKILLs),
/// optional secondary build triggers (such as a Rust syntax staticlib), and symlinking
/// a shared dev runtime host alongside the CLI binary.
pub struct SwiftCliPlugin;

impl SwiftCliPlugin {
    fn staging_dir(ctx: &HookContext) -> PathBuf {
        let configuration = opt_str(ctx, "configuration").unwrap_or("debug");
        let pkg = opt_str(ctx, "package_path").unwrap_or("cli");
        let default_rel = format!("{pkg}/.build/bin/{configuration}");
        let raw = opt_str(ctx, "staging_dir").unwrap_or(&default_rel);
        let path = PathBuf::from(interpolate(raw, &ctx.workspace_root, &ctx.artifacts));
        if path.is_absolute() {
            path
        } else {
            ctx.workspace_root.join(path)
        }
    }

    fn product(ctx: &HookContext) -> String {
        opt_str(ctx, "product").unwrap_or("cli").to_string()
    }

    fn staged_binary(ctx: &HookContext) -> PathBuf {
        Self::staging_dir(ctx).join(Self::product(ctx))
    }

    fn display_rel(ctx: &HookContext, path: &Path) -> String {
        path.strip_prefix(&ctx.workspace_root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }
}

#[async_trait]
impl DevPlugin for SwiftCliPlugin {
    fn name(&self) -> &str {
        "swift-cli"
    }

    fn description(&self) -> &str {
        "Incremental SwiftPM CLI builder with inode-safe staging and shared runtime symlink"
    }

    async fn resolve_config(&self, ctx: &HookContext) -> Result<ResolvedTargetContribution> {
        Ok(ResolvedTargetContribution {
            default_artifact: Some(Self::staged_binary(ctx).to_string_lossy().into_owned()),
            ..Default::default()
        })
    }

    fn classify_change(&self, rel_path: &str, target: &TargetConfig) -> ChangeHint {
        let mut flags = BTreeMap::new();
        if let Some(prefix) = target.options.get("syntax_watch").and_then(|v| v.as_str()) {
            let normalized = prefix.trim_start_matches("./");
            if rel_path.starts_with(normalized) {
                flags.insert("rebuild_syntax".to_string(), "1".to_string());
            }
        }
        ChangeHint {
            matched: true,
            flags,
        }
    }

    async fn build(&self, ctx: &HookContext) -> Result<BuildOutcome> {
        let mut env = resolve_env_map(ctx, &ctx.target.build_env);
        let rebuild_syntax = ctx
            .change_flags
            .get("rebuild_syntax")
            .is_some_and(|v| v == "1");
        if rebuild_syntax {
            env.insert("RAN_REBUILD_SYNTAX".to_string(), "1".to_string());
            env.insert("NORA_DEV_REBUILD_SYNTAX".to_string(), "1".to_string());
        }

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
                    message: format!("CLI build script exited with code {code}"),
                });
            }
            let staged = Self::staged_binary(ctx);
            return Ok(BuildOutcome {
                artifact: Some(staged.to_string_lossy().into_owned()),
                summary: Some(Self::display_rel(ctx, &staged)),
                ..Default::default()
            });
        }

        let swift = opt_str(ctx, "swift")
            .map(String::from)
            .or_else(|| std::env::var("SWIFT").ok())
            .unwrap_or_else(|| "swift".to_string());
        let package_path = opt_str(ctx, "package_path").unwrap_or("cli");
        let configuration = opt_str(ctx, "configuration").unwrap_or("debug");

        let mut args = vec![
            "build".to_string(),
            "--package-path".to_string(),
            ctx.workspace_root
                .join(package_path)
                .to_string_lossy()
                .into_owned(),
            "-c".to_string(),
            configuration.to_string(),
        ];
        args.extend(opt_string_list(ctx, "extra_flags"));

        let code = run_command_for_target(
            &ctx.target_id,
            &swift,
            &args,
            &ctx.workspace_root,
            &env,
            ctx.verbose,
        )
        .await?;
        if code != 0 {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: format!("swift build exited with code {code}"),
            });
        }

        let mut show_args = args;
        show_args.push("--show-bin-path".to_string());
        let bin_output = std::process::Command::new(&swift)
            .args(&show_args)
            .current_dir(&ctx.workspace_root)
            .envs(&env)
            .output()?;
        if !bin_output.status.success() {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: "failed to resolve SwiftPM bin path".to_string(),
            });
        }
        let bin_dir = PathBuf::from(String::from_utf8_lossy(&bin_output.stdout).trim());
        let product = Self::product(ctx);
        let built_bin = bin_dir.join(&product);
        let staging_dir = Self::staging_dir(ctx);
        std::fs::create_dir_all(&staging_dir)?;

        let staged_bin = staging_dir.join(&product);
        let _ = std::fs::remove_file(&staged_bin);
        std::fs::copy(&built_bin, &staged_bin)?;

        if let Some(runtime_tpl) = opt_str(ctx, "symlink_runtime") {
            let runtime_path = PathBuf::from(interpolate(
                runtime_tpl,
                &ctx.workspace_root,
                &ctx.artifacts,
            ));
            if runtime_path.exists() {
                let link_name = opt_str(ctx, "symlink_name").unwrap_or("nora-runtime-host");
                let dst = staging_dir.join(link_name);
                let _ = std::fs::remove_file(&dst);
                #[cfg(unix)]
                std::os::unix::fs::symlink(&runtime_path, &dst)?;
            }
        }

        Ok(BuildOutcome {
            artifact: Some(staged_bin.to_string_lossy().into_owned()),
            summary: Some(Self::display_rel(ctx, &staged_bin)),
            ..Default::default()
        })
    }
}
