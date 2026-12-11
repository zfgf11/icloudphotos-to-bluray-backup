use crate::source::{is_heic_filename, AssetFilter, MediaAsset, MediaKind, MediaScanSummary};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const APPLE_CORE_DATA_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
const ESTIMATED_LIVE_VIDEO_BYTES: u64 = 3_500_000;

pub fn default_photos_library_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join("Pictures").join("Photos Library.photoslibrary"))
}

pub fn is_library_readable(library_path: &Path) -> bool {
    let db = library_path.join("database").join("Photos.sqlite");
    db.exists() && fs::File::open(&db).is_ok()
}

#[derive(Debug, Deserialize)]
struct SqliteTableRow {
    name: String,
}

#[derive(Debug, Deserialize)]
struct SqliteColRow {
    name: String,
}

#[derive(Debug, Deserialize)]
struct AssetQueryRow {
    uuid: Option<String>,
    filename: Option<String>,
    original_filename: Option<String>,
    directory: Option<String>,
    date_created: Option<f64>,
    kind: Option<i64>,
    kind_subtype: Option<i64>,
    original_size: Option<i64>,
}

pub fn scan_photos_sqlite(
    library_path: &Path,
    filter: &AssetFilter,
    backed_up_ids: &HashSet<String>,
) -> Result<MediaScanSummary> {
    let db_path = library_path.join("database").join("Photos.sqlite");
    if !db_path.exists() {
        bail!(
            "Apple Photos database not found at {}. Use --source local-dir, --source icloudpd, or --size-gb.",
            db_path.display()
        );
    }

    // Never touch the live Photos library for writing; if locked by Photos.app WAL, copy only a read-only snapshot.
    let (query_db_path, snapshot_dir) = prepare_readonly_db_handle(&db_path)?;
    let result = query_assets_from_db(&query_db_path, library_path, filter, backed_up_ids);

    if let Some(dir) = snapshot_dir {
        let _ = fs::remove_dir_all(dir);
    }
    result
}

fn prepare_readonly_db_handle(db_path: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    match run_sqlite_json(db_path, "SELECT name FROM sqlite_master WHERE type='table' LIMIT 1;") {
        Ok(_) => Ok((db_path.to_path_buf(), None)),
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.contains("Operation not permitted") || msg.contains("authorization denied") {
                bail!(
                    "macOS blocked read access to {} (TCC privacy protection).\n\
                     Either grant Full Disk Access to your terminal app in System Settings -> Privacy & Security,\n\
                     or use `--size-gb <N>`, `--source icloudpd`, or `--source local-dir`.",
                    db_path.display()
                );
            }
            if msg.contains("locked") || msg.contains("unable to open") || msg.contains("disk I/O") {
                let snap_dir = std::env::temp_dir()
                    .join(format!("icloud-bd-backup-ro-db-{}", std::process::id()));
                fs::create_dir_all(&snap_dir)?;
                let snap_db = snap_dir.join("Photos.sqlite");
                fs::copy(db_path, &snap_db).with_context(|| {
                    format!("Failed to snapshot {} for read-only query", db_path.display())
                })?;
                let wal_src = db_path.with_file_name("Photos.sqlite-wal");
                if wal_src.exists() {
                    let _ = fs::copy(&wal_src, snap_dir.join("Photos.sqlite-wal"));
                }
                return Ok((snap_db, Some(snap_dir)));
            }
            Err(err)
        }
    }
}

