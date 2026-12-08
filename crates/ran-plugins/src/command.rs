use crate::options::{opt_str, resolve_cwd, resolve_env_map};
use async_trait::async_trait;
use ran_core::{
    BuildOutcome, DevPlugin, HookContext, LaunchSpec, RanError, ReloadOutcome, ReloadStrategy,
    ResolvedTargetContribution, Result, Tone, interpolate, log_line, run_shell_inherited,
};

/// Generic shell-command plugin (`uses = "command"`).
/// Supports one-shot build steps (`reload = "none"`) and supervised daemon processes
/// (`run = "..."` with `reload = "restart"`).
pub struct CommandPlugin;

#[async_trait]
impl DevPlugin for CommandPlugin {
    fn name(&self) -> &str {
        "command"
    }

    fn description(&self) -> &str {
        "Run arbitrary shell build/daemon commands with artifact export"
    }

    async fn resolve_config(&self, ctx: &HookContext) -> Result<ResolvedTargetContribution> {
        let default_artifact =
            opt_str(ctx, "artifact").map(|a| interpolate(a, &ctx.workspace_root, &ctx.artifacts));
        Ok(ResolvedTargetContribution {
            default_artifact,
            ..Default::default()
        })
    }

    async fn build(&self, ctx: &HookContext) -> Result<BuildOutcome> {
        let Some(script) = opt_str(ctx, "build") else {
            return Ok(BuildOutcome {
                artifact: opt_str(ctx, "artifact")
                    .map(|a| interpolate(a, &ctx.workspace_root, &ctx.artifacts)),
                summary: Some("ready".to_string()),
                ..Default::default()
            });
        };

        let cwd = resolve_cwd(ctx);
        let env = resolve_env_map(ctx, &ctx.target.build_env);
        let script = interpolate(script, &ctx.workspace_root, &ctx.artifacts);
        log_line(&ctx.target_id, Tone::Cyan, format!("Running: {script}"));

        let code = run_shell_inherited(&script, &cwd, &env).await?;
        if code != 0 {
            return Err(RanError::Plugin {
                plugin: self.name().to_string(),
                message: format!("command exited with code {code}"),
            });
        }

        let artifact =
            opt_str(ctx, "artifact").map(|a| interpolate(a, &ctx.workspace_root, &ctx.artifacts));
        Ok(BuildOutcome {
            artifact,
            summary: Some("ready".to_string()),
            ..Default::default()
        })
    }

    async fn reload(&self, ctx: &HookContext, _outcome: &BuildOutcome) -> Result<ReloadOutcome> {
        if !ctx.launch_enabled || ctx.target.reload == ReloadStrategy::None {
            return Ok(ReloadOutcome::default());
        }
        let Some(run_cmd) = opt_str(ctx, "run") else {
            return Ok(ReloadOutcome::default());
        };
        let cwd = resolve_cwd(ctx);
        let env = resolve_env_map(ctx, &ctx.target.env);
        let run_cmd = interpolate(run_cmd, &ctx.workspace_root, &ctx.artifacts);
        let pid = ctx
            .supervisor
            .launch(
                &ctx.target_id,
                LaunchSpec {
                    executable: "/bin/sh".into(),
                    args: vec!["-c".to_string(), run_cmd],
                    cwd,
                    env,
                    quiet: ctx.quiet_app,
                },
            )
            .await?;
        log_line(
            &ctx.target_id,
            Tone::Green,
            format!("Started daemon (pid {pid})"),
        );
        Ok(ReloadOutcome::default())
    }
}
