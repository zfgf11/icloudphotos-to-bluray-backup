use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=swift/photokit_export.swift");
    println!("cargo:rerun-if-changed=swift/Info.plist");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let out_bin = out_dir.join("icloud-bd-photokit");

    let status = Command::new("/usr/bin/swiftc")
        .args([
            "-O",
            "swift/photokit_export.swift",
            "-o",
        ])
        .arg(&out_bin)
        .args([
            "-Xlinker",
            "-sectcreate",
            "-Xlinker",
            "__TEXT",
            "-Xlinker",
            "__info_plist",
            "-Xlinker",
            "swift/Info.plist",
        ])
        .status()
        .expect("Failed to invoke /usr/bin/swiftc to compile PhotoKit helper");

    assert!(
        status.success(),
        "swiftc failed compiling swift/photokit_export.swift with status {status}"
    );
}
