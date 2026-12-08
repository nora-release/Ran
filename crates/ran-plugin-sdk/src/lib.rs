//! Lightweight SDK for authoring external `ran` plugins in Rust.
//!
//! External plugins are normal executables declared under `[plugins.<name>]` in `ran.toml`.
//! `ran` invokes them with a single JSON-RPC request line on stdin and reads a single JSON
//! response line from stdout.

use ran_core::{
    BuildOutcome, PluginRpcRequest, PluginRpcResponse, ReloadOutcome, ResolvedTargetContribution,
};
use serde_json::Value;
use std::io::{self, BufRead, Write};

pub trait ExternalDevPlugin {
    fn resolve_config(
        &self,
        _req: &PluginRpcRequest,
    ) -> Result<ResolvedTargetContribution, String> {
        Ok(ResolvedTargetContribution::default())
    }

    fn before_build(&self, _req: &PluginRpcRequest) -> Result<(), String> {
        Ok(())
    }

    fn build(&self, req: &PluginRpcRequest) -> Result<BuildOutcome, String>;

    fn reload(
        &self,
        _req: &PluginRpcRequest,
        _outcome: &BuildOutcome,
    ) -> Result<ReloadOutcome, String> {
        Ok(ReloadOutcome::default())
    }

    fn teardown(&self, _req: &PluginRpcRequest) -> Result<(), String> {
        Ok(())
    }
}

/// Reads one `PluginRpcRequest` JSON line from stdin, dispatches it to `plugin`,
/// and writes the corresponding `PluginRpcResponse` JSON line to stdout.
pub fn serve<P: ExternalDevPlugin>(plugin: &P) -> io::Result<()> {
    let stdin = io::stdin();
    let mut line = String::new();
    stdin.lock().read_line(&mut line)?;
    if line.trim().is_empty() {
        return Ok(());
    }

    let response = match serde_json::from_str::<PluginRpcRequest>(line.trim()) {
        Ok(req) => dispatch(plugin, &req),
        Err(err) => PluginRpcResponse {
            ok: false,
            error: Some(format!("invalid plugin rpc request: {err}")),
            payload: Value::Null,
        },
    };

    let mut stdout = io::stdout().lock();
    let encoded = serde_json::to_string(&response).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"failed to encode plugin response","payload":null}"#.to_string()
    });
    writeln!(stdout, "{encoded}")?;
    stdout.flush()
}

fn dispatch<P: ExternalDevPlugin>(plugin: &P, req: &PluginRpcRequest) -> PluginRpcResponse {
    let result: Result<Value, String> = match req.hook.as_str() {
        "resolve_config" => plugin
            .resolve_config(req)
            .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string())),
        "before_build" => plugin.before_build(req).map(|()| Value::Null),
        "build" => plugin
            .build(req)
            .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string())),
        "reload" => {
            let outcome = req.build_outcome.clone().unwrap_or_default();
            plugin
                .reload(req, &outcome)
                .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
        }
        "teardown" => plugin.teardown(req).map(|()| Value::Null),
        other => Err(format!("unknown hook '{other}'")),
    };

    match result {
        Ok(payload) => PluginRpcResponse {
            ok: true,
            error: None,
            payload,
        },
        Err(error) => PluginRpcResponse {
            ok: false,
            error: Some(error),
            payload: Value::Null,
        },
    }
}
