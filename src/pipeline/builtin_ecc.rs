use crate::config::SECTOR_BYTES;
use crate::fs_util::format_bytes;
use crate::pipeline::dvdisaster::{DvdisasterTarget, EccHealth, EccVerifyReport};
use anyhow::{bail, Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use reed_solomon_erasure::galois_8::ReedSolomon;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

const SECTOR_LEN: usize = SECTOR_BYTES as usize;
const TOTAL_SHARDS: usize = 255;
const TAIL_SUPERBLOCK_SECTORS: u64 = 64;
const BATCH_STRIPES: usize = 128;
const MAGIC: &[u8; 8] = b"ICBD-RS1";
const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone)]
pub struct EccSuperblock {
    pub version: u32,
    pub orig_iso_bytes: u64,
    pub iso_sectors: u64,
    pub crc_sectors: u64,
    pub sectors_per_layer: u64,
    pub target_sectors: u64,
    pub data_shards_k: u8,
    pub parity_shards_p: u8,
    pub orig_iso_sha256: [u8; 32],
}

impl EccSuperblock {
    pub fn protected_sectors(&self) -> u64 {
        self.iso_sectors + self.crc_sectors
    }

    pub fn to_sector_bytes(&self) -> [u8; SECTOR_LEN] {
        let mut buf = [0u8; SECTOR_LEN];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..20].copy_from_slice(&self.orig_iso_bytes.to_le_bytes());
        buf[20..28].copy_from_slice(&self.iso_sectors.to_le_bytes());
        buf[28..36].copy_from_slice(&self.crc_sectors.to_le_bytes());
        buf[36..44].copy_from_slice(&self.sectors_per_layer.to_le_bytes());
        buf[44..52].copy_from_slice(&self.target_sectors.to_le_bytes());
        buf[52] = self.data_shards_k;
        buf[53] = self.parity_shards_p;
        buf[54..56].copy_from_slice(&[0u8; 2]);
        buf[56..88].copy_from_slice(&self.orig_iso_sha256);
        let header_hash: [u8; 32] = Sha256::digest(&buf[0..88]).into();
        buf[88..120].copy_from_slice(&header_hash);
        buf
    }

    pub fn from_sector_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < SECTOR_LEN || &buf[0..8] != MAGIC {
            return None;
        }
        let expected_hash: [u8; 32] = Sha256::digest(&buf[0..88]).into();
        if buf[88..120] != expected_hash {
            return None;
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().ok()?);
        if version != FORMAT_VERSION {
            return None;
        }
        let orig_iso_bytes = u64::from_le_bytes(buf[12..20].try_into().ok()?);
        let iso_sectors = u64::from_le_bytes(buf[20..28].try_into().ok()?);
        let crc_sectors = u64::from_le_bytes(buf[28..36].try_into().ok()?);
        let sectors_per_layer = u64::from_le_bytes(buf[36..44].try_into().ok()?);
        let target_sectors = u64::from_le_bytes(buf[44..52].try_into().ok()?);
        let data_shards_k = buf[52];
        let parity_shards_p = buf[53];
        let orig_iso_sha256: [u8; 32] = buf[56..88].try_into().ok()?;

        if data_shards_k == 0
            || parity_shards_p < 2
            || (data_shards_k as usize) + (parity_shards_p as usize) != TOTAL_SHARDS
            || iso_sectors == 0
            || sectors_per_layer == 0
        {
            return None;
        }

        Some(Self {
            version,
            orig_iso_bytes,
            iso_sectors,
            crc_sectors,
            sectors_per_layer,
            target_sectors,
            data_shards_k,
            parity_shards_p,
            orig_iso_sha256,
        })
    }
}

pub fn has_builtin_ecc(target: &DvdisasterTarget) -> bool {
    let Ok(mut file) = open_target_readonly(target) else {
        return false;
    };
    locate_superblock(&mut file).is_ok()
}