fn query_assets_from_db(
    query_db_path: &Path,
    library_path: &Path,
    filter: &AssetFilter,
    backed_up_ids: &HashSet<String>,
) -> Result<MediaScanSummary> {
    let tables_json = run_sqlite_json(
        query_db_path,
        "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('ZASSET','ZGENERICASSET');",
    )?;
    let tables: Vec<SqliteTableRow> = serde_json::from_str(&tables_json).unwrap_or_default();
    let asset_table = if tables.iter().any(|t| t.name == "ZASSET") {
        "ZASSET"
    } else if tables.iter().any(|t| t.name == "ZGENERICASSET") {
        "ZGENERICASSET"
    } else {
        bail!("Neither ZASSET nor ZGENERICASSET found in {}", query_db_path.display());
    };

    let cols_json = run_sqlite_json(query_db_path, &format!("PRAGMA table_info({asset_table});"))?;
    let cols: Vec<SqliteColRow> = serde_json::from_str(&cols_json).unwrap_or_default();
    let col_set: HashSet<String> = cols.into_iter().map(|c| c.name).collect();

    let trashed_expr = if col_set.contains("ZTRASHEDSTATE") {
        "COALESCE(a.ZTRASHEDSTATE, 0) = 0"
    } else {
        "1=1"
    };
    let hidden_expr = if col_set.contains("ZHIDDEN") {
        "COALESCE(a.ZHIDDEN, 0) = 0"
    } else {
        "1=1"
    };
    let kind_subtype_expr = if col_set.contains("ZKINDSUBTYPE") {
        "a.ZKINDSUBTYPE"
    } else {
        "0"
    };
    let join_attr = if col_set.contains("ZADDITIONALATTRIBUTES") {
        "LEFT JOIN ZADDITIONALASSETATTRIBUTES attr ON a.ZADDITIONALATTRIBUTES = attr.Z_PK"
    } else {
        "LEFT JOIN ZADDITIONALASSETATTRIBUTES attr ON 1=0"
    };

    let sql = format!(
        "SELECT \
            a.ZUUID AS uuid, \
            a.ZFILENAME AS filename, \
            attr.ZORIGINALFILENAME AS original_filename, \
            a.ZDIRECTORY AS directory, \
            a.ZDATECREATED AS date_created, \
            a.ZKIND AS kind, \
            {kind_subtype_expr} AS kind_subtype, \
            attr.ZORIGINALFILESIZE AS original_size \
         FROM {asset_table} a \
         {join_attr} \
         WHERE {trashed_expr} AND {hidden_expr} AND a.ZUUID IS NOT NULL;"
    );

    let rows_json = run_sqlite_json(query_db_path, &sql)?;
    let rows: Vec<AssetQueryRow> = if rows_json.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&rows_json).context("Failed to parse Photos.sqlite JSON output")?
    };

    let originals_root = library_path.join("originals");
    let mut assets = Vec::new();
    let mut missing_local_originals = 0usize;

    for row in rows {
        let Some(uuid) = row.uuid.filter(|s| !s.is_empty()) else {
            continue;
        };
        let created_at = core_data_to_utc(row.date_created.unwrap_or(0.0));
        let display_name = row
            .original_filename
            .clone()
            .or_else(|| row.filename.clone())
            .unwrap_or_else(|| format!("{uuid}.dat"));
        let disk_filename = row.filename.clone().unwrap_or_else(|| display_name.clone());
        let dir_rel = row.directory.clone().unwrap_or_default();

        let local_candidate = if dir_rel.is_empty() {
            originals_root.join(&disk_filename)
        } else {
            originals_root.join(&dir_rel).join(&disk_filename)
        };
        let local_path = if local_candidate.exists() {
            Some(local_candidate.clone())
        } else {
            missing_local_originals += 1;
            None
        };

        let size_bytes = row
            .original_size
            .filter(|&s| s > 0)
            .map(|s| s as u64)
            .or_else(|| {
                local_path
                    .as_ref()
                    .and_then(|p| fs::metadata(p).ok().map(|m| m.len()))
            })
            .unwrap_or(3_000_000);

        let kind = match row.kind.unwrap_or(0) {
            1 => MediaKind::Video,
            _ => MediaKind::Photo,
        };
        let is_live_photo = kind == MediaKind::Photo && row.kind_subtype.unwrap_or(0) == 2;
        let live_group_id = if is_live_photo {
            Some(format!("live:{uuid}"))
        } else {
            None
        };

        let primary = MediaAsset {
            id: uuid.clone(),
            original_filename: display_name.clone(),
            created_at,
            size_bytes,
            kind,
            is_heic: is_heic_filename(&display_name),
            live_group_id: live_group_id.clone(),
            albums: Vec::new(),
            local_path,
        };

        if filter.matches_asset(&primary, backed_up_ids) {
            assets.push(primary);
        }

        if is_live_photo && filter.include_live_videos {
            let companion_path = find_live_photo_video(&originals_root, &dir_rel, &uuid, &disk_filename);
            let companion_size = companion_path
                .as_ref()
                .and_then(|p| fs::metadata(p).ok().map(|m| m.len()))
                .unwrap_or(ESTIMATED_LIVE_VIDEO_BYTES);
            let stem = Path::new(&display_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&uuid);
            let companion = MediaAsset {
                id: format!("{uuid}:live-mov"),
                original_filename: format!("{stem}.mov"),
                created_at,
                size_bytes: companion_size,
                kind: MediaKind::LivePhotoVideo,
                is_heic: false,
                live_group_id,
                albums: Vec::new(),
                local_path: companion_path,
            };
            if filter.matches_asset(&companion, backed_up_ids) {
                assets.push(companion);
            }
        }
    }

    assets.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
    let mut notes = vec![format!(
        "Read Apple Photos metadata from {} (read-only)",
        library_path.display()
    )];
    if missing_local_originals > 0 {
        notes.push(format!(
            "{missing_local_originals} asset(s) are currently iCloud-optimized (not downloaded locally). Use `--source icloudpd` for direct download to your external workdir."
        ));
    }

    Ok(MediaScanSummary {
        assets,
        missing_local_originals,
        notes,
    })
}

