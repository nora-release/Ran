use crate::config::RanConfig;
use crate::error::{RanError, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use indexmap::IndexSet;
use std::collections::{BTreeMap, BTreeSet};

/// Dependency graph and execution wave planner for `ran` targets.
#[derive(Debug, Clone)]
pub struct TargetGraph {
    /// Ordered subset of active targets (including transitive dependencies).
    active_targets: Vec<String>,
    dependencies: BTreeMap<String, Vec<String>>,
    /// Topological waves where targets in the same wave can build in parallel.
    startup_waves: Vec<Vec<String>>,
}

impl TargetGraph {
    pub fn build(config: &RanConfig, only: Option<&[String]>) -> Result<Self> {
        let selected = resolve_active_targets(config, only)?;
        let mut dependencies = BTreeMap::new();
        for id in &selected {
            let deps = config
                .targets
                .get(id)
                .map(|t| {
                    t.depends_on
                        .iter()
                        .filter(|d| selected.contains(*d))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            dependencies.insert(id.clone(), deps);
        }

        let startup_waves = compute_waves(&selected, &dependencies)?;
        Ok(Self {
            active_targets: selected.into_iter().collect(),
            dependencies,
            startup_waves,
        })
    }

    pub fn active_targets(&self) -> &[String] {
        &self.active_targets
    }

    pub fn startup_waves(&self) -> &[Vec<String>] {
        &self.startup_waves
    }

    /// Computes parallel build waves for a subset of changed targets.
    /// Does not pull in unrelated targets, while respecting relative dependency order
    /// among the targets in `changed`.
    pub fn waves_for_subset(&self, changed: &BTreeSet<String>) -> Vec<Vec<String>> {
        let subset: IndexSet<String> = self
            .active_targets
            .iter()
            .filter(|id| changed.contains(*id))
            .cloned()
            .collect();
        if subset.is_empty() {
            return Vec::new();
        }
        let mut sub_deps = BTreeMap::new();
        for id in &subset {
            let deps = self
                .dependencies
                .get(id)
                .map(|list| {
                    list.iter()
                        .filter(|d| subset.contains(*d))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            sub_deps.insert(id.clone(), deps);
        }
        compute_waves(&subset, &sub_deps).unwrap_or_default()
    }
}

fn resolve_active_targets(config: &RanConfig, only: Option<&[String]>) -> Result<IndexSet<String>> {
    let Some(requested) = only else {
        return Ok(config.targets.keys().cloned().collect());
    };
    if requested.is_empty() {
        return Ok(config.targets.keys().cloned().collect());
    }

    let mut active = IndexSet::new();
    let mut stack = Vec::new();
    for id in requested {
        if !config.targets.contains_key(id) {
            return Err(RanError::UnknownTarget(id.clone()));
        }
        stack.push(id.clone());
    }

    while let Some(id) = stack.pop() {
        if active.contains(&id) {
            continue;
        }
        if let Some(target) = config.targets.get(&id) {
            for dep in &target.depends_on {
                if !active.contains(dep) {
                    stack.push(dep.clone());
                }
            }
        }
        active.insert(id);
    }

    // Preserve declaration order from ran.toml for deterministic logs.
    Ok(config
        .targets
        .keys()
        .filter(|id| active.contains(*id))
        .cloned()
        .collect())
}

fn compute_waves(
    nodes: &IndexSet<String>,
    dependencies: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<Vec<String>>> {
    let mut remaining: IndexSet<String> = nodes.clone();
    let mut completed: BTreeSet<String> = BTreeSet::new();
    let mut waves = Vec::new();

    while !remaining.is_empty() {
        let mut wave = Vec::new();
        for id in &remaining {
            let ready = dependencies
                .get(id)
                .map(|deps| deps.iter().all(|d| completed.contains(d)))
                .unwrap_or(true);
            if ready {
                wave.push(id.clone());
            }
        }
        if wave.is_empty() {
            let stuck = remaining.iter().next().cloned().unwrap_or_default();
            return Err(RanError::DependencyCycle(stuck));
        }
        for id in &wave {
            remaining.shift_remove(id);
            completed.insert(id.clone());
        }
        waves.push(wave);
    }

    Ok(waves)
}

/// Compiled glob matcher for ignore rules and target watch patterns.
#[derive(Debug, Clone)]
pub struct PathMatcher {
    set: GlobSet,
}

impl PathMatcher {
    pub fn compile(patterns: &[String]) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        for raw in patterns {
            let pattern = normalize_glob(raw);
            let glob = Glob::new(&pattern).map_err(|source| RanError::InvalidGlob {
                pattern: raw.clone(),
                source: Box::new(source),
            })?;
            builder.add(glob);
        }
        let set = builder.build().map_err(|source| RanError::InvalidGlob {
            pattern: patterns.join(", "),
            source: Box::new(source),
        })?;
        Ok(Self { set })
    }

    pub fn is_match(&self, normalized_rel_path: &str) -> bool {
        if self.set.is_match(normalized_rel_path) {
            return true;
        }
        // Also match segment-level ignores like `.git` or `.DS_Store`.
        for segment in normalized_rel_path.split('/') {
            if self.set.is_match(segment) {
                return true;
            }
        }
        false
    }
}

fn normalize_glob(pattern: &str) -> String {
    pattern
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn computes_parallel_waves_respecting_dependencies() {
        let raw = r#"
[targets.ghostty]
uses = "command"

[targets.runtime]
uses = "rust-hotswap"

[targets.macos]
uses = "xcode-macos"
depends_on = ["ghostty", "runtime"]

[targets.cli]
uses = "swift-cli"
depends_on = ["runtime"]
"#;
        let cfg = RanConfig::parse(raw, Path::new("ran.toml")).unwrap();
        let graph = TargetGraph::build(&cfg, None).unwrap();
        assert_eq!(
            graph.startup_waves(),
            &[
                vec!["ghostty".to_string(), "runtime".to_string()],
                vec!["macos".to_string(), "cli".to_string()],
            ]
        );

        let subset = BTreeSet::from(["cli".to_string(), "runtime".to_string()]);
        assert_eq!(
            graph.waves_for_subset(&subset),
            vec![vec!["runtime".to_string()], vec!["cli".to_string()]]
        );
    }

    #[test]
    fn detects_dependency_cycles() {
        let raw = r#"
[targets.a]
uses = "command"
depends_on = ["b"]

[targets.b]
uses = "command"
depends_on = ["a"]
"#;
        let cfg = RanConfig::parse(raw, Path::new("ran.toml")).unwrap();
        let err = TargetGraph::build(&cfg, None).unwrap_err();
        assert!(matches!(err, RanError::DependencyCycle(_)));
    }

    #[test]
    fn only_filter_includes_transitive_dependencies() {
        let raw = r#"
[targets.runtime]
uses = "rust-hotswap"

[targets.macos]
uses = "xcode-macos"
depends_on = ["runtime"]

[targets.cli]
uses = "swift-cli"
depends_on = ["runtime"]
"#;
        let cfg = RanConfig::parse(raw, Path::new("ran.toml")).unwrap();
        let graph = TargetGraph::build(&cfg, Some(&["cli".to_string()])).unwrap();
        assert_eq!(
            graph.active_targets(),
            &["runtime".to_string(), "cli".to_string()]
        );
    }
}