pub fn augment_iso_builtin(iso_path: &Path, target_sectors: u64, show_progress: bool) -> Result<u64> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(iso_path)
        .with_context(|| format!("Failed to open {} for built-in ECC augmentation", iso_path.display()))?;

    let orig_iso_bytes = file.metadata()?.len();
    if orig_iso_bytes == 0 {
        bail!("Cannot augment empty ISO {}", iso_path.display());
    }
    let iso_sectors = orig_iso_bytes.div_ceil(SECTOR_BYTES);
    let crc_sectors = iso_sectors.div_ceil(512);
    let protected_sectors = iso_sectors + crc_sectors;

    let (data_k, parity_p, sectors_per_layer) = choose_rs_params(protected_sectors, target_sectors)?;
    let total_bytes = target_sectors * SECTOR_BYTES;

    // Pad ISO up to sector boundary and extend file to exact target_sectors.
    let mut iso_hasher = Sha256::new();
    let mut crc_table = vec![0u8; (crc_sectors as usize) * SECTOR_LEN];
    let mut read_buf = vec![0u8; BATCH_STRIPES * SECTOR_LEN];

    let mut sec_idx = 0u64;
    while sec_idx < iso_sectors {
        let count = ((iso_sectors - sec_idx) as usize).min(BATCH_STRIPES);
        let byte_len = count * SECTOR_LEN;
        let slice = &mut read_buf[..byte_len];
        slice.fill(0);

        let file_offset = sec_idx * SECTOR_BYTES;
        let available = orig_iso_bytes.saturating_sub(file_offset).min(byte_len as u64) as usize;
        if available > 0 {
            read_exact_at(&file, file_offset, &mut slice[..available])?;
        }
        // If last sector was unaligned to 2048 bytes, write zero-padded tail back.
        if available < byte_len {
            write_all_at(&file, file_offset + available as u64, &slice[available..])?;
        }

        iso_hasher.update(&*slice);
        for local_s in 0..count {
            let s_global = (sec_idx as usize) + local_s;
            let sector_slice = &slice[local_s * SECTOR_LEN..(local_s + 1) * SECTOR_LEN];
            let crc = crc32fast::hash(sector_slice);
            let off = s_global * 4;
            crc_table[off..off + 4].copy_from_slice(&crc.to_le_bytes());
        }

        sec_idx += count as u64;
    }

    let orig_iso_sha256: [u8; 32] = iso_hasher.finalize().into();

    // Extend file to full target disc size and write CRC table right after the ISO.
    file.set_len(total_bytes)
        .with_context(|| format!("Failed to extend {} to {} bytes", iso_path.display(), total_bytes))?;
    write_all_at(&file, iso_sectors * SECTOR_BYTES, &crc_table)?;

    // Zero any virtual padding sectors between end of CRC table and parity start.
    let parity_start_sector = (data_k as u64) * sectors_per_layer;
    if parity_start_sector > protected_sectors {
        let zero_chunk = vec![0u8; BATCH_STRIPES * SECTOR_LEN];
        let mut s = protected_sectors;
        while s < parity_start_sector {
            let n = ((parity_start_sector - s) as usize).min(BATCH_STRIPES);
            write_all_at(&file, s * SECTOR_BYTES, &zero_chunk[..n * SECTOR_LEN])?;
            s += n as u64;
        }
    }

    let sb = EccSuperblock {
        version: FORMAT_VERSION,
        orig_iso_bytes,
        iso_sectors,
        crc_sectors,
        sectors_per_layer,
        target_sectors,
        data_shards_k: data_k,
        parity_shards_p: parity_p,
        orig_iso_sha256,
    };

    encode_all_parity_layers(&file, &sb, show_progress)?;
    write_superblock_copies(&file, &sb)?;
    file.sync_data()?;

    Ok(total_bytes)
}

