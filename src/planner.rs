use crate::config::{
    DiscProfile, PhotoFormat, HEIC_TO_JPEG_SIZE_FACTOR, SECTOR_BYTES,
};
use crate::fs_util::allocate_unique_rel_path;
use crate::source::MediaAsset;
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone)]
pub struct RedundancyOption {
    pub redundancy_percent: u8,
    pub max_payload_bytes: u64,
    pub ecc_bytes_per_full_disc: u64,
    pub discs_needed: usize,
    pub effective_avg_redundancy_percent: f64,
}

#[derive(Debug, Clone)]
pub struct PlannedAsset {
    pub asset: MediaAsset,
    pub target_rel_path: String,
}

#[derive(Debug, Clone)]
pub struct DiscPlan {
    pub disc_number: u32,
    pub disc_id: String,
    pub volume_id: String,
    pub estimated_payload_bytes: u64,
    pub earliest_date: Option<DateTime<Utc>>,
    pub latest_date: Option<DateTime<Utc>>,
    pub assets: Vec<PlannedAsset>,
}

pub fn max_iso_and_payload_bytes(profile: DiscProfile, redundancy_percent: u8) -> Result<(u64, u64)> {
    if !(5..=60).contains(&redundancy_percent) {
        bail!("Redundancy must be between 5% and 60% (got {redundancy_percent}%)");
    }
    let total_disc_bytes = profile.total_disc_bytes();
    let max_iso_bytes =
        ((total_disc_bytes as f64) * (1.0 - (redundancy_percent as f64 / 100.0))).floor() as u64;
    let max_payload_bytes = max_iso_bytes.saturating_sub(profile.udf_overhead_bytes());
    if max_payload_bytes < 100 * 1024 * 1024 {
        bail!("Usable payload capacity per disc is too small for {profile} at {redundancy_percent}% redundancy");
    }
    Ok((max_iso_bytes, max_payload_bytes))
}

pub fn estimated_asset_bytes(asset: &MediaAsset, format: PhotoFormat) -> u64 {
    if format == PhotoFormat::Jpeg && asset.is_heic {
        ((asset.size_bytes as f64) * HEIC_TO_JPEG_SIZE_FACTOR).ceil() as u64
    } else {
        asset.size_bytes
    }
}

pub fn compute_redundancy_options(
    total_media_bytes: u64,
    profile: DiscProfile,
    tiers: &[u8],
) -> Result<Vec<RedundancyOption>> {
    let total_disc_bytes = profile.total_disc_bytes();
    let mut out = Vec::with_capacity(tiers.len());

    for &pct in tiers {
        let (max_iso_bytes, max_payload_bytes) = max_iso_and_payload_bytes(profile, pct)?;
        let ecc_bytes_per_full_disc = total_disc_bytes.saturating_sub(max_iso_bytes);
        let discs_needed = if total_media_bytes == 0 {
            0
        } else {
            total_media_bytes.div_ceil(max_payload_bytes) as usize
        };

        let effective_avg_redundancy_percent = if discs_needed == 0 {
            pct as f64
        } else {
            let total_capacity = (discs_needed as u64) * total_disc_bytes;
            let total_used_iso = total_media_bytes + (discs_needed as u64) * profile.udf_overhead_bytes();
            let total_ecc = total_capacity.saturating_sub(total_used_iso);
            (total_ecc as f64 / total_capacity as f64) * 100.0
        };

        out.push(RedundancyOption {
            redundancy_percent: pct,
            max_payload_bytes,
            ecc_bytes_per_full_disc,
            discs_needed,
            effective_avg_redundancy_percent,
        });
    }

    Ok(out)
}

