use crate::config::{DiscProfile, SECTOR_BYTES};
use crate::fs_util::format_bytes;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;
use walkdir::WalkDir;

const FAT_4GIB_LIMIT: u64 = 4_294_967_295;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsoBackendKind {
    Xorriso,
    Hdiutil,
    Mkisofs,
}

impl std::fmt::Display for IsoBackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IsoBackendKind::Xorriso => f.write_str("xorriso"),
            IsoBackendKind::Hdiutil => f.write_str("hdiutil"),
            IsoBackendKind::Mkisofs => f.write_str("mkisofs/genisoimage"),
        }
    }
}

pub trait IsoBuilder {
    fn build_iso(
        &self,
        staging_dir: &Path,
        iso_path: &Path,
        volume_id: &str,
        profile: DiscProfile,
        max_iso_bytes: u64,
    ) -> Result<u64>;
}

pub struct SystemIsoBuilder;

pub fn detect_iso_backend() -> Option<(IsoBackendKind, String)> {
    if command_in_path("xorriso") {
        Some((IsoBackendKind::Xorriso, "xorriso".to_string()))
    } else if cfg!(target_os = "macos") && Path::new("/usr/bin/hdiutil").exists() {
        Some((IsoBackendKind::Hdiutil, "/usr/bin/hdiutil".to_string()))
    } else if command_in_path("mkisofs") {
        Some((IsoBackendKind::Mkisofs, "mkisofs".to_string()))
    } else if command_in_path("genisoimage") {
        Some((IsoBackendKind::Mkisofs, "genisoimage".to_string()))
    } else {
        None
    }
}

impl IsoBuilder for SystemIsoBuilder {
    fn build_iso(
        &self,
        staging_dir: &Path,
        iso_path: &Path,
        volume_id: &str,
        profile: DiscProfile,
        max_iso_bytes: u64,
    ) -> Result<u64> {
        if let Some(parent) = iso_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if iso_path.exists() {
            fs::remove_file(iso_path)
                .with_context(|| format!("Failed to remove existing ISO {}", iso_path.display()))?;
        }

        let Some((kind, bin)) = detect_iso_backend() else {
            bail!(
                "No UDF/ISO builder found. Install `xorriso` (`brew install xorriso` on macOS, `apt install xorriso` on Linux)."
            );
        };

        let has_large_file = max_staged_file_size(staging_dir)? >= FAT_4GIB_LIMIT;

        let output = match kind {
            IsoBackendKind::Xorriso => Command::new(&bin)
                .arg("-as")
                .arg("mkisofs")
                .arg("-udf")
                .arg("-iso-level")
                .arg("3")
                .arg("-R")
                .arg("-J")
                .arg("-V")
                .arg(volume_id)
                .arg("-o")
                .arg(iso_path)
                .arg(staging_dir)
                .output()
                .context("Failed to execute xorriso")?,
            IsoBackendKind::Hdiutil => {
                let mut cmd = Command::new(&bin);
                cmd.arg("makehybrid")
                    .arg("-udf")
                    .arg("-udf-version")
                    .arg("1.50");
                if !has_large_file {
                    cmd.arg("-iso").arg("-joliet");
                }
                cmd.arg("-default-volume-name")
                    .arg(volume_id)
                    .arg("-o")
                    .arg(iso_path)
                    .arg(staging_dir);
                cmd.output().context("Failed to execute hdiutil makehybrid")?
            }
            IsoBackendKind::Mkisofs => Command::new(&bin)
                .arg("-udf")
                .arg("-iso-level")
                .arg("3")
                .arg("-R")
                .arg("-J")
                .arg("-V")
                .arg(volume_id)
                .arg("-o")
                .arg(iso_path)
                .arg(staging_dir)
                .output()
                .with_context(|| format!("Failed to execute {bin}"))?,
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "{kind} failed building ISO {}:\n{}\n{}",
                iso_path.display(),
                stdout.trim(),
                stderr.trim()
            );
        }

        let meta = fs::metadata(iso_path)
            .with_context(|| format!("Built ISO not found at {}", iso_path.display()))?;
        let iso_bytes = meta.len();
        let hard_disc_limit = profile.target_sectors() * SECTOR_BYTES;

        if iso_bytes > hard_disc_limit {
            bail!(
                "Built ISO ({}) exceeds disc capacity ({}) for {profile}.",
                format_bytes(iso_bytes),
                format_bytes(hard_disc_limit)
            );
        }
        if iso_bytes > max_iso_bytes {
            bail!(
                "Built ISO ({}) exceeds configured redundancy payload limit ({}). \
                 Increase UDF overhead margin or lower redundancy slightly.",
                format_bytes(iso_bytes),
                format_bytes(max_iso_bytes)
            );
        }

        Ok(iso_bytes)
    }
}

fn max_staged_file_size(dir: &Path) -> Result<u64> {
    let mut max_size = 0u64;
    for entry in WalkDir::new(dir) {
        let entry = entry?;
        if entry.file_type().is_file() {
            max_size = max_size.max(entry.metadata()?.len());
        }
    }
    Ok(max_size)
}

fn command_in_path(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
