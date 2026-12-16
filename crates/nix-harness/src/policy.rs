use crate::config::NixPolicyConfig;
use anyhow::{anyhow, bail, Result};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// Validate a nixpkgs attribute name requested by the agent before handing it to `nix build`.
/// Prevents option injection (`--...`), flake URL smuggling (`github:...`), or shell metacharacters.
pub fn validate_nix_package(attr: &str, policy: &NixPolicyConfig) -> Result<()> {
    let trimmed = attr.trim();
    if trimmed.is_empty() {
        bail!("package attribute cannot be empty");
    }
    if trimmed.starts_with('-') || trimmed.starts_with('.') {
        bail!("invalid package attribute '{trimmed}': cannot start with '-' or '.'");
    }
    if trimmed.contains('#') || trimmed.contains(':') || trimmed.contains('/') || trimmed.contains("..") {
        bail!(
            "invalid package attribute '{trimmed}': only plain nixpkgs attribute paths (e.g. 'jq', 'python3Packages.pytest') are permitted"
        );
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
    {
        bail!("invalid characters in package attribute '{trimmed}'");
    }

    if policy
        .blocked_packages
        .iter()
        .any(|b| b == trimmed || trimmed.ends_with(&format!(".{b}")))
    {
        bail!("package '{trimmed}' is blocked by Nix policy");
    }

    if !policy.allowed_packages.is_empty()
        && !policy.allowed_packages.iter().any(|a| a == trimmed)
    {
        bail!(
            "package '{trimmed}' is not in the configured allowed_packages policy ({:?})",
            policy.allowed_packages
        );
    }

    Ok(())
}

/// Safely resolve a workspace-relative (or `/workspace/...`) path on the host without allowing
/// `..` traversal or symlink escapes outside `workspace_root`.
pub fn resolve_workspace_path(workspace_root: &Path, raw_path: &str) -> Result<PathBuf> {
    let canonical_root = std::fs::canonicalize(workspace_root)
        .map_err(|e| anyhow!("failed to canonicalize workspace root: {e}"))?;

    let stripped = raw_path
        .trim()
        .strip_prefix("/workspace/")
        .or_else(|| {
            if raw_path.trim() == "/workspace" {
                Some("")
            } else {
                None
            }
        })
        .unwrap_or(raw_path.trim());

    let rel = Path::new(stripped);
    if rel.is_absolute() {
        bail!("path '{raw_path}' escapes workspace root (absolute host paths are forbidden)");
    }

    // Build normalized candidate path rejecting any `..` that would escape root
    let mut normalized = canonical_root.clone();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => normalized.push(seg),
            Component::ParentDir => {
                if normalized == canonical_root {
                    bail!("path '{raw_path}' attempts to escape workspace root via '..'");
                }
                normalized.pop();
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("invalid path component in '{raw_path}'");
            }
        }
    }

    // Verify existing ancestor symlink chain stays strictly inside canonical_root
    let mut probe = normalized.clone();
    let mut tail_components = Vec::new();
    while !probe.exists() {
        if let Some(name) = probe.file_name() {
            tail_components.push(name.to_os_string());
            if !probe.pop() {
                break;
            }
        } else {
            break;
        }
    }

    let resolved_ancestor = std::fs::canonicalize(&probe)
        .map_err(|e| anyhow!("failed to resolve ancestor of '{raw_path}': {e}"))?;

    if !resolved_ancestor.starts_with(&canonical_root) {
        bail!(
            "symlink escape detected: '{}' resolves outside workspace root",
            raw_path
        );
    }

    let mut final_path = resolved_ancestor;
    for seg in tail_components.into_iter().rev() {
        final_path.push(seg);
    }

    if !final_path.starts_with(&canonical_root) {
        bail!("resolved path '{}' escapes workspace root", raw_path);
    }

    Ok(final_path)
}