pub fn compute_redundancy_options_for_assets(
    assets: &[MediaAsset],
    profile: DiscProfile,
    tiers: &[u8],
    format: PhotoFormat,
    starting_disc_number: u32,
) -> Result<Vec<RedundancyOption>> {
    let total_disc_bytes = profile.total_disc_bytes();
    let total_media_bytes: u64 = assets.iter().map(|a| estimated_asset_bytes(a, format)).sum();
    let mut out = Vec::with_capacity(tiers.len());

    for &pct in tiers {
        let (max_iso_bytes, max_payload_bytes) = max_iso_and_payload_bytes(profile, pct)?;
        let ecc_bytes_per_full_disc = total_disc_bytes.saturating_sub(max_iso_bytes);
        let packed = pack_assets_into_discs(assets, max_payload_bytes, starting_disc_number, format)?;
        let discs_needed = packed.len();

        let effective_avg_redundancy_percent = if discs_needed == 0 {
            pct as f64
        } else {
            let total_capacity = (discs_needed as u64) * total_disc_bytes;
            let total_used_iso = total_media_bytes + (discs_needed as u64) * profile.udf_overhead_bytes();
            let total_ecc = total_capacity.saturating_sub(total_used_iso);
            (total_ecc as f64 / total_capacity as f64) * 100.0
        };

        out.push(RedundancyOption {
            redundancy_percent: pct,
            max_payload_bytes,
            ecc_bytes_per_full_disc,
            discs_needed,
            effective_avg_redundancy_percent,
        });
    }

    Ok(out)
}

pub fn pack_assets_into_discs(
    assets: &[MediaAsset],
    max_payload_bytes: u64,
    starting_disc_number: u32,
    format: PhotoFormat,
) -> Result<Vec<DiscPlan>> {
    if assets.is_empty() {
        return Ok(Vec::new());
    }

    // Group Live Photo still+video pairs together so they are never split across discs.
    let mut grouped: BTreeMap<String, Vec<&MediaAsset>> = BTreeMap::new();
    for asset in assets {
        let key = asset
            .live_group_id
            .clone()
            .unwrap_or_else(|| format!("single:{}", asset.id));
        grouped.entry(key).or_default().push(asset);
    }

    let mut units: Vec<(DateTime<Utc>, String, Vec<&MediaAsset>, u64)> = grouped
        .into_values()
        .map(|mut members| {
            members.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
            let earliest = members.iter().map(|m| m.created_at).min().unwrap_or_else(Utc::now);
            let tie_name = members[0].original_filename.clone();
            let unit_bytes: u64 = members.iter().map(|m| estimated_asset_bytes(m, format)).sum();
            (earliest, tie_name, members, unit_bytes)
        })
        .collect();

    units.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut discs: Vec<DiscPlan> = Vec::new();
    let mut current_disc_num = starting_disc_number;
    let mut current_assets: Vec<PlannedAsset> = Vec::new();
    let mut current_bytes: u64 = 0;
    let mut used_paths: HashSet<String> = HashSet::new();

    for (_, _, members, unit_bytes) in units {
        if unit_bytes > max_payload_bytes {
            bail!(
                "Asset '{}' ({} bytes) exceeds single-disc usable payload capacity ({} bytes). \
                 Choose a larger disc profile (--disc 100gb) or lower redundancy (--redundancy).",
                members[0].original_filename,
                unit_bytes,
                max_payload_bytes
            );
        }

        if !current_assets.is_empty() && current_bytes + unit_bytes > max_payload_bytes {
            discs.push(finalize_disc_plan(current_disc_num, current_assets, current_bytes));
            current_disc_num += 1;
            current_assets = Vec::new();
            current_bytes = 0;
            used_paths.clear();
        }

        for member in members {
            let folder = format!(
                "media/{}/{}",
                member.created_at.format("%Y"),
                member.created_at.format("%Y-%m")
            );
            let target_rel_path =
                allocate_unique_rel_path(&folder, &member.original_filename, &mut used_paths);
            let est = estimated_asset_bytes(member, format);
            current_assets.push(PlannedAsset {
                asset: member.clone(),
                target_rel_path,
            });
            current_bytes += est;
        }
    }

    if !current_assets.is_empty() {
        discs.push(finalize_disc_plan(current_disc_num, current_assets, current_bytes));
    }

    Ok(discs)
}

