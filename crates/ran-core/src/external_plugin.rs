use crate::config::{ExternalPluginSpec, TargetConfig};
use crate::error::{RanError, Result};
use crate::plugin::{
    BuildOutcome, DevPlugin, HookContext, ReloadOutcome, ResolvedTargetContribution,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Wire request sent to an external plugin over stdin as one JSON line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRpcRequest {
    pub hook: String,
    pub workspace_root: PathBuf,
    pub target_id: String,
    pub target: TargetConfig,
    pub sign_identity: String,
    pub artifacts: BTreeMap<String, String>,
    pub launch_enabled: bool,
    pub quiet_app: bool,
    pub changed_files: Vec<String>,
    pub change_flags: BTreeMap<String, String>,
    #[serde(default)]
    pub build_outcome: Option<BuildOutcome>,
}

/// Wire response returned by an external plugin on stdout as one JSON line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRpcResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

/// Adapter that executes any external command speaking `ran`'s JSON-RPC stdio protocol
/// as a first-class `DevPlugin`. Plugins can be written in Rust, Swift, TypeScript,
/// Python, or Shell without ABI coupling.
pub struct ExternalPlugin {
    name: String,
    description: String,
    spec: ExternalPluginSpec,
}

impl ExternalPlugin {
    pub fn new(name: String, spec: ExternalPluginSpec) -> Self {
        let description = format!("External plugin ({})", spec.command);
        Self {
            name,
            description,
            spec,
        }
    }

    async fn invoke(&self, request: &PluginRpcRequest) -> Result<Value> {
        let mut cmd = Command::new(&self.spec.command);
        cmd.args(&self.spec.args)
            .current_dir(&request.workspace_root)
            .envs(&self.spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd.spawn().map_err(|err| RanError::Plugin {
            plugin: self.name.clone(),
            message: format!("failed to spawn '{}': {err}", self.spec.command),
        })?;

        let mut payload = serde_json::to_string(request).map_err(|err| RanError::Plugin {
            plugin: self.name.clone(),
            message: format!("failed to serialize rpc request: {err}"),
        })?;
        payload.push('\n');

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.shutdown().await?;
        }

        let stdout = child.stdout.take().ok_or_else(|| RanError::Plugin {
            plugin: self.name.clone(),
            message: "plugin stdout unavailable".to_string(),
        })?;

        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).await?;

        let status = child.wait().await?;
        if line.trim().is_empty() {
            if status.success() {
                return Ok(Value::Null);
            }
            return Err(RanError::Plugin {
                plugin: self.name.clone(),
                message: format!("hook '{}' exited with status {status}", request.hook),
            });
        }

        let response: PluginRpcResponse =
            serde_json::from_str(line.trim()).map_err(|err| RanError::Plugin {
                plugin: self.name.clone(),
                message: format!("invalid JSON-RPC response from plugin: {err}"),
            })?;

        if !response.ok {
            return Err(RanError::Plugin {
                plugin: self.name.clone(),
                message: response
                    .error
                    .unwrap_or_else(|| format!("hook '{}' failed", request.hook)),
            });
        }

        Ok(response.payload)
    }

    fn request_for(
        ctx: &HookContext,
        hook: &str,
        build_outcome: Option<BuildOutcome>,
    ) -> PluginRpcRequest {
        PluginRpcRequest {
            hook: hook.to_string(),
            workspace_root: ctx.workspace_root.clone(),
            target_id: ctx.target_id.clone(),
            target: ctx.target.clone(),
            sign_identity: ctx.sign_identity.clone(),
            artifacts: ctx.artifacts.clone(),
            launch_enabled: ctx.launch_enabled,
            quiet_app: ctx.quiet_app,
            changed_files: ctx.changed_files.clone(),
            change_flags: ctx.change_flags.clone(),
            build_outcome,
        }
    }
}

#[async_trait]
impl DevPlugin for ExternalPlugin {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    async fn resolve_config(&self, ctx: &HookContext) -> Result<ResolvedTargetContribution> {
        let req = Self::request_for(ctx, "resolve_config", None);
        let val = self.invoke(&req).await?;
        if val.is_null() {
            return Ok(ResolvedTargetContribution::default());
        }
        serde_json::from_value(val).map_err(|err| RanError::Plugin {
            plugin: self.name.clone(),
            message: format!("invalid resolve_config payload: {err}"),
        })
    }

    async fn before_build(&self, ctx: &HookContext) -> Result<()> {
        let req = Self::request_for(ctx, "before_build", None);
        let _ = self.invoke(&req).await?;
        Ok(())
    }

    async fn build(&self, ctx: &HookContext) -> Result<BuildOutcome> {
        let req = Self::request_for(ctx, "build", None);
        let val = self.invoke(&req).await?;
        if val.is_null() {
            return Ok(BuildOutcome::default());
        }
        serde_json::from_value(val).map_err(|err| RanError::Plugin {
            plugin: self.name.clone(),
            message: format!("invalid build payload: {err}"),
        })
    }

    async fn reload(&self, ctx: &HookContext, outcome: &BuildOutcome) -> Result<ReloadOutcome> {
        let req = Self::request_for(ctx, "reload", Some(outcome.clone()));
        let val = self.invoke(&req).await?;
        if val.is_null() {
            return Ok(ReloadOutcome::default());
        }
        serde_json::from_value(val).map_err(|err| RanError::Plugin {
            plugin: self.name.clone(),
            message: format!("invalid reload payload: {err}"),
        })
    }

    async fn teardown(&self, ctx: &HookContext) -> Result<()> {
        let req = Self::request_for(ctx, "teardown", None);
        let _ = self.invoke(&req).await?;
        Ok(())
    }
}
