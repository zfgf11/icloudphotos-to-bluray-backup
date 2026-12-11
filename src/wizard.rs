use crate::cli::{BackupArgs, BurnArgs, PlanArgs, SourceFilterArgs, VerifyArgs};
use crate::config::{DiscProfile, EccMethod, PhotoFormat};
use crate::source::icloudpd::ensure_icloudpd_ready;
use crate::source::SourceKind;
use anyhow::Result;
use chrono::NaiveDate;
use dialoguer::{Confirm, Input, Select};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopMenuAction {
    Plan,
    PrepareIsos,
    BurnPrepared,
    BackupAndBurn,
    Verify,
    Catalog,
    Doctor,
}

pub fn prompt_top_menu() -> Result<TopMenuAction> {
    let items = &[
        "Plan backup & calculate redundancy options (dry-run)",
        "Prepare ISOs only — overnight download & ECC prep (burn later)",
        "Burn prepared ISOs to Blu-ray — feed & burn pending discs one by one",
        "Full backup & burn immediately (download -> ISO -> ECC -> burn)",
        "Verify or repair an already-burned Blu-ray disc",
        "List & inspect local backup catalog",
        "Run system check (doctor)",
    ];
    let idx = Select::new()
        .with_prompt("icloud-bd-backup — What would you like to do?")
        .items(items)
        .default(0)
        .interact()?;

    Ok(match idx {
        0 => TopMenuAction::Plan,
        1 => TopMenuAction::PrepareIsos,
        2 => TopMenuAction::BurnPrepared,
        3 => TopMenuAction::BackupAndBurn,
        4 => TopMenuAction::Verify,
        5 => TopMenuAction::Catalog,
        _ => TopMenuAction::Doctor,
    })
}

pub fn prompt_plan_args(defaults: PlanArgs) -> Result<PlanArgs> {
    let common = prompt_common_filter(defaults.common, true)?;

    let workdir_str: String = Input::new()
        .with_prompt("Working directory to check free space (optional, Enter to skip)")
        .allow_empty(true)
        .default(
            defaults
                .workdir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        )
        .interact_text()?;

    let workdir = if workdir_str.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(workdir_str.trim()))
    };

    Ok(PlanArgs {
        common,
        redundancy: defaults.redundancy,
        workdir,
        interactive: false,
    })
}

pub fn prompt_backup_args(defaults: BackupArgs, fixed_no_burn: Option<bool>) -> Result<BackupArgs> {
    let no_burn = match fixed_no_burn {
        Some(v) => v,
        None => {
            let mode_idx = Select::new()
                .with_prompt("Backup mode")
                .items(&[
                    "Prepare ISOs only (unattended download & ECC prep, burn later)",
                    "Full backup & burn immediately",
                ])
                .default(usize::from(!defaults.no_burn))
                .interact()?;
            mode_idx == 0
        }
    };

    let common = prompt_common_filter(defaults.common, false)?;

    let workdir_default = defaults
        .workdir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let workdir_str: String = Input::new()
        .with_prompt("Working directory on external SSD (for staging & ISOs)")
        .default(workdir_default)
        .validate_with(|input: &String| -> std::result::Result<(), &str> {
            if input.trim().is_empty() {
                Err("A working directory path is required")
            } else {
                Ok(())
            }
        })
        .interact_text()?;

    let redundancy_choices = &["15%", "20%", "25% (Recommended)", "35%"];
    let r_idx = Select::new()
        .with_prompt("Reed-Solomon ECC redundancy per disc")
        .items(redundancy_choices)
        .default(2)
        .interact()?;
    let redundancy = match r_idx {
        0 => 15,
        1 => 20,
        2 => 25,
        _ => 35,
    };

    let ecc_idx = Select::new()
        .with_prompt("Error-correction (ECC) codec")
        .items(&[
            "Built-in Reed-Solomon ECC (Integrated, no external install needed — Recommended)",
            "External dvdisaster RS02",
            "External dvdisaster RS03",
        ])
        .default(0)
        .interact()?;
    let ecc_method = match ecc_idx {
        0 => EccMethod::Builtin,
        1 => EccMethod::Rs02,
        _ => EccMethod::Rs03,
    };

    Ok(BackupArgs {
        common,
        workdir: Some(PathBuf::from(workdir_str.trim())),
        redundancy,
        ecc_method,
        skip_ecc: defaults.skip_ecc,
        no_burn,
        cleanup_iso: defaults.cleanup_iso,
        device: defaults.device,
        burn_speed: defaults.burn_speed,
        no_eject: defaults.no_eject,
        yes: defaults.yes,
        skip_space_check: defaults.skip_space_check,
        interactive: false,
    })
}

pub fn prompt_burn_args(defaults: BurnArgs, pending_count: usize) -> Result<BurnArgs> {
    let mut workdir = defaults.workdir.clone();
    let mut iso = defaults.iso.clone();

    if pending_count == 0 && iso.is_none() {
        let wd_str: String = Input::new()
            .with_prompt("Working directory containing `isos/` (or Enter to specify a single .iso)")
            .allow_empty(true)
            .interact_text()?;
        if !wd_str.trim().is_empty() {
            workdir = Some(PathBuf::from(wd_str.trim()));
        } else {
            let iso_str: String = Input::new()
                .with_prompt("Path to .iso file to burn (optional)")
                .allow_empty(true)
                .interact_text()?;
            iso = non_empty_path(&iso_str);
        }
    }

    let cleanup_iso = Confirm::new()
        .with_prompt("Delete each .iso file after a successful burn & verification?")
        .default(defaults.cleanup_iso)
        .interact()?;

    Ok(BurnArgs {
        workdir,
        disc_id: defaults.disc_id,
        iso,
        cleanup_iso,
        device: defaults.device,
        burn_speed: defaults.burn_speed,
        no_eject: defaults.no_eject,
        yes: defaults.yes,
        interactive: false,
    })
}

