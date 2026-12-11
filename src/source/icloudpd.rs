use crate::source::AssetFilter;
use anyhow::{bail, Context, Result};
use chrono::Duration;
use console::style;
use dialoguer::Confirm;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct IcloudpdConfig {
    pub apple_id: String,
    pub cookie_dir: Option<std::path::PathBuf>,
    pub album: Option<String>,
}

const FORBIDDEN_FLAGS: &[&str] = &[
    "delete",
    "remove",
    "keep-icloud-recent",
    "auto-delete",
    "delete-after-download",
];

/// Hard safety invariant: icloudpd MUST never be invoked with any flag that deletes iCloud data.
pub fn validate_readonly_icloudpd_args(args: &[String]) -> Result<()> {
    for arg in args {
        let lower = arg.to_ascii_lowercase();
        for forbidden in FORBIDDEN_FLAGS {
            if lower.contains(forbidden) {
                bail!(
                    "Refusing to run icloudpd with potentially destructive flag '{arg}'. \
                     This tool is strictly read-only."
                );
            }
        }
    }
    Ok(())
}

pub fn build_icloudpd_args(
    cfg: &IcloudpdConfig,
    target_dir: &Path,
    filter: &AssetFilter,
    dry_run_only_filenames: bool,
) -> Vec<String> {
    let mut args = vec![
        "--directory".to_string(),
        target_dir.to_string_lossy().to_string(),
        "--username".to_string(),
        cfg.apple_id.clone(),
        "--folder-structure".to_string(),
        "{:%Y/%Y-%m}".to_string(),
    ];

    if let Some(cookie_dir) = &cfg.cookie_dir {
        args.push("--cookie-directory".to_string());
        args.push(cookie_dir.to_string_lossy().to_string());
    }
    if let Some(album) = &cfg.album {
        args.push("--album".to_string());
        args.push(album.clone());
    }
    if let Some(from) = filter.from {
        args.push("--skip-created-before".to_string());
        args.push(from.format("%Y-%m-%d").to_string());
    }
    if let Some(to) = filter.to {
        // Add one day so the `--to` boundary date is included reliably.
        let after = to + Duration::days(1);
        args.push("--skip-created-after".to_string());
        args.push(after.format("%Y-%m-%d").to_string());
    }
    if !filter.include_videos {
        args.push("--skip-videos".to_string());
    }
    if !filter.include_live_videos {
        args.push("--skip-live-photos".to_string());
    }
    if dry_run_only_filenames {
        args.push("--only-print-filenames".to_string());
    }

    args
}

pub fn resolve_icloudpd_bin() -> Option<PathBuf> {
    if let Ok(out) = Command::new("which").arg("icloudpd").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                let p = PathBuf::from(s);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    let mut candidates = vec![
        PathBuf::from("/opt/homebrew/bin/icloudpd"),
        PathBuf::from("/usr/local/bin/icloudpd"),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        candidates.push(home.join(".local/bin/icloudpd"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn ensure_icloudpd_ready(interactive: bool) -> Result<PathBuf> {
    if let Some(bin) = resolve_icloudpd_bin() {
        return Ok(bin);
    }

    if !interactive || !std::io::stdin().is_terminal() {
        bail!(
            "`icloudpd` was not found.\n\
             Install it once with: `brew install pipx && pipx install icloudpd`"
        );
    }

    println!(
        "\n{} `icloudpd` is needed to download iCloud-only originals directly to your external SSD.",
        style("Setup:").cyan().bold()
    );
    let install_now = Confirm::new()
        .with_prompt("Install `icloudpd` automatically now? (uses Homebrew + pipx)")
        .default(true)
        .interact()?;

    if !install_now {
        bail!(
            "Aborted. Install `icloudpd` manually (`brew install pipx && pipx install icloudpd`) and re-run."
        );
    }

    let mut pipx_bin = find_bin_with_fallback("pipx", &["/opt/homebrew/bin/pipx", "/usr/local/bin/pipx"]);
    if pipx_bin.is_none() {
        let brew = find_bin_with_fallback("brew", &["/opt/homebrew/bin/brew", "/usr/local/bin/brew"])
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Neither `pipx` nor `brew` was found. Install `icloudpd` manually via `pip install icloudpd`."
                )
            })?;
        println!("  Installing `pipx` via Homebrew...");
        let status = Command::new(&brew)
            .args(["install", "pipx"])
            .status()
            .context("Failed to run `brew install pipx`")?;
        if !status.success() {
            bail!("`brew install pipx` exited with status {status}");
        }
        pipx_bin = find_bin_with_fallback("pipx", &["/opt/homebrew/bin/pipx", "/usr/local/bin/pipx"]);
    }

    let pipx = pipx_bin.ok_or_else(|| anyhow::anyhow!("`pipx` still not found after installation"))?;
    println!("  Installing `icloudpd` via pipx...");
    let status = Command::new(&pipx)
        .args(["install", "icloudpd"])
        .status()
        .context("Failed to run `pipx install icloudpd`")?;
    if !status.success() {
        bail!("`pipx install icloudpd` exited with status {status}");
    }

    resolve_icloudpd_bin().ok_or_else(|| {
        anyhow::anyhow!(
            "`icloudpd` was installed, but could not be located in PATH or ~/.local/bin/icloudpd. Open a new terminal and try again."
        )
    })
}

fn find_bin_with_fallback(name: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    if let Ok(out) = Command::new("which").arg(name).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                let p = PathBuf::from(s);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    fallbacks.iter().map(PathBuf::from).find(|p| p.is_file())
}

pub fn run_icloudpd_download(
    cfg: &IcloudpdConfig,
    target_dir: &Path,
    filter: &AssetFilter,
) -> Result<()> {
    std::fs::create_dir_all(target_dir)?;
    let args = build_icloudpd_args(cfg, target_dir, filter, false);
    validate_readonly_icloudpd_args(&args)?;

    let bin = resolve_icloudpd_bin().unwrap_or_else(|| PathBuf::from("icloudpd"));
    let status = Command::new(&bin)
        .args(&args)
        .status()
        .context("Failed to execute `icloudpd`. Install via `brew install pipx && pipx install icloudpd`.")?;

    if !status.success() {
        bail!("icloudpd exited with status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_destructive_icloudpd_flags() {
        let bad = vec!["--directory".into(), "/tmp".into(), "--auto-delete".into()];
        assert!(validate_readonly_icloudpd_args(&bad).is_err());

        let bad2 = vec!["--keep-icloud-recent-days".into(), "30".into()];
        assert!(validate_readonly_icloudpd_args(&bad2).is_err());

        let good = build_icloudpd_args(
            &IcloudpdConfig {
                apple_id: "user@example.com".into(),
                cookie_dir: None,
                album: None,
            },
            Path::new("/tmp/work"),
            &AssetFilter::default(),
            false,
        );
        assert!(validate_readonly_icloudpd_args(&good).is_ok());
    }
}