pub fn verify_builtin(target: &DvdisasterTarget, show_progress: bool) -> Result<EccVerifyReport> {
    let mut file = open_target_readonly(target)?;
    let sb = locate_superblock(&mut file).context(
        "No valid ICBD-RS1 Reed-Solomon superblock found on disc/image.",
    )?;

    let k = sb.data_shards_k as usize;
    let p = sb.parity_shards_p as usize;
    let rs = ReedSolomon::new(k, p).context("Invalid RS parameters in superblock")?;

    let crc_len = (sb.crc_sectors as usize) * SECTOR_LEN;
    let mut crc_bytes = vec![0u8; crc_len];
    let mut crc_readable = vec![false; sb.crc_sectors as usize];
    read_sector_batch_resilient(
        &file,
        sb.iso_sectors,
        sb.crc_sectors as usize,
        &mut crc_bytes,
        &mut crc_readable,
    );

    let pb = make_progress_bar(sb.sectors_per_layer, "Verifying RS ECC", show_progress);

    let mut unreadable_sectors = 0u64;
    let mut corrupted_sectors = 0u64;
    let mut unrecoverable_stripes = 0u64;
    let mut max_stripe_errors = 0usize;

    let mut batch_start = 0u64;
    while batch_start < sb.sectors_per_layer {
        let count = ((sb.sectors_per_layer - batch_start) as usize).min(BATCH_STRIPES);
        let mut layer_bufs = vec![vec![0u8; count * SECTOR_LEN]; TOTAL_SHARDS];
        let mut layer_read_ok = vec![vec![false; count]; TOTAL_SHARDS];

        for j in 0..TOTAL_SHARDS {
            let start_sec = (j as u64) * sb.sectors_per_layer + batch_start;
            read_sector_batch_resilient(
                &file,
                start_sec,
                count,
                &mut layer_bufs[j],
                &mut layer_read_ok[j],
            );
        }

        let stripe_results = verify_batch_stripes(
            &rs,
            &sb,
            batch_start,
            count,
            &layer_bufs,
            &layer_read_ok,
            &crc_bytes,
            &crc_readable,
        )?;

        for res in stripe_results {
            unreadable_sectors += res.unreadable as u64;
            corrupted_sectors += res.corrupted as u64;
            if res.unrecoverable {
                unrecoverable_stripes += 1;
            }
            max_stripe_errors = max_stripe_errors.max(res.total_errors);
        }

        batch_start += count as u64;
        if let Some(pb) = &pb {
            pb.set_position(batch_start);
        }
    }

    if let Some(pb) = pb {
        pb.finish_and_clear();
    }

    // If all sectors appear clean so far, verify full ISO SHA-256 too.
    let mut sha_mismatch = false;
    if unrecoverable_stripes == 0 && unreadable_sectors == 0 && corrupted_sectors == 0 {
        match hash_iso_sectors(&file, sb.iso_sectors) {
            Ok(actual) if actual == sb.orig_iso_sha256 => {}
            _ => {
                sha_mismatch = true;
            }
        }
    }

    let total_damaged = unreadable_sectors + corrupted_sectors;
    let health = if unrecoverable_stripes > 0 || sha_mismatch {
        EccHealth::Failed
    } else if total_damaged > 0 {
        EccHealth::RecoverableWarnings
    } else {
        EccHealth::Healthy
    };

    let reserve_pct = ((p.saturating_sub(max_stripe_errors)) as f64 / p as f64) * 100.0;
    let summary = match health {
        EccHealth::Healthy => format!(
            "ICBD-RS1 RS({k},{p}) verified {} sectors ({} protected): 0 errors, 100.0% ECC reserve",
            sb.target_sectors,
            sb.iso_sectors
        ),
        EccHealth::RecoverableWarnings => format!(
            "ICBD-RS1 RS({k},{p}): {unreadable_sectors} unreadable + {corrupted_sectors} corrupted sectors (max {max_stripe_errors}/{p} per stripe, {reserve_pct:.1}% ECC reserve remaining)"
        ),
        EccHealth::Failed => format!(
            "ICBD-RS1 RS({k},{p}) FAILED: {unrecoverable_stripes} unrecoverable stripe(s), sha_mismatch={sha_mismatch}, {unreadable_sectors} unreadable + {corrupted_sectors} corrupted sectors"
        ),
    };

    let raw_output = format!(
        "Built-in Reed-Solomon Check (ICBD-RS1)\n\
         Codec:           RS(data={k}, parity={p}), {} stripes\n\
         ISO Payload:     {} ({} sectors)\n\
         Unreadable:      {unreadable_sectors} sector(s)\n\
         Corrupted:       {corrupted_sectors} sector(s)\n\
         Max errors/stripe: {max_stripe_errors} / {p}\n\
         ECC Reserve:     {reserve_pct:.1}%\n\
         Status:          {health}\n",
        sb.sectors_per_layer,
        format_bytes(sb.orig_iso_bytes),
        sb.iso_sectors,
    );

    Ok(EccVerifyReport {
        health,
        summary,
        raw_output,
    })
}

