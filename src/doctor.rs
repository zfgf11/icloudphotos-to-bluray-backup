use crate::config::default_state_file_path;
use crate::pipeline::dvdisaster::resolve_dvdisaster_bin;
use crate::pipeline::iso::detect_iso_backend;
use crate::source::icloudpd::resolve_icloudpd_bin;
use crate::source::macos_photos::{default_photos_library_path, is_library_readable};
use console::style;
use std::path::Path;
use std::process::Command;

pub fn run_doctor(state_path: Option<&Path>) {
    println!("{}", style("icloud-bd-backup system check (doctor)").bold());
    println!("=========================================");

    // 1. Built-in Reed-Solomon ECC (always available)
    print_status(
        "OK",
        "Built-in RS ECC",
        "Integrated in binary (255-way interleaved GF(2^8) Reed-Solomon + CRC32)",
    );

    if cfg!(target_os = "macos") {
        print_status(
            "OK",
            "PhotoKit Helper",
            "Embedded native macOS PhotoKit exporter (Advanced Data Protection / E2EE compatible)",
        );
    }

    // 2. Optional external dvdisaster
    if let Some(bin) = resolve_dvdisaster_bin() {
        print_status(
            "OK",
            "dvdisaster",
            &format!("{} (optional RS02/RS03 compatibility ready)", bin.display()),
        );
    } else {
        print_status(
            "OPTIONAL",
            "dvdisaster",
            "not installed (only needed for `--ecc-method rs02/rs03`; built-in ECC is active by default)",
        );
    }

    // 2. ISO/UDF builder
    match detect_iso_backend() {
        Some((kind, path)) => {
            print_status("OK", "UDF/ISO builder", &format!("{kind} ({path})"));
        }
        None => {
            print_status(
                "MISSING",
                "UDF/ISO builder",
                "neither xorriso nor hdiutil/mkisofs found. Install: `brew install xorriso`",
            );
        }
    }

    // 3. Burner
    if cfg!(target_os = "macos") {
        if Path::new("/usr/bin/drutil").exists() {
            print_status("OK", "Disc burner", "/usr/bin/drutil");
        } else {
            print_status("MISSING", "Disc burner", "/usr/bin/drutil not found");
        }
    } else if command_exists("xorriso") || command_exists("growisofs") {
        print_status("OK", "Disc burner", "xorriso/growisofs available");
    } else {
        print_status(
            "MISSING",
            "Disc burner",
            "install `xorriso` or `dvd+rw-tools` (growisofs)",
        );
    }

    // 5. icloudpd
    if let Some(bin) = resolve_icloudpd_bin() {
        print_status(
            "OK",
            "icloudpd",
            &format!("{} (direct external-SSD iCloud download ready)", bin.display()),
        );
    } else {
        print_status(
            "OPTIONAL",
            "icloudpd",
            "not found (guided auto-install available, or `brew install pipx && pipx install icloudpd`)",
        );
    }

    // 5. HEIC -> JPEG converter
    if cfg!(target_os = "macos") && Path::new("/usr/bin/sips").exists() {
        print_status("OK", "HEIC->JPEG converter", "/usr/bin/sips (built-in)");
    } else if command_exists("heif-convert") || command_exists("magick") {
        print_status("OK", "HEIC->JPEG converter", "heif-convert / magick available");
    } else {
        print_status(
            "OPTIONAL",
            "HEIC->JPEG converter",
            "not found (only needed if using `--format jpeg`)",
        );
    }

    // 6. macOS Photos.sqlite
    if cfg!(target_os = "macos") {
        if let Some(lib) = default_photos_library_path() {
            if is_library_readable(&lib) {
                print_status(
                    "OK",
                    "Apple Photos DB",
                    &format!("readable at {}", lib.display()),
                );
            } else if lib.exists() {
                print_status(
                    "OPTIONAL",
                    "Apple Photos DB",
                    &format!(
                        "{} exists, but terminal lacks permission (macOS TCC). Grant Full Disk Access or use `--source icloudpd` / `--source local-dir`.",
                        lib.display()
                    ),
                );
            } else {
                print_status(
                    "OPTIONAL",
                    "Apple Photos DB",
                    &format!("not found at {}", lib.display()),
                );
            }
        }
    }

    // 7. State file
    let resolved_state = state_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_state_file_path);
    print_status("INFO", "Catalog state path", &resolved_state.display().to_string());
}

fn print_status(badge: &str, name: &str, detail: &str) {
    let styled_badge = match badge {
        "OK" => style(format!("[{badge:^8}]")).green().bold(),
        "OPTIONAL" | "INFO" => style(format!("[{badge:^8}]")).yellow().bold(),
        _ => style(format!("[{badge:^8}]")).red().bold(),
    };
    println!("{styled_badge} {:<20} {detail}", name);
}

fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
