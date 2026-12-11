use crate::source::{is_heic_filename, AssetFilter, MediaAsset, MediaKind, MediaScanSummary};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const PHOTO_EXTS: &[&str] = &[
    "heic", "heif", "jpg", "jpeg", "png", "dng", "cr2", "cr3", "nef", "arw", "raf", "webp",
    "tif", "tiff",
];
const VIDEO_EXTS: &[&str] = &["mov", "mp4", "m4v", "avi", "mkv"];
const MAX_LIVE_PHOTO_VIDEO_BYTES: u64 = 25 * 1024 * 1024;

pub fn scan_local_dir(
    root: &Path,
    filter: &AssetFilter,
    backed_up_ids: &HashSet<String>,
) -> Result<MediaScanSummary> {
    if !root.exists() {
        bail!("Input directory does not exist: {}", root.display());
    }

    let mut raw_files: Vec<(PathBuf, String, u64, DateTime<Utc>)> = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            e.depth() == 0 || !name.starts_with('.')
        })
    {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path().to_path_buf();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !PHOTO_EXTS.contains(&ext.as_str()) && !VIDEO_EXTS.contains(&ext.as_str()) {
            continue;
        }

        let meta = entry
            .metadata()
            .with_context(|| format!("Failed to read metadata for {}", path.display()))?;
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let fallback_dt: DateTime<Utc> = meta
            .modified()
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(|_| Utc::now());
        let created_at = infer_date_from_rel_path(&rel).unwrap_or(fallback_dt);

        raw_files.push((path, rel, meta.len(), created_at));
    }

    // Identify Live Photo still+mov pairs inside the same parent directory with identical file stem.
    let mut still_keys: HashMap<(PathBuf, String), String> = HashMap::new();
    for (path, rel, _, _) in &raw_files {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if PHOTO_EXTS.contains(&ext.as_str()) {
            if let (Some(parent), Some(stem)) = (
                path.parent().map(Path::to_path_buf),
                path.file_stem().and_then(|s| s.to_str()),
            ) {
                still_keys.insert((parent, stem.to_ascii_lowercase()), rel.clone());
            }
        }
    }

    let mut live_group_map: HashMap<String, String> = HashMap::new();
    for (path, rel, size, _) in &raw_files {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "mov" && *size <= MAX_LIVE_PHOTO_VIDEO_BYTES {
            if let (Some(parent), Some(stem)) = (
                path.parent().map(Path::to_path_buf),
                path.file_stem().and_then(|s| s.to_str()),
            ) {
                if let Some(still_rel) = still_keys.get(&(parent, stem.to_ascii_lowercase())) {
                    let group_id = format!("live:{}", still_rel);
                    live_group_map.insert(still_rel.clone(), group_id.clone());
                    live_group_map.insert(rel.clone(), group_id);
                }
            }
        }
    }

    let mut assets = Vec::new();
    for (path, rel, size_bytes, created_at) in raw_files {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let live_group_id = live_group_map.get(&rel).cloned();
        let kind = if PHOTO_EXTS.contains(&ext.as_str()) {
            MediaKind::Photo
        } else if live_group_id.is_some() {
            MediaKind::LivePhotoVideo
        } else {
            MediaKind::Video
        };

        let original_filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        let asset = MediaAsset {
            id: format!("local:{rel}:{size_bytes}"),
            original_filename: original_filename.clone(),
            created_at,
            size_bytes,
            kind,
            is_heic: is_heic_filename(&original_filename),
            live_group_id,
            albums: Vec::new(),
            local_path: Some(path),
        };

        if filter.matches_asset(&asset, backed_up_ids) {
            assets.push(asset);
        }
    }

    assets.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
    Ok(MediaScanSummary {
        assets,
        missing_local_originals: 0,
        notes: vec![format!("Scanned local directory {}", root.display())],
    })
}

fn infer_date_from_rel_path(rel: &str) -> Option<DateTime<Utc>> {
    // Try YYYY-MM-DD in filename or path first, then YYYY/YYYY-MM or YYYY/MM/DD.
    for part in rel.split('/') {
        if part.len() >= 10 {
            if let Ok(d) = NaiveDate::parse_from_str(&part[..10], "%Y-%m-%d") {
                return d
                    .and_hms_opt(12, 0, 0)
                    .map(|dt| Utc.from_utc_datetime(&dt));
            }
        }
        if part.len() == 7 && part.chars().nth(4) == Some('-') {
            if let Ok(d) = NaiveDate::parse_from_str(&format!("{part}-01"), "%Y-%m-%d") {
                return d
                    .and_hms_opt(12, 0, 0)
                    .map(|dt| Utc.from_utc_datetime(&dt));
            }
        }
    }
    None
}