pub fn read_and_repair_builtin(
    source: &DvdisasterTarget,
    output_iso: &Path,
    show_progress: bool,
) -> Result<EccVerifyReport> {
    if let Some(parent) = output_iso.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut src_file = open_target_readonly(source)?;
    let sb = locate_superblock(&mut src_file)
        .context("No valid ICBD-RS1 superblock found on source disc/ISO")?;

    let k = sb.data_shards_k as usize;
    let p = sb.parity_shards_p as usize;
    let rs = ReedSolomon::new(k, p).context("Invalid RS parameters in superblock")?;

    let out_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(output_iso)
        .with_context(|| format!("Failed to create repaired output ISO {}", output_iso.display()))?;

    let total_sectors = sb.target_sectors;
    out_file.set_len(total_sectors * SECTOR_BYTES)?;

    // Step 1: Resilient sector-by-sector copy of source -> output_iso while tracking readable mask.
    let copy_pb = make_progress_bar(total_sectors, "Reading sectors", show_progress);
    let mut sector_readable = vec![false; total_sectors as usize];
    let mut copy_buf = vec![0u8; BATCH_STRIPES * SECTOR_LEN];

    let mut sec = 0u64;
    while sec < total_sectors {
        let count = ((total_sectors - sec) as usize).min(BATCH_STRIPES);
        let byte_len = count * SECTOR_LEN;
        read_sector_batch_resilient(
            &src_file,
            sec,
            count,
            &mut copy_buf[..byte_len],
            &mut sector_readable[sec as usize..sec as usize + count],
        );
        write_all_at(&out_file, sec * SECTOR_BYTES, &copy_buf[..byte_len])?;
        sec += count as u64;
        if let Some(pb) = &copy_pb {
            pb.set_position(sec);
        }
    }
    if let Some(pb) = copy_pb {
        pb.finish_and_clear();
    }

    // Step 2: Load CRC table from output_iso
    let mut crc_bytes = vec![0u8; (sb.crc_sectors as usize) * SECTOR_LEN];
    read_exact_at(&out_file, sb.iso_sectors * SECTOR_BYTES, &mut crc_bytes)?;

    // Step 3: Reconstruct all damaged stripes in 128-stripe batches
    let repair_pb = make_progress_bar(sb.sectors_per_layer, "Repairing RS stripes", show_progress);
    let mut batch_start = 0u64;
    while batch_start < sb.sectors_per_layer {
        let count = ((sb.sectors_per_layer - batch_start) as usize).min(BATCH_STRIPES);
        let mut layer_bufs = vec![vec![0u8; count * SECTOR_LEN]; TOTAL_SHARDS];
        for j in 0..TOTAL_SHARDS {
            let start_sec = (j as u64) * sb.sectors_per_layer + batch_start;
            read_exact_at(&out_file, start_sec * SECTOR_BYTES, &mut layer_bufs[j])?;
        }

        let repaired_batch = repair_batch_stripes(
            &rs,
            &sb,
            batch_start,
            count,
            &mut layer_bufs,
            &sector_readable,
            &crc_bytes,
        )?;

        if repaired_batch {
            for j in 0..TOTAL_SHARDS {
                let start_sec = (j as u64) * sb.sectors_per_layer + batch_start;
                write_all_at(&out_file, start_sec * SECTOR_BYTES, &layer_bufs[j])?;
            }
        }

        batch_start += count as u64;
        if let Some(pb) = &repair_pb {
            pb.set_position(batch_start);
        }
    }
    if let Some(pb) = repair_pb {
        pb.finish_and_clear();
    }

    // Step 4: Cryptographically verify repaired ISO payload against superblock SHA-256
    let repaired_sha = hash_iso_sectors(&out_file, sb.iso_sectors)?;
    if repaired_sha != sb.orig_iso_sha256 {
        bail!(
            "Repaired ISO SHA-256 mismatch! Damage exceeded Reed-Solomon correction capacity ({p} parity shards per stripe)."
        );
    }

    // Step 5: Rewrite canonical CRC table, re-encode parity layers cleanly, and rewrite 64 superblock copies
    let mut canonical_crc = vec![0u8; (sb.crc_sectors as usize) * SECTOR_LEN];
    let mut tmp = vec![0u8; BATCH_STRIPES * SECTOR_LEN];
    let mut s = 0u64;
    while s < sb.iso_sectors {
        let count = ((sb.iso_sectors - s) as usize).min(BATCH_STRIPES);
        read_exact_at(&out_file, s * SECTOR_BYTES, &mut tmp[..count * SECTOR_LEN])?;
        for local in 0..count {
            let crc = crc32fast::hash(&tmp[local * SECTOR_LEN..(local + 1) * SECTOR_LEN]);
            let off = ((s as usize) + local) * 4;
            canonical_crc[off..off + 4].copy_from_slice(&crc.to_le_bytes());
        }
        s += count as u64;
    }
    write_all_at(&out_file, sb.iso_sectors * SECTOR_BYTES, &canonical_crc)?;

    // Zero virtual padding region before re-encoding parity
    let parity_start = (k as u64) * sb.sectors_per_layer;
    if parity_start > sb.protected_sectors() {
        let zeros = vec![0u8; BATCH_STRIPES * SECTOR_LEN];
        let mut psec = sb.protected_sectors();
        while psec < parity_start {
            let n = ((parity_start - psec) as usize).min(BATCH_STRIPES);
            write_all_at(&out_file, psec * SECTOR_BYTES, &zeros[..n * SECTOR_LEN])?;
            psec += n as u64;
        }
    }

    encode_all_parity_layers(&out_file, &sb, false)?;
    write_superblock_copies(&out_file, &sb)?;
    out_file.sync_data()?;

    verify_builtin(&DvdisasterTarget::Iso(output_iso.to_path_buf()), false)
}

fn choose_rs_params(protected_sectors: u64, target_sectors: u64) -> Result<(u8, u8, u64)> {
    if target_sectors <= protected_sectors + TAIL_SUPERBLOCK_SECTORS {
        bail!(
            "Target disc size ({} sectors) is too small for ISO + CRC ({} sectors) + ECC.",
            target_sectors,
            protected_sectors
        );
    }

    for k in 1..=253usize {
        let sectors_per_layer = protected_sectors.div_ceil(k as u64);
        let needed = (TOTAL_SHARDS as u64) * sectors_per_layer + TAIL_SUPERBLOCK_SECTORS;
        if needed <= target_sectors {
            let p = TOTAL_SHARDS - k;
            return Ok((k as u8, p as u8, sectors_per_layer));
        }
    }

    bail!(
        "ISO payload ({} sectors) leaves insufficient room for Reed-Solomon ECC on {} target sectors. \
         Lower redundancy or use a larger disc profile.",
        protected_sectors,
        target_sectors
    );
}

