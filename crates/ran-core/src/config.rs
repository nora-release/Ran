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
    /// The shell `build` and `run` scripts run in: a program and its arguments, the
    /// script appended last. Defaults to `/bin/sh -c` on Unix and `cmd /D /S /C` on
    /// Windows; e.g. `["pwsh", "-NoProfile", "-Command"]` or `["bash", "-c"]`.
    #[serde(default)]
    pub shell: Option<Vec<String>>,
}

impl Default for DevSettings {
    fn default() -> Self {
        Self {
            debounce_ms: default_debounce_ms(),
            ignore: default_ignores(),
            shell: None,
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

/// How ran tells that a started target is ready, so targets that depend on it wait for it.
/// Exactly one of `http`, `tcp` or `log` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyProbe {
    /// An `http://` URL that answers with a 2xx status once the target is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<String>,
    /// A `host:port` that accepts connections once the target is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<String>,
    /// Text the target's output contains once it is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// How long to wait before giving up.
    #[serde(default = "ReadyProbe::default_timeout_ms")]
    pub timeout_ms: u64,
    /// How long to wait between `http` and `tcp` attempts.
    #[serde(default = "ReadyProbe::default_interval_ms")]
    pub interval_ms: u64,
}

impl ReadyProbe {
    fn default_timeout_ms() -> u64 {
        60_000
    }

    fn default_interval_ms() -> u64 {
        250
    }

    fn validate(&self, target: &str) -> Result<()> {
        let kinds = [&self.http, &self.tcp, &self.log]
            .iter()
            .filter(|kind| kind.is_some())
            .count();
        if kinds != 1 {
            return Err(RanError::InvalidConfig(format!(
                "target '{target}' ready needs exactly one of http, tcp or log"
            )));
        }
        if let Some(url) = &self.http
            && !url.starts_with("http://")
        {
            return Err(RanError::InvalidConfig(format!(
                "target '{target}' ready.http must be an http:// URL, got '{url}'"
            )));
        }
        if let Some(addr) = &self.tcp
            && !addr
                .rsplit_once(':')
                .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
        {
            return Err(RanError::InvalidConfig(format!(
                "target '{target}' ready.tcp must be host:port, got '{addr}'"
            )));
        }
        if self.log.as_deref() == Some("") {
            return Err(RanError::InvalidConfig(format!(
                "target '{target}' ready.log must not be empty"
            )));
        }
        Ok(())
    }

    /// What the probe waits for, for the console.
    pub fn describe(&self) -> String {
        match (&self.http, &self.tcp, &self.log) {
            (Some(url), _, _) => url.clone(),
            (_, Some(addr), _) => format!("tcp {addr}"),
            (_, _, Some(text)) => format!("log \"{text}\""),
            _ => "ready".to_string(),
        }
    }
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
    /// still started when it is not running, and pressing `r` in its tab still restarts it.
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
    /// When set, the target counts as started (and its dependents start) only once this passes.
    #[serde(default)]
    pub ready: Option<ReadyProbe>,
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
            source: Box::new(source),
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
        if self
            .dev
            .shell
            .as_ref()
            .is_some_and(|shell| shell.is_empty())
        {
            return Err(RanError::InvalidConfig(
                "[dev] shell needs at least a program, e.g. [\"bash\", \"-c\"]".to_string(),
            ));
        }
        for (id, target) in &self.targets {
            if target.options.contains_key("hotkey") {
                return Err(RanError::InvalidConfig(format!(
                    "target '{id}': `hotkey` is no longer supported; delete it and press `r` \
                     in the target's tab of the log viewer to reload it"
                )));
            }
            if let Some(ready) = &target.ready {
                ready.validate(id)?;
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
    fn a_leftover_hotkey_is_rejected_with_a_hint() {
        let raw = r#"
version = 1

[targets.web]
uses = "command"
run = "pnpm dev"
hotkey = "w"
"#;
        let err = RanConfig::parse(raw, Path::new("ran.toml")).unwrap_err();
        assert!(err.to_string().contains("press `r`"), "{err}");
    }

    #[test]
    fn parses_valid_config_and_interpolates_placeholders() {
        let raw = r#"
version = 1

[targets.runtime]
uses = "rust-hotswap"
package = "demo-bridge"
watch = ["packages/runtime/**"]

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
