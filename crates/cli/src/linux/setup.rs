//! Downloads Firecracker and its kernel the first time, and checks them.

use super::{image::sha256, tool, ROOT};
use anyhow::{bail, ensure, Context, Result};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

static INIT: &[u8] = include_bytes!(env!("FIRE_INIT", "build with ./build.sh"));

const VERSION: &str = "v1.19.0";
const KERNEL: &str = "6.18.56";
const KERNEL_BUILD: &str = "20261105-6ea6634994fa-0";

#[cfg(target_arch = "aarch64")]
const ARCH: &str = "aarch64";
#[cfg(target_arch = "aarch64")]
const FIRECRACKER_SHA256: &str = "73ff6d342a3a318c8c233325dbcbc422ee40713ea174d53c190bf76cd2f6d19d";
#[cfg(target_arch = "aarch64")]
const KERNEL_SHA256: &str = "5e1990cd2f6e1c70196955b9405e32a5059f9f0a2c839478bc4f064a08f3a2ff";

#[cfg(target_arch = "x86_64")]
const ARCH: &str = "x86_64";
#[cfg(target_arch = "x86_64")]
const FIRECRACKER_SHA256: &str = "400ed33374acad0ab938d0462bfcc4b86a972ea0ae36c8caaab2cf9dc9df5d4a";
#[cfg(target_arch = "x86_64")]
const KERNEL_SHA256: &str = "af348226aa2a25b846156150d5cdb5dae3bf2a022f1db176e3a2b9a3249817bf";

const NGINR: &str = "v0.7.5";
#[cfg(target_arch = "aarch64")]
const NGINR_SHA256: &str = "cb8e7cc6e61b1bbd4d712eee67be6524f4fa385b2fc84788f036303a39f42849";
#[cfg(target_arch = "x86_64")]
const NGINR_SHA256: &str = "0362e5e2da92dba985a3bcdcb871aa1149010910d711b2610f3e8ad152f22988";

pub fn nginr() -> PathBuf {
    Path::new(ROOT).join(format!("bin/nginr-{NGINR}"))
}

pub fn ensure_nginr() -> Result<()> {
    if nginr().exists() {
        return Ok(());
    }
    eprintln!("Downloading nginr {NGINR} for HTTPS...");
    let name = format!("nginr-{NGINR}-{ARCH}-unknown-linux-musl");
    let url = format!("https://github.com/svviitzerland/nginr/releases/download/{NGINR}/{name}.tar.gz");
    install_from(&download(&url, NGINR_SHA256)?, &Path::new(&name).join("nginr"), &nginr())
}

pub fn firecracker() -> PathBuf {
    Path::new(ROOT).join(format!("bin/firecracker-{VERSION}"))
}

pub fn kernel() -> PathBuf {
    Path::new(ROOT).join(format!("bin/vmlinux-{KERNEL}-{KERNEL_BUILD}"))
}

/// Changes with every change of our init.
pub fn init_version() -> String {
    super::image::sha256(INIT)
}

pub fn initrd() -> PathBuf {
    Path::new(ROOT).join("bin/initrd")
}

/// Whether this is the Linux VM that fire made on a Mac.
pub fn on_mac() -> bool {
    std::env::var_os("FIRE_MAC").is_some()
}

/// Makes sure that the Linux VM on a Mac has enough large pages for a VM of this size in MiB. Cached
/// files take them apart over time.
pub fn make_large_pages(memory: u32) {
    let free = || -> u64 {
        // Each line has the number of free blocks with 1, 2, 4... pages. From the tenth on, they are large.
        let text = fs::read_to_string("/proc/buddyinfo").unwrap_or_default();
        let blocks = text.lines().flat_map(|line| line.split_whitespace().skip(4).enumerate().skip(9));
        blocks.map(|(order, count)| (count.parse::<u64>().unwrap_or(0) << order) * 4096).sum::<u64>() >> 20
    };
    for (file, what) in [("compact_memory", "1"), ("drop_caches", "1"), ("compact_memory", "1")] {
        if free() >= memory as u64 {
            return;
        }
        let _ = fs::write(Path::new("/proc/sys/vm").join(file), what);
    }
}

