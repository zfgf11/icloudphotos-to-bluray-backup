use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Converts a staged `.heic`/`.heif` file inside `staging_dir` to `.jpg` and removes the staged HEIC copy.
/// Never touches original source files outside the staging directory.
pub fn convert_staged_heic_to_jpeg(staged_heic_path: &Path) -> Result<PathBuf> {
    let jpeg_path = staged_heic_path.with_extension("jpg");
    let orig_mtime = fs::metadata(staged_heic_path)
        .ok()
        .and_then(|m| m.modified().ok());

    if cfg!(target_os = "macos") && Path::new("/usr/bin/sips").exists() {
        let output = Command::new("/usr/bin/sips")
            .arg("-s")
            .arg("format")
            .arg("jpeg")
            .arg("-s")
            .arg("formatOptions")
            .arg("92")
            .arg(staged_heic_path)
            .arg("--out")
            .arg(&jpeg_path)
            .output()
            .context("Failed to execute /usr/bin/sips for HEIC->JPEG conversion")?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            bail!(
                "sips failed converting {}: {}",
                staged_heic_path.display(),
                err.trim()
            );
        }
    } else if command_exists("heif-convert") {
        let output = Command::new("heif-convert")
            .arg("-q")
            .arg("92")
            .arg(staged_heic_path)
            .arg(&jpeg_path)
            .output()
            .context("Failed to execute heif-convert")?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            bail!(
                "heif-convert failed converting {}: {}",
                staged_heic_path.display(),
                err.trim()
            );
        }
    } else if command_exists("magick") {
        let output = Command::new("magick")
            .arg(staged_heic_path)
            .arg("-quality")
            .arg("92")
            .arg(&jpeg_path)
            .output()
            .context("Failed to execute ImageMagick `magick`")?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            bail!(
                "magick failed converting {}: {}",
                staged_heic_path.display(),
                err.trim()
            );
        }
    } else {
        bail!("No HEIC->JPEG converter found. On macOS `sips` is built in; on Linux install `libheif-examples` (`heif-convert`) or ImageMagick (`magick`).");
    }

    if !jpeg_path.exists() {
        bail!("Expected converted JPEG was not created: {}", jpeg_path.display());
    }

    if let Some(mtime) = orig_mtime {
        if let Ok(f) = fs::File::options().write(true).open(&jpeg_path) {
            let _ = f.set_modified(mtime);
        }
    }
    fs::remove_file(staged_heic_path).with_context(|| {
        format!(
            "Failed to remove temporary staged HEIC {}",
            staged_heic_path.display()
        )
    })?;

    Ok(jpeg_path)
}

fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
