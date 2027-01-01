//! Disks from after a slow step of a deploy. The next deploy with the same step starts from there.

use super::{client, image::sha256, vm::{self, Vm}, ROOT};
use anyhow::Result;
use fire_proto::Action;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MOST_BYTES: u64 = 10 << 30;
const LONGEST: Duration = Duration::from_secs(14 * 24 * 3600);

fn root() -> PathBuf {
    Path::new(ROOT).join("layers")
}

/// Names a step by everything that it depends on.
pub fn key(parts: &[&str]) -> String {
    sha256(parts.iter().map(|part| format!("{}:{part}", part.len())).collect::<String>().as_bytes())
}

pub fn find(key: &str) -> Option<PathBuf> {
    let path = root().join(key);
    // Tells `clean` that it is still useful.
    fs::File::options().append(true).open(&path).ok()?.set_modified(SystemTime::now()).ok()?;
    Some(path)
}

/// Only saves time later, so a deploy goes on if it fails.
pub fn keep(key: &str, vm: &Vm) {
    let result = || -> Result<()> {
        fs::create_dir_all(root())?;
        fs::set_permissions(root(), fs::Permissions::from_mode(0o700))?;
        client::call(vm, Action::Sync)?;
        let new = root().join(format!("new-{}", vm.name));
        let _ = fs::remove_file(&new);
        vm::save_disk(vm, &new)?;
        Ok(fs::rename(new, root().join(key))?)
    }();
    if let Err(error) = result {
        eprintln!("could not keep this step for the next deploy: {error:#}");
    }
}

/// Deletes the ones that nobody used for the longest time.
pub fn clean() {
    let files = fs::read_dir(root()).into_iter().flatten().flatten();
    let mut files: Vec<_> = files.filter_map(|file| file.metadata().ok().map(|data| (file.path(), data))).collect();
    files.sort_by_key(|(_, data)| std::cmp::Reverse(data.modified().ok()));
    let mut total = 0;
    for (path, data) in files {
        total += data.blocks() * 512;
        let age = data.modified().ok().and_then(|time| time.elapsed().ok()).unwrap_or_default();
        if total > MOST_BYTES || age > LONGEST {
            let _ = fs::remove_file(path);
        }
    }
}

/// A hash of files with their names and modes. `skip` is as for `client::copy_dir`.
pub fn hash_files(root: &Path, inside: &Path, skip: &dyn Fn(&Path) -> bool) -> Result<String> {
    fn add(hasher: &mut Sha256, root: &Path, path: &Path, skip: &dyn Fn(&Path) -> bool) -> Result<()> {
        let full = root.join(path);
        let data = fs::symlink_metadata(&full)?;
        let left_out = !path.as_os_str().is_empty() && skip(path);
        if !left_out {
            hasher.update(format!("{}\0{:o}\0{}\0", path.display(), data.mode(), if data.is_file() { data.len() } else { 0 }));
            if data.is_symlink() {
                hasher.update(fs::read_link(&full)?.as_os_str().as_encoded_bytes());
            } else if data.is_file() {
                std::io::copy(&mut fs::File::open(&full)?, hasher)?;
            }
        }
        if data.is_dir() && !(left_out && skip(&path.join("\0"))) {
            let mut names = fs::read_dir(&full)?.map(|entry| Ok(entry?.file_name())).collect::<std::io::Result<Vec<_>>>()?;
            names.sort();
            for name in names {
                add(hasher, root, &path.join(name), skip)?;
            }
        }
        Ok(())
    }
    let mut hasher = Sha256::new();
    add(&mut hasher, root, inside, skip)?;
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}
