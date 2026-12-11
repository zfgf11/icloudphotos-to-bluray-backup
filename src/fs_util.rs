use anyhow::{Context, Result};
use std::collections::HashSet;
use std::ffi::CString;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct SpaceCheck {
    pub available_bytes: u64,
    pub required_bytes: u64,
    pub sufficient: bool,
}

/// Returns available unprivileged bytes on the filesystem containing `path`
/// (walking up to the nearest existing ancestor directory).
pub fn available_space_bytes(path: &Path) -> Result<u64> {
    let mut probe = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    while !probe.exists() {
        if !probe.pop() {
            probe = PathBuf::from("/");
            break;
        }
    }

    let c_path = CString::new(probe.as_os_str().as_bytes())
        .with_context(|| format!("Invalid path for statvfs: {}", probe.display()))?;

    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is a valid NUL-terminated string and `stat` is a properly aligned struct buffer.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("statvfs failed for {}", probe.display()));
    }

    // SAFETY: `statvfs` returned 0, so `stat` is initialized.
    let stat = unsafe { stat.assume_init() };
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Ok((stat.f_bavail as u64).saturating_mul(block_size))
}

pub fn check_workdir_space(workdir: &Path, required_bytes: u64) -> Result<SpaceCheck> {
    let available_bytes = available_space_bytes(workdir)?;
    Ok(SpaceCheck {
        available_bytes,
        required_bytes,
        sufficient: available_bytes >= required_bytes,
    })
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' => '_',
            _ => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

/// Allocates a collision-free relative Unix path inside `folder` (e.g. `media/2023/2023-07/IMG_0001__2.HEIC`).
pub fn allocate_unique_rel_path(
    folder: &str,
    filename: &str,
    used_paths: &mut HashSet<String>,
) -> String {
    let safe_name = sanitize_filename(filename);
    let candidate = format!("{folder}/{safe_name}");
    if used_paths.insert(candidate.clone()) {
        return candidate;
    }

    let path_ref = Path::new(&safe_name);
    let stem = path_ref
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("file");
    let ext = path_ref.extension().and_then(|s| s.to_str());

    let mut counter = 2usize;
    loop {
        let renamed = match ext {
            Some(e) if !e.is_empty() => format!("{stem}__{counter}.{e}"),
            _ => format!("{stem}__{counter}"),
        };
        let next = format!("{folder}/{renamed}");
        if used_paths.insert(next.clone()) {
            return next;
        }
        counter += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_preserves_extension() {
        let mut used = HashSet::new();
        assert_eq!(
            allocate_unique_rel_path("media/2024/2024-01", "IMG_0001.HEIC", &mut used),
            "media/2024/2024-01/IMG_0001.HEIC"
        );
        assert_eq!(
            allocate_unique_rel_path("media/2024/2024-01", "IMG_0001.HEIC", &mut used),
            "media/2024/2024-01/IMG_0001__2.HEIC"
        );
        assert_eq!(
            allocate_unique_rel_path("media/2024/2024-01", "IMG_0001.HEIC", &mut used),
            "media/2024/2024-01/IMG_0001__3.HEIC"
        );
    }

    #[test]
    fn available_space_works_on_temp_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = available_space_bytes(tmp.path()).unwrap();
        assert!(bytes > 0);
    }
}
