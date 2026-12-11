pub mod builtin_ecc;
pub mod burner;
pub mod convert;
pub mod dvdisaster;
pub mod iso;

use crate::config::{DiscProfile, EccMethod, PhotoFormat, SECTOR_BYTES};
use crate::fs_util::{check_workdir_space, format_bytes};
use crate::manifest::{
    sha256_file, verify_mounted_disc_manifest, write_disc_metadata, CatalogEntry, DiscCatalog,
};
use crate::pipeline::builtin_ecc::{
    augment_iso_builtin, has_builtin_ecc, read_and_repair_builtin, verify_builtin,
};
use crate::pipeline::burner::{default_burner, BurnOptions, DiscBurner};
use crate::pipeline::convert::convert_staged_heic_to_jpeg;
use crate::pipeline::dvdisaster::{
    augment_iso, read_and_repair_disc, test_image_or_device, DvdisasterTarget, EccHealth,
    EccVerifyReport,
};
use crate::pipeline::iso::{IsoBuilder, SystemIsoBuilder};
use crate::planner::{iso_actual_redundancy_percent, max_iso_and_payload_bytes, DiscPlan};
use crate::source::icloudpd::{run_icloudpd_download, IcloudpdConfig};
use crate::source::local_dir::scan_local_dir;
use crate::source::photokit::export_asset_via_photokit;
use crate::source::AssetFilter;
use crate::state::{BackupState, DiscRecord, DiscStatus};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use console::style;
use dialoguer::{Confirm, Select};
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscStage {
    Planned,
    Staged,
    MetadataWritten,
    IsoBuilt,
    EccAugmented,
    Burned,
    Verified,
    Completed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscCheckpoint {
    pub disc_id: String,
    pub stage: DiscStage,
    pub entries: Vec<CatalogEntry>,
    pub iso_path: Option<String>,
    pub payload_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct BackupRunConfig {
    pub workdir: PathBuf,
    pub state_path: PathBuf,
    pub disc_profile: DiscProfile,
    pub redundancy_percent: u8,
    pub ecc_method: EccMethod,
    pub skip_ecc: bool,
    pub photo_format: PhotoFormat,
    pub no_burn: bool,
    pub cleanup_iso: bool,
    pub burn_device: Option<String>,
    pub burn_speed: Option<u32>,
    pub eject_after: bool,
    pub auto_yes: bool,
    pub skip_space_check: bool,
    pub use_photokit_fallback: bool,
    pub icloudpd_fallback: Option<IcloudpdConfig>,
}

#[derive(Debug, Clone)]
pub struct BackupRunReport {
    pub discs_processed: usize,
    pub files_archived: usize,
    pub total_payload_bytes: u64,
    pub generated_isos: Vec<PathBuf>,
}

pub fn run_backup_pipeline(
    discs: &[DiscPlan],
    cfg: &BackupRunConfig,
    state: &mut BackupState,
) -> Result<BackupRunReport> {
    if discs.is_empty() {
        println!("Nothing to back up — 0 discs planned.");
        return Ok(BackupRunReport {
            discs_processed: 0,
            files_archived: 0,
            total_payload_bytes: 0,
            generated_isos: Vec::new(),
        });
    }

    fs::create_dir_all(&cfg.workdir).with_context(|| {
        format!(
            "Failed to create working directory {}",
            cfg.workdir.display()
        )
    })?;
    let staging_root = cfg.workdir.join("staging");
    let isos_root = cfg.workdir.join("isos");
    let checkpoints_root = cfg.workdir.join("checkpoints");
    fs::create_dir_all(&staging_root)?;
    fs::create_dir_all(&isos_root)?;
    fs::create_dir_all(&checkpoints_root)?;

    let (max_iso_bytes, _) = max_iso_and_payload_bytes(cfg.disc_profile, cfg.redundancy_percent)?;
    let iso_builder = SystemIsoBuilder;
    let burner = default_burner();

    let mut report = BackupRunReport {
        discs_processed: 0,
        files_archived: 0,
        total_payload_bytes: 0,
        generated_isos: Vec::new(),
    };

    // If icloudpd fallback is needed (e.g. iCloud-only assets), track fetched date windows inside workdir.
    let icloud_cache_dir = cfg.workdir.join("icloud-cache");
    let mut fetched_windows: HashSet<(Option<chrono::NaiveDate>, Option<chrono::NaiveDate>)> =
        HashSet::new();

    for disc in discs {
        println!(
            "\n{} {} ({} files, ~{} payload)",
            style("==> Processing").cyan().bold(),
            style(&disc.disc_id).bold(),
            disc.assets.len(),
            format_bytes(disc.estimated_payload_bytes)
        );

        let disc_staging = staging_root.join(&disc.disc_id);
        let iso_path = isos_root.join(format!("{}.iso", disc.disc_id));
        let cp_path = checkpoints_root.join(format!("{}.checkpoint.json", disc.disc_id));

        let mut cp = load_checkpoint(&cp_path).unwrap_or(DiscCheckpoint {
            disc_id: disc.disc_id.clone(),
            stage: DiscStage::Planned,
            entries: Vec::new(),
            iso_path: Some(iso_path.to_string_lossy().to_string()),
            payload_bytes: 0,
        });

        // Space check before staging this disc
        if !cfg.skip_space_check && cp.stage < DiscStage::IsoBuilt {
            let required = disc.estimated_payload_bytes
                + cfg.disc_profile.total_disc_bytes()
                + (256 * 1024 * 1024);
            let check = check_workdir_space(&cfg.workdir, required)?;
            if !check.sufficient {
                bail!(
                    "Insufficient free space in workdir {}: {} free, {} needed for {} (staging + ISO). \
                     Free space or pass `--skip-space-check`.",
                    cfg.workdir.display(),
                    format_bytes(check.available_bytes),
                    format_bytes(check.required_bytes),
                    disc.disc_id
                );
            }
        }

        // Stage files if not already staged (or if staging dir was removed)
        if cp.stage < DiscStage::Staged || !disc_staging.exists() {
            fs::create_dir_all(&disc_staging)?;
            let pb = ProgressBar::new(disc.assets.len() as u64);
            pb.set_style(
                ProgressStyle::with_template(
                    "{spinner:.green} [{bar:35.cyan/blue}] {pos}/{len} Staging {msg}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );

            let mut entries = Vec::with_capacity(disc.assets.len());
            let mut total_bytes = 0u64;
            let mut skipped_in_disc = 0usize;

            for planned in &disc.assets {
                pb.set_message(planned.asset.original_filename.clone());

                let mut target_rel = planned.target_rel_path.clone();
                let mut dst_path = disc_staging.join(&target_rel);
                if let Some(parent) = dst_path.parent() {
                    fs::create_dir_all(parent)?;
                }

                match &planned.asset.local_path {
                    Some(p) if p.exists() => {
                        // Read-only copy from local source into staging
                        fs::copy(p, &dst_path).with_context(|| {
                            format!(
                                "Failed to copy {} to staging {}",
                                p.display(),
                                dst_path.display()
                            )
                        })?;
                        if let Ok(meta) = fs::metadata(p) {
                            if let Ok(mtime) = meta.modified() {
                                if let Ok(f) = fs::File::options().write(true).open(&dst_path) {
                                    let _ = f.set_modified(mtime);
                                }
                            }
                        }
                    }
                    _ if cfg.use_photokit_fallback => {
                        if let Err(err) = export_asset_via_photokit(
                            &planned.asset.id,
                            planned.asset.kind,
                            &dst_path,
                        ) {
                            skipped_in_disc += 1;
                            let warn_line = format!(
                                "[{}] SKIPPED {} ({}) [{}]: {err:#}",
                                disc.disc_id,
                                planned.asset.original_filename,
                                planned.asset.id,
                                planned.asset.kind
                            );
                            pb.println(format!("{} {warn_line}", style("Warning:").yellow().bold()));
                            if let Ok(mut logf) = fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(cfg.workdir.join("skipped_assets.log"))
                            {
                                use std::io::Write;
                                let _ = writeln!(logf, "{warn_line}");
                            }
                            pb.inc(1);
                            continue;
                        }
                    }
                    _ => {
                        let src_path = if let Some(ic_cfg) = &cfg.icloudpd_fallback {
                            if let Ok(found) =
                                find_cached_file(&icloud_cache_dir, &planned.asset.original_filename)
                            {
                                found
                            } else {
                                let window = (
                                    disc.earliest_date.map(|d| d.date_naive()),
                                    disc.latest_date.map(|d| d.date_naive()),
                                );
                                if fetched_windows.insert(window) {
                                    println!(
                                        "\n{} Fetching missing iCloud originals into {}...",
                                        style("Info:").yellow(),
                                        icloud_cache_dir.display()
                                    );
                                    let batch_filter = AssetFilter {
                                        from: window.0,
                                        to: window.1,
                                        include_videos: true,
                                        include_live_videos: true,
                                        only_new: false,
                                    };
                                    run_icloudpd_download(ic_cfg, &icloud_cache_dir, &batch_filter)?;
                                }
                                find_cached_file(&icloud_cache_dir, &planned.asset.original_filename)?
                            }
                        } else {
                            bail!(
                                "Asset '{}' ({}) is not downloaded locally on this Mac. \
                                 Run `icloud-bd-backup` interactively or pass `--apple-id <email>` so originals download directly into your external workdir.",
                                planned.asset.original_filename,
                                planned.asset.id
                            );
                        };
                        fs::copy(&src_path, &dst_path).with_context(|| {
                            format!(
                                "Failed to copy {} to staging {}",
                                src_path.display(),
                                dst_path.display()
                            )
                        })?;
                        if let Ok(meta) = fs::metadata(&src_path) {
                            if let Ok(mtime) = meta.modified() {
                                if let Ok(f) = fs::File::options().write(true).open(&dst_path) {
                                    let _ = f.set_modified(mtime);
                                }
                            }
                        }
                    }
                }

                if cfg.photo_format == PhotoFormat::Jpeg && planned.asset.is_heic {
                    dst_path = convert_staged_heic_to_jpeg(&dst_path)?;
                    target_rel = dst_path
                        .strip_prefix(&disc_staging)
                        .unwrap_or(&dst_path)
                        .to_string_lossy()
                        .replace('\\', "/");
                }

                let actual_size = fs::metadata(&dst_path)?.len();
                let sha256 = sha256_file(&dst_path)?;
                total_bytes += actual_size;

                entries.push(CatalogEntry {
                    id: planned.asset.id.clone(),
                    relative_path: target_rel,
                    original_filename: planned.asset.original_filename.clone(),
                    created_at: planned.asset.created_at,
                    kind: planned.asset.kind,
                    albums: planned.asset.albums.clone(),
                    size_bytes: actual_size,
                    sha256,
                });

                pb.inc(1);
            }
            pb.finish_and_clear();
            if skipped_in_disc > 0 {
                println!(
                    "  {} {skipped_in_disc} file(s) in {} could not be exported from iCloud (logged in {}).",
                    style("Warning:").yellow().bold(),
                    disc.disc_id,
                    cfg.workdir.join("skipped_assets.log").display()
                );
            }
            if entries.is_empty() {
                bail!("No files were successfully staged for {}.", disc.disc_id);
            }

            cp.entries = entries;
            cp.payload_bytes = total_bytes;
            cp.stage = DiscStage::Staged;
            save_checkpoint(&cp_path, &cp)?;
        }

        // Write manifest.sha256, catalog.json, README.txt
        if cp.stage < DiscStage::MetadataWritten {
            let catalog = DiscCatalog {
                disc_id: disc.disc_id.clone(),
                volume_id: disc.volume_id.clone(),
                created_at: Utc::now(),
                tool_version: env!("CARGO_PKG_VERSION").to_string(),
                disc_profile: cfg.disc_profile,
                target_sectors: cfg.disc_profile.target_sectors(),
                ecc_method: if cfg.skip_ecc {
                    None
                } else {
                    Some(cfg.ecc_method)
                },
                redundancy_percent: cfg.redundancy_percent,
                photo_format: cfg.photo_format,
                earliest_date: disc.earliest_date,
                latest_date: disc.latest_date,
                total_files: cp.entries.len(),
                total_bytes: cp.payload_bytes,
                entries: cp.entries.clone(),
            };
            write_disc_metadata(&disc_staging, &catalog)?;
            cp.stage = DiscStage::MetadataWritten;
            save_checkpoint(&cp_path, &cp)?;
        }

        // Build UDF/ISO
        if cp.stage < DiscStage::IsoBuilt || !iso_path.exists() {
            println!("  Building UDF/ISO image at {}...", iso_path.display());
            let iso_bytes = iso_builder.build_iso(
                &disc_staging,
                &iso_path,
                &disc.volume_id,
                cfg.disc_profile,
                max_iso_bytes,
            )?;
            let actual_ecc_pct = iso_actual_redundancy_percent(iso_bytes, cfg.disc_profile);
            println!(
                "  ISO built: {} (max disc size {}, available ECC space ~{:.1}%)",
                format_bytes(iso_bytes),
                format_bytes(cfg.disc_profile.target_sectors() * SECTOR_BYTES),
                actual_ecc_pct
            );
            cp.stage = DiscStage::IsoBuilt;
            save_checkpoint(&cp_path, &cp)?;
        }

        // Augment ISO with Reed-Solomon ECC (built-in ICBD-RS1 or external dvdisaster)
        if cp.stage < DiscStage::EccAugmented {
            if cfg.skip_ecc {
                println!(
                    "  {} Skipping Reed-Solomon ECC (--skip-ecc).",
                    style("Warning:").yellow()
                );
            } else {
                let augmented_size = match cfg.ecc_method {
                    EccMethod::Builtin => {
                        println!(
                            "  Embedding built-in Reed-Solomon ECC ({} target sectors)...",
                            cfg.disc_profile.target_sectors()
                        );
                        augment_iso_builtin(
                            &iso_path,
                            cfg.disc_profile.target_sectors(),
                            true,
                        )?
                    }
                    EccMethod::Rs02 | EccMethod::Rs03 => {
                        println!(
                            "  Adding dvdisaster {} error correction ({} target sectors)...",
                            cfg.ecc_method,
                            cfg.disc_profile.target_sectors()
                        );
                        augment_iso(
                            &iso_path,
                            cfg.ecc_method,
                            cfg.disc_profile.target_sectors(),
                        )?
                    }
                };
                println!("  ECC embedded. Final image size: {}", format_bytes(augmented_size));
            }
            cp.stage = DiscStage::EccAugmented;
            save_checkpoint(&cp_path, &cp)?;
        }

        // Clean up staging directory once ISO (and ECC) is safely on disk
        if disc_staging.exists() {
            let _ = fs::remove_dir_all(&disc_staging);
        }

        let mut disc_status = DiscStatus::IsoCreated;
        let mut verify_ok_opt = None;
        let mut verify_summary_opt = None;

        if !cfg.no_burn {
            if !cfg.auto_yes {
                let prompt = format!(
                    "Insert blank {} disc for {} and press Enter to burn (or 'n' to skip burning)",
                    cfg.disc_profile, disc.disc_id
                );
                let proceed = Confirm::new()
                    .with_prompt(prompt)
                    .default(true)
                    .interact()?;
                if !proceed {
                    println!("  Skipping burn for {}. ISO kept at {}", disc.disc_id, iso_path.display());
                    record_disc_in_state(
                        state,
                        &cfg.state_path,
                        disc,
                        &cp,
                        cfg,
                        DiscStatus::IsoCreated,
                        Some(&iso_path),
                        None,
                        None,
                    )?;
                    report.discs_processed += 1;
                    report.files_archived += cp.entries.len();
                    report.total_payload_bytes += cp.payload_bytes;
                    report.generated_isos.push(iso_path);
                    continue;
                }
            }

            if cp.stage < DiscStage::Burned {
                println!("  Burning {} to optical disc...", iso_path.display());
                burner.burn_iso(
                    &iso_path,
                    &BurnOptions {
                        device: cfg.burn_device.clone(),
                        speed: cfg.burn_speed,
                    },
                )?;
                cp.stage = DiscStage::Burned;
                save_checkpoint(&cp_path, &cp)?;
            }

            disc_status = DiscStatus::BurnedUnverified;
            if cp.stage < DiscStage::Verified {
                let (next_status, v_ok, v_summary) = post_burn_verify_disc(
                    burner.as_ref(),
                    &disc.volume_id,
                    cfg.burn_device.as_deref(),
                    cfg.skip_ecc,
                )?;
                disc_status = next_status;
                verify_ok_opt = v_ok;
                verify_summary_opt = v_summary;
                cp.stage = DiscStage::Verified;
                save_checkpoint(&cp_path, &cp)?;
            }

            if cfg.eject_after {
                let _ = burner.eject(cfg.burn_device.as_deref());
            }

            if cfg.cleanup_iso && disc_status == DiscStatus::BurnedAndVerified && iso_path.exists() {
                let _ = fs::remove_file(&iso_path);
            }
        }

        let stored_iso_path = if iso_path.exists() {
            Some(iso_path.as_path())
        } else {
            None
        };
        record_disc_in_state(
            state,
            &cfg.state_path,
            disc,
            &cp,
            cfg,
            disc_status,
            stored_iso_path,
            verify_ok_opt,
            verify_summary_opt,
        )?;

        cp.stage = DiscStage::Completed;
        let _ = fs::remove_file(&cp_path);

        report.discs_processed += 1;
        report.files_archived += cp.entries.len();
        report.total_payload_bytes += cp.payload_bytes;
        if iso_path.exists() {
            report.generated_isos.push(iso_path);
        }
    }

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn record_disc_in_state(
    state: &mut BackupState,
    state_path: &Path,
    disc: &DiscPlan,
    cp: &DiscCheckpoint,
    cfg: &BackupRunConfig,
    status: DiscStatus,
    iso_path: Option<&Path>,
    verify_ok: Option<bool>,
    verify_summary: Option<String>,
) -> Result<()> {
    let record = DiscRecord {
        disc_number: disc.disc_number,
        disc_id: disc.disc_id.clone(),
        volume_id: disc.volume_id.clone(),
        created_at: Utc::now(),
        disc_profile: cfg.disc_profile,
        ecc_method: if cfg.skip_ecc {
            None
        } else {
            Some(cfg.ecc_method)
        },
        redundancy_percent: cfg.redundancy_percent,
        photo_format: cfg.photo_format,
        status,
        iso_path: iso_path.map(|p| p.to_string_lossy().to_string()),
        earliest_date: disc.earliest_date,
        latest_date: disc.latest_date,
        payload_bytes: cp.payload_bytes,
        total_files: cp.entries.len(),
        last_verified_at: verify_ok.map(|_| Utc::now()),
        last_verify_ok: verify_ok,
        last_verify_summary: verify_summary,
        entries: cp.entries.clone(),
    };
    state.upsert_disc(record);
    state.save_atomic(state_path)?;
    Ok(())
}

fn find_cached_file(cache_dir: &Path, original_filename: &str) -> Result<PathBuf> {
    if !cache_dir.exists() {
        bail!("iCloud cache directory does not exist yet: {}", cache_dir.display());
    }
    let summary = scan_local_dir(
        cache_dir,
        &AssetFilter {
            only_new: false,
            ..Default::default()
        },
        &HashSet::new(),
    )?;
    for asset in &summary.assets {
        if asset.original_filename == original_filename {
            if let Some(p) = &asset.local_path {
                return Ok(p.clone());
            }
        }
    }
    for asset in &summary.assets {
        if asset
            .original_filename
            .eq_ignore_ascii_case(original_filename)
        {
            if let Some(p) = &asset.local_path {
                return Ok(p.clone());
            }
        }
    }
    bail!(
        "Downloaded iCloud cache in {} did not contain '{}'",
        cache_dir.display(),
        original_filename
    );
}

fn load_checkpoint(path: &Path) -> Option<DiscCheckpoint> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_checkpoint(path: &Path, cp: &DiscCheckpoint) -> Result<()> {
    let json = serde_json::to_string_pretty(cp)?;
    fs::write(path, json)?;
    Ok(())
}

fn post_burn_verify_disc(
    burner: &dyn DiscBurner,
    volume_id: &str,
    burn_device: Option<&str>,
    skip_ecc: bool,
) -> Result<(DiscStatus, Option<bool>, Option<String>)> {
    let mut all_ok = true;
    let mut summaries = Vec::new();

    if !skip_ecc {
        if let Some(dev) = burn_device {
            println!("  Running post-burn ECC verification on {dev}...");
            let target = DvdisasterTarget::Device(dev.to_string());
            let ecc_rep = verify_ecc_auto(&target, true)?;
            println!("  ECC verify: {} ({})", ecc_rep.health, ecc_rep.summary);
            if ecc_rep.health == EccHealth::Failed {
                all_ok = false;
            }
            summaries.push(format!("ECC: {}", ecc_rep.health));
        }
    }

    if let Some(mount_dir) = burner.find_mounted_disc(volume_id) {
        println!(
            "  Verifying manifest.sha256 on mounted disc {}...",
            mount_dir.display()
        );
        let m_rep = verify_mounted_disc_manifest(&mount_dir, true)?;
        if !m_rep.is_ok() {
            all_ok = false;
        }
        summaries.push(format!(
            "Manifest: {}/{} files OK",
            m_rep.ok_count, m_rep.total_checked
        ));
    }

    let verify_ok_opt = if summaries.is_empty() {
        None
    } else {
        Some(all_ok)
    };
    let verify_summary_opt = if summaries.is_empty() {
        None
    } else {
        Some(summaries.join("; "))
    };
    let status = if all_ok && !summaries.is_empty() {
        DiscStatus::BurnedAndVerified
    } else {
        DiscStatus::BurnedUnverified
    };

    Ok((status, verify_ok_opt, verify_summary_opt))
}

#[derive(Debug, Clone)]
pub struct BurnPreparedConfig {
    pub workdir: Option<PathBuf>,
    pub disc_id: Option<String>,
    pub standalone_iso: Option<PathBuf>,
    pub cleanup_iso: bool,
    pub burn_device: Option<String>,
    pub burn_speed: Option<u32>,
    pub eject_after: bool,
    pub auto_yes: bool,
    pub state_path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct BurnPreparedReport {
    pub discs_burned: usize,
    pub discs_verified: usize,
    pub discs_skipped: usize,
    pub remaining_pending: usize,
}

pub fn run_burn_prepared(
    cfg: &BurnPreparedConfig,
    state: &mut BackupState,
) -> Result<BurnPreparedReport> {
    let burner = default_burner();
    burn_prepared_with_burner(cfg, state, burner.as_ref())
}

pub fn burn_prepared_with_burner(
    cfg: &BurnPreparedConfig,
    state: &mut BackupState,
    burner: &dyn DiscBurner,
) -> Result<BurnPreparedReport> {
    let mut pending = state.pending_unburned_discs(cfg.disc_id.as_deref());

    // If `--iso <path>` matches a pending catalog disc, filter the queue to that disc;
    // otherwise treat it as a standalone ISO burn.
    if let Some(iso_arg) = &cfg.standalone_iso {
        let matched: Vec<DiscRecord> = pending
            .iter()
            .filter(|d| {
                d.iso_path
                    .as_deref()
                    .map(|p| Path::new(p) == iso_arg.as_path())
                    .unwrap_or(false)
                    || iso_arg
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|stem| stem.eq_ignore_ascii_case(&d.disc_id))
                        .unwrap_or(false)
            })
            .cloned()
            .collect();

        if matched.is_empty() {
            return burn_standalone_iso(iso_arg, cfg, burner);
        }
        pending = matched;
    }

    if pending.is_empty() {
        println!("No pending unburned ISOs in catalog.");
        if let Some(wd) = &cfg.workdir {
            let isos_dir = wd.join("isos");
            if isos_dir.is_dir() {
                let mut found_isos: Vec<PathBuf> = fs::read_dir(&isos_dir)?
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("iso"))
                            .unwrap_or(false)
                    })
                    .collect();
                found_isos.sort();
                if !found_isos.is_empty() {
                    println!("Found untracked ISO file(s) in {}:", isos_dir.display());
                    for p in found_isos {
                        println!("  - {} (burn directly with `--iso \"{}\"`)", p.display(), p.display());
                    }
                }
            }
        }
        return Ok(BurnPreparedReport::default());
    }

    let mut queue: Vec<(DiscRecord, PathBuf)> = Vec::with_capacity(pending.len());
    for record in pending {
        let iso_path = resolve_prepared_iso_path(&record, cfg.workdir.as_deref())?;
        queue.push((record, iso_path));
    }

    println!(
        "\n{} ({} pending disc(s)):",
        style("Prepared Blu-ray Burn Queue").bold(),
        queue.len()
    );
    for (rec, iso_path) in &queue {
        let iso_size = fs::metadata(iso_path).map(|m| m.len()).unwrap_or(0);
        let span = match (rec.earliest_date, rec.latest_date) {
            (Some(a), Some(b)) => format!("{}..{}", a.format("%Y-%m-%d"), b.format("%Y-%m-%d")),
            _ => "N/A".to_string(),
        };
        println!(
            "  {}  {:<12}  {:>9}  {:>5} files  ({span})  {}",
            style(&rec.disc_id).cyan().bold(),
            rec.disc_profile.display_name(),
            format_bytes(iso_size),
            rec.total_files,
            iso_path.display()
        );
    }

    let mut report = BurnPreparedReport::default();
    let total = queue.len();

    for (idx, (mut record, iso_path)) in queue.into_iter().enumerate() {
        if !cfg.auto_yes {
            let options = &[
                format!(
                    "[{}/{}] Insert blank {} & burn {} now",
                    idx + 1,
                    total,
                    record.disc_profile,
                    record.disc_id
                ),
                format!("Skip {} for now (keep in queue)", record.disc_id),
                "Stop here & burn remaining discs later".to_string(),
            ];
            let choice = Select::new()
                .with_prompt(format!("Ready for {}", record.disc_id))
                .items(options)
                .default(0)
                .interact()?;

            match choice {
                0 => {}
                1 => {
                    report.discs_skipped += 1;
                    continue;
                }
                _ => {
                    println!(
                        "Stopping burn queue. Remaining pending discs stay queued for your next `burn` run."
                    );
                    break;
                }
            }
        }

        println!(
            "\n{} [{}/{}] Burning {} ({})...",
            style("==>").cyan().bold(),
            idx + 1,
            total,
            style(&record.disc_id).bold(),
            iso_path.display()
        );
        burner.burn_iso(
            &iso_path,
            &BurnOptions {
                device: cfg.burn_device.clone(),
                speed: cfg.burn_speed,
            },
        )?;

        let (disc_status, verify_ok_opt, verify_summary_opt) = post_burn_verify_disc(
            burner,
            &record.volume_id,
            cfg.burn_device.as_deref(),
            record.ecc_method.is_none(),
        )?;

        if cfg.eject_after {
            let _ = burner.eject(cfg.burn_device.as_deref());
        }

        record.status = disc_status;
        record.last_verified_at = verify_ok_opt.map(|_| Utc::now());
        record.last_verify_ok = verify_ok_opt;
        record.last_verify_summary = verify_summary_opt;

        let verify_failed = verify_ok_opt == Some(false);
        if cfg.cleanup_iso && disc_status == DiscStatus::BurnedAndVerified && iso_path.exists() {
            fs::remove_file(&iso_path).with_context(|| {
                format!("Failed to clean up burned ISO {}", iso_path.display())
            })?;
            record.iso_path = None;
        }

        state.upsert_disc(record.clone());
        state.save_atomic(&cfg.state_path)?;

        report.discs_burned += 1;
        if disc_status == DiscStatus::BurnedAndVerified {
            report.discs_verified += 1;
        }

        if verify_failed {
            bail!(
                "Post-burn verification failed for {}. The ISO file was kept at {}",
                record.disc_id,
                iso_path.display()
            );
        }
    }

    report.remaining_pending = state.pending_unburned_discs(None).len();
    Ok(report)
}

fn burn_standalone_iso(
    iso_path: &Path,
    cfg: &BurnPreparedConfig,
    burner: &dyn DiscBurner,
) -> Result<BurnPreparedReport> {
    if !iso_path.is_file() {
        bail!("ISO file does not exist: {}", iso_path.display());
    }
    let iso_size = fs::metadata(iso_path)?.len();
    let has_ecc = has_builtin_ecc(&DvdisasterTarget::Iso(iso_path.to_path_buf()));
    println!(
        "Standalone ISO: {} ({}, built-in ECC: {})",
        iso_path.display(),
        format_bytes(iso_size),
        if has_ecc { "yes" } else { "no/external" }
    );

    if !cfg.auto_yes {
        let proceed = Confirm::new()
            .with_prompt(format!(
                "Insert a blank Blu-ray disc and burn {} now?",
                iso_path.display()
            ))
            .default(true)
            .interact()?;
        if !proceed {
            return Ok(BurnPreparedReport {
                discs_skipped: 1,
                ..Default::default()
            });
        }
    }

    burner.burn_iso(
        iso_path,
        &BurnOptions {
            device: cfg.burn_device.clone(),
            speed: cfg.burn_speed,
        },
    )?;

    let mut verified = false;
    if let Some(dev) = &cfg.burn_device {
        if has_ecc || dvdisaster::resolve_dvdisaster_bin().is_some() {
            let rep = verify_ecc_auto(&DvdisasterTarget::Device(dev.clone()), true)?;
            println!("  Post-burn ECC verify: {} ({})", rep.health, rep.summary);
            if rep.health == EccHealth::Failed {
                bail!("Post-burn ECC verification failed for {}", iso_path.display());
            }
            verified = true;
        }
    }

    if cfg.eject_after {
        let _ = burner.eject(cfg.burn_device.as_deref());
    }

    if cfg.cleanup_iso && verified {
        fs::remove_file(iso_path)?;
    }

    Ok(BurnPreparedReport {
        discs_burned: 1,
        discs_verified: usize::from(verified),
        discs_skipped: 0,
        remaining_pending: 0,
    })
}

fn resolve_prepared_iso_path(record: &DiscRecord, workdir: Option<&Path>) -> Result<PathBuf> {
    if let Some(recorded) = &record.iso_path {
        let p = PathBuf::from(recorded);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(wd) = workdir {
        let fallback = wd.join("isos").join(format!("{}.iso", record.disc_id));
        if fallback.is_file() {
            return Ok(fallback);
        }
    }
    bail!(
        "Prepared ISO for {} was not found (recorded path: {}). Pass `--workdir <path>` if you moved it.",
        record.disc_id,
        record.iso_path.as_deref().unwrap_or("<none>")
    );
}

#[derive(Debug, Clone)]
pub struct VerifyRequest {
    pub mount_dir: Option<PathBuf>,
    pub device: Option<String>,
    pub iso_path: Option<PathBuf>,
    pub repair_to: Option<PathBuf>,
    pub skip_ecc: bool,
    pub state_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub overall_ok: bool,
    pub repaired_iso: Option<PathBuf>,
}

pub fn run_verify(req: &VerifyRequest, state: &mut BackupState) -> Result<VerifyOutcome> {
    let mut mount_dir = req.mount_dir.clone();

    // Auto-detect mounted backup disc on macOS if user passed no explicit target
    if mount_dir.is_none() && req.device.is_none() && req.iso_path.is_none() {
        mount_dir = auto_detect_mounted_backup_volume();
        if mount_dir.is_none() {
            bail!(
                "No target specified and no mounted BD_* / BD-* archive disc found in /Volumes.\n\
                 Pass `--mount <path>`, `--device <dev>`, or `--iso <path>`."
            );
        }
    }

    let mut repaired_iso = None;
    let mut overall_ok = true;
    let mut summary_parts = Vec::new();
    let mut matched_disc_id: Option<String> = None;

    if let Some(repair_out) = &req.repair_to {
        let source_target = if let Some(dev) = &req.device {
            DvdisasterTarget::Device(dev.clone())
        } else if let Some(iso) = &req.iso_path {
            DvdisasterTarget::Iso(iso.clone())
        } else {
            bail!("`--repair-to` requires `--device <dev>` or `--iso <damaged.iso>`.");
        };

        let rep = if has_builtin_ecc(&source_target) {
            println!("Reading & repairing built-in Reed-Solomon image into {}...", repair_out.display());
            read_and_repair_builtin(&source_target, repair_out, true)?
        } else {
            let DvdisasterTarget::Device(dev) = &source_target else {
                bail!("External `dvdisaster` repair requires `--device <dev>` (or use an image with built-in ICBD-RS1 ECC).");
            };
            println!("Reading optical disc {dev} via dvdisaster and repairing into {}...", repair_out.display());
            read_and_repair_disc(dev, repair_out)?
        };

        println!("  Repair & test result: {} ({})", rep.health, rep.summary);
        if rep.health == EccHealth::Failed {
            println!("{}", rep.raw_output);
            overall_ok = false;
        }
        summary_parts.push(format!("Repair ECC: {}", rep.health));
        repaired_iso = Some(repair_out.clone());
    } else if !req.skip_ecc {
        if let Some(dev) = &req.device {
            println!("Testing optical disc sectors on {dev}...");
            let rep = verify_ecc_auto(&DvdisasterTarget::Device(dev.clone()), true)?;
            println!("  ECC verify: {} ({})", rep.health, rep.summary);
            if rep.health != EccHealth::Healthy {
                println!("{}", rep.raw_output);
            }
            if rep.health == EccHealth::Failed {
                overall_ok = false;
            }
            summary_parts.push(format!("Device ECC: {}", rep.health));
        } else if let Some(iso) = &req.iso_path {
            println!("Testing ISO image ECC on {}...", iso.display());
            let rep = verify_ecc_auto(&DvdisasterTarget::Iso(iso.clone()), true)?;
            println!("  ECC verify: {} ({})", rep.health, rep.summary);
            if rep.health != EccHealth::Healthy {
                println!("{}", rep.raw_output);
            }
            if rep.health == EccHealth::Failed {
                overall_ok = false;
            }
            summary_parts.push(format!("ISO ECC: {}", rep.health));
        }
    }

    if let Some(mdir) = &mount_dir {
        println!("Verifying SHA-256 checksums in {}...", mdir.display());
        let mrep = verify_mounted_disc_manifest(mdir, true)?;
        matched_disc_id = mrep.disc_id.clone();
        println!(
            "  Manifest: {}/{} files verified OK",
            mrep.ok_count, mrep.total_checked
        );
        if !mrep.missing_files.is_empty() {
            println!("  Missing files ({}): {:?}", mrep.missing_files.len(), mrep.missing_files);
        }
        if !mrep.mismatched_files.is_empty() {
            println!(
                "  SHA-256 mismatches ({}): {:?}",
                mrep.mismatched_files.len(),
                mrep.mismatched_files
            );
        }
        if !mrep.unreadable_files.is_empty() {
            println!(
                "  Unreadable files ({}): {:?}",
                mrep.unreadable_files.len(),
                mrep.unreadable_files
            );
        }
        if !mrep.is_ok() {
            overall_ok = false;
        }
        summary_parts.push(format!(
            "Manifest: {}/{} OK",
            mrep.ok_count, mrep.total_checked
        ));
    }

    if let Some(disc_id) = matched_disc_id {
        if !summary_parts.is_empty()
            && state.update_verification(&disc_id, Utc::now(), overall_ok, summary_parts.join("; "))
        {
            let _ = state.save_atomic(&req.state_path);
        }
    }

    Ok(VerifyOutcome {
        overall_ok,
        repaired_iso,
    })
}

fn verify_ecc_auto(target: &DvdisasterTarget, show_progress: bool) -> Result<EccVerifyReport> {
    if has_builtin_ecc(target) {
        verify_builtin(target, show_progress)
    } else {
        test_image_or_device(target)
    }
}

fn auto_detect_mounted_backup_volume() -> Option<PathBuf> {
    let volumes = Path::new("/Volumes");
    if !volumes.exists() {
        return None;
    }
    let entries = fs::read_dir(volumes).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("manifest.sha256").exists() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::{max_iso_and_payload_bytes, pack_assets_into_discs};

    #[test]
    fn end_to_end_local_backup_creates_iso_and_updates_incremental_state() {
        let tmp = tempfile::tempdir().unwrap();
        let source_dir = tmp.path().join("source");
        let workdir = tmp.path().join("workdir");
        let state_path = tmp.path().join("state/backup-state.json");
        fs::create_dir_all(source_dir.join("2024/2024-07")).unwrap();

        let p1 = source_dir.join("2024/2024-07/IMG_100.HEIC");
        let p2 = source_dir.join("2024/2024-07/IMG_101.JPG");
        fs::write(&p1, b"fake-heic-photo-data-12345").unwrap();
        fs::write(&p2, b"fake-jpeg-photo-data-67890").unwrap();
        let p1_before = fs::read(&p1).unwrap();

        let filter = AssetFilter::default();
        let mut state = BackupState::load(&state_path).unwrap();
        let backed_up = state.backed_up_asset_ids(false);
        let summary = scan_local_dir(&source_dir, &filter, &backed_up).unwrap();
        assert_eq!(summary.assets.len(), 2);

        let (_, max_payload) = max_iso_and_payload_bytes(DiscProfile::Bd50, 25).unwrap();
        let discs = pack_assets_into_discs(&summary.assets, max_payload, 1, PhotoFormat::Original).unwrap();
        assert_eq!(discs.len(), 1);

        let cfg = BackupRunConfig {
            workdir: workdir.clone(),
            state_path: state_path.clone(),
            disc_profile: DiscProfile::Bd50,
            redundancy_percent: 25,
            ecc_method: EccMethod::Rs02,
            skip_ecc: true,
            photo_format: PhotoFormat::Original,
            no_burn: true,
            cleanup_iso: false,
            burn_device: None,
            burn_speed: None,
            eject_after: false,
            auto_yes: true,
            skip_space_check: true,
            use_photokit_fallback: false,
            icloudpd_fallback: None,
        };

        let report = run_backup_pipeline(&discs, &cfg, &mut state).unwrap();
        assert_eq!(report.discs_processed, 1);
        assert_eq!(report.files_archived, 2);
        assert!(workdir.join("isos/BD-001.iso").exists());
        assert_eq!(fs::read(&p1).unwrap(), p1_before);

        // Reload state and verify incremental scan skips already-backed-up assets
        let reloaded = BackupState::load(&state_path).unwrap();
        assert_eq!(reloaded.discs.len(), 1);
        assert_eq!(reloaded.discs[0].disc_id, "BD-001");
        let new_scan =
            scan_local_dir(&source_dir, &filter, &reloaded.backed_up_asset_ids(false)).unwrap();
        assert_eq!(new_scan.assets.len(), 0);
    }

    #[test]
    fn real_udf_iso_with_builtin_ecc_repairs_damaged_payload_via_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let media = staging.join("media/2024/2024-08");
        fs::create_dir_all(&media).unwrap();
        let photo_data: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
        fs::write(media.join("IMG_500.HEIC"), &photo_data).unwrap();

        let iso_path = tmp.path().join("BD-001.iso");
        let iso_builder = SystemIsoBuilder;
        let orig_iso_size = iso_builder
            .build_iso(
                &staging,
                &iso_path,
                "BD_001",
                DiscProfile::Bd25,
                4096 * SECTOR_BYTES,
            )
            .unwrap();

        let target_sectors = 4096u64;
        augment_iso_builtin(&iso_path, target_sectors, false).unwrap();
        let clean_prefix = fs::read(&iso_path).unwrap()[..orig_iso_size as usize].to_vec();

        // Corrupt 100 sectors inside the UDF ISO payload area
        let mut damaged = fs::read(&iso_path).unwrap();
        for s in 10..110 {
            damaged[s * (SECTOR_BYTES as usize)] ^= 0xff;
            damaged[s * (SECTOR_BYTES as usize) + 123] ^= 0x55;
        }
        fs::write(&iso_path, &damaged).unwrap();

        let state_path = tmp.path().join("state.json");
        let mut state = BackupState::default();
        let repaired_iso = tmp.path().join("BD-001-repaired.iso");

        let outcome = run_verify(
            &VerifyRequest {
                mount_dir: None,
                device: None,
                iso_path: Some(iso_path),
                repair_to: Some(repaired_iso.clone()),
                skip_ecc: false,
                state_path,
            },
            &mut state,
        )
        .unwrap();

        assert!(outcome.overall_ok);
        let repaired_bytes = fs::read(&repaired_iso).unwrap();
        assert_eq!(&repaired_bytes[..orig_iso_size as usize], clean_prefix.as_slice());
    }

    struct MockDiscBurner {
        burned_isos: std::sync::Mutex<Vec<PathBuf>>,
        ejected: std::sync::Mutex<usize>,
        mount_map: std::collections::HashMap<String, PathBuf>,
    }

    impl DiscBurner for MockDiscBurner {
        fn burn_iso(&self, iso_path: &Path, _opts: &BurnOptions) -> Result<()> {
            self.burned_isos.lock().unwrap().push(iso_path.to_path_buf());
            Ok(())
        }

        fn find_mounted_disc(&self, volume_id: &str) -> Option<PathBuf> {
            self.mount_map.get(volume_id).cloned()
        }

        fn eject(&self, _device: Option<&str>) -> Result<()> {
            *self.ejected.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[test]
    fn two_stage_prepare_overnight_then_burn_queue_updates_state_and_cleans_up_isos() {
        let tmp = tempfile::tempdir().unwrap();
        let source_dir = tmp.path().join("source");
        let workdir = tmp.path().join("workdir");
        let state_path = tmp.path().join("state/backup-state.json");
        fs::create_dir_all(source_dir.join("2024/2024-09")).unwrap();

        let f1 = source_dir.join("2024/2024-09/IMG_001.HEIC");
        let f2 = source_dir.join("2024/2024-09/IMG_002.HEIC");
        fs::write(&f1, vec![1u8; 600]).unwrap();
        fs::write(&f2, vec![2u8; 600]).unwrap();

        let mut state = BackupState::load(&state_path).unwrap();
        let summary =
            scan_local_dir(&source_dir, &AssetFilter::default(), &HashSet::new()).unwrap();
        // Force split across 2 discs (BD-001 and BD-002) using max_payload = 700
        let discs = pack_assets_into_discs(&summary.assets, 700, 1, PhotoFormat::Original).unwrap();
        assert_eq!(discs.len(), 2);

        // Stage 1: Overnight "Prepare ISOs only"
        let prep_cfg = BackupRunConfig {
            workdir: workdir.clone(),
            state_path: state_path.clone(),
            disc_profile: DiscProfile::Bd50,
            redundancy_percent: 25,
            ecc_method: EccMethod::Builtin,
            skip_ecc: true,
            photo_format: PhotoFormat::Original,
            no_burn: true,
            cleanup_iso: false,
            burn_device: None,
            burn_speed: None,
            eject_after: false,
            auto_yes: true,
            skip_space_check: true,
            use_photokit_fallback: false,
            icloudpd_fallback: None,
        };
        let prep_report = run_backup_pipeline(&discs, &prep_cfg, &mut state).unwrap();
        assert_eq!(prep_report.discs_processed, 2);
        assert_eq!(state.pending_unburned_discs(None).len(), 2);

        let iso1 = workdir.join("isos/BD-001.iso");
        let iso2 = workdir.join("isos/BD-002.iso");
        assert!(iso1.is_file());
        assert!(iso2.is_file());

        // Prepare mock mounted folders with matching manifest.sha256 for post-burn verification
        let mut mount_map = std::collections::HashMap::new();
        for rec in state.pending_unburned_discs(None) {
            let mdir = tmp.path().join("mounts").join(&rec.volume_id);
            for entry in &rec.entries {
                let p = mdir.join(&entry.relative_path);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                let src = if entry.original_filename == "IMG_001.HEIC" {
                    &f1
                } else {
                    &f2
                };
                fs::copy(src, &p).unwrap();
            }
            let catalog = DiscCatalog {
                disc_id: rec.disc_id.clone(),
                volume_id: rec.volume_id.clone(),
                created_at: rec.created_at,
                tool_version: env!("CARGO_PKG_VERSION").to_string(),
                disc_profile: rec.disc_profile,
                target_sectors: rec.disc_profile.target_sectors(),
                ecc_method: rec.ecc_method,
                redundancy_percent: rec.redundancy_percent,
                photo_format: rec.photo_format,
                earliest_date: rec.earliest_date,
                latest_date: rec.latest_date,
                total_files: rec.total_files,
                total_bytes: rec.payload_bytes,
                entries: rec.entries.clone(),
            };
            write_disc_metadata(&mdir, &catalog).unwrap();
            mount_map.insert(rec.volume_id.clone(), mdir);
        }

        // Stage 2: Next-day "Burn prepared ISOs"
        let mock_burner = MockDiscBurner {
            burned_isos: std::sync::Mutex::new(Vec::new()),
            ejected: std::sync::Mutex::new(0),
            mount_map,
        };
        let burn_cfg = BurnPreparedConfig {
            workdir: Some(workdir.clone()),
            disc_id: None,
            standalone_iso: None,
            cleanup_iso: true,
            burn_device: None,
            burn_speed: None,
            eject_after: true,
            auto_yes: true,
            state_path: state_path.clone(),
        };

        let mut reloaded = BackupState::load(&state_path).unwrap();
        let burn_report =
            burn_prepared_with_burner(&burn_cfg, &mut reloaded, &mock_burner).unwrap();

        assert_eq!(burn_report.discs_burned, 2);
        assert_eq!(burn_report.discs_verified, 2);
        assert_eq!(burn_report.remaining_pending, 0);
        assert_eq!(*mock_burner.burned_isos.lock().unwrap(), vec![iso1.clone(), iso2.clone()]);
        assert_eq!(*mock_burner.ejected.lock().unwrap(), 2);
        assert!(!iso1.exists());
        assert!(!iso2.exists());

        let final_state = BackupState::load(&state_path).unwrap();
        assert!(final_state.pending_unburned_discs(None).is_empty());
        assert!(final_state
            .discs
            .iter()
            .all(|d| d.status == DiscStatus::BurnedAndVerified));
    }
}
