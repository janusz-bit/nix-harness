use crate::config::NixPolicyConfig;
use anyhow::{anyhow, bail, Result};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

/// Maximum file size the host file tools will read or write (10 MiB).
pub const MAX_HOST_FILE_BYTES: usize = 10 * 1024 * 1024;

/// Validate a nixpkgs attribute name requested by the agent before handing it to `nix build`.
/// Prevents option injection (`--...`), flake URL smuggling (`github:...`), or shell metacharacters.
pub fn validate_nix_package(attr: &str, policy: &NixPolicyConfig) -> Result<()> {
    let trimmed = attr.trim();
    validate_attr_path_syntax(trimmed)?;

    if policy.nixpkgs_ref.trim().is_empty() || policy.nixpkgs_ref.trim().starts_with('-') {
        bail!("invalid configured nixpkgs_ref '{}'", policy.nixpkgs_ref);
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

/// Strictly validate a `nix_eval` installable so the agent can ONLY inspect attributes under the
/// configured `policy.nixpkgs_ref` (never arbitrary remote flakes, `path:/etc/...`, or CLI flags).
pub fn validate_nix_eval_installable(raw: &str, policy: &NixPolicyConfig) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        bail!("invalid nix_eval installable '{trimmed}'");
    }
    let expected_ref = policy.nixpkgs_ref.trim();
    if expected_ref.is_empty() || expected_ref.starts_with('-') {
        bail!("invalid configured nixpkgs_ref '{expected_ref}'");
    }

    let attr_part = if let Some((flake_part, attr)) = trimmed.split_once('#') {
        if flake_part != expected_ref && flake_part != "nixpkgs" {
            bail!(
                "nix_eval only permits evaluating attributes under configured nixpkgs_ref ('{expected_ref}#<attr>'); arbitrary flake URLs or host paths like '{flake_part}' are forbidden"
            );
        }
        attr
    } else {
        trimmed
    };

    validate_attr_path_syntax(attr_part)?;
    Ok(format!("{expected_ref}#{attr_part}"))
}

fn validate_attr_path_syntax(attr: &str) -> Result<()> {
    if attr.is_empty() {
        bail!("Nix attribute path cannot be empty");
    }
    if attr.starts_with('-') || attr.starts_with('.') || attr.ends_with('.') {
        bail!("invalid Nix attribute path '{attr}': cannot start/end with '-' or '.'");
    }
    if attr.contains('#')
        || attr.contains(':')
        || attr.contains('/')
        || attr.contains("..")
        || attr.contains('\0')
    {
        bail!(
            "invalid Nix attribute path '{attr}': only plain nixpkgs attribute paths (e.g. 'jq', 'python3.version') are permitted"
        );
    }
    if !attr
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
    {
        bail!("invalid characters in Nix attribute path '{attr}'");
    }
    Ok(())
}

/// Validate and normalize a guest working directory so it stays strictly under `/workspace`.
pub fn validate_guest_cwd(raw: Option<&str>) -> Result<String> {
    let Some(s) = raw else {
        return Ok("/workspace".to_string());
    };
    let trimmed = s.trim();
    if trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        bail!("invalid control character in cwd");
    }
    if trimmed.is_empty() || trimmed == "." || trimmed == "/workspace" {
        return Ok("/workspace".to_string());
    }

    let rel_str = if let Some(rest) = trimmed.strip_prefix("/workspace/") {
        rest
    } else if trimmed.starts_with('/') {
        bail!("cwd '{trimmed}' must be inside /workspace");
    } else {
        trimmed
    };

    let mut stack: Vec<&str> = Vec::new();
    for comp in Path::new(rel_str).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF8 path segment in cwd"))?;
                stack.push(s);
            }
            Component::ParentDir => {
                if stack.pop().is_none() {
                    bail!("cwd '{trimmed}' attempts to escape /workspace via '..'");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("invalid cwd '{trimmed}'");
            }
        }
    }

    if stack.is_empty() {
        Ok("/workspace".to_string())
    } else {
        Ok(format!("/workspace/{}", stack.join("/")))
    }
}

