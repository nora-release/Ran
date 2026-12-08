use crate::config::TargetConfig;
use crate::error::{RanError, Result};
use crate::process::ProcessSupervisor;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Runtime context passed into plugin lifecycle hooks.
#[derive(Clone)]
pub struct HookContext {
    pub workspace_root: PathBuf,
    pub target_id: String,
    pub target: TargetConfig,
    pub sign_identity: String,
    pub artifacts: BTreeMap<String, String>,
    pub launch_enabled: bool,
    pub quiet_app: bool,
    pub verbose: bool,
    pub changed_files: Vec<String>,
    pub change_flags: BTreeMap<String, String>,
    pub supervisor: ProcessSupervisor,
}

/// Optional config contributions returned by `resolve_config` (analogous to Vite's `config`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolvedTargetContribution {
    #[serde(default)]
    pub extra_watch: Vec<String>,
    #[serde(default)]
    pub extra_ignore: Vec<String>,
    #[serde(default)]
    pub default_artifact: Option<String>,
}

/// Optional plugin-defined change classification for a matched file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeHint {
    #[serde(default = "default_true")]
    pub matched: bool,
    #[serde(default)]
    pub flags: BTreeMap<String, String>,
}

impl Default for ChangeHint {
    fn default() -> Self {
        Self {
            matched: true,
            flags: BTreeMap::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

/// Result returned by a plugin's `build` hook.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildOutcome {
    /// Primary artifact path (e.g., `macos/.build/dev-runtime/current/nora-runtime-host`
    /// or `cli/.build/bin/debug/nora`), exposed to sibling targets via `${targets.<id>.artifact}`.
    #[serde(default)]
    pub artifact: Option<String>,
    /// Optional human-readable summary shown in the terminal log.
    #[serde(default)]
    pub summary: Option<String>,
    /// Extra metadata passed directly to `reload`.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Result returned by a plugin's `reload` hook.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReloadOutcome {
    #[serde(default)]
    pub summary: Option<String>,
}

/// Vite-inspired plugin contract for `ran`.
///
/// Built-in plugins implement this trait directly in Rust; external plugins implement
/// the same hooks over newline-delimited JSON-RPC via `ExternalPlugin`.
#[async_trait]
pub trait DevPlugin: Send + Sync {
    /// Unique plugin identifier referenced by `uses = "<name>"` in `ran.toml`.
    fn name(&self) -> &str;

    /// Short description displayed by `ran plugins`.
    fn description(&self) -> &str;

    /// Called once during startup to contribute default watch globs or artifact paths.
    async fn resolve_config(&self, _ctx: &HookContext) -> Result<ResolvedTargetContribution> {
        Ok(ResolvedTargetContribution::default())
    }

    /// Optional fine-grained file classification hook (e.g., detecting syntax crate changes).
    fn classify_change(&self, _rel_path: &str, _target: &TargetConfig) -> ChangeHint {
        ChangeHint::default()
    }

    /// Runs right before `build` (e.g., gracefully stopping a running `.app` before writing its bundle).
    async fn before_build(&self, _ctx: &HookContext) -> Result<()> {
        Ok(())
    }

    /// Runs the incremental build step and returns produced artifacts.
    async fn build(&self, ctx: &HookContext) -> Result<BuildOutcome>;

    /// Applies the new build (`hotswap`, `restart`, or `none`).
    async fn reload(&self, _ctx: &HookContext, _outcome: &BuildOutcome) -> Result<ReloadOutcome> {
        Ok(ReloadOutcome::default())
    }

    /// Called on graceful shutdown (`Ctrl+C` / `q`) to clean up plugin-owned resources.
    async fn teardown(&self, _ctx: &HookContext) -> Result<()> {
        Ok(())
    }
}

/// Registry holding both built-in Rust plugins and external JSON-RPC plugins.
#[derive(Default)]
pub struct PluginRegistry {
    plugins: BTreeMap<String, Arc<dyn DevPlugin>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<P: DevPlugin + 'static>(&mut self, plugin: P) {
        self.plugins
            .insert(plugin.name().to_string(), Arc::new(plugin));
    }

    pub fn register_arc(&mut self, name: impl Into<String>, plugin: Arc<dyn DevPlugin>) {
        self.plugins.insert(name.into(), plugin);
    }

    pub fn get(&self, name: &str) -> Result<Arc<dyn DevPlugin>> {
        self.plugins
            .get(name)
            .cloned()
            .ok_or_else(|| RanError::UnknownPlugin(name.to_string()))
    }

    pub fn list(&self) -> Vec<(&str, &str)> {
        self.plugins
            .values()
            .map(|p| (p.name(), p.description()))
            .collect()
    }
}
