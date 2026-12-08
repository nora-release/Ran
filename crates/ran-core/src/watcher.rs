use crate::error::{RanError, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// Computes the minimal set of filesystem watch roots from a list of glob patterns.
/// Single files are watched via their parent directory (non-recursively) so atomic
/// editor renames never detach the watcher.
pub fn derive_watch_roots(
    workspace_root: &Path,
    patterns: &[String],
) -> Vec<(PathBuf, RecursiveMode)> {
    let mut recursive_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut non_recursive_roots: BTreeSet<PathBuf> = BTreeSet::new();

    for raw in patterns {
        let normalized = raw.replace('\\', "/").trim_start_matches("./").to_string();
        let (prefix, is_recursive) = split_glob_prefix(&normalized);
        let candidate = if prefix.is_empty() {
            workspace_root.to_path_buf()
        } else {
            workspace_root.join(prefix)
        };

        if !candidate.exists() {
            continue;
        }

        if candidate.is_file() {
            if let Some(parent) = candidate.parent() {
                non_recursive_roots.insert(parent.to_path_buf());
            }
        } else if is_recursive {
            recursive_roots.insert(candidate);
        } else {
            non_recursive_roots.insert(candidate);
        }
    }

    // Prune recursive roots already covered by an ancestor recursive root.
    let mut minimal_recursive: Vec<PathBuf> = Vec::new();
    for dir in recursive_roots {
        if minimal_recursive
            .iter()
            .any(|parent| dir.starts_with(parent))
        {
            continue;
        }
        minimal_recursive.push(dir);
    }

    let mut result: Vec<(PathBuf, RecursiveMode)> = minimal_recursive
        .iter()
        .cloned()
        .map(|d| (d, RecursiveMode::Recursive))
        .collect();

    for dir in non_recursive_roots {
        if minimal_recursive
            .iter()
            .any(|parent| dir.starts_with(parent))
        {
            continue;
        }
        result.push((dir, RecursiveMode::NonRecursive));
    }

    result
}

fn split_glob_prefix(pattern: &str) -> (String, bool) {
    let mut static_segments = Vec::new();
    let mut saw_glob = false;

    for segment in pattern.split('/') {
        if segment.contains('*')
            || segment.contains('?')
            || segment.contains('{')
            || segment.contains('[')
        {
            saw_glob = true;
            break;
        }
        if !segment.is_empty() {
            static_segments.push(segment);
        }
    }

    let is_recursive = pattern.contains("**") || saw_glob;
    (static_segments.join("/"), is_recursive)
}

pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
}

impl WorkspaceWatcher {
    pub fn start(
        workspace_root: PathBuf,
        patterns: &[String],
    ) -> Result<(Self, mpsc::UnboundedReceiver<String>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let canonical_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.clone());
        let root_for_cb = canonical_root.clone();
        let raw_root_for_cb = workspace_root.clone();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            match event.kind {
                EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) => {}
                _ => return,
            }
            for path in event.paths {
                let rel = path
                    .strip_prefix(&root_for_cb)
                    .or_else(|_| path.strip_prefix(&raw_root_for_cb));
                if let Ok(rel_path) = rel {
                    let normalized = rel_path.to_string_lossy().replace('\\', "/");
                    if !normalized.is_empty() {
                        let _ = tx.send(normalized);
                    }
                }
            }
        })
        .map_err(|err| RanError::Watcher(err.to_string()))?;

        let roots = derive_watch_roots(&canonical_root, patterns);
        for (dir, mode) in roots {
            watcher
                .watch(&dir, mode)
                .map_err(|err| RanError::Watcher(format!("{}: {err}", dir.display())))?;
        }

        Ok((Self { _watcher: watcher }, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_glob_prefixes_cleanly() {
        assert_eq!(
            split_glob_prefix("packages/runtime/**"),
            ("packages/runtime".to_string(), true)
        );
        assert_eq!(
            split_glob_prefix("Cargo.toml"),
            ("Cargo.toml".to_string(), false)
        );
        assert_eq!(
            split_glob_prefix("packages/{theme,icones}/Sources/**"),
            ("packages".to_string(), true)
        );
    }

    #[tokio::test]
    async fn watches_recursive_subdir_alongside_non_recursive_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let src_dir = root.join("packages/runtime/agent/src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let target_file = src_dir.join("lib.rs");
        std::fs::write(&target_file, "// v1\n").unwrap();

        let patterns = vec!["Cargo.toml".to_string(), "packages/runtime/**".to_string()];
        let (_watcher, mut rx) = WorkspaceWatcher::start(root.clone(), &patterns).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        std::fs::write(&target_file, "// v2\n").unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_lib = false;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(path)) if path == "packages/runtime/agent/src/lib.rs" => {
                    saw_lib = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(
            saw_lib,
            "expected event for packages/runtime/agent/src/lib.rs"
        );
    }
}
