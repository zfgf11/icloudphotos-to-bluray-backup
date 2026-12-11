use crate::config::EccMethod;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub enum DvdisasterTarget {
    Iso(PathBuf),
    Device(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EccHealth {
    Healthy,
    RecoverableWarnings,
    Failed,
}

impl std::fmt::Display for EccHealth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EccHealth::Healthy => f.write_str("HEALTHY (0 errors)"),
            EccHealth::RecoverableWarnings => f.write_str("RECOVERABLE WARNINGS (ECC active; consider re-burning)"),
            EccHealth::Failed => f.write_str("FAILED (unrecoverable/corrupted sectors detected)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EccVerifyReport {
    pub health: EccHealth,
    pub summary: String,
    pub raw_output: String,
}

pub fn resolve_dvdisaster_bin() -> Option<PathBuf> {
    if let Some(env_bin) = std::env::var_os("DVDISASTER_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }

    if let Ok(out) = Command::new("which").arg("dvdisaster").output() {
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

    if cfg!(target_os = "macos") {
        let mut candidates = vec![
            PathBuf::from("/Applications/dvdisaster.app/Contents/MacOS/dvdisaster"),
        ];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            candidates.push(home.join("Applications/dvdisaster.app/Contents/MacOS/dvdisaster"));
            candidates.push(home.join(".local/bin/dvdisaster"));
        }
        if let Ok(entries) = std::fs::read_dir("/Volumes") {
            for entry in entries.flatten() {
                let p = entry
                    .path()
                    .join("Applications/dvdisaster.app/Contents/MacOS/dvdisaster");
                candidates.push(p);
            }
        }
        for c in candidates {
            if c.is_file() {
                return Some(c);
            }
        }
    }

    None
}

pub fn build_augment_args(iso_path: &Path, method: EccMethod, target_sectors: u64) -> Vec<String> {
    let flag = method.cli_flag().unwrap_or("-mRS02");
    vec![
        "-i".to_string(),
        iso_path.to_string_lossy().to_string(),
        flag.to_string(),
        "-n".to_string(),
        target_sectors.to_string(),
        "-c".to_string(),
    ]
}

pub fn build_test_args(target: &DvdisasterTarget) -> Vec<String> {
    match target {
        DvdisasterTarget::Iso(p) => vec![
            "-i".to_string(),
            p.to_string_lossy().to_string(),
            "-t".to_string(),
        ],
        DvdisasterTarget::Device(dev) => vec!["-d".to_string(), dev.clone(), "-t".to_string()],
    }
}

pub fn build_read_args(device: &str, output_iso: &Path) -> Vec<String> {
    vec![
        "-d".to_string(),
        device.to_string(),
        "-i".to_string(),
        output_iso.to_string_lossy().to_string(),
        "-r".to_string(),
    ]
}

pub fn build_fix_args(iso_path: &Path) -> Vec<String> {
    vec![
        "-i".to_string(),
        iso_path.to_string_lossy().to_string(),
        "-f".to_string(),
    ]
}

pub fn augment_iso(iso_path: &Path, method: EccMethod, target_sectors: u64) -> Result<u64> {
    let bin = ensure_dvdisaster()?;
    let args = build_augment_args(iso_path, method, target_sectors);
    let output = Command::new(&bin)
        .args(&args)
        .output()
        .with_context(|| format!("Failed to execute dvdisaster at {}", bin.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "dvdisaster ECC augmentation failed for {}:\n{}\n{}",
            iso_path.display(),
            stdout.trim(),
            stderr.trim()
        );
    }

    let final_size = std::fs::metadata(iso_path)?.len();
    Ok(final_size)
}

pub fn test_image_or_device(target: &DvdisasterTarget) -> Result<EccVerifyReport> {
    let bin = ensure_dvdisaster()?;
    let args = build_test_args(target);
    let output = Command::new(&bin)
        .args(&args)
        .output()
        .with_context(|| format!("Failed to execute dvdisaster -t at {}", bin.display()))?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(parse_dvdisaster_test_output(output.status.success(), &combined))
}

pub fn read_and_repair_disc(device: &str, output_iso: &Path) -> Result<EccVerifyReport> {
    let bin = ensure_dvdisaster()?;
    if let Some(parent) = output_iso.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let read_args = build_read_args(device, output_iso);
    let read_out = Command::new(&bin)
        .args(&read_args)
        .output()
        .with_context(|| format!("Failed to execute dvdisaster -r at {}", bin.display()))?;
    if !read_out.status.success() {
        let msg = String::from_utf8_lossy(&read_out.stderr);
        bail!("dvdisaster -r failed reading {device}: {}", msg.trim());
    }

    let fix_args = build_fix_args(output_iso);
    let fix_out = Command::new(&bin)
        .args(&fix_args)
        .output()
        .with_context(|| format!("Failed to execute dvdisaster -f at {}", bin.display()))?;
    if !fix_out.status.success() {
        let msg = String::from_utf8_lossy(&fix_out.stderr);
        let out = String::from_utf8_lossy(&fix_out.stdout);
        bail!(
            "dvdisaster -f could not fully repair {}:\n{}\n{}",
            output_iso.display(),
            out.trim(),
            msg.trim()
        );
    }

    test_image_or_device(&DvdisasterTarget::Iso(output_iso.to_path_buf()))
}

pub fn parse_dvdisaster_test_output(exit_ok: bool, raw_output: &str) -> EccVerifyReport {
    let lower = raw_output.to_ascii_lowercase();
    let has_unrecoverable = !exit_ok
        || lower.contains("unrecoverable")
        || lower.contains("too many errors")
        || lower.contains("cannot be repaired")
        || lower.contains("missing ecc")
        || lower.contains("no ecc");

    let has_warnings = lower.contains("corrected")
        || lower.contains("repaired")
        || lower.contains("unreadable")
        || lower.contains("missing sector")
        || lower.contains("crc error");

    let health = if has_unrecoverable {
        EccHealth::Failed
    } else if has_warnings {
        EccHealth::RecoverableWarnings
    } else {
        EccHealth::Healthy
    };

    let summary_line = raw_output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("dvdisaster check finished")
        .trim()
        .to_string();

    EccVerifyReport {
        health,
        summary: summary_line,
        raw_output: raw_output.trim().to_string(),
    }
}

fn ensure_dvdisaster() -> Result<PathBuf> {
    if let Some(bin) = resolve_dvdisaster_bin() {
        return Ok(bin);
    }
    bail!(
        "`dvdisaster` was not found (checked PATH, DVDISASTER_BIN, and macOS Applications).\n\
         Note: Homebrew has no dvdisaster formula.\n\
         Install on macOS:\n\
         - Download `.dmg` from https://github.com/speed47/dvdisaster/releases (installs dvdisaster.app),\n\
         - OR build CLI from source: git clone https://github.com/speed47/dvdisaster && ./configure --with-gui=no && make\n\
         Install on Linux: `sudo apt install dvdisaster`\n\
         Or pass `--skip-ecc` to build an ISO without dvdisaster error correction."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_exact_dvdisaster_flags() {
        let iso = Path::new("/tmp/BD-001.iso");
        assert_eq!(
            build_augment_args(iso, EccMethod::Rs02, 24_182_784),
            vec!["-i", "/tmp/BD-001.iso", "-mRS02", "-n", "24182784", "-c"]
        );
        assert_eq!(
            build_augment_args(iso, EccMethod::Rs03, 12_032_000),
            vec!["-i", "/tmp/BD-001.iso", "-mRS03", "-n", "12032000", "-c"]
        );
        assert_eq!(
            build_test_args(&DvdisasterTarget::Device("/dev/sr0".into())),
            vec!["-d", "/dev/sr0", "-t"]
        );
        assert_eq!(
            build_read_args("/dev/disk4", iso),
            vec!["-d", "/dev/disk4", "-i", "/tmp/BD-001.iso", "-r"]
        );
        assert_eq!(build_fix_args(iso), vec!["-i", "/tmp/BD-001.iso", "-f"]);
    }

    #[test]
    fn parses_healthy_and_damaged_outputs() {
        let ok = parse_dvdisaster_test_output(true, "Good! All 24182784 sectors ok.\nCheck complete.");
        assert_eq!(ok.health, EccHealth::Healthy);

        let warn = parse_dvdisaster_test_output(true, "Warning: 14 sectors corrected via RS02.");
        assert_eq!(warn.health, EccHealth::RecoverableWarnings);

        let fail = parse_dvdisaster_test_output(false, "Error: unrecoverable read errors on 4000 sectors.");
        assert_eq!(fail.health, EccHealth::Failed);
    }
}