/// Safely resolve a workspace-relative (or `/workspace/...`) path on the host without allowing
/// `..` traversal, symlink escapes, or dangling-symlink writes outside `workspace_root`.
///
/// Uses `symlink_metadata` (`lstat`) on every existing component instead of `Path::exists()`
/// so a dangling symlink pointing outside `/workspace` is ALWAYS caught and rejected.
pub fn resolve_workspace_path(workspace_root: &Path, raw_path: &str) -> Result<PathBuf> {
    resolve_workspace_path_inner(workspace_root, raw_path, false)
}

/// Like `resolve_workspace_path`, additionally forbidding the final path component itself from
/// being a symlink (for safe writes/edits with `O_NOFOLLOW`).
pub fn resolve_workspace_path_for_write(workspace_root: &Path, raw_path: &str) -> Result<PathBuf> {
    resolve_workspace_path_inner(workspace_root, raw_path, true)
}

fn resolve_workspace_path_inner(
    workspace_root: &Path,
    raw_path: &str,
    reject_final_symlink: bool,
) -> Result<PathBuf> {
    if raw_path.contains('\0') {
        bail!("invalid NUL byte in path");
    }
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|e| anyhow!("failed to canonicalize workspace root: {e}"))?;

    let trimmed = raw_path.trim();
    let stripped = trimmed
        .strip_prefix("/workspace/")
        .or_else(|| if trimmed == "/workspace" { Some("") } else { None })
        .unwrap_or(trimmed);

    let rel = Path::new(stripped);
    if rel.is_absolute() {
        bail!("path '{raw_path}' escapes workspace root (absolute host paths are forbidden)");
    }

    let mut segments = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => segments.push(seg.to_os_string()),
            Component::ParentDir => {
                if segments.pop().is_none() {
                    bail!("path '{raw_path}' attempts to escape workspace root via '..'");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("invalid path component in '{raw_path}'");
            }
        }
    }

    // Walk component-by-component using lstat (`symlink_metadata`) so dangling symlinks and
    // intermediate directory symlinks escaping `canonical_root` are always caught.
    let mut cur = canonical_root.clone();
    let total = segments.len();
    for (idx, seg) in segments.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        cur.push(&seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if is_last && reject_final_symlink {
                        bail!("refusing to write through symlink '{}'", raw_path);
                    }
                    // Resolve the symlink; if it is dangling or points outside workspace, reject!
                    let target = fs::canonicalize(&cur).map_err(|_| {
                        anyhow!(
                            "symlink escape / dangling symlink rejected for '{}'",
                            raw_path
                        )
                    })?;
                    if !target.starts_with(&canonical_root) {
                        bail!(
                            "symlink escape detected: '{}' resolves outside workspace root",
                            raw_path
                        );
                    }
                    cur = target;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Component does not exist yet; remaining tail segments will be created inside
                // the already-verified `cur.parent()` strictly under `canonical_root`.
            }
            Err(e) => {
                return Err(anyhow!("failed to inspect path '{}': {e}", raw_path));
            }
        }
    }

    if !cur.starts_with(&canonical_root) {
        bail!("resolved path '{}' escapes workspace root", raw_path);
    }
    Ok(cur)
}