fn encode_all_parity_layers(file: &File, sb: &EccSuperblock, show_progress: bool) -> Result<()> {
    let k = sb.data_shards_k as usize;
    let p = sb.parity_shards_p as usize;
    let rs = ReedSolomon::new(k, p).context("Invalid RS parameters")?;
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(1);

    let pb = make_progress_bar(sb.sectors_per_layer, "Encoding RS ECC", show_progress);

    let mut batch_start = 0u64;
    while batch_start < sb.sectors_per_layer {
        let count = ((sb.sectors_per_layer - batch_start) as usize).min(BATCH_STRIPES);
        let mut data_bufs = vec![vec![0u8; count * SECTOR_LEN]; k];
        for j in 0..k {
            let start_sec = (j as u64) * sb.sectors_per_layer + batch_start;
            read_exact_at(file, start_sec * SECTOR_BYTES, &mut data_bufs[j])?;
        }

        let mut parity_bufs = vec![vec![0u8; count * SECTOR_LEN]; p];
        let chunk_stripes = count.div_ceil(threads).max(1);

        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::new();
            for chunk_idx in 0..threads {
                let s_from = chunk_idx * chunk_stripes;
                if s_from >= count {
                    break;
                }
                let s_to = (s_from + chunk_stripes).min(count);
                let data_ref = &data_bufs;
                let rs_ref = &rs;

                handles.push(scope.spawn(move || -> Result<(usize, Vec<Vec<u8>>)> {
                    let local_count = s_to - s_from;
                    let mut local_parity = vec![vec![0u8; local_count * SECTOR_LEN]; p];
                    let mut shards = vec![vec![0u8; SECTOR_LEN]; TOTAL_SHARDS];

                    for local_i in 0..local_count {
                        let stripe_in_batch = s_from + local_i;
                        let off = stripe_in_batch * SECTOR_LEN;
                        for j in 0..k {
                            shards[j].copy_from_slice(&data_ref[j][off..off + SECTOR_LEN]);
                        }
                        for j in k..TOTAL_SHARDS {
                            shards[j].fill(0);
                        }
                        rs_ref.encode(&mut shards)?;
                        let p_off = local_i * SECTOR_LEN;
                        for pj in 0..p {
                            local_parity[pj][p_off..p_off + SECTOR_LEN]
                                .copy_from_slice(&shards[k + pj]);
                        }
                    }
                    Ok((s_from, local_parity))
                }));
            }

            for h in handles {
                let (s_from, local_parity) = h.join().map_err(|_| anyhow::anyhow!("RS encoder thread panicked"))??;
                let byte_off = s_from * SECTOR_LEN;
                for pj in 0..p {
                    let len = local_parity[pj].len();
                    parity_bufs[pj][byte_off..byte_off + len].copy_from_slice(&local_parity[pj]);
                }
            }
            Ok(())
        })?;

        for pj in 0..p {
            let j = k + pj;
            let start_sec = (j as u64) * sb.sectors_per_layer + batch_start;
            write_all_at(file, start_sec * SECTOR_BYTES, &parity_bufs[pj])?;
        }

        batch_start += count as u64;
        if let Some(pb) = &pb {
            pb.set_position(batch_start);
        }
    }

    if let Some(pb) = pb {
        pb.finish_and_clear();
    }
    Ok(())
}

struct StripeVerifyResult {
    unreadable: usize,
    corrupted: usize,
    total_errors: usize,
    unrecoverable: bool,
}

