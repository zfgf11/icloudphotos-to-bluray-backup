pub mod icloudpd;
pub mod local_dir;
pub mod macos_photos;
pub mod photokit;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Photo,
    Video,
    LivePhotoVideo,
}

impl std::fmt::Display for MediaKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaKind::Photo => f.write_str("Photo"),
            MediaKind::Video => f.write_str("Video"),
            MediaKind::LivePhotoVideo => f.write_str("LivePhotoVideo"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaAsset {
    pub id: String,
    pub original_filename: String,
    pub created_at: DateTime<Utc>,
    pub size_bytes: u64,
    pub kind: MediaKind,
    pub is_heic: bool,
    pub live_group_id: Option<String>,
    pub albums: Vec<String>,
    pub local_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct AssetFilter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub include_videos: bool,
    pub include_live_videos: bool,
    pub only_new: bool,
}

impl Default for AssetFilter {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            include_videos: true,
            include_live_videos: true,
            only_new: true,
        }
    }
}

impl AssetFilter {
    pub fn matches_asset(&self, asset: &MediaAsset, backed_up_ids: &HashSet<String>) -> bool {
        if self.only_new && backed_up_ids.contains(&asset.id) {
            return false;
        }
        match asset.kind {
            MediaKind::Photo => {}
            MediaKind::Video if !self.include_videos => return false,
            MediaKind::LivePhotoVideo if !self.include_live_videos => return false,
            _ => {}
        }
        if let Some(from) = self.from {
            if let Some(start) = from
                .and_hms_opt(0, 0, 0)
                .map(|dt| Utc.from_utc_datetime(&dt))
            {
                if asset.created_at < start {
                    return false;
                }
            }
        }
        if let Some(to) = self.to {
            if let Some(end) = to
                .and_hms_opt(23, 59, 59)
                .map(|dt| Utc.from_utc_datetime(&dt))
            {
                if asset.created_at > end {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum SourceKind {
    #[default]
    Auto,
    MacosPhotos,
    LocalDir,
    Icloudpd,
    Manual,
}

#[derive(Debug, Clone, Default)]
pub struct MediaScanSummary {
    pub assets: Vec<MediaAsset>,
    pub missing_local_originals: usize,
    pub notes: Vec<String>,
}

pub fn is_heic_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".heic") || lower.ends_with(".heif")
}