/// Read a workspace file safely on the host using `O_NOFOLLOW` and a strict byte limit.
pub fn read_workspace_file_capped(workspace_root: &Path, raw_path: &str) -> Result<String> {
    let path = resolve_workspace_path(workspace_root, raw_path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| anyhow!("failed to open '{}': {e}", raw_path))?;

    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("'{}' is not a regular file", raw_path);
    }
    if meta.len() as usize > MAX_HOST_FILE_BYTES {
        bail!(
            "'{}' exceeds maximum readable size ({} bytes)",
            raw_path,
            MAX_HOST_FILE_BYTES
        );
    }

    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_HOST_FILE_BYTES));
    file.take((MAX_HOST_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_HOST_FILE_BYTES {
        bail!("'{}' exceeds maximum readable size", raw_path);
    }
    String::from_utf8(buf).map_err(|e| anyhow!("'{}' is not valid UTF-8: {e}", raw_path))
}

/// Write a workspace file safely on the host using `O_NOFOLLOW` and a strict byte limit.
pub fn write_workspace_file_nofollow(
    workspace_root: &Path,
    raw_path: &str,
    content: &str,
) -> Result<()> {
    if content.len() > MAX_HOST_FILE_BYTES {
        bail!(
            "content exceeds maximum writable size ({} bytes)",
            MAX_HOST_FILE_BYTES
        );
    }
    let path = resolve_workspace_path_for_write(workspace_root, raw_path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        // Re-verify parent resolves strictly inside workspace after create_dir_all
        let canon_root = fs::canonicalize(workspace_root)?;
        let canon_parent = fs::canonicalize(parent)?;
        if !canon_parent.starts_with(&canon_root) {
            bail!("parent directory of '{}' escaped workspace root", raw_path);
        }
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| anyhow!("failed to open '{}' for writing: {e}", raw_path))?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

/// Scrub environment variables so host API keys, tokens, credentials, and SSH state can NEVER
/// leak into the isolated guest MicroVM or container.
pub fn filter_guest_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, v)| is_valid_env_entry(k, v) && !is_sensitive_env_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn is_valid_env_entry(key: &str, val: &str) -> bool {
    !key.is_empty()
        && !key.contains('=')
        && !key.contains('\0')
        && !key.contains('\n')
        && !val.contains('\0')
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
    fn restricts_nix_eval_to_configured_nixpkgs() {
        let policy = NixPolicyConfig::default();
        assert_eq!(
            validate_nix_eval_installable("nixpkgs#ripgrep.version", &policy).unwrap(),
            "nixpkgs#ripgrep.version"
        );
        assert_eq!(
            validate_nix_eval_installable("jq.version", &policy).unwrap(),
            "nixpkgs#jq.version"
        );
        assert!(validate_nix_eval_installable("github:attacker/evil#pwn", &policy).is_err());
        assert!(validate_nix_eval_installable("path:/etc/nixos#foo", &policy).is_err());
        assert!(validate_nix_eval_installable("--expr", &policy).is_err());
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
    fn blocks_path_traversal_symlink_and_dangling_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "hello").unwrap();
        symlink(outside.path(), dir.path().join("escape_link")).unwrap();
        // Dangling symlink pointing to a non-existent file OUTSIDE workspace
        symlink(
            outside.path().join("would_be_created.txt"),
            dir.path().join("dangling_escape"),
        )
        .unwrap();
        // In-workspace symlink pointing to an existing workspace file
        symlink(dir.path().join("ok.txt"), dir.path().join("local_link")).unwrap();

        assert!(resolve_workspace_path(dir.path(), "ok.txt").is_ok());
        assert!(resolve_workspace_path(dir.path(), "/workspace/ok.txt").is_ok());
        assert!(resolve_workspace_path(dir.path(), "nested/new_file.rs").is_ok());
        assert!(resolve_workspace_path(dir.path(), "../secret.txt").is_err());
        assert!(resolve_workspace_path(dir.path(), "/etc/passwd").is_err());
        assert!(resolve_workspace_path(dir.path(), "escape_link/secret.txt").is_err());
        // Dangling symlink MUST be rejected for both read and write!
        assert!(resolve_workspace_path(dir.path(), "dangling_escape").is_err());
        assert!(write_workspace_file_nofollow(dir.path(), "dangling_escape", "pwned").is_err());
        assert!(!outside.path().join("would_be_created.txt").exists());
        // Writing through any symlink MUST be rejected
        assert!(write_workspace_file_nofollow(dir.path(), "local_link", "overwrite").is_err());
    }

    #[test]
    fn validates_guest_cwd_confinement() {
        assert_eq!(validate_guest_cwd(None).unwrap(), "/workspace");
        assert_eq!(validate_guest_cwd(Some("src/app")).unwrap(), "/workspace/src/app");
        assert_eq!(
            validate_guest_cwd(Some("/workspace/a/../b")).unwrap(),
            "/workspace/b"
        );
        assert!(validate_guest_cwd(Some("/etc")).is_err());
        assert!(validate_guest_cwd(Some("../../etc")).is_err());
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