#[allow(clippy::too_many_arguments)]
fn verify_batch_stripes(
    rs: &ReedSolomon,
    sb: &EccSuperblock,
    batch_start: u64,
    count: usize,
    layer_bufs: &[Vec<u8>],
    layer_read_ok: &[Vec<bool>],
    crc_bytes: &[u8],
    crc_readable: &[bool],
) -> Result<Vec<StripeVerifyResult>> {
    let k = sb.data_shards_k as usize;
    let p = sb.parity_shards_p as usize;
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(1);
    let chunk_stripes = count.div_ceil(threads).max(1);

    let mut all_results = Vec::with_capacity(count);
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        for chunk_idx in 0..threads {
            let s_from = chunk_idx * chunk_stripes;
            if s_from >= count {
                break;
            }
            let s_to = (s_from + chunk_stripes).min(count);

            handles.push(scope.spawn(move || -> Result<Vec<StripeVerifyResult>> {
                let mut out = Vec::with_capacity(s_to - s_from);
                let mut shards: Vec<Option<Vec<u8>>> = vec![None; TOTAL_SHARDS];
                let mut raw_refs: Vec<Vec<u8>> = vec![vec![0u8; SECTOR_LEN]; TOTAL_SHARDS];

                for i in s_from..s_to {
                    let s_global = batch_start + i as u64;
                    let off = i * SECTOR_LEN;
                    let mut unreadable = 0usize;
                    let mut corrupted = 0usize;

                    for j in 0..TOTAL_SHARDS {
                        let sec_idx = (j as u64) * sb.sectors_per_layer + s_global;
                        if !layer_read_ok[j][i] {
                            shards[j] = None;
                            unreadable += 1;
                            continue;
                        }
                        let sec_data = &layer_bufs[j][off..off + SECTOR_LEN];
                        if sec_idx < sb.iso_sectors {
                            let crc_sec = (sec_idx / 512) as usize;
                            if crc_readable[crc_sec] {
                                let c_off = (sec_idx as usize) * 4;
                                let expected_crc = u32::from_le_bytes(
                                    crc_bytes[c_off..c_off + 4].try_into().unwrap(),
                                );
                                if crc32fast::hash(sec_data) != expected_crc {
                                    shards[j] = None;
                                    corrupted += 1;
                                    continue;
                                }
                            }
                        } else if sec_idx >= sb.protected_sectors()
                            && j < k
                            && sec_data.iter().any(|&b| b != 0)
                        {
                            shards[j] = None;
                            corrupted += 1;
                            continue;
                        }

                        raw_refs[j].copy_from_slice(sec_data);
                        shards[j] = Some(raw_refs[j].clone());
                    }

                    let erasures = unreadable + corrupted;
                    let mut unrecoverable = false;
                    let mut total_errors = erasures;

                    if erasures > p {
                        unrecoverable = true;
                    } else if erasures > 0 {
                        if rs.reconstruct(&mut shards).is_err() {
                            unrecoverable = true;
                        } else {
                            let reconstructed: Vec<&[u8]> = shards
                                .iter()
                                .map(|s| s.as_deref().unwrap())
                                .collect();
                            if !rs.verify(&reconstructed).unwrap_or(false) {
                                // Additional silent corruption existed in an unchecked shard (e.g. parity/CRC)
                                corrupted += 1;
                                total_errors += 1;
                                if total_errors > p {
                                    unrecoverable = true;
                                }
                            }
                        }
                    } else {
                        let check_refs: Vec<&[u8]> =
                            raw_refs.iter().map(|v| v.as_slice()).collect();
                        if !rs.verify(&check_refs).unwrap_or(false) {
                            // Data CRCs & padding were clean, so a parity or CRC sector had a silent bit flip.
                            corrupted += 1;
                            total_errors += 1;
                        }
                    }

                    out.push(StripeVerifyResult {
                        unreadable,
                        corrupted,
                        total_errors,
                        unrecoverable,
                    });
                }
                Ok(out)
            }));
        }

        for h in handles {
            let mut part = h.join().map_err(|_| anyhow::anyhow!("RS verify thread panicked"))??;
            all_results.append(&mut part);
        }
        Ok(())
    })?;

    Ok(all_results)
}

fn repair_batch_stripes(
    rs: &ReedSolomon,
    sb: &EccSuperblock,
    batch_start: u64,
    count: usize,
    layer_bufs: &mut [Vec<u8>],
    sector_readable: &[bool],
    crc_bytes: &[u8],
) -> Result<bool> {
    let k = sb.data_shards_k as usize;
    let p = sb.parity_shards_p as usize;
    let mut any_repaired = false;

    let mut shards: Vec<Option<Vec<u8>>> = vec![None; TOTAL_SHARDS];
    let mut raw_refs: Vec<Vec<u8>> = vec![vec![0u8; SECTOR_LEN]; TOTAL_SHARDS];

    for i in 0..count {
        let s_global = batch_start + i as u64;
        let off = i * SECTOR_LEN;
        let mut erasures = 0usize;

        for j in 0..TOTAL_SHARDS {
            let sec_idx = (j as u64) * sb.sectors_per_layer + s_global;
            if !sector_readable[sec_idx as usize] {
                shards[j] = None;
                erasures += 1;
                continue;
            }
            let sec_data = &layer_bufs[j][off..off + SECTOR_LEN];
            if sec_idx < sb.iso_sectors {
                let crc_sec = (sec_idx / 512) as usize;
                let crc_sec_global = (sb.iso_sectors + crc_sec as u64) as usize;
                if sector_readable[crc_sec_global] {
                    let c_off = (sec_idx as usize) * 4;
                    let expected_crc =
                        u32::from_le_bytes(crc_bytes[c_off..c_off + 4].try_into().unwrap());
                    if crc32fast::hash(sec_data) != expected_crc {
                        shards[j] = None;
                        erasures += 1;
                        continue;
                    }
                }
            } else if sec_idx >= sb.protected_sectors()
                && j < k
                && sec_data.iter().any(|&b| b != 0)
            {
                shards[j] = None;
                erasures += 1;
                continue;
            }

            raw_refs[j].copy_from_slice(sec_data);
            shards[j] = Some(raw_refs[j].clone());
        }

        if erasures > p {
            bail!(
                "Stripe {s_global} has {erasures} damaged shards, exceeding parity capacity ({p})."
            );
        }

        if erasures > 0 {
            rs.reconstruct(&mut shards).with_context(|| {
                format!("Reed-Solomon reconstruction failed at stripe {s_global}")
            })?;
            for j in 0..TOTAL_SHARDS {
                if let Some(repaired) = &shards[j] {
                    layer_bufs[j][off..off + SECTOR_LEN].copy_from_slice(repaired);
                }
            }
            any_repaired = true;
        }
    }

    Ok(any_repaired)
}

