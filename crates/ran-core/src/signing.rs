use std::process::Command;

/// Resolves the macOS signing identity once per `ran` session so repeated builds
/// never re-poll Keychain or drop TCC (Screen Recording / Accessibility) grants.
pub fn resolve_debug_sign_identity() -> String {
    if let Ok(override_id) = std::env::var("RAN_SIGN_IDENTITY") {
        let trimmed = override_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(override_id) = std::env::var("NORA_DEBUG_SIGN_IDENTITY") {
        let trimmed = override_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    #[cfg(target_os = "macos")]
    {
        for attempt in 0..3 {
            if let Ok(output) = Command::new("security")
                .args(["find-identity", "-v", "-p", "codesigning"])
                .output()
                && output.status.success()
            {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Some(hash) = parse_first_apple_development_identity(&stdout) {
                    return hash;
                }
            }
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
    }

    "-".to_string()
}

pub fn parse_first_apple_development_identity(security_output: &str) -> Option<String> {
    for line in security_output.lines() {
        if !line.contains("\"Apple Development: ") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let _index = parts.next()?;
        let hash = parts.next()?;
        if !hash.is_empty() {
            return Some(hash.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_apple_development_identity_hash() {
        let sample = r#"
  1) AAAA1111BBBB2222 "Developer ID Application: Example"
  2) 9999888877776666 "Apple Development: dev@example.com (TEAM123)"
     2 valid identities found
"#;
        assert_eq!(
            parse_first_apple_development_identity(sample).as_deref(),
            Some("9999888877776666")
        );
    }
}