fn finalize_disc_plan(
    disc_number: u32,
    assets: Vec<PlannedAsset>,
    estimated_payload_bytes: u64,
) -> DiscPlan {
    let earliest_date = assets.iter().map(|a| a.asset.created_at).min();
    let latest_date = assets.iter().map(|a| a.asset.created_at).max();
    DiscPlan {
        disc_number,
        disc_id: format!("BD-{disc_number:03}"),
        volume_id: format!("BD_{disc_number:03}"),
        estimated_payload_bytes,
        earliest_date,
        latest_date,
        assets,
    }
}

pub fn iso_actual_redundancy_percent(iso_bytes_before_ecc: u64, profile: DiscProfile) -> f64 {
    let total_bytes = profile.target_sectors() * SECTOR_BYTES;
    if total_bytes == 0 {
        return 0.0;
    }
    let ecc_bytes = total_bytes.saturating_sub(iso_bytes_before_ecc);
    (ecc_bytes as f64 / total_bytes as f64) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_REDUNDANCY_TIERS;
    use crate::source::MediaKind;
    use chrono::TimeZone;

    fn make_asset(id: &str, name: &str, day: u32, size: u64, kind: MediaKind, group: Option<&str>) -> MediaAsset {
        MediaAsset {
            id: id.into(),
            original_filename: name.into(),
            created_at: Utc.with_ymd_and_hms(2024, 6, day, 10, 0, 0).unwrap(),
            size_bytes: size,
            kind,
            is_heic: name.to_ascii_lowercase().ends_with(".heic"),
            live_group_id: group.map(str::to_string),
            albums: Vec::new(),
            local_path: None,
        }
    }

    #[test]
    fn redundancy_options_math_for_140gb_on_bd50() {
        let bytes = 140 * 1_000_000_000u64;
        let opts = compute_redundancy_options(bytes, DiscProfile::Bd50, DEFAULT_REDUNDANCY_TIERS).unwrap();
        assert_eq!(opts.len(), 5);
        // At 10% redundancy ~41 GiB payload -> 4 discs; at 35% ~29.6 GiB payload -> 5 discs
        assert!(opts[0].discs_needed <= opts[4].discs_needed);
        assert_eq!(opts[0].discs_needed, 4);
        assert_eq!(opts[4].discs_needed, 5);
    }

    #[test]
    fn live_photo_pair_never_splits_across_discs() {
        let assets = vec![
            make_asset("1", "IMG_01.HEIC", 1, 700, MediaKind::Photo, None),
            make_asset("2", "IMG_02.HEIC", 2, 250, MediaKind::Photo, Some("live:2")),
            make_asset("3", "IMG_02.MOV", 2, 250, MediaKind::LivePhotoVideo, Some("live:2")),
            make_asset("4", "IMG_01.HEIC", 3, 100, MediaKind::Photo, None),
        ];

        // Max payload = 1000 bytes:
        // IMG_01 (700) fits on BD-001. Adding live pair (500) would exceed 1000, so BOTH go to BD-002!
        let discs = pack_assets_into_discs(&assets, 1000, 1, PhotoFormat::Original).unwrap();
        assert_eq!(discs.len(), 2);
        assert_eq!(discs[0].disc_id, "BD-001");
        assert_eq!(discs[0].assets.len(), 1);
        assert_eq!(discs[1].disc_id, "BD-002");
        assert_eq!(discs[1].assets.len(), 3);
        assert_eq!(discs[1].assets[0].target_rel_path, "media/2024/2024-06/IMG_02.HEIC");
        assert_eq!(discs[1].assets[1].target_rel_path, "media/2024/2024-06/IMG_02.MOV");
        assert_eq!(discs[1].assets[2].target_rel_path, "media/2024/2024-06/IMG_01.HEIC");
    }
}
