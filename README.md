# `icloud-bd-backup`

A **GPLv3-licensed** Rust CLI tool for creating long-term, verifiable **Blu-ray backups** (25 GB / 50 GB / 100 GB) of your **iCloud Photos** library with **built-in Reed-Solomon optical error-correction** (plus optional `dvdisaster` RS02/RS03 compatibility).

## Key Features

- **Strictly Read-Only:** Never modifies or deletes anything in iCloud Photos or your local Apple Photos library (`icloudpd` destructive flags are blocked by an explicit safety guard; `Photos.sqlite` is queried with `-readonly`).
- **Low Internal SSD Usage:** Works disc-by-disc in a configurable external `--workdir` (staging + ISO + ECC for one disc at a time).
- **Built-in Reed-Solomon ECC (No External `dvdisaster` Required):** Embeds a 255-way interleaved $GF(2^8)$ Reed-Solomon error-correction layer + CRC-32 sector table (`ICBD-RS1`) directly into every UDF/ISO image. Discs still mount normally as standard UDF on macOS/Linux/Windows, and `verify --repair-to` can reconstruct damaged discs/ISOs.
- **Redundancy Planning (`plan`):** Compares redundancy tiers (10%–35%) and shows exact Blu-ray disc counts before downloading or burning.
- **Live Photo & Format Support:** Keeps Live Photo `.heic` + `.mov` pairs together on the same disc; archives lossless **originals** by default, with optional `--format jpeg` conversion.
- **Self-Verifying Discs (`verify`):** Every disc contains `manifest.sha256`, `catalog.json`, `README.txt`, and embedded Reed-Solomon ECC sectors. Check old discs anytime with `verify`.
- **Incremental Catalog (`catalog` / `status`):** Tracks what is on `BD-001`, `BD-002`, … so future backups skip already-archived assets and you can search which disc holds any photo.

## Requirements

- **Rust** (`cargo build --release`)
- **Reed-Solomon ECC:** Integrated directly into `icloud-bd-backup` (`--ecc-method builtin`, default). Optional external `dvdisaster` is only needed if you explicitly choose `--ecc-method rs02` or `rs03`.
- **UDF/ISO Builder:** Built-in `hdiutil makehybrid` on macOS (automatic), or `xorriso` (`brew install xorriso` / `apt install xorriso`)
- **Native macOS PhotoKit (ADP / E2EE Compatible):** Automatically streams iCloud-only originals directly to your external `--workdir` SSD using your Mac's trusted session — works even with **Advanced Data Protection** enabled, with no `icloudpd` or web-access toggle needed.
- **Optional iCloud Web Downloader (`icloudpd`):** Also supported (`pipx install icloudpd`) for Linux or headless workflows.

Run `icloud-bd-backup doctor` to check your system setup.

## Quick Start

```bash
# 1. Check installed dependencies
cargo run -- doctor

# 2. Estimate discs needed for 140 GB on 50 GB BD-R DL discs
cargo run -- plan --size-gb 140 --disc 50gb

# 3. Plan from a local folder (or macOS Photos.app with --source macos-photos)
cargo run -- plan --source local-dir --input-dir /Volumes/ExtSSD/PhotosExport --disc 50gb

# 4. Two-stage workflow (recommended): prepare ISOs overnight, burn next day
# Stage A: Download & build ECC-protected ISOs without waiting for blank discs
cargo run -- prepare \
  --source icloudpd \
  --apple-id you@icloud.com \
  --workdir /Volumes/ExtSSD/bd-work \
  --disc 50gb \
  --redundancy 25

# Stage B: Feed & burn pending ISOs one by one whenever you have time
cargo run -- burn --cleanup-iso

# 5. Or run single-stage backup & burn immediately
cargo run -- backup \
  --source icloudpd \
  --apple-id you@icloud.com \
  --workdir /Volumes/ExtSSD/bd-work \
  --disc 50gb \
  --redundancy 25

# 6. Periodically verify an already-burned Blu-ray disc
cargo run -- verify --mount /Volumes/BD_001 --device /dev/disk4

# 7. Search the local archive catalog
cargo run -- catalog list
cargo run -- catalog search 2024-07
```

## License

GNU General Public License v3.0 (`GPL-3.0-only`). See [LICENSE](LICENSE).