fn write_superblock_copies(file: &File, sb: &EccSuperblock) -> Result<()> {
    let sb_bytes = sb.to_sector_bytes();
    let tail_start = (TOTAL_SHARDS as u64) * sb.sectors_per_layer;
    let tail_end = sb.target_sectors;
    let span = tail_end.saturating_sub(tail_start);
    if span == 0 {
        bail!("No space left at end of image for EccSuperblock");
    }

    let copies = span.min(TAIL_SUPERBLOCK_SECTORS);
    for idx in 0..copies {
        let sector = if copies == 1 {
            tail_end - 1
        } else {
            tail_start + (idx * (span - 1)) / (copies - 1)
        };
        write_all_at(file, sector * SECTOR_BYTES, &sb_bytes)?;
    }
    Ok(())
}

fn locate_superblock(file: &mut File) -> Result<EccSuperblock> {
    let len_bytes = detect_file_or_device_len(file)?;
    let total_sectors = len_bytes / SECTOR_BYTES;
    if total_sectors == 0 {
        bail!("Target file/device is empty");
    }

    let mut sec_buf = [0u8; SECTOR_LEN];
    // Fast path: check final sector first
    if read_exact_at(file, (total_sectors - 1) * SECTOR_BYTES, &mut sec_buf).is_ok() {
        if let Some(sb) = EccSuperblock::from_sector_bytes(&sec_buf) {
            return Ok(sb);
        }
    }

    // Fallback: scan backwards through tail / slack region (up to 16384 sectors = 32 MiB)
    let scan_limit = total_sectors.min(16_384);
    let min_sec = total_sectors - scan_limit;
    let mut s = total_sectors - 1;
    while s > min_sec {
        s -= 1;
        if read_exact_at(file, s * SECTOR_BYTES, &mut sec_buf).is_ok() {
            if let Some(sb) = EccSuperblock::from_sector_bytes(&sec_buf) {
                return Ok(sb);
            }
        }
    }

    bail!("Could not locate a valid ICBD-RS1 EccSuperblock")
}

fn hash_iso_sectors(file: &File, iso_sectors: u64) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BATCH_STRIPES * SECTOR_LEN];
    let mut sec = 0u64;
    while sec < iso_sectors {
        let count = ((iso_sectors - sec) as usize).min(BATCH_STRIPES);
        let slice = &mut buf[..count * SECTOR_LEN];
        read_exact_at(file, sec * SECTOR_BYTES, slice)?;
        hasher.update(slice);
        sec += count as u64;
    }
    Ok(hasher.finalize().into())
}

fn detect_file_or_device_len(file: &mut File) -> Result<u64> {
    let meta_len = file.metadata()?.len();
    if meta_len > 0 {
        return Ok(meta_len);
    }
    let end = file.seek(SeekFrom::End(0))?;
    Ok(end)
}

fn open_target_readonly(target: &DvdisasterTarget) -> Result<File> {
    match target {
        DvdisasterTarget::Iso(p) => File::open(p)
            .with_context(|| format!("Failed to open ISO {}", p.display())),
        DvdisasterTarget::Device(dev) => File::open(dev)
            .with_context(|| format!("Failed to open optical device {dev}")),
    }
}

