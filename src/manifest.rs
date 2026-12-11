use crate::config::{DiscProfile, EccMethod, PhotoFormat};
use crate::source::MediaKind;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub relative_path: String,
    pub original_filename: String,
    pub created_at: DateTime<Utc>,
    pub kind: MediaKind,
    pub albums: Vec<String>,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscCatalog {
    pub disc_id: String,
    pub volume_id: String,
    pub created_at: DateTime<Utc>,
    pub tool_version: String,
    pub disc_profile: DiscProfile,
    pub target_sectors: u64,
    pub ecc_method: Option<EccMethod>,
    pub redundancy_percent: u8,
    pub photo_format: PhotoFormat,
    pub earliest_date: Option<DateTime<Utc>>,
    pub latest_date: Option<DateTime<Utc>>,
    pub total_files: usize,
    pub total_bytes: u64,
    pub entries: Vec<CatalogEntry>,
}

#[derive(Debug, Clone)]
pub struct ManifestVerifyReport {
    pub disc_id: Option<String>,
    pub total_checked: usize,
    pub ok_count: usize,
    pub missing_files: Vec<String>,
    pub mismatched_files: Vec<String>,
    pub unreadable_files: Vec<String>,
}

impl ManifestVerifyReport {
    pub fn is_ok(&self) -> bool {
        self.total_checked > 0
            && self.missing_files.is_empty()
            && self.mismatched_files.is_empty()
            && self.unreadable_files.is_empty()
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("Failed to open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn write_disc_metadata(staging_dir: &Path, disc_catalog: &DiscCatalog) -> Result<()> {
    let catalog_path = staging_dir.join("catalog.json");
    let catalog_json = serde_json::to_string_pretty(disc_catalog)?;
    fs::write(&catalog_path, catalog_json)
        .with_context(|| format!("Failed to write {}", catalog_path.display()))?;

    let readme_path = staging_dir.join("README.txt");
    let readme = build_disc_readme(disc_catalog);
    fs::write(&readme_path, readme)
        .with_context(|| format!("Failed to write {}", readme_path.display()))?;

    let catalog_sha = sha256_file(&catalog_path)?;
    let readme_sha = sha256_file(&readme_path)?;

    let mut lines: Vec<(String, String)> = disc_catalog
        .entries
        .iter()
        .map(|e| (e.relative_path.clone(), e.sha256.clone()))
        .collect();
    lines.push(("README.txt".to_string(), readme_sha));
    lines.push(("catalog.json".to_string(), catalog_sha));
    lines.sort_by(|a, b| a.0.cmp(&b.0));

    let mut manifest_content = String::new();
    for (rel, hash) in lines {
        manifest_content.push_str(&format!("{hash}  {rel}\n"));
    }

    let manifest_path = staging_dir.join("manifest.sha256");
    fs::write(&manifest_path, manifest_content)
        .with_context(|| format!("Failed to write {}", manifest_path.display()))?;

    Ok(())
}

fn build_disc_readme(c: &DiscCatalog) -> String {
    let ecc_info = match c.ecc_method {
        Some(EccMethod::Builtin) => format!(
            "Built-in ICBD-RS1 (255-way GF(2^8) Reed-Solomon, target {} sectors, ~{}% redundancy)",
            c.target_sectors, c.redundancy_percent
        ),
        Some(m) => format!(
            "{} (target {} sectors, ~{}% redundancy)",
            m, c.target_sectors, c.redundancy_percent
        ),
        None => "None (--skip-ecc)".to_string(),
    };
    let ecc_recovery_help = match c.ecc_method {
        Some(EccMethod::Builtin) | None => {
            "2) Test or recover sectors with icloud-bd-backup (built-in Reed-Solomon):\n\
                icloud-bd-backup verify --mount <disc-mount-path> --device <dev>\n\
                icloud-bd-backup verify --device <dev> --repair-to recovered.iso"
        }
        Some(EccMethod::Rs02) | Some(EccMethod::Rs03) => {
            "2) Test or recover sectors with dvdisaster:\n\
                dvdisaster -d /dev/sr0 -t\n\
                dvdisaster -d /dev/sr0 -i img.iso -r && dvdisaster -i img.iso -f"
        }
    };
    let date_span = match (c.earliest_date, c.latest_date) {
        (Some(a), Some(b)) => format!("{} .. {}", a.format("%Y-%m-%d"), b.format("%Y-%m-%d")),
        _ => "N/A".to_string(),
    };

    format!(
        "====================================================================\n\
         iCloud Photos Blu-ray Archive - {disc_id} ({volume_id})\n\
         ====================================================================\n\
         Created:       {created}\n\
         Tool Version:  icloud-bd-backup v{ver}\n\
         Disc Profile:  {profile}\n\
         Date Range:    {date_span}\n\
         Format:        {format}\n\
         Total Files:   {files}\n\
         Payload Size:  {bytes} bytes\n\
         ECC Codec:     {ecc_info}\n\n\
         1) Verify file checksums (macOS / Linux):\n\
            cd <disc-mount-path>\n\
            shasum -a 256 -c manifest.sha256    # macOS\n\
            sha256sum -c manifest.sha256        # Linux\n\n\
         {ecc_recovery_help}\n\n\
         3) Metadata index:\n\
            See catalog.json for capture dates, original filenames, and albums.\n",
        disc_id = c.disc_id,
        volume_id = c.volume_id,
        created = c.created_at.to_rfc3339(),
        ver = c.tool_version,
        profile = c.disc_profile,
        date_span = date_span,
        format = c.photo_format,
        files = c.total_files,
        bytes = c.total_bytes,
        ecc_info = ecc_info,
        ecc_recovery_help = ecc_recovery_help,
    )
}

pub fn verify_mounted_disc_manifest(mount_dir: &Path, show_progress: bool) -> Result<ManifestVerifyReport> {
    let manifest_path = mount_dir.join("manifest.sha256");
    if !manifest_path.exists() {
        bail!(
            "No manifest.sha256 found in {}",
            mount_dir.display()
        );
    }

    let disc_id = read_disc_id_from_catalog(&mount_dir.join("catalog.json"));

    let file = File::open(&manifest_path)
        .with_context(|| format!("Failed to open {}", manifest_path.display()))?;
    let reader = BufReader::new(file);

    let mut expected: Vec<(String, String)> = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let Some((hash, rel)) = trimmed.split_once("  ") else {
            bail!(
                "Invalid manifest.sha256 line {} in {}: expected '<sha256>  <path>'",
                idx + 1,
                manifest_path.display()
            );
        };
        expected.push((hash.to_lowercase(), rel.to_string()));
    }

    let pb = if show_progress {
        let pb = ProgressBar::new(expected.len() as u64);
        pb.set_style(
            ProgressStyle::with_template("{spinner:.green} [{bar:35.cyan/blue}] {pos}/{len} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        Some(pb)
    } else {
        None
    };

    let mut ok_count = 0usize;
    let mut missing_files = Vec::new();
    let mut mismatched_files = Vec::new();
    let mut unreadable_files = Vec::new();

    for (expected_hash, rel) in &expected {
        if let Some(pb) = &pb {
            pb.set_message(rel.clone());
        }
        let target = mount_dir.join(rel);
        if !target.exists() {
            missing_files.push(rel.clone());
        } else {
            match sha256_file(&target) {
                Ok(actual) if actual == *expected_hash => {
                    ok_count += 1;
                }
                Ok(_) => {
                    mismatched_files.push(rel.clone());
                }
                Err(_) => {
                    unreadable_files.push(rel.clone());
                }
            }
        }
        if let Some(pb) = &pb {
            pb.inc(1);
        }
    }

    if let Some(pb) = pb {
        pb.finish_and_clear();
    }

    Ok(ManifestVerifyReport {
        disc_id,
        total_checked: expected.len(),
        ok_count,
        missing_files,
        mismatched_files,
        unreadable_files,
    })
}

fn read_disc_id_from_catalog(catalog_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(catalog_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("disc_id").and_then(|v| v.as_str()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DiscProfile, EccMethod, PhotoFormat};

    #[test]
    fn manifest_verify_detects_ok_and_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let media_dir = tmp.path().join("media/2024/2024-05");
        fs::create_dir_all(&media_dir).unwrap();
        let img = media_dir.join("IMG_001.HEIC");
        fs::write(&img, b"hello-heic-bytes").unwrap();
        let hash = sha256_file(&img).unwrap();

        let catalog = DiscCatalog {
            disc_id: "BD-001".to_string(),
            volume_id: "BD_001".to_string(),
            created_at: Utc::now(),
            tool_version: "0.1.0".to_string(),
            disc_profile: DiscProfile::Bd50,
            target_sectors: DiscProfile::Bd50.target_sectors(),
            ecc_method: Some(EccMethod::Rs02),
            redundancy_percent: 25,
            photo_format: PhotoFormat::Original,
            earliest_date: None,
            latest_date: None,
            total_files: 1,
            total_bytes: 16,
            entries: vec![CatalogEntry {
                id: "id-1".to_string(),
                relative_path: "media/2024/2024-05/IMG_001.HEIC".to_string(),
                original_filename: "IMG_001.HEIC".to_string(),
                created_at: Utc::now(),
                kind: MediaKind::Photo,
                albums: vec!["Summer".to_string()],
                size_bytes: 16,
                sha256: hash,
            }],
        };

        write_disc_metadata(tmp.path(), &catalog).unwrap();
        let report_ok = verify_mounted_disc_manifest(tmp.path(), false).unwrap();
        assert!(report_ok.is_ok());
        assert_eq!(report_ok.disc_id.as_deref(), Some("BD-001"));
        assert_eq!(report_ok.ok_count, 3);

        // Corrupt 1 byte
        fs::write(&img, b"hello-heic-bytez").unwrap();
        let report_bad = verify_mounted_disc_manifest(tmp.path(), false).unwrap();
        assert!(!report_bad.is_ok());
        assert_eq!(
            report_bad.mismatched_files,
            vec!["media/2024/2024-05/IMG_001.HEIC"]
        );
    }
}
