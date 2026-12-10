use crate::error::{RanError, Result};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_NAME: &str = "ran.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RanConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub dev: DevSettings,
    #[serde(default)]
    pub plugins: IndexMap<String, ExternalPluginSpec>,
    #[serde(default)]
    pub targets: IndexMap<String, TargetConfig>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevSettings {
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_ignores")]
    pub ignore: Vec<String>,
}

impl Default for DevSettings {
    fn default() -> Self {
        Self {
            debounce_ms: default_debounce_ms(),
            ignore: default_ignores(),
        }
    }
}

fn default_debounce_ms() -> u64 {
    250
}

pub fn default_ignores() -> Vec<String> {
    vec![
        ".git".to_string(),
        ".build".to_string(),
        "target".to_string(),
        "DerivedData".to_string(),
        "node_modules".to_string(),
        ".ran".to_string(),
        ".DS_Store".to_string(),
        "*.swp".to_string(),
        "*.swo".to_string(),
        "*.tmp".to_string(),
        "*.xcresult".to_string(),
        "*.profraw".to_string(),
        "xcuserdata".to_string(),
        "__pycache__".to_string(),
    ]
}

/// Declares an external plugin executable speaking the `ran` JSON-RPC stdio protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPluginSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Whether a change to a target's watched files restarts its running process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    /// Rebuild, then restart the process (or reload it however its plugin does).
    #[default]
    OnChange,
    /// Rebuild only and leave a running process alone, for servers that reload
    /// themselves (Vite, `uvicorn --reload`, Spring Boot devtools). The process is
    /// still started when it is not running, and its hotkey still restarts it.
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ReloadStrategy {
    #[default]
    Auto,
    Hotswap,
    Restart,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetConfig {
    /// Plugin name (built-in like `xcode-macos`, `rust-hotswap`, `swift-cli`, `command`,
    /// or an external plugin declared under `[plugins]`).
    pub uses: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub watch: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub build_env: BTreeMap<String, String>,
    #[serde(default)]
    pub reload: ReloadStrategy,
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Optional single-character interactive hotkey in the `ran` console.
    #[serde(default)]
    pub hotkey: Option<String>,
    /// Lines a supervised app or daemon prints that the console leaves out: any
    /// line containing one of these strings, such as a system framework's noise.
    #[serde(default)]
    pub log_ignore: Vec<String>,
    /// Plugin-specific options passed verbatim to the target's plugin.
    #[serde(flatten)]
    pub options: toml::map::Map<String, toml::Value>,
}

impl RanConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|source| RanError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&content, path)
    }

    pub fn parse(content: &str, path: &Path) -> Result<Self> {
        let config: Self = toml::from_str(content).map_err(|source| RanError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(RanError::InvalidConfig(format!(
                "unsupported config version {} (expected 1)",
                self.version
            )));
        }
        if self.targets.is_empty() {
            return Err(RanError::InvalidConfig(
                "ran.toml must define at least one target under [targets.<id>]".to_string(),
            ));
        }
        for (id, target) in &self.targets {
            if let Some(hotkey) = &target.hotkey
                && hotkey.chars().count() != 1
            {
                return Err(RanError::InvalidConfig(format!(
                    "target '{id}' hotkey must be a single character, got '{hotkey}'"
                )));
            }
            for dep in &target.depends_on {
                if !self.targets.contains_key(dep) {
                    return Err(RanError::UnknownDependency {
                        target: id.clone(),
                        dependency: dep.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn discover(start_dir: &Path) -> Result<PathBuf> {
        let mut current = start_dir
            .canonicalize()
            .unwrap_or_else(|_| start_dir.to_path_buf());
        loop {
            let candidate = current.join(DEFAULT_CONFIG_NAME);
            if candidate.is_file() {
                return Ok(candidate);
            }
            if !current.pop() {
                return Err(RanError::ConfigNotFound(start_dir.to_path_buf()));
            }
        }
    }
}

/// Interpolates `${workspace}`, `${env.KEY}`, and `${targets.<id>.artifact}` placeholders.
pub fn interpolate(
    template: &str,
    workspace_root: &Path,
    artifacts: &BTreeMap<String, String>,
) -> String {
    let mut output = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && let Some(end_offset) = template[i + 2..].find('}')
        {
            let expr = &template[i + 2..i + 2 + end_offset];
            if let Some(replacement) = resolve_expr(expr, workspace_root, artifacts) {
                output.push_str(&replacement);
            } else {
                output.push_str(&template[i..i + 3 + end_offset]);
            }
            i += 3 + end_offset;
            continue;
        }
        let ch = template[i..].chars().next().unwrap_or_default();
        output.push(ch);
        i += ch.len_utf8();
    }

    output
}

fn resolve_expr(
    expr: &str,
    workspace_root: &Path,
    artifacts: &BTreeMap<String, String>,
) -> Option<String> {
    if expr == "workspace" {
        return Some(workspace_root.to_string_lossy().into_owned());
    }
    if let Some(var) = expr.strip_prefix("env.") {
        return std::env::var(var).ok();
    }
    if let Some(rest) = expr.strip_prefix("targets.")
        && let Some(target_id) = rest.strip_suffix(".artifact")
    {
        return artifacts.get(target_id).cloned();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_config_and_interpolates_placeholders() {
        let raw = r#"
version = 1

[targets.runtime]
uses = "rust-hotswap"
package = "demo-bridge"
watch = ["packages/runtime/**"]
hotkey = "r"

[targets.macos]
uses = "xcode-macos"
depends_on = ["runtime"]
watch = ["macos/**"]
env = { RUNTIME = "${targets.runtime.artifact}", ROOT = "${workspace}" }
"#;
        let cfg = RanConfig::parse(raw, Path::new("ran.toml")).unwrap();
        assert_eq!(cfg.targets.len(), 2);
        assert_eq!(cfg.dev.debounce_ms, 250);

        let mut artifacts = BTreeMap::new();
        artifacts.insert(
            "runtime".to_string(),
            "/tmp/dev/current/runtime-host".to_string(),
        );
        let resolved = interpolate(
            "${targets.runtime.artifact}@${workspace}",
            Path::new("/repo"),
            &artifacts,
        );
        assert_eq!(resolved, "/tmp/dev/current/runtime-host@/repo");
    }

    #[test]
    fn rejects_unknown_dependency() {
        let raw = r#"
[targets.app]
uses = "command"
depends_on = ["missing"]
"#;
        let err = RanConfig::parse(raw, Path::new("ran.toml")).unwrap_err();
        assert!(matches!(err, RanError::UnknownDependency { .. }));
    }
}
