use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

pub const SECTOR_BYTES: u64 = 2048;
pub const HEIC_TO_JPEG_SIZE_FACTOR: f64 = 1.35;
pub const DEFAULT_REDUNDANCY_TIERS: &[u8] = &[10, 15, 20, 25, 35];
pub const RECOMMENDED_REDUNDANCY_PERCENT: u8 = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiscProfile {
    #[value(name = "25gb")]
    Bd25,
    #[default]
    #[value(name = "50gb")]
    Bd50,
    #[value(name = "100gb")]
    Bd100,
}

impl DiscProfile {
    pub fn target_sectors(self) -> u64 {
        match self {
            DiscProfile::Bd25 => 12_032_000,
            DiscProfile::Bd50 => 24_182_784,
            DiscProfile::Bd100 => 48_584_272,
        }
    }

    pub fn total_disc_bytes(self) -> u64 {
        self.target_sectors() * SECTOR_BYTES
    }

    pub fn udf_overhead_bytes(self) -> u64 {
        match self {
            DiscProfile::Bd25 => 256 * 1024 * 1024,
            DiscProfile::Bd50 => 384 * 1024 * 1024,
            DiscProfile::Bd100 => 512 * 1024 * 1024,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            DiscProfile::Bd25 => "BD-R 25 GB",
            DiscProfile::Bd50 => "BD-R DL 50 GB",
            DiscProfile::Bd100 => "BDXL 100 GB",
        }
    }
}

impl fmt::Display for DiscProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PhotoFormat {
    #[default]
    Original,
    Jpeg,
}

impl fmt::Display for PhotoFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PhotoFormat::Original => f.write_str("Original (HEIC/RAW/MOV)"),
            PhotoFormat::Jpeg => f.write_str("JPEG (HEIC converted)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EccMethod {
    #[default]
    Builtin,
    Rs02,
    Rs03,
}

impl EccMethod {
    /// Returns the exact dvdisaster CLI flag (no space between `-m` and method),
    /// or `None` for the integrated built-in Reed-Solomon codec.
    pub fn cli_flag(self) -> Option<&'static str> {
        match self {
            EccMethod::Builtin => None,
            EccMethod::Rs02 => Some("-mRS02"),
            EccMethod::Rs03 => Some("-mRS03"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            EccMethod::Builtin => "Built-in RS (ICBD-RS1)",
            EccMethod::Rs02 => "dvdisaster RS02",
            EccMethod::Rs03 => "dvdisaster RS03",
        }
    }
}

impl fmt::Display for EccMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

pub fn default_state_file_path() -> PathBuf {
    let base = if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|h| h.join("Library").join("Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|h| h.join(".config"))
            })
    };

    base.unwrap_or_else(|| PathBuf::from("."))
        .join("icloud-bd-backup")
        .join("backup-state.json")
}