pub fn prompt_verify_args() -> Result<VerifyArgs> {
    let mount_str: String = Input::new()
        .with_prompt("Mounted disc path (e.g. /Volumes/BD_001, Enter to auto-detect)")
        .allow_empty(true)
        .interact_text()?;
    let dev_str: String = Input::new()
        .with_prompt("Optical device for dvdisaster -t (optional, e.g. /dev/sr0)")
        .allow_empty(true)
        .interact_text()?;
    let iso_str: String = Input::new()
        .with_prompt("ISO path to test with dvdisaster (optional)")
        .allow_empty(true)
        .interact_text()?;

    Ok(VerifyArgs {
        mount: non_empty_path(&mount_str),
        device: non_empty_string(&dev_str),
        iso: non_empty_path(&iso_str),
        repair_to: None,
        skip_ecc: false,
    })
}

fn prompt_common_filter(mut c: SourceFilterArgs, allow_manual_size: bool) -> Result<SourceFilterArgs> {
    let source_items = if allow_manual_size {
        vec![
            "Auto-detect (Apple Photos DB + guided iCloud download if needed)",
            "Local directory (exported folder)",
            "iCloud direct download (icloudpd)",
            "Manual GB size estimate only",
        ]
    } else {
        vec![
            "Auto-detect (Apple Photos DB + guided iCloud download if needed)",
            "Local directory (exported folder)",
            "iCloud direct download (icloudpd)",
        ]
    };

    let s_idx = Select::new()
        .with_prompt("Media source")
        .items(&source_items)
        .default(0)
        .interact()?;

    c.source = match s_idx {
        0 => SourceKind::Auto,
        1 => SourceKind::LocalDir,
        2 => SourceKind::Icloudpd,
        _ => SourceKind::Manual,
    };

    match c.source {
        SourceKind::Manual => {
            let gb: f64 = Input::new()
                .with_prompt("Approximate iCloud Photos size in GB (e.g. 150)")
                .default(c.size_gb.unwrap_or(100.0))
                .interact_text()?;
            c.size_gb = Some(gb);
        }
        SourceKind::LocalDir => {
            let dir: String = Input::new()
                .with_prompt("Local media input directory")
                .interact_text()?;
            c.input_dir = Some(PathBuf::from(dir.trim()));
        }
        SourceKind::Icloudpd => {
            ensure_icloudpd_ready(true)?;
            let email: String = Input::new()
                .with_prompt("Apple ID email for icloudpd")
                .interact_text()?;
            c.apple_id = Some(email.trim().to_string());
        }
        _ => {}
    }

    if c.source != SourceKind::Manual {
        let from_str: String = Input::new()
            .with_prompt("Start date YYYY-MM-DD (Enter for all)")
            .allow_empty(true)
            .interact_text()?;
        if !from_str.trim().is_empty() {
            c.from = Some(NaiveDate::parse_from_str(from_str.trim(), "%Y-%m-%d")?);
        }

        let to_str: String = Input::new()
            .with_prompt("End date YYYY-MM-DD (Enter for all)")
            .allow_empty(true)
            .interact_text()?;
        if !to_str.trim().is_empty() {
            c.to = Some(NaiveDate::parse_from_str(to_str.trim(), "%Y-%m-%d")?);
        }

        let include_videos = Confirm::new()
            .with_prompt("Include videos (.mov / .mp4)?")
            .default(true)
            .interact()?;
        c.no_videos = !include_videos;
        c.include_videos = include_videos;

        if !include_videos {
            let keep_live = Confirm::new()
                .with_prompt("Keep Live Photo companion .mov clips?")
                .default(true)
                .interact()?;
            c.no_live_videos = !keep_live;
        }
    }

    let format_idx = Select::new()
        .with_prompt("Archive file format")
        .items(&[
            "Original (HEIC / RAW / MOV — Recommended, smaller & lossless)",
            "Convert HEIC to JPEG (~35% larger, maximum legacy compatibility)",
        ])
        .default(0)
        .interact()?;
    c.format = if format_idx == 0 {
        PhotoFormat::Original
    } else {
        PhotoFormat::Jpeg
    };

    let disc_idx = Select::new()
        .with_prompt("Blu-ray disc size")
        .items(&["25 GB (BD-R SL)", "50 GB (BD-R DL)", "100 GB (BDXL)"])
        .default(1)
        .interact()?;
    c.disc = match disc_idx {
        0 => DiscProfile::Bd25,
        1 => DiscProfile::Bd50,
        _ => DiscProfile::Bd100,
    };

    Ok(c)
}

fn non_empty_string(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn non_empty_path(s: &str) -> Option<PathBuf> {
    non_empty_string(s).map(PathBuf::from)
}
