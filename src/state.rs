use crate::config::{DiscProfile, EccMethod, PhotoFormat};
use crate::manifest::CatalogEntry;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscStatus {
    IsoCreated,
    BurnedAndVerified,
    BurnedUnverified,
}

impl std::fmt::Display for DiscStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiscStatus::IsoCreated => f.write_str("ISO ready (not burned)"),
            DiscStatus::BurnedAndVerified => f.write_str("Burned & verified"),
            DiscStatus::BurnedUnverified => f.write_str("Burned (unverified)"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscRecord {
    pub disc_number: u32,
    pub disc_id: String,
    pub volume_id: String,
    pub created_at: DateTime<Utc>,
    pub disc_profile: DiscProfile,
    pub ecc_method: Option<EccMethod>,
    pub redundancy_percent: u8,
    pub photo_format: PhotoFormat,
    pub status: DiscStatus,
    pub iso_path: Option<String>,
    pub earliest_date: Option<DateTime<Utc>>,
    pub latest_date: Option<DateTime<Utc>>,
    pub payload_bytes: u64,
    pub total_files: usize,
    pub last_verified_at: Option<DateTime<Utc>>,
    pub last_verify_ok: Option<bool>,
    pub last_verify_summary: Option<String>,
    pub entries: Vec<CatalogEntry>,
}

#[derive(Debug, Clone)]
pub struct CatalogSearchHit<'a> {
    pub disc: &'a DiscRecord,
    pub entry: &'a CatalogEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupState {
    pub version: u32,
    pub discs: Vec<DiscRecord>,
}

impl Default for BackupState {
    fn default() -> Self {
        Self {
            version: 1,
            discs: Vec::new(),
        }
    }
}

impl BackupState {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read state file {}", path.display()))?;
        let state: BackupState = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse state file {}", path.display()))?;
        Ok(state)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create state directory {}", parent.display())
            })?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("backup-state.json"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        fs::write(&tmp_path, json)
            .with_context(|| format!("Failed to write temp state file {}", tmp_path.display()))?;
        fs::rename(&tmp_path, path)
            .with_context(|| format!("Failed to atomically save state file {}", path.display()))?;
        Ok(())
    }

    pub fn backed_up_asset_ids(&self, ignore_unburned: bool) -> HashSet<String> {
        let mut ids = HashSet::new();
        for disc in &self.discs {
            if ignore_unburned && disc.status == DiscStatus::IsoCreated {
                continue;
            }
            for entry in &disc.entries {
                ids.insert(entry.id.clone());
            }
        }
        ids
    }

    pub fn next_disc_number(&self) -> u32 {
        self.discs
            .iter()
            .map(|d| d.disc_number)
            .max()
            .unwrap_or(0)
            + 1
    }

    pub fn pending_unburned_discs(&self, filter_disc_id: Option<&str>) -> Vec<DiscRecord> {
        let mut pending: Vec<DiscRecord> = self
            .discs
            .iter()
            .filter(|d| d.status == DiscStatus::IsoCreated)
            .filter(|d| {
                filter_disc_id
                    .map(|id| d.disc_id.eq_ignore_ascii_case(id.trim()))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        pending.sort_by_key(|d| d.disc_number);
        pending
    }

    pub fn upsert_disc(&mut self, record: DiscRecord) {
        if let Some(existing) = self.discs.iter_mut().find(|d| d.disc_id == record.disc_id) {
            *existing = record;
        } else {
            self.discs.push(record);
            self.discs.sort_by_key(|d| d.disc_number);
        }
    }

    pub fn update_verification(
        &mut self,
        disc_id: &str,
        verified_at: DateTime<Utc>,
        ok: bool,
        summary: String,
    ) -> bool {
        if let Some(disc) = self.discs.iter_mut().find(|d| d.disc_id == disc_id) {
            disc.last_verified_at = Some(verified_at);
            disc.last_verify_ok = Some(ok);
            disc.last_verify_summary = Some(summary);
            if ok && disc.status == DiscStatus::BurnedUnverified {
                disc.status = DiscStatus::BurnedAndVerified;
            }
            true
        } else {
            false
        }
    }

    pub fn search(&self, query: &str) -> Vec<CatalogSearchHit<'_>> {
        let q = query.trim().to_lowercase();
        let mut hits = Vec::new();
        for disc in &self.discs {
            for entry in &disc.entries {
                let date_str = entry.created_at.format("%Y-%m-%d").to_string();
                let matches = entry.original_filename.to_lowercase().contains(&q)
                    || entry.relative_path.to_lowercase().contains(&q)
                    || entry.sha256.to_lowercase().starts_with(&q)
                    || date_str.contains(&q)
                    || entry.albums.iter().any(|a| a.to_lowercase().contains(&q))
                    || disc.disc_id.to_lowercase() == q;
                if matches {
                    hits.push(CatalogSearchHit { disc, entry });
                }
            }
        }
        hits
    }
}
