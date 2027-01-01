//! What a function keeps with `--data`: a disk that outlives its VMs. Only one VM can have it at a time.

use super::{tool, vm::Vm, ROOT};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub fn file(function: &str) -> PathBuf {
    Path::new(ROOT).join("data").join(format!("{function}.ext4"))
}

fn format(path: &Path, size: u64) -> Result<()> {
    let options = "lazy_itable_init=1,lazy_journal_init=1,nodiscard";
    tool("mkfs.ext4", &["-q", "-F", "-m", "0", "-E", options, path.to_str().context("bad path")?, &format!("{}K", size >> 10)])?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Makes the disk of a function if it has none yet. Returns its size.
pub fn prepare(function: &str, gigabytes: u32) -> Result<u64> {
    let path = file(function);
    if !path.exists() {
        fs::create_dir_all(path.parent().unwrap())?;
        let new = path.with_extension("new");
        format(&new, (gigabytes as u64) << 30)?;
        fs::rename(new, &path)?;
    }
    Ok(fs::metadata(path)?.size())
}

/// An empty disk of the same size, to try the app without touching the real one.
pub fn stand_in(vm: &Vm, size: u64) -> Result<()> {
    let path = vm.jail().join("data.ext4");
    format(&path, size)?;
    vm.own(&path)
}

/// Gives a VM the disk of its function, as soon as the VM that has it is gone.
pub fn attach(vm: &Vm, function: &str) -> Result<()> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|error| error.into_inner());
    let start = Instant::now();
    let in_use = || -> Result<bool> {
        let others = Vm::all()?.into_iter().filter(|other| other.name != vm.name && other.function.as_deref() == Some(function));
        Ok(others.into_iter().any(|other| other.data.is_some() && other.jail().join("data.ext4").exists() && other.is_running()))
    };
    while in_use()? {
        ensure!(start.elapsed() < Duration::from_secs(60), "the version before still uses the data");
        std::thread::sleep(Duration::from_millis(20));
    }
    let path = vm.jail().join("data.ext4");
    fs::hard_link(file(function), &path).with_context(|| format!("the data of {function} is missing"))?;
    vm.own(&path)
}

pub fn remove(function: &str) -> Result<()> {
    fs::remove_file(file(function)).with_context(|| format!("{function} keeps no data"))
}
