//! Native binary installation check and upgrade guidance (`sesskit upgrade`).
//!
//! Never reads or writes session history.

use std::process::Command;

use crate::envelope::{ApiError, EXIT_ERROR, TOOL_VERSION};

pub const LATEST_RELEASE_URL: &str = "https://github.com/x0c/sesskit/releases/latest";

#[derive(Debug, Clone)]
pub struct UpgradeQuery {
    pub dry_run: bool,
    pub offline: bool,
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches('v');
    let mut parts = clean.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn lookup_latest_tag() -> Result<String, ApiError> {
    let out = Command::new("curl")
        .args([
            "-fsSIL",
            "-o",
            "/dev/null",
            "-w",
            "%{url_effective}",
            "--max-time",
            "15",
            LATEST_RELEASE_URL,
        ])
        .output()
        .map_err(|e| {
            ApiError::new(
                "release_lookup_failed",
                format!("GitHub release lookup failed: {e}"),
                EXIT_ERROR,
            )
            .with_hint("check network access and retry `sesskit upgrade --dry-run`")
        })?;

    if !out.status.success() {
        return Err(ApiError::new(
            "release_lookup_failed",
            "GitHub release lookup returned non-zero status",
            EXIT_ERROR,
        )
        .with_hint("check network access and retry `sesskit upgrade --dry-run`"));
    }

    let final_url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let tag = final_url
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|s| s.starts_with('v'))
        .ok_or_else(|| {
            ApiError::new(
                "release_format_changed",
                format!("unexpected latest release URL: {final_url}"),
                EXIT_ERROR,
            )
        })?;
    Ok(tag.to_string())
}

pub fn run_upgrade(q: &UpgradeQuery) -> Result<serde_json::Value, ApiError> {
    let binary_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let current_ver = TOOL_VERSION;

    let (latest_tag, latest_ver, update_available) = if q.offline {
        (format!("v{current_ver}"), current_ver.to_string(), false)
    } else {
        let tag = lookup_latest_tag()?;
        let ver = tag.trim_start_matches('v').to_string();
        let avail = match (parse_semver(current_ver), parse_semver(&ver)) {
            (Some(cur), Some(lat)) => lat > cur,
            _ => false,
        };
        (tag, ver, avail)
    };

    if !q.dry_run && update_available {
        return Err(ApiError::new(
            "manual_upgrade_required",
            format!(
                "native binary self-replacement for {latest_tag} is completed in M5 standalone release cutover"
            ),
            EXIT_ERROR,
        )
        .with_hint("download the release binary from GitHub Releases or run `cargo install --path crates/sesskit-cli`"));
    }

    Ok(serde_json::json!({
        "install_kind": "native_binary",
        "binary_path": binary_path,
        "current_version": current_ver,
        "latest_version": latest_ver,
        "latest_tag": latest_tag,
        "update_available": update_available,
        "upgraded": false,
        "dry_run": q.dry_run,
        "release_url": LATEST_RELEASE_URL,
    }))
}
