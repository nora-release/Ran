use crate::config::interpolate;
use crate::plugin::HookContext;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub fn opt_str<'a>(ctx: &'a HookContext, key: &str) -> Option<&'a str> {
    ctx.target.options.get(key).and_then(|v| v.as_str())
}

pub fn opt_bool(ctx: &HookContext, key: &str, default: bool) -> bool {
    ctx.target
        .options
        .get(key)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

pub fn opt_usize(ctx: &HookContext, key: &str, default: usize) -> usize {
    ctx.target
        .options
        .get(key)
        .and_then(|v| v.as_integer())
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(default)
}

pub fn opt_string_list(ctx: &HookContext, key: &str) -> Vec<String> {
    ctx.target
        .options
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

pub fn resolve_cwd(ctx: &HookContext) -> PathBuf {
    match opt_str(ctx, "cwd") {
        Some(rel) if !rel.is_empty() => ctx.workspace_root.join(rel),
        _ => ctx.workspace_root.clone(),
    }
}

pub fn resolve_env_map(
    ctx: &HookContext,
    raw: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("RAN_SIGN_IDENTITY".to_string(), ctx.sign_identity.clone());
    env.insert(
        "NORA_DEBUG_SIGN_IDENTITY".to_string(),
        ctx.sign_identity.clone(),
    );
    for (k, v) in raw {
        env.insert(
            k.clone(),
            interpolate(v, &ctx.workspace_root, &ctx.artifacts),
        );
    }
    env
}