/// Scrub environment variables so host API keys, tokens, credentials, and SSH state can NEVER
/// leak into the isolated guest MicroVM or container.
pub fn filter_guest_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, _)| !is_sensitive_env_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const SENSITIVE_SUBSTRINGS: &[&str] = &[
        "KEY",
        "SECRET",
        "TOKEN",
        "PASS",
        "AUTH",
        "COOKIE",
        "CREDENTIAL",
        "PRIVATE",
        "SIGNING",
    ];
    const SENSITIVE_PREFIXES: &[&str] = &[
        "OPENAI_",
        "ANTHROPIC_",
        "GEMINI_",
        "GOOGLE_",
        "AWS_",
        "AZURE_",
        "GCP_",
        "GH_",
        "GITHUB_",
        "GITLAB_",
        "SSH_",
        "GPG_",
        "NPM_",
        "CARGO_REGISTRY_",
        "DOCKER_",
        "KUBE",
    ];

    SENSITIVE_SUBSTRINGS.iter().any(|s| upper.contains(s))
        || SENSITIVE_PREFIXES.iter().any(|p| upper.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn validates_nix_package_attributes() {
        let policy = NixPolicyConfig::default();
        assert!(validate_nix_package("ripgrep", &policy).is_ok());
        assert!(validate_nix_package("python3Packages.pytest", &policy).is_ok());
        assert!(validate_nix_package("sudo", &policy).is_err());
        assert!(validate_nix_package("--impure", &policy).is_err());
        assert!(validate_nix_package("github:evil/flake#pkg", &policy).is_err());
        assert!(validate_nix_package("jq; rm -rf /", &policy).is_err());
    }

    #[test]
    fn enforces_allowlist_when_configured() {
        let policy = NixPolicyConfig {
            allowed_packages: vec!["jq".to_string(), "ripgrep".to_string()],
            ..Default::default()
        };
        assert!(validate_nix_package("jq", &policy).is_ok());
        assert!(validate_nix_package("python3", &policy).is_err());
    }

    #[test]
    fn blocks_path_traversal_and_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "hello").unwrap();
        symlink(outside.path(), dir.path().join("escape_link")).unwrap();

        assert!(resolve_workspace_path(dir.path(), "ok.txt").is_ok());
        assert!(resolve_workspace_path(dir.path(), "/workspace/ok.txt").is_ok());
        assert!(resolve_workspace_path(dir.path(), "nested/new_file.rs").is_ok());
        assert!(resolve_workspace_path(dir.path(), "../secret.txt").is_err());
        assert!(resolve_workspace_path(dir.path(), "/etc/passwd").is_err());
        assert!(resolve_workspace_path(dir.path(), "escape_link/secret.txt").is_err());
    }

    #[test]
    fn scrubs_sensitive_env_vars() {
        let mut env = BTreeMap::new();
        env.insert("PKG_CONFIG_PATH".to_string(), "/nix/store/x/lib/pkgconfig".to_string());
        env.insert("OPENAI_API_KEY".to_string(), "sk-123".to_string());
        env.insert("ANTHROPIC_API_KEY".to_string(), "sk-ant".to_string());
        env.insert("GEMINI_API_KEY".to_string(), "AIza...".to_string());
        env.insert("GITHUB_TOKEN".to_string(), "ghp_...".to_string());
        env.insert("MY_CUSTOM_SECRET".to_string(), "abc".to_string());
        env.insert("CC".to_string(), "/nix/store/gcc/bin/gcc".to_string());

        let filtered = filter_guest_env(&env);
        assert!(filtered.contains_key("PKG_CONFIG_PATH"));
        assert!(filtered.contains_key("CC"));
        assert!(!filtered.contains_key("OPENAI_API_KEY"));
        assert!(!filtered.contains_key("ANTHROPIC_API_KEY"));
        assert!(!filtered.contains_key("GEMINI_API_KEY"));
        assert!(!filtered.contains_key("GITHUB_TOKEN"));
        assert!(!filtered.contains_key("MY_CUSTOM_SECRET"));
    }
}