fn read_sector_batch_resilient(
    file: &File,
    start_sector: u64,
    count: usize,
    dst: &mut [u8],
    readable_mask: &mut [bool],
) {
    let byte_len = count * SECTOR_LEN;
    if read_exact_at(file, start_sector * SECTOR_BYTES, &mut dst[..byte_len]).is_ok() {
        readable_mask[..count].fill(true);
        return;
    }

    // Fall back to per-sector reads so unreadable sectors become isolated erasures.
    dst[..byte_len].fill(0);
    for i in 0..count {
        let off = i * SECTOR_LEN;
        let sec = start_sector + i as u64;
        readable_mask[i] = read_exact_at(file, sec * SECTOR_BYTES, &mut dst[off..off + SECTOR_LEN]).is_ok();
    }
}

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF during read_at",
            ));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.write_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "write_at wrote 0 bytes",
            ));
        }
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

fn make_progress_bar(len: u64, label: &str, show_progress: bool) -> Option<ProgressBar> {
    if !show_progress {
        return None;
    }
    let pb = ProgressBar::new(len);
    pb.set_style(
        ProgressStyle::with_template(&format!(
            "{{spinner:.green}} [{{bar:35.cyan/blue}}] {{pos}}/{{len}} {label}"
        ))
        .unwrap_or_else(|_| ProgressStyle::default_bar()),
    );
    Some(pb)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deterministic_pattern(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i * 31 + (i >> 8) * 17 + 7) & 0xff) as u8)
            .collect()
    }

    #[test]
    fn builtin_ecc_augments_verifies_and_repairs_heavy_burst_damage() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("test.iso");
        let orig_bytes = deterministic_pattern(3000 * SECTOR_LEN);
        fs::write(&iso_path, &orig_bytes).unwrap();

        // 4096 target sectors => 3000 ISO + 6 CRC = 3006 protected; K=195, P=60 (~23.5% ECC!)
        let target_sectors = 4096u64;
        let final_size = augment_iso_builtin(&iso_path, target_sectors, false).unwrap();
        assert_eq!(final_size, target_sectors * SECTOR_BYTES);

        let iso_target = DvdisasterTarget::Iso(iso_path.clone());
        assert!(has_builtin_ecc(&iso_target));
        let clean = verify_builtin(&iso_target, false).unwrap();
        assert_eq!(clean.health, EccHealth::Healthy);

        // Corrupt a contiguous 18% burst (550 sectors spanning data + CRC) AND 40 scattered sectors + 63/64 superblocks!
        let mut damaged = fs::read(&iso_path).unwrap();
        for s in 1200..1750 {
            damaged[s * SECTOR_LEN] ^= 0xff;
            damaged[s * SECTOR_LEN + 500] ^= 0x5a;
        }
        for s in (100..2900).step_by(70) {
            damaged[s * SECTOR_LEN + 10] ^= 0xa5;
        }
        // Wipe 63 tail superblock sectors, leaving only the very last sector intact
        let tail_start = (target_sectors as usize - 64) * SECTOR_LEN;
        let last_sec_start = (target_sectors as usize - 1) * SECTOR_LEN;
        for b in &mut damaged[tail_start..last_sec_start] {
            *b = 0;
        }
        fs::write(&iso_path, &damaged).unwrap();

        let warn = verify_builtin(&iso_target, false).unwrap();
        assert_eq!(warn.health, EccHealth::RecoverableWarnings);

        let repaired_path = tmp.path().join("repaired.iso");
        let rep = read_and_repair_builtin(&iso_target, &repaired_path, false).unwrap();
        assert_eq!(rep.health, EccHealth::Healthy);

        let repaired_iso_bytes = fs::read(&repaired_path).unwrap();
        assert_eq!(&repaired_iso_bytes[..orig_bytes.len()], orig_bytes.as_slice());
    }

    #[test]
    fn builtin_ecc_fails_cleanly_when_damage_exceeds_parity() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("too_damaged.iso");
        let orig_bytes = deterministic_pattern(3000 * SECTOR_LEN);
        fs::write(&iso_path, &orig_bytes).unwrap();

        let target_sectors = 4096u64;
        augment_iso_builtin(&iso_path, target_sectors, false).unwrap();

        let iso_target = DvdisasterTarget::Iso(iso_path.clone());
        let mut f = File::open(&iso_path).unwrap();
        let sb = locate_superblock(&mut f).unwrap();
        drop(f);

        // Corrupt P + 5 shards in stripe 0 -> unrecoverable!
        let mut damaged = fs::read(&iso_path).unwrap();
        let corrupt_shards = (sb.parity_shards_p as usize) + 5;
        for j in 0..corrupt_shards {
            let sec = j * (sb.sectors_per_layer as usize);
            damaged[sec * SECTOR_LEN] ^= 0xff;
        }
        fs::write(&iso_path, &damaged).unwrap();

        let report = verify_builtin(&iso_target, false).unwrap();
        assert_eq!(report.health, EccHealth::Failed);

        let repaired_path = tmp.path().join("should_fail.iso");
        assert!(read_and_repair_builtin(&iso_target, &repaired_path, false).is_err());
    }
}
