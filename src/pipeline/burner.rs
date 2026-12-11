use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct BurnOptions {
    pub device: Option<String>,
    pub speed: Option<u32>,
}

pub trait DiscBurner {
    fn burn_iso(&self, iso_path: &Path, opts: &BurnOptions) -> Result<()>;
    fn find_mounted_disc(&self, volume_id: &str) -> Option<PathBuf>;
    fn eject(&self, device: Option<&str>) -> Result<()>;
}

pub fn default_burner() -> Box<dyn DiscBurner> {
    if cfg!(target_os = "macos") {
        Box::new(MacosDrutilBurner)
    } else {
        Box::new(LinuxBurner)
    }
}

pub struct MacosDrutilBurner;

impl DiscBurner for MacosDrutilBurner {
    fn burn_iso(&self, iso_path: &Path, opts: &BurnOptions) -> Result<()> {
        let mut cmd = Command::new("/usr/bin/drutil");
        if let Some(dev) = &opts.device {
            cmd.arg("-drive").arg(dev);
        }
        cmd.arg("burn")
            .arg("-noappendable")
            .arg("-verify")
            .arg("-mount");

        if let Some(speed) = opts.speed {
            cmd.arg("-speed").arg(speed.to_string());
        }
        cmd.arg(iso_path);

        let status = cmd
            .status()
            .context("Failed to execute /usr/bin/drutil burn")?;
        if !status.success() {
            bail!("drutil burn failed with status {status}");
        }
        Ok(())
    }

    fn find_mounted_disc(&self, volume_id: &str) -> Option<PathBuf> {
        let candidate = PathBuf::from("/Volumes").join(volume_id);
        for _ in 0..10 {
            if candidate.exists() {
                return Some(candidate);
            }
            thread::sleep(Duration::from_secs(1));
        }
        None
    }

    fn eject(&self, device: Option<&str>) -> Result<()> {
        let mut cmd = Command::new("/usr/bin/drutil");
        if let Some(dev) = device {
            cmd.arg("-drive").arg(dev);
        }
        cmd.arg("eject");
        let status = cmd.status().context("Failed to execute /usr/bin/drutil eject")?;
        if !status.success() {
            bail!("drutil eject failed with status {status}");
        }
        Ok(())
    }
}

pub struct LinuxBurner;

impl DiscBurner for LinuxBurner {
    fn burn_iso(&self, iso_path: &Path, opts: &BurnOptions) -> Result<()> {
        let dev = opts.device.as_deref().unwrap_or("/dev/sr0");
        if command_in_path("xorriso") {
            let mut cmd = Command::new("xorriso");
            cmd.arg("-as")
                .arg("cdrecord")
                .arg("-v")
                .arg(format!("dev={dev}"))
                .arg("-dao");
            if let Some(speed) = opts.speed {
                cmd.arg(format!("speed={speed}"));
            }
            cmd.arg(iso_path);
            let status = cmd.status().context("Failed to execute xorriso -as cdrecord")?;
            if !status.success() {
                bail!("xorriso burn failed with status {status}");
            }
            return Ok(());
        }

        if command_in_path("growisofs") {
            let mut cmd = Command::new("growisofs");
            cmd.arg("-dvd-compat");
            if let Some(speed) = opts.speed {
                cmd.arg(format!("-speed={speed}"));
            }
            cmd.arg("-Z")
                .arg(format!("{dev}={}", iso_path.display()));
            let status = cmd.status().context("Failed to execute growisofs")?;
            if !status.success() {
                bail!("growisofs burn failed with status {status}");
            }
            return Ok(());
        }

        bail!("Neither `xorriso` nor `growisofs` found in PATH for burning on Linux.")
    }

    fn find_mounted_disc(&self, volume_id: &str) -> Option<PathBuf> {
        let mut bases = vec![PathBuf::from("/media"), PathBuf::from("/mnt")];
        if let Some(user) = std::env::var_os("USER") {
            bases.push(PathBuf::from("/run/media").join(user));
        }
        for _ in 0..10 {
            for base in &bases {
                let candidate = base.join(volume_id);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
        None
    }

    fn eject(&self, device: Option<&str>) -> Result<()> {
        let dev = device.unwrap_or("/dev/sr0");
        let status = Command::new("eject")
            .arg(dev)
            .status()
            .context("Failed to execute eject")?;
        if !status.success() {
            bail!("eject {dev} failed with status {status}");
        }
        Ok(())
    }
}

fn command_in_path(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
