mod cli;
mod config;
mod doctor;
mod fs_util;
mod manifest;
mod pipeline;
mod planner;
mod source;
mod state;
mod wizard;

use crate::cli::{
    BackupArgs, BurnArgs, CatalogAction, Cli, Commands, PlanArgs, SourceFilterArgs, VerifyArgs,
};
use crate::config::{
    default_state_file_path, DEFAULT_REDUNDANCY_TIERS, HEIC_TO_JPEG_SIZE_FACTOR,
    RECOMMENDED_REDUNDANCY_PERCENT,
};
use crate::fs_util::{check_workdir_space, format_bytes};
use crate::pipeline::{
    run_backup_pipeline, run_burn_prepared, run_verify, BackupRunConfig, BurnPreparedConfig,
    VerifyRequest,
};
use crate::planner::{
    compute_redundancy_options, compute_redundancy_options_for_assets, max_iso_and_payload_bytes,
    pack_assets_into_discs, RedundancyOption,
};
use crate::source::icloudpd::{
    build_icloudpd_args, ensure_icloudpd_ready, run_icloudpd_download, IcloudpdConfig,
};
use crate::source::local_dir::scan_local_dir;
use crate::source::macos_photos::{
    default_photos_library_path, is_library_readable, scan_photos_sqlite,
};
use crate::source::photokit::check_photokit_authorization;
use crate::source::{AssetFilter, MediaScanSummary, SourceKind};
use crate::state::BackupState;
use crate::wizard::{
    prompt_backup_args, prompt_burn_args, prompt_plan_args, prompt_top_menu, prompt_verify_args,
    TopMenuAction,
};
use anyhow::{bail, Result};
use clap::{CommandFactory, Parser};
use console::style;
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;