fn find_live_photo_video(
    originals_root: &Path,
    dir_rel: &str,
    uuid: &str,
    disk_filename: &str,
) -> Option<PathBuf> {
    let dir = if dir_rel.is_empty() {
        originals_root.to_path_buf()
    } else {
        originals_root.join(dir_rel)
    };
    let stem = Path::new(disk_filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(uuid);
    let candidates = [
        dir.join(format!("{uuid}_3.mov")),
        dir.join(format!("{uuid}_3.MOV")),
        dir.join(format!("{stem}.mov")),
        dir.join(format!("{stem}.MOV")),
    ];
    candidates.into_iter().find(|p| p.exists())
}

fn core_data_to_utc(seconds_since_2001: f64) -> DateTime<Utc> {
    let unix_secs = (seconds_since_2001 + APPLE_CORE_DATA_EPOCH_OFFSET_SECS).round() as i64;
    Utc.timestamp_opt(unix_secs, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

fn run_sqlite_json(db_path: &Path, sql: &str) -> Result<String> {
    let sqlite_bin = if Path::new("/usr/bin/sqlite3").exists() {
        "/usr/bin/sqlite3"
    } else {
        "sqlite3"
    };
    let output = Command::new(sqlite_bin)
        .arg("-readonly")
        .arg("-json")
        .arg(db_path)
        .arg(sql)
        .output()
        .with_context(|| format!("Failed to invoke {sqlite_bin}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("sqlite3 failed on {}: {}", db_path.display(), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn scans_mock_photos_sqlite_readonly_without_modifying_db() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Photos Library.photoslibrary");
        let db_dir = lib.join("database");
        let orig_dir = lib.join("originals/0");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&orig_dir).unwrap();
        fs::write(orig_dir.join("UUID-1.HEIC"), vec![0u8; 1234]).unwrap();

        let db_path = db_dir.join("Photos.sqlite");
        let schema_sql = r#"
            CREATE TABLE ZADDITIONALASSETATTRIBUTES (
                Z_PK INTEGER PRIMARY KEY,
                ZORIGINALFILENAME TEXT,
                ZORIGINALFILESIZE INTEGER
            );
            CREATE TABLE ZASSET (
                Z_PK INTEGER PRIMARY KEY,
                ZUUID TEXT,
                ZFILENAME TEXT,
                ZDIRECTORY TEXT,
                ZDATECREATED REAL,
                ZKIND INTEGER,
                ZKINDSUBTYPE INTEGER,
                ZTRASHEDSTATE INTEGER,
                ZHIDDEN INTEGER,
                ZADDITIONALATTRIBUTES INTEGER
            );
            INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (1, 'IMG_1001.HEIC', 1234);
            INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (2, 'TRASHED.HEIC', 9999);
            INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (3, 'VID_2002.MOV', 55555);
            -- 2024-01-01T00:00:00Z = unix 1704067200 = CoreData 725760000
            INSERT INTO ZASSET VALUES (1, 'UUID-1', 'UUID-1.HEIC', '0', 725760000.0, 0, 0, 0, 0, 1);
            INSERT INTO ZASSET VALUES (2, 'UUID-2', 'UUID-2.HEIC', '0', 725760000.0, 0, 0, 1, 0, 2);
            INSERT INTO ZASSET VALUES (3, 'UUID-3', 'UUID-3.MOV', '0', 725846400.0, 1, 0, 0, 0, 3);
        "#;

        let status = Command::new("sqlite3")
            .arg(&db_path)
            .arg(schema_sql)
            .status()
            .unwrap();
        assert!(status.success());

        let before_bytes = fs::read(&db_path).unwrap();

        let filter = AssetFilter::default();
        let summary = scan_photos_sqlite(&lib, &filter, &HashSet::new()).unwrap();
        assert_eq!(summary.assets.len(), 2);
        assert_eq!(summary.assets[0].original_filename, "IMG_1001.HEIC");
        assert_eq!(summary.assets[0].size_bytes, 1234);
        assert!(summary.assets[0].local_path.is_some());
        assert_eq!(summary.assets[1].original_filename, "VID_2002.MOV");
        assert_eq!(summary.assets[1].kind, MediaKind::Video);

        let after_bytes = fs::read(&db_path).unwrap();
        assert_eq!(before_bytes, after_bytes);
    }
}
