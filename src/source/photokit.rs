use crate::source::MediaKind;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
const PHOTOKIT_BIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icloud-bd-photokit"));

pub fn strip_asset_uuid(asset_id: &str) -> &str {
    asset_id.strip_suffix(":live-mov").unwrap_or(asset_id)
}

pub fn stable_photokit_helper_path() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join("Library").join("Application Support"))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("icloud-bd-backup")
        .join("bin")
        .join("icloud-bd-photokit")
}

#[cfg(target_os = "macos")]
pub fn ensure_photokit_helper() -> Result<PathBuf> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let path = stable_photokit_helper_path();
    let needs_write = match fs::read(&path) {
        Ok(existing) => existing != PHOTOKIT_BIN,
        Err(_) => true,
    };

    if needs_write {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create helper directory {}", parent.display())
            })?;
        }
        let tmp = path.with_file_name(format!(".icloud-bd-photokit.tmp.{}", std::process::id()));
        fs::write(&tmp, PHOTOKIT_BIN)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

#[cfg(not(target_os = "macos"))]
pub fn ensure_photokit_helper() -> Result<PathBuf> {
    bail!("Native PhotoKit helper is only available on macOS")
}

pub fn check_photokit_authorization() -> Result<()> {
    let helper = ensure_photokit_helper()?;
    let output = std::process::Command::new(&helper)
        .arg("--check-auth")
        .output()
        .with_context(|| format!("Failed to invoke PhotoKit helper at {}", helper.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{}", stderr.trim());
    }
    Ok(())
}

pub fn export_asset_via_photokit(asset_id: &str, kind: MediaKind, dest: &Path) -> Result<()> {
    let helper = ensure_photokit_helper()?;
    let uuid = strip_asset_uuid(asset_id);
    let kind_arg = match kind {
        MediaKind::Photo => "photo",
        MediaKind::Video => "video",
        MediaKind::LivePhotoVideo => "live_photo_video",
    };

    let output = std::process::Command::new(&helper)
        .args(["--uuid", uuid, "--kind", kind_arg, "--dest"])
        .arg(dest)
        .output()
        .with_context(|| format!("Failed to invoke PhotoKit helper at {}", helper.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "PhotoKit export failed for {} ({}): {}",
            uuid,
            kind_arg,
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_live_mov_suffix() {
        assert_eq!(
            strip_asset_uuid("22A9A2BE-94E3-4B67-8560-D8D7C7575049:live-mov"),
            "22A9A2BE-94E3-4B67-8560-D8D7C7575049"
        );
        assert_eq!(
            strip_asset_uuid("22A9A2BE-94E3-4B67-8560-D8D7C7575049"),
            "22A9A2BE-94E3-4B67-8560-D8D7C7575049"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_photokit_helper_is_valid_executable() {
        assert!(!PHOTOKIT_BIN.is_empty());
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("icloud-bd-photokit");
        std::fs::write(&p, PHOTOKIT_BIN).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(p.is_file());
    }
}
