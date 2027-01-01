use std::ffi::CString;
use std::fs;
use std::io::{self, Error, Write};
use std::os::unix::fs::symlink;
use std::ptr;

pub fn console(message: &str) {
    if let Ok(mut out) = fs::OpenOptions::new().write(true).open("/dev/console") {
        let _ = writeln!(out, "[fire] {message}");
    }
}

/// Firecracker ends when the guest resets.
pub fn power_off() -> ! {
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
        libc::_exit(1)
    }
}

fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong, data: &str) -> io::Result<()> {
    let c = |s: &str| CString::new(s).unwrap();
    let (s, t, k, d) = (c(source), c(target), c(kind), c(data));
    let result = unsafe { libc::mount(s.as_ptr(), t.as_ptr(), k.as_ptr(), flags, d.as_ptr().cast()) };
    if result != 0 {
        let error = Error::last_os_error();
        return Err(Error::new(error.kind(), format!("mount {source} on {target}: {error}")));
    }
    Ok(())
}

/// The image is a read-only disk that all its VMs share. Each VM's changes go to its own disk.
pub fn mount_root() -> io::Result<()> {
    for dir in ["/dev", "/proc", "/sys", "/image", "/disk", "/root"] {
        fs::create_dir_all(dir)?;
    }
    let safe = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    mount("dev", "/dev", "devtmpfs", libc::MS_NOSUID, "mode=0755")?;
    mount("/dev/vda", "/image", "ext4", libc::MS_RDONLY, "")?;
    mount("/dev/vdb", "/disk", "ext4", libc::MS_NOATIME, "noinit_itable")?;
    fs::create_dir_all("/disk/files")?;
    fs::create_dir_all("/disk/work")?;
    mount("root", "/root", "overlay", 0, "lowerdir=/image,upperdir=/disk/files,workdir=/disk/work")?;
    for dir in ["/root/dev", "/root/proc", "/root/sys"] {
        fs::create_dir_all(dir)?;
    }
    mount("/dev", "/root/dev", "", libc::MS_MOVE, "")?;
    mount("proc", "/root/proc", "proc", safe, "")?;
    mount("sys", "/root/sys", "sysfs", safe, "")?;
    std::env::set_current_dir("/root")?;
    mount(".", "/", "", libc::MS_MOVE, "")?;
    if unsafe { libc::chroot(c".".as_ptr()) } != 0 {
        return Err(Error::last_os_error());
    }
    std::env::set_current_dir("/")?;

    fs::create_dir_all("/dev/pts")?;
    fs::create_dir_all("/dev/shm")?;
    mount("devpts", "/dev/pts", "devpts", libc::MS_NOSUID | libc::MS_NOEXEC, "mode=0620,ptmxmode=0666,gid=5")?;
    mount("shm", "/dev/shm", "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=1777")?;
    let _ = mount("cgroup", "/sys/fs/cgroup", "cgroup2", safe, "");
    for name in ETC {
        if let Err(error) = in_memory(name) {
            console(&format!("/etc/{name}: {error}"));
        }
    }
    let _ = fs::remove_file("/dev/ptmx");
    for (to, from) in [
        ("pts/ptmx", "/dev/ptmx"),
        ("/proc/self/fd", "/dev/fd"),
        ("/proc/self/fd/0", "/dev/stdin"),
        ("/proc/self/fd/1", "/dev/stdout"),
        ("/proc/self/fd/2", "/dev/stderr"),
    ] {
        let _ = symlink(to, from);
    }
    // As in Docker: images that don't run as root still expect to open port 80.
    let _ = fs::write("/proc/sys/net/ipv4/ip_unprivileged_port_start", "0");
    unsafe {
        let files = libc::rlimit { rlim_cur: 65536, rlim_max: 1 << 20 };
        libc::setrlimit(libc::RLIMIT_NOFILE, &files);
    }
    loopback()
}

/// The disk that outlives the VM. It was already attached when this VM was saved, maybe with something
/// else on it, so nothing that the kernel remembers about it counts.
pub fn mount_data(path: &str) -> io::Result<()> {
    const BLKFLSBUF: libc::c_ulong = 0x1261;
    let device = fs::File::open("/dev/vdc")?;
    if unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&device), BLKFLSBUF as _, 0) } != 0 {
        return Err(Error::last_os_error());
    }
    drop(device);
    fs::create_dir_all(path)?;
    mount("/dev/vdc", path, "ext4", libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV, "")?;
    // Some databases want an empty directory.
    let _ = fs::remove_dir(format!("{}/lost+found", path.trim_end_matches('/')));
    Ok(())
}

pub fn unmount(path: &str) -> io::Result<()> {
    let path = CString::new(path)?;
    if unsafe { libc::umount2(path.as_ptr(), 0) } != 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

/// What every VM has its own version of. A copy of a VM rewrites them as it wakes up, which is much
/// faster in memory than on the disk.
pub const ETC: [&str; 3] = ["hostname", "hosts", "resolv.conf"];

fn in_memory(name: &str) -> io::Result<()> {
    fs::create_dir_all("/etc")?;
    fs::create_dir_all("/dev/fire")?;
    let (from, to) = (format!("/dev/fire/{name}"), format!("/etc/{name}"));
    fs::write(&from, "")?;
    // The image may have a link there, even one that leads nowhere.
    if fs::symlink_metadata(&to).is_ok_and(|file| !file.is_file()) {
        fs::remove_file(&to)?;
    }
    fs::OpenOptions::new().append(true).create(true).open(&to)?;
    mount(&from, &to, "", libc::MS_BIND, "")
}

/// The kernel configures eth0 from its command line, but leaves the loopback interface down.
fn loopback() -> io::Result<()> {
    unsafe {
        let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        let mut request: libc::ifreq = std::mem::zeroed();
        ptr::copy_nonoverlapping(c"lo".as_ptr(), request.ifr_name.as_mut_ptr(), 3);
        request.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as i16;
        let result = libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &request);
        let error = Error::last_os_error();
        libc::close(sock);
        if result != 0 { Err(error) } else { Ok(()) }
    }
}