fn main() {
    if let Err(err) = run() {
        eprintln!("{} {err:#}", style("Error:").red().bold());
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let state_path = cli
        .state_file
        .clone()
        .unwrap_or_else(default_state_file_path);

    let mut fixed_no_burn: Option<bool> = None;
    let command = match cli.command {
        Some(cmd) => cmd,
        None => {
            if std::io::stdin().is_terminal() {
                match prompt_top_menu()? {
                    TopMenuAction::Plan => Commands::Plan(PlanArgs {
                        common: default_filter_args(),
                        redundancy: None,
                        workdir: None,
                        interactive: true,
                    }),
                    TopMenuAction::PrepareIsos => {
                        fixed_no_burn = Some(true);
                        Commands::Prepare(default_backup_args(true, true))
                    }
                    TopMenuAction::BurnPrepared => Commands::Burn(BurnArgs {
                        workdir: None,
                        disc_id: None,
                        iso: None,
                        cleanup_iso: false,
                        device: None,
                        burn_speed: None,
                        no_eject: false,
                        yes: false,
                        interactive: true,
                    }),
                    TopMenuAction::BackupAndBurn => {
                        fixed_no_burn = Some(false);
                        Commands::Backup(default_backup_args(false, true))
                    }
                    TopMenuAction::Verify => Commands::Verify(prompt_verify_args()?),
                    TopMenuAction::Catalog => Commands::Status,
                    TopMenuAction::Doctor => Commands::Doctor,
                }
            } else {
                Cli::command().print_help()?;
                println!();
                return Ok(());
            }
        }
    };

    match command {
        Commands::Doctor => {
            doctor::run_doctor(Some(&state_path));
        }
        Commands::Status => {
            handle_catalog_list(&state_path)?;
        }
        Commands::Catalog(args) => match args.action {
            CatalogAction::List => handle_catalog_list(&state_path)?,
            CatalogAction::Search { query } => handle_catalog_search(&state_path, &query)?,
        },
        Commands::Plan(mut args) => {
            if args.interactive {
                args = prompt_plan_args(args)?;
            }
            handle_plan(args, &state_path)?;
        }
        Commands::Prepare(mut args) => {
            args.no_burn = true;
            if args.interactive {
                args = prompt_backup_args(args, Some(true))?;
                args.no_burn = true;
            }
            handle_backup(args, &state_path)?;
        }
        Commands::Burn(args) => {
            handle_burn(args, &state_path)?;
        }
        Commands::Backup(mut args) => {
            if args.interactive {
                args = prompt_backup_args(args, fixed_no_burn)?;
            }
            handle_backup(args, &state_path)?;
        }
        Commands::Verify(args) => {
            handle_verify(args, &state_path)?;
        }
    }

    Ok(())
}

fn default_backup_args(no_burn: bool, interactive: bool) -> BackupArgs {
    BackupArgs {
        common: default_filter_args(),
        workdir: None,
        redundancy: RECOMMENDED_REDUNDANCY_PERCENT,
        ecc_method: Default::default(),
        skip_ecc: false,
        no_burn,
        cleanup_iso: false,
        device: None,
        burn_speed: None,
        no_eject: false,
        yes: false,
        skip_space_check: false,
        interactive,
    }
}

fn default_filter_args() -> SourceFilterArgs {
    SourceFilterArgs {
        source: SourceKind::Auto,
        size_gb: None,
        photos_library: None,
        input_dir: None,
        apple_id: None,
        cookie_dir: None,
        album: None,
        from: None,
        to: None,
        include_videos: false,
        no_videos: false,
        no_live_videos: false,
        include_backed_up: false,
        format: Default::default(),
        disc: Default::default(),
    }
}

fn build_asset_filter(common: &SourceFilterArgs) -> AssetFilter {
    AssetFilter {
        from: common.from,
        to: common.to,
        include_videos: common.videos_enabled(),
        include_live_videos: !common.no_live_videos,
        only_new: !common.include_backed_up,
    }
}

fn build_redundancy_tiers(custom: Option<u8>) -> Vec<u8> {
    let mut tiers: Vec<u8> = DEFAULT_REDUNDANCY_TIERS.to_vec();
    if let Some(c) = custom {
        if !tiers.contains(&c) {
            tiers.push(c);
            tiers.sort_unstable();
        }
    }
    tiers
}

fn handle_plan(args: PlanArgs, state_path: &PathBuf) -> Result<()> {
    let state = BackupState::load(state_path)?;
    let backed_up = if args.common.include_backed_up {
        HashSet::new()
    } else {
        state.backed_up_asset_ids(false)
    };
    let filter = build_asset_filter(&args.common);
    let tiers = build_redundancy_tiers(args.redundancy);

    if let Some(gb) = args.common.size_gb {
        if gb <= 0.0 {
            bail!("--size-gb must be greater than 0");
        }
        let mut total_bytes = (gb * 1_000_000_000.0).round() as u64;
        if args.common.format == crate::config::PhotoFormat::Jpeg {
            total_bytes = ((total_bytes as f64) * HEIC_TO_JPEG_SIZE_FACTOR).round() as u64;
        }
        let options = compute_redundancy_options(total_bytes, args.common.disc, &tiers)?;
        print_plan_header(
            &format!("Manual estimate ({gb:.1} GB decimal)"),
            args.common.disc,
            args.common.format,
            None,
            0,
            total_bytes,
            &[],
        );
        print_redundancy_table(&options, args.redundancy);
        print_workdir_space_note(args.workdir.as_ref(), args.common.disc)?;
        return Ok(());
    }

    let resolved = resolve_scan_for_plan(&args.common, &filter, &backed_up, state.next_disc_number())?;
    let total_bytes: u64 = resolved
        .assets
        .iter()
        .map(|a| crate::planner::estimated_asset_bytes(a, args.common.format))
        .sum();

    let options = compute_redundancy_options_for_assets(
        &resolved.assets,
        args.common.disc,
        &tiers,
        args.common.format,
        state.next_disc_number(),
    )?;

    print_plan_header(
        "Scanned media library",
        args.common.disc,
        args.common.format,
        Some(resolved.assets.len()),
        resolved.missing_local_originals,
        total_bytes,
        &resolved.notes,
    );
    print_redundancy_table(&options, args.redundancy);
    print_workdir_space_note(args.workdir.as_ref(), args.common.disc)?;
    Ok(())
}

fn handle_backup(args: BackupArgs, state_path: &PathBuf) -> Result<()> {
    let Some(workdir) = args.workdir.clone() else {
        bail!("--workdir <path> is required (use your external SSD path, or pass --interactive).");
    };

    let mut state = BackupState::load(state_path)?;
    let backed_up = if args.common.include_backed_up {
        HashSet::new()
    } else {
        state.backed_up_asset_ids(false)
    };
    let filter = build_asset_filter(&args.common);

    let (summary, use_photokit_fallback, icloudpd_fallback) =
        resolve_scan_for_backup(&args.common, &filter, &backed_up, &workdir)?;

    for note in &summary.notes {
        println!("{} {note}", style("Note:").cyan());
    }

    if summary.assets.is_empty() {
        println!(
            "{} No matching new assets found to back up.",
            style("Done:").green().bold()
        );
        return Ok(());
    }

    let (_, max_payload) = max_iso_and_payload_bytes(args.common.disc, args.redundancy)?;
    let discs = pack_assets_into_discs(
        &summary.assets,
        max_payload,
        state.next_disc_number(),
        args.common.format,
    )?;

    println!(
        "\nPlanned {} disc(s) for {} file(s) using {} ({}% target ECC redundancy):",
        style(discs.len()).bold(),
        summary.assets.len(),
        args.common.disc,
        args.redundancy
    );
    for d in &discs {
        let span = match (d.earliest_date, d.latest_date) {
            (Some(a), Some(b)) => format!("{}..{}", a.format("%Y-%m-%d"), b.format("%Y-%m-%d")),
            _ => "N/A".to_string(),
        };
        println!(
            "  {}  {:>5} files  {:>10}  ({span})",
            style(&d.disc_id).bold(),
            d.assets.len(),
            format_bytes(d.estimated_payload_bytes)
        );
    }

    if args.no_burn && !args.skip_space_check {
        let first_staging = discs.first().map(|d| d.estimated_payload_bytes).unwrap_or(0);
        let total_overnight_bytes =
            (discs.len() as u64) * args.common.disc.total_disc_bytes() + first_staging;
        if let Ok(check) = check_workdir_space(&workdir, total_overnight_bytes) {
            if !check.sufficient {
                println!(
                    "{} Overnight ISO-only mode plans {} disc(s) (~{} total needed for all ISOs at once), \
                     but {} currently has {} free. Per-disc space guard remains active.",
                    style("Warning:").yellow().bold(),
                    discs.len(),
                    format_bytes(check.required_bytes),
                    workdir.display(),
                    format_bytes(check.available_bytes)
                );
            }
        }
    }

    let cfg = BackupRunConfig {
        workdir,
        state_path: state_path.clone(),
        disc_profile: args.common.disc,
        redundancy_percent: args.redundancy,
        ecc_method: args.ecc_method,
        skip_ecc: args.skip_ecc,
        photo_format: args.common.format,
        no_burn: args.no_burn,
        cleanup_iso: args.cleanup_iso,
        burn_device: args.device,
        burn_speed: args.burn_speed,
        eject_after: !args.no_eject,
        auto_yes: args.yes,
        skip_space_check: args.skip_space_check,
        use_photokit_fallback,
        icloudpd_fallback,
    };

    let report = run_backup_pipeline(&discs, &cfg, &mut state)?;
    println!(
        "\n{} Processed {} disc(s), {} files ({}).",
        style("Finished:").green().bold(),
        report.discs_processed,
        report.files_archived,
        format_bytes(report.total_payload_bytes)
    );
    let generated_count = report.generated_isos.len();
    for iso in report.generated_isos {
        println!("  ISO ready: {}", iso.display());
    }
    if args.no_burn && generated_count > 0 {
        println!(
            "\n{} Run `icloud-bd-backup burn` (or `icloud-bd-backup` -> \"Burn prepared ISOs\") whenever you're ready to feed blank Blu-ray discs.",
            style("Next step:").cyan().bold()
        );
    }

    Ok(())
}

fn handle_burn(mut args: BurnArgs, state_path: &PathBuf) -> Result<()> {
    let mut state = BackupState::load(state_path)?;
    if args.interactive {
        let pending_count = state.pending_unburned_discs(args.disc_id.as_deref()).len();
        args = prompt_burn_args(args, pending_count)?;
    }

    let report = run_burn_prepared(
        &BurnPreparedConfig {
            workdir: args.workdir,
            disc_id: args.disc_id,
            standalone_iso: args.iso,
            cleanup_iso: args.cleanup_iso,
            burn_device: args.device,
            burn_speed: args.burn_speed,
            eject_after: !args.no_eject,
            auto_yes: args.yes,
            state_path: state_path.clone(),
        },
        &mut state,
    )?;

    if report.discs_burned > 0 || report.discs_skipped > 0 {
        println!(
            "\n{} Burned {} disc(s) ({} verified), {} skipped, {} still pending in queue.",
            style("Burn summary:").green().bold(),
            report.discs_burned,
            report.discs_verified,
            report.discs_skipped,
            report.remaining_pending
        );
    }
    Ok(())
}

fn handle_verify(args: VerifyArgs, state_path: &PathBuf) -> Result<()> {
    let mut state = BackupState::load(state_path)?;
    let req = VerifyRequest {
        mount_dir: args.mount,
        device: args.device,
        iso_path: args.iso,
        repair_to: args.repair_to,
        skip_ecc: args.skip_ecc,
        state_path: state_path.clone(),
    };

    let outcome = run_verify(&req, &mut state)?;
    if let Some(rep) = outcome.repaired_iso {
        println!("Repaired ISO written to: {}", rep.display());
    }
    if outcome.overall_ok {
        println!("{} Disc verification PASSED.", style("OK:").green().bold());
        Ok(())
    } else {
        bail!("Disc verification reported errors. See output above.")
    }
}

fn handle_catalog_list(state_path: &PathBuf) -> Result<()> {
    let state = BackupState::load(state_path)?;
    if state.discs.is_empty() {
        println!(
            "No discs recorded yet in {}. Run `icloud-bd-backup backup` first.",
            state_path.display()
        );
        return Ok(());
    }

    println!(
        "{:<8} {:<14} {:<23} {:>7} {:>10} {:>5}  {:<20} Last Verify",
        "Disc", "Profile", "Date Range", "Files", "Payload", "ECC%", "Status"
    );
    println!("{}", "-".repeat(104));
    for d in &state.discs {
        let span = match (d.earliest_date, d.latest_date) {
            (Some(a), Some(b)) => format!("{}..{}", a.format("%Y-%m-%d"), b.format("%Y-%m-%d")),
            _ => "N/A".to_string(),
        };
        let verify_str = match (d.last_verified_at, d.last_verify_ok) {
            (Some(ts), Some(true)) => format!("OK ({})", ts.format("%Y-%m-%d")),
            (Some(ts), Some(false)) => format!("FAIL ({})", ts.format("%Y-%m-%d")),
            _ => "-".to_string(),
        };
        println!(
            "{:<8} {:<14} {:<23} {:>7} {:>10} {:>4}%  {:<20} {}",
            d.disc_id,
            d.disc_profile.display_name(),
            span,
            d.total_files,
            format_bytes(d.payload_bytes),
            d.redundancy_percent,
            d.status,
            verify_str
        );
    }
    Ok(())
}

fn handle_catalog_search(state_path: &PathBuf, query: &str) -> Result<()> {
    let state = BackupState::load(state_path)?;
    let hits = state.search(query);
    if hits.is_empty() {
        println!("No archived files matched '{query}'.");
        return Ok(());
    }
    println!("Found {} match(es) for '{query}':", hits.len());
    for hit in hits {
        println!(
            "  [{}] {}  {}  ({})",
            style(&hit.disc.disc_id).cyan().bold(),
            hit.entry.created_at.format("%Y-%m-%d"),
            hit.entry.relative_path,
            format_bytes(hit.entry.size_bytes)
        );
    }
    Ok(())
}

fn resolve_scan_for_plan(
    common: &SourceFilterArgs,
    filter: &AssetFilter,
    backed_up: &HashSet<String>,
    _next_disc: u32,
) -> Result<MediaScanSummary> {
    match common.source {
        SourceKind::Manual => {
            bail!("Pass `--size-gb <N>` when using `--source manual`.");
        }
        SourceKind::LocalDir => {
            let dir = common
                .input_dir
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--input-dir is required for --source local-dir"))?;
            scan_local_dir(dir, filter, backed_up)
        }
        SourceKind::MacosPhotos => {
            let lib = common
                .photos_library
                .clone()
                .or_else(default_photos_library_path)
                .ok_or_else(|| anyhow::anyhow!("Could not locate macOS Photos Library"))?;
            scan_photos_sqlite(&lib, filter, backed_up)
        }
        SourceKind::Icloudpd => {
            let apple_id = common
                .apple_id
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--apple-id is required for --source icloudpd"))?;
            let args = build_icloudpd_args(
                &IcloudpdConfig {
                    apple_id: apple_id.clone(),
                    cookie_dir: common.cookie_dir.clone(),
                    album: common.album.clone(),
                },
                std::path::Path::new("<workdir>"),
                filter,
                true,
            );
            bail!(
                "icloudpd remote-only planning requires running `icloudpd` with your Apple 2FA session.\n\
                 Command preview: icloudpd {}\n\
                 Tip: Pass `--size-gb <N>` for instant capacity planning, or use `--source macos-photos` if Photos.app is synced on this Mac.",
                args.join(" ")
            );
        }
        SourceKind::Auto => {
            if let Some(dir) = &common.input_dir {
                return scan_local_dir(dir, filter, backed_up);
            }
            if cfg!(target_os = "macos") {
                if let Some(lib) = common.photos_library.clone().or_else(default_photos_library_path) {
                    if is_library_readable(&lib) {
                        return scan_photos_sqlite(&lib, filter, backed_up);
                    }
                }
            }
            bail!(
                "Could not auto-detect a readable media library.\n\
                 Options:\n\
                 - Pass `--size-gb <N>` for quick capacity planning\n\
                 - Pass `--source local-dir --input-dir <path>`\n\
                 - Pass `--source macos-photos` (requires Full Disk Access for Terminal)"
            );
        }
    }
}

fn resolve_scan_for_backup(
    common: &SourceFilterArgs,
    filter: &AssetFilter,
    backed_up: &HashSet<String>,
    workdir: &std::path::Path,
) -> Result<(MediaScanSummary, bool, Option<IcloudpdConfig>)> {
    let icloud_cfg = common.apple_id.as_ref().map(|email| IcloudpdConfig {
        apple_id: email.clone(),
        cookie_dir: common.cookie_dir.clone(),
        album: common.album.clone(),
    });

    match common.source {
        SourceKind::Manual => {
            bail!("`backup` needs concrete files from `--source local-dir`, `--source macos-photos`, or `--source icloudpd`.");
        }
        SourceKind::LocalDir => {
            let dir = common
                .input_dir
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--input-dir is required for --source local-dir"))?;
            Ok((scan_local_dir(dir, filter, backed_up)?, false, None))
        }
        SourceKind::MacosPhotos => {
            let lib = common
                .photos_library
                .clone()
                .or_else(default_photos_library_path)
                .ok_or_else(|| anyhow::anyhow!("Could not locate macOS Photos Library"))?;
            let summary = scan_photos_sqlite(&lib, filter, backed_up)?;
            let (use_photokit, fallback) = maybe_setup_guided_icloud_fallback(
                &summary,
                icloud_cfg,
                common,
                workdir,
            )?;
            Ok((summary, use_photokit, fallback))
        }
        SourceKind::Icloudpd => {
            ensure_icloudpd_ready(std::io::stdin().is_terminal())?;
            let cfg = icloud_cfg.ok_or_else(|| {
                anyhow::anyhow!("--apple-id is required for --source icloudpd")
            })?;
            let cache_dir = workdir.join("icloud-cache");
            println!(
                "{} Downloading matching iCloud Photos directly to external cache {} (read-only)...",
                style("==>").cyan().bold(),
                cache_dir.display()
            );
            run_icloudpd_download(&cfg, &cache_dir, filter)?;
            let summary = scan_local_dir(&cache_dir, filter, backed_up)?;
            Ok((summary, false, Some(cfg)))
        }
        SourceKind::Auto => {
            if let Some(dir) = &common.input_dir {
                return Ok((scan_local_dir(dir, filter, backed_up)?, false, None));
            }
            if cfg!(target_os = "macos") {
                if let Some(lib) = common.photos_library.clone().or_else(default_photos_library_path) {
                    if is_library_readable(&lib) {
                        let summary = scan_photos_sqlite(&lib, filter, backed_up)?;
                        let (use_photokit, fallback) = maybe_setup_guided_icloud_fallback(
                            &summary,
                            icloud_cfg,
                            common,
                            workdir,
                        )?;
                        return Ok((summary, use_photokit, fallback));
                    }
                }
            }
            if let Some(cfg) = icloud_cfg {
                ensure_icloudpd_ready(std::io::stdin().is_terminal())?;
                let cache_dir = workdir.join("icloud-cache");
                run_icloudpd_download(&cfg, &cache_dir, filter)?;
                let summary = scan_local_dir(&cache_dir, filter, backed_up)?;
                return Ok((summary, false, Some(cfg)));
            }
            bail!(
                "Could not auto-detect media source for backup.\n\
                 Specify `--source local-dir --input-dir <path>`, `--source macos-photos`, or `--source icloudpd --apple-id <email>`."
            );
        }
    }
}

fn maybe_setup_guided_icloud_fallback(
    summary: &MediaScanSummary,
    existing_cfg: Option<IcloudpdConfig>,
    common: &SourceFilterArgs,
    workdir: &std::path::Path,
) -> Result<(bool, Option<IcloudpdConfig>)> {
    let missing_count = summary
        .assets
        .iter()
        .filter(|a| a.local_path.as_ref().map(|p| !p.exists()).unwrap_or(true))
        .count();

    if missing_count == 0 {
        return Ok((false, existing_cfg));
    }

    let default_cookies = common
        .cookie_dir
        .clone()
        .unwrap_or_else(|| workdir.join("icloud-cookies"));

    if let Some(mut cfg) = existing_cfg {
        ensure_icloudpd_ready(std::io::stdin().is_terminal())?;
        if cfg.cookie_dir.is_none() {
            cfg.cookie_dir = Some(default_cookies);
        }
        return Ok((false, Some(cfg)));
    }

    if !std::io::stdin().is_terminal() {
        if cfg!(target_os = "macos") {
            check_photokit_authorization()?;
            return Ok((true, None));
        }
        return Ok((false, None));
    }

    println!(
        "\n{} {missing_count} selected photo(s)/video(s) are currently only in iCloud (not downloaded locally).",
        style("iCloud Download Needed:").yellow().bold()
    );

    if cfg!(target_os = "macos") {
        println!(
            "Native macOS PhotoKit can stream those originals directly into your external workdir ({}) using your Mac's trusted session (works with Advanced Data Protection / E2EE!).",
            workdir.display()
        );
        let choice = dialoguer::Select::new()
            .with_prompt("How should missing iCloud originals be downloaded?")
            .items(&[
                "Native macOS PhotoKit (works with Advanced Data Protection / E2EE — Recommended)",
                "icloudpd (iCloud web downloader)",
                "Abort",
            ])
            .default(0)
            .interact()?;

        match choice {
            0 => {
                check_photokit_authorization()?;
                return Ok((true, None));
            }
            1 => {}
            _ => bail!("Aborted by user."),
        }
    } else {
        let use_icloudpd = dialoguer::Confirm::new()
            .with_prompt("Set up & use `icloudpd` to download missing iCloud originals automatically?")
            .default(true)
            .interact()?;
        if !use_icloudpd {
            return Ok((false, None));
        }
    }

    ensure_icloudpd_ready(true)?;
    let apple_id: String = dialoguer::Input::new()
        .with_prompt("Apple ID email for iCloud download")
        .validate_with(|s: &String| -> std::result::Result<(), &str> {
            if s.trim().contains('@') {
                Ok(())
            } else {
                Err("Please enter a valid Apple ID email address")
            }
        })
        .interact_text()?;

    Ok((
        false,
        Some(IcloudpdConfig {
            apple_id: apple_id.trim().to_string(),
            cookie_dir: Some(default_cookies),
            album: common.album.clone(),
        }),
    ))
}

fn print_plan_header(
    source_desc: &str,
    profile: crate::config::DiscProfile,
    format: crate::config::PhotoFormat,
    file_count: Option<usize>,
    missing_local_originals: usize,
    total_bytes: u64,
    notes: &[String],
) {
    println!("{}", style("Backup Capacity Plan").bold());
    println!("====================");
    println!("Source:       {source_desc}");
    if let Some(n) = file_count {
        println!("Assets:       {n} file(s)");
    }
    if missing_local_originals > 0 {
        println!("iCloud-Only:  {missing_local_originals} file(s) (size estimated/from metadata)");
    }
    println!("Est. Payload: {}", format_bytes(total_bytes));
    println!("Format:       {format}");
    println!("Disc Profile: {profile}");
    for note in notes {
        println!("Note:         {note}");
    }
    println!();
}

fn print_redundancy_table(options: &[RedundancyOption], highlight: Option<u8>) {
    println!(
        "{:<14} {:>14} {:>14} {:>8} {:>16}",
        "Redundancy", "Usable / Disc", "ECC / Disc", "Discs", "Effective Avg ECC"
    );
    println!("{}", "-".repeat(72));
    for opt in options {
        let mut label = format!("{}%", opt.redundancy_percent);
        if opt.redundancy_percent == RECOMMENDED_REDUNDANCY_PERCENT {
            label.push_str(" (Rec)");
        } else if highlight == Some(opt.redundancy_percent) {
            label.push_str(" *");
        }
        println!(
            "{:<14} {:>14} {:>14} {:>8} {:>15.1}%",
            label,
            format_bytes(opt.max_payload_bytes),
            format_bytes(opt.ecc_bytes_per_full_disc),
            opt.discs_needed,
            opt.effective_avg_redundancy_percent
        );
    }
}

fn print_workdir_space_note(
    workdir: Option<&PathBuf>,
    profile: crate::config::DiscProfile,
) -> Result<()> {
    if let Some(wd) = workdir {
        let needed_for_one_disc = profile.total_disc_bytes() * 2;
        let check = check_workdir_space(wd, needed_for_one_disc)?;
        println!(
            "\nWorkdir {}: {} free (1-disc batch peak ~{}): {}",
            wd.display(),
            format_bytes(check.available_bytes),
            format_bytes(check.required_bytes),
            if check.sufficient {
                style("OK").green().bold()
            } else {
                style("LOW SPACE").red().bold()
            }
        );
    }
    Ok(())
}
