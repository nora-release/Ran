use async_trait::async_trait;
use ran_core::options::{opt_bool, opt_str, resolve_cwd, resolve_env_map};
use ran_core::{
    BuildOutcome, DevPlugin, HookContext, LaunchSpec, RanError, ReloadOutcome,
    ResolvedTargetContribution, Result, interpolate, run_command_for_target, run_shell_for_target,
    stop_matching_processes, terminate_matching_processes,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Convenience constructor for `ran_dev::App::new().plugin(ran_plugin_xcode::xcode_macos())`.
pub fn xcode_macos() -> XcodeMacosPlugin {
    XcodeMacosPlugin
}

/// Builds and supervises a native macOS `.app` via incremental `xcodebuild` (or a custom
/// build script), stopping the app before bundle mutation to preserve macOS TCC grants
/// and launching it directly with injected artifact environment variables.
pub struct XcodeMacosPlugin;

impl XcodeMacosPlugin {
    fn configuration(ctx: &HookContext) -> String {
        opt_str(ctx, "configuration")
            .unwrap_or("UnsignedDebug")
            .to_string()
    }

    fn scheme(ctx: &HookContext) -> String {
        opt_str(ctx, "scheme").unwrap_or("App").to_string()
    }

    fn derived_data(ctx: &HookContext) -> PathBuf {
        let raw = opt_str(ctx, "derived_data").unwrap_or("macos/.build/DerivedData");
        let path = PathBuf::from(interpolate(raw, &ctx.workspace_root, &ctx.artifacts));
        if path.is_absolute() {
            path
        } else {
            ctx.workspace_root.join(path)
        }
    }

    fn app_bundle_path(ctx: &HookContext) -> PathBuf {
        if let Some(explicit) = opt_str(ctx, "app_path") {
            let expanded = interpolate(explicit, &ctx.workspace_root, &ctx.artifacts);
            let p = PathBuf::from(expanded);
            return if p.is_absolute() {
                p
            } else {
                ctx.workspace_root.join(p)
            };
        }
        let app_name = opt_str(ctx, "app_name")
            .map(String::from)
            .unwrap_or_else(|| format!("{}.app", Self::scheme(ctx)));
        Self::derived_data(ctx)
            .join("Build/Products")
            .join(Self::configuration(ctx))
            .join(app_name)
    }

    fn executable_path(ctx: &HookContext) -> PathBuf {
        let app = Self::app_bundle_path(ctx);
        let binary = opt_str(ctx, "executable_name")
            .map(String::from)
            .unwrap_or_else(|| Self::scheme(ctx));
        app.join("Contents/MacOS").join(binary)
    }
}

#[async_trait]
impl DevPlugin for XcodeMacosPlugin {
    fn name(&self) -> &str {
        "xcode-macos"
    }

    fn description(&self) -> &str {
        "Incremental macOS Xcode build with TCC-safe app restart and env injection"
    }

    async fn resolve_config(&self, ctx: &HookContext) -> Result<ResolvedTargetContribution> {
        Ok(ResolvedTargetContribution {
            default_artifact: Some(Self::app_bundle_path(ctx).to_string_lossy().into_owned()),
            ..Default::default()
        })
    }

    async fn before_build(&self, ctx: &HookContext) -> Result<()> {
        ctx.supervisor.stop(&ctx.target_id).await;
        let exe = Self::executable_path(ctx);
        let _ = stop_matching_processes(&exe.to_string_lossy(), None);
        Ok(())
    }

    async fn build(&self, ctx: &HookContext) -> Result<BuildOutcome> {
        let cwd = resolve_cwd(ctx);
        let mut env = resolve_env_map(ctx, &ctx.target.build_env);
        let configuration = Self::configuration(ctx);
        env.entry("BUILD_CONFIGURATION".to_string())
            .or_insert_with(|| configuration.clone());

        if let Some(script) = opt_str(ctx, "build_script") {
            let script = interpolate(script, &ctx.workspace_root, &ctx.artifacts);
            let code =
                run_shell_for_target(&ctx.target_id, &script, &cwd, &env, ctx.verbose).await?;
            if code != 0 {
                return Err(RanError::Plugin {
                    plugin: self.name().to_string(),
                    message: format!("macOS build script exited with code {code}"),
                });
            }
        } else {
            let scheme = Self::scheme(ctx);
            let derived = Self::derived_data(ctx);
            let mut args = Vec::new();
            if let Some(ws) = opt_str(ctx, "workspace") {
                args.push("-workspace".to_string());
                args.push(ctx.workspace_root.join(ws).to_string_lossy().into_owned());
            } else if let Some(proj) = opt_str(ctx, "project") {
                args.push("-project".to_string());
                args.push(ctx.workspace_root.join(proj).to_string_lossy().into_owned());
            } else {
                return Err(RanError::Plugin {
                    plugin: self.name().to_string(),
                    message: "xcode-macos requires `workspace`, `project`, or `build_script`"
                        .to_string(),
                });
            }

            args.extend([
                "-scheme".to_string(),
                scheme,
                "-configuration".to_string(),
                configuration.clone(),
                "-destination".to_string(),
                "platform=macOS".to_string(),
                "-skipPackagePluginValidation".to_string(),
                "-skipMacroValidation".to_string(),
                "-derivedDataPath".to_string(),
                derived.to_string_lossy().into_owned(),
            ]);

            if opt_bool(ctx, "incremental", true) {
                args.push("-onlyUsePackageVersionsFromResolvedFile".to_string());
            }
            if opt_bool(ctx, "quiet", true) {
                args.push("-quiet".to_string());
            }
            args.push("build".to_string());

            let code = run_command_for_target(
                &ctx.target_id,
                "xcodebuild",
                &args,
                &cwd,
                &env,
                ctx.verbose,
            )
            .await?;
            if code != 0 {
                return Err(RanError::Plugin {
                    plugin: self.name().to_string(),
                    message: format!("xcodebuild failed (exit {code})"),
                });
            }

            if opt_bool(ctx, "resign", true) {
                let app = Self::app_bundle_path(ctx);
                let mut sign_args = vec![
                    "--force".to_string(),
                    "--sign".to_string(),
                    ctx.sign_identity.clone(),
                    "--timestamp=none".to_string(),
                ];
                if let Some(ent) = opt_str(ctx, "entitlements") {
                    let ent_path = ctx.workspace_root.join(ent);
                    if ent_path.is_file() {
                        sign_args.push("--entitlements".to_string());
                        sign_args.push(ent_path.to_string_lossy().into_owned());
                    }
                }
                sign_args.push(app.to_string_lossy().into_owned());
                let sign_code = run_command_for_target(
                    &ctx.target_id,
                    "codesign",
                    &sign_args,
                    &cwd,
                    &BTreeMap::new(),
                    ctx.verbose,
                )
                .await?;
                if sign_code != 0 {
                    return Err(RanError::Plugin {
                        plugin: self.name().to_string(),
                        message: format!("codesign failed (exit {sign_code})"),
                    });
                }
            }
        }

        Ok(BuildOutcome {
            artifact: Some(Self::app_bundle_path(ctx).to_string_lossy().into_owned()),
            summary: Some(format!("{}.app built", Self::scheme(ctx))),
            ..Default::default()
        })
    }

    async fn reload(&self, ctx: &HookContext, _outcome: &BuildOutcome) -> Result<ReloadOutcome> {
        if !ctx.launch_enabled {
            return Ok(ReloadOutcome::default());
        }
        let exe = Self::executable_path(ctx);
        let env = resolve_env_map(ctx, &ctx.target.env);
        let pid = ctx
            .supervisor
            .launch(
                &ctx.target_id,
                LaunchSpec {
                    executable: exe,
                    args: Vec::new(),
                    cwd: ctx.workspace_root.clone(),
                    env,
                    quiet: ctx.quiet_app,
                },
            )
            .await?;
        Ok(ReloadOutcome {
            summary: Some(format!("running · pid {pid}")),
        })
    }

    async fn teardown(&self, ctx: &HookContext) -> Result<()> {
        ctx.supervisor.stop(&ctx.target_id).await;
        let exe = Self::executable_path(ctx);
        let _ = terminate_matching_processes(&exe.to_string_lossy(), None);
        Ok(())
    }
}