pub fn ensure() -> Result<()> {
    if on_mac() {
        // Apple's chips are slow to look up memory for a VM in a VM. With large pages there is much less
        // to look up, which makes programs up to 8 times as fast.
        let _ = fs::write("/sys/kernel/mm/transparent_hugepage/enabled", "always");
        let _ = fs::write("/sys/kernel/mm/transparent_hugepage/defrag", "always");
    }
    for dir in ["", "bin", "functions", "images", "networks", "refs", "tmp", "vms"] {
        let path = Path::new(ROOT).join(dir);
        fs::create_dir_all(&path)?;
        // Firecracker runs as another user. It may pass through, but not look around.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o711))?;
    }
    let archive = cpio(INIT);
    if fs::read(initrd()).ok().as_ref() != Some(&archive) {
        install(&initrd(), &archive, 0o644)?;
    }
    if firecracker().exists() && kernel().exists() {
        return Ok(());
    }

    if !Path::new("/dev/kvm").exists() {
        bail!("this machine has no /dev/kvm. Turn on virtualization, or nested virtualization if it is a VM");
    }
    for (program, package) in [("curl", "curl"), ("ip", "iproute2"), ("iptables", "iptables"), ("iptables-restore", "iptables"), ("mkfs.ext4", "e2fsprogs")] {
        tool("sh", &["-c", &format!("command -v {program}")])
            .ok()
            .with_context(|| format!("{program} is missing. Install the package {package}"))?;
    }
    eprintln!("Downloading Firecracker {VERSION} and its kernel...");
    let name = format!("firecracker-{VERSION}-{ARCH}");
    let archive = download(
        &format!("https://github.com/firecracker-microvm/firecracker/releases/download/{VERSION}/{name}.tgz"),
        FIRECRACKER_SHA256,
    )?;
    let wanted = Path::new(&format!("release-{VERSION}-{ARCH}")).join(name);
    install_from(&archive, &wanted, &firecracker())?;
    let url = format!("https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/{KERNEL_BUILD}/{ARCH}/vmlinux-{KERNEL}");
    install(&kernel(), &download(&url, KERNEL_SHA256)?, 0o644)
}

fn download(url: &str, hash: &str) -> Result<Vec<u8>> {
    let output = std::process::Command::new("curl")
        .args(["-fsSL", "--retry", "3", "--proto", "=https", url])
        .stderr(std::process::Stdio::inherit())
        .output()?;
    ensure!(output.status.success(), "could not download {url}");
    ensure!(sha256(&output.stdout) == hash, "{url} is not the expected file");
    Ok(output.stdout)
}

/// Installs one program from a .tar.gz archive.
fn install_from(archive: &[u8], wanted: &Path, to: &Path) -> Result<()> {
    for entry in tar::Archive::new(flate2::read::GzDecoder::new(archive)).entries()? {
        let mut entry = entry?;
        if entry.path()? == wanted {
            let mut binary = Vec::new();
            std::io::copy(&mut entry, &mut binary)?;
            return install(to, &binary, 0o755);
        }
    }
    bail!("the archive has no {}", wanted.display())
}

fn install(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let new = PathBuf::from(format!("{}.{}", path.display(), std::process::id()));
    let mut file = fs::File::create(&new)?;
    file.write_all(data)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    drop(file);
    Ok(fs::rename(new, path)?)
}

/// An initramfs with one file, in the kernel's "newc" format.
fn cpio(init: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, mode, data) in [("init", 0o100755, init), ("TRAILER!!!", 0, &[][..])] {
        let fields = [1, mode, 0, 0, 1, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
        out.extend(b"070701");
        for field in fields {
            out.extend(format!("{field:08x}").bytes());
        }
        out.extend(name.bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}
