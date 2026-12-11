use crate::config::{DiscProfile, EccMethod, PhotoFormat};
use crate::source::SourceKind;
use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "icloud-bd-backup",
    version,
    about = "Read-only iCloud Photos to Blu-ray archive CLI with integrated Reed-Solomon error correction (GPLv3)"
)]
pub struct Cli {
    /// Override the local backup state/catalog JSON path
    #[arg(long, global = true)]
    pub state_file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Calculate required Blu-ray discs and Reed-Solomon redundancy options (dry-run)
    Plan(PlanArgs),

    /// Prepare ECC-protected ISOs unattended (e.g. overnight) without burning; burn later with `burn`
    Prepare(BackupArgs),

    /// Burn previously prepared ISOs from the catalog to Blu-ray discs one by one
    Burn(BurnArgs),

    /// Run a disc-by-disc backup (stage, checksum, UDF/ISO, Reed-Solomon ECC, burn & verify)
    Backup(BackupArgs),

    /// Verify or repair Blu-ray discs / ISOs (integrated Reed-Solomon or dvdisaster + SHA-256 manifest)
    Verify(VerifyArgs),

    /// Inspect or search the local backup catalog
    Catalog(CatalogArgs),

    /// Alias for `catalog list`
    Status,

    /// Check required and optional external tools (dvdisaster, xorriso, icloudpd, Photos.sqlite)
    Doctor,
}

#[derive(Debug, Args, Clone)]
pub struct SourceFilterArgs {
    /// Where to read media/metadata from
    #[arg(long, value_enum, default_value_t = SourceKind::Auto)]
    pub source: SourceKind,

    /// Manual library size in decimal GB (e.g. 150) for quick capacity planning
    #[arg(long)]
    pub size_gb: Option<f64>,

    /// Path to macOS Photos Library (defaults to ~/Pictures/Photos Library.photoslibrary)
    #[arg(long)]
    pub photos_library: Option<PathBuf>,

    /// Path to local photo/video export directory (for --source local-dir)
    #[arg(long)]
    pub input_dir: Option<PathBuf>,

    /// Apple ID email (for --source icloudpd)
    #[arg(long)]
    pub apple_id: Option<String>,

    /// Cookie directory for icloudpd 2FA sessions
    #[arg(long)]
    pub cookie_dir: Option<PathBuf>,

    /// Optional album name filter (for icloudpd)
    #[arg(long)]
    pub album: Option<String>,

    /// Only include media captured on or after YYYY-MM-DD
    #[arg(long)]
    pub from: Option<NaiveDate>,

    /// Only include media captured on or before YYYY-MM-DD
    #[arg(long)]
    pub to: Option<NaiveDate>,

    /// Explicitly include videos (default: true unless --no-videos is set)
    #[arg(long, conflicts_with = "no_videos")]
    pub include_videos: bool,

    /// Exclude standard video files (.mov/.mp4)
    #[arg(long, conflicts_with = "include_videos")]
    pub no_videos: bool,

    /// Exclude Live Photo companion .mov clips
    #[arg(long)]
    pub no_live_videos: bool,

    /// Include assets already recorded in backup-state.json
    #[arg(long)]
    pub include_backed_up: bool,

    /// Keep originals (HEIC/RAW/MOV) or convert HEIC to JPEG in staging
    #[arg(long, value_enum, default_value_t = PhotoFormat::Original)]
    pub format: PhotoFormat,

    /// Blu-ray media profile (25gb, 50gb, 100gb)
    #[arg(long, value_enum, default_value_t = DiscProfile::Bd50)]
    pub disc: DiscProfile,
}

impl SourceFilterArgs {
    pub fn videos_enabled(&self) -> bool {
        if self.no_videos {
            false
        } else {
            // Default is true, and --include-videos reinforces true.
            true
        }
    }
}

#[derive(Debug, Args, Clone)]
pub struct PlanArgs {
    #[command(flatten)]
    pub common: SourceFilterArgs,

    /// Optional custom redundancy % (5..=60) to highlight in the options table
    #[arg(long)]
    pub redundancy: Option<u8>,

    /// Optional working directory (external SSD) to check available free space
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Prompt interactively for options
    #[arg(short, long)]
    pub interactive: bool,
}

#[derive(Debug, Args, Clone)]
pub struct BackupArgs {
    #[command(flatten)]
    pub common: SourceFilterArgs,

    /// Working directory for staging and ISO images (recommended: external SSD)
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Target Reed-Solomon ECC redundancy percentage (5..=60)
    #[arg(long, default_value_t = 25)]
    pub redundancy: u8,

    /// Error-correction codec (builtin = integrated Reed-Solomon, rs02/rs03 = external dvdisaster)
    #[arg(long, value_enum, default_value_t = EccMethod::Builtin)]
    pub ecc_method: EccMethod,

    /// Skip Reed-Solomon ECC augmentation (not recommended for archival)
    #[arg(long)]
    pub skip_ecc: bool,

    /// Build ISOs and ECC in workdir without burning to optical disc
    #[arg(long)]
    pub no_burn: bool,

    /// Remove generated ISO file after a successful burn and post-burn verification
    #[arg(long)]
    pub cleanup_iso: bool,

    /// Optical drive device path (e.g. /dev/sr0 on Linux, optional drive spec on macOS)
    #[arg(long)]
    pub device: Option<String>,

    /// Optical burn speed multiplier (e.g. 2 or 4)
    #[arg(long)]
    pub burn_speed: Option<u32>,

    /// Do not eject disc automatically after burn/verify
    #[arg(long)]
    pub no_eject: bool,

    /// Skip interactive confirmation prompts before burning
    #[arg(short, long)]
    pub yes: bool,

    /// Skip free-space guard on working directory
    #[arg(long)]
    pub skip_space_check: bool,

    /// Prompt interactively for options
    #[arg(short, long)]
    pub interactive: bool,
}

#[derive(Debug, Args, Clone)]
pub struct VerifyArgs {
    /// Path to mounted Blu-ray directory (checks manifest.sha256)
    #[arg(long)]
    pub mount: Option<PathBuf>,

    /// Optical drive device path (runs ECC sector test on `--device`)
    #[arg(long)]
    pub device: Option<String>,

    /// Path to an ISO image file (runs ECC sector test on `--iso`)
    #[arg(long)]
    pub iso: Option<PathBuf>,

    /// Read damaged disc/ISO from `--device` or `--iso` and write a repaired ISO to this path
    #[arg(long)]
    pub repair_to: Option<PathBuf>,

    /// Only check manifest.sha256 without running ECC sector verification
    #[arg(long)]
    pub skip_ecc: bool,
}

#[derive(Debug, Args, Clone)]
pub struct BurnArgs {
    /// Optional working directory (fallback lookup `<workdir>/isos/<disc_id>.iso` if moved)
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Burn only a specific prepared disc ID (e.g. BD-001)
    #[arg(long)]
    pub disc_id: Option<String>,

    /// Burn a standalone ISO file directly (even if not recorded in catalog state)
    #[arg(long)]
    pub iso: Option<PathBuf>,

    /// Remove each ISO file after a successful burn and post-burn verification
    #[arg(long)]
    pub cleanup_iso: bool,

    /// Optical drive device path (e.g. /dev/sr0 on Linux, optional drive spec on macOS)
    #[arg(long)]
    pub device: Option<String>,

    /// Optical burn speed multiplier (e.g. 2 or 4)
    #[arg(long)]
    pub burn_speed: Option<u32>,

    /// Do not eject disc automatically after burn/verify
    #[arg(long)]
    pub no_eject: bool,

    /// Burn pending discs without interactive prompts
    #[arg(short, long)]
    pub yes: bool,

    /// Prompt interactively for burn options
    #[arg(short, long)]
    pub interactive: bool,
}

#[derive(Debug, Args, Clone)]
pub struct CatalogArgs {
    #[command(subcommand)]
    pub action: CatalogAction,
}

#[derive(Debug, Subcommand, Clone)]
pub enum CatalogAction {
    /// List all archived discs and their verification status
    List,
    /// Search archived files by filename, YYYY-MM date, album, or SHA-256 prefix
    Search {
        /// Search term (e.g. IMG_1234, 2024-07, Vacation)
        query: String,
    },
}
