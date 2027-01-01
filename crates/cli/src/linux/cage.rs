//! What a Firecracker process may do. It runs as a user of its own and filters its system calls, and
//! this adds two walls for the case that a guest breaks out of its VM: Landlock lets it open only its
//! own files, and a cgroup limits its memory and processes.
//!
//! It starts inside of its cgroup. Moving it there afterwards takes the kernel several milliseconds.

use super::{memory, setup, vm::Vm};
use anyhow::{ensure, Context, Result};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Error, Read};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

const EXECUTE: u64 = 1;
const WRITE: u64 = 1 << 1;
const READ: u64 = 1 << 2;
const LIST: u64 = 1 << 3;
const DEVICE: u64 = 1 << 15;

const CREATE_RULESET: libc::c_long = 444;
const ADD_RULE: libc::c_long = 445;
const RESTRICT_SELF: libc::c_long = 446;

fn group(name: &str) -> PathBuf {
    Path::new("/sys/fs/cgroup/fire").join(name)
}

/// What the new process is given. All of it is opened by root.
pub struct Start<'a> {
    pub vm: &'a Vm,
    pub uid: u32,
    pub args: &'a [&'a str],
    pub output: File,
    pub network: File,
}

/// Starts Firecracker as a user of its own, and returns its number.
pub fn start(start: Start) -> Result<i32> {
    let (files, group) = (files(start.vm)?, limits(start.vm));
    let c = |text: &str| CString::new(text).context("a zero in a path");
    let program = c(setup::firecracker().to_str().context("bad path")?)?;
    let directory = c(start.vm.jail().to_str().context("bad path")?)?;
    let args: Vec<CString> = [program.to_str()?].iter().chain(start.args).map(|arg| c(arg)).collect::<Result<_>>()?;
    let mut args: Vec<_> = args.iter().map(|arg| arg.as_ptr()).collect();
    args.push(std::ptr::null());
    let kvm = std::os::unix::fs::MetadataExt::gid(&fs::metadata("/dev/kvm").context("this machine has no /dev/kvm")?);
    let groups = [kvm, memory::GROUP];
    let nothing = File::open("/dev/null")?;
    let (mut errors, report) = std::io::pipe()?;

    /// What the kernel calls `clone_args`.
    #[repr(C)]
    #[derive(Default)]
    struct Clone {
        flags: u64,
        unused: [u64; 3],
        exit_signal: u64,
        also_unused: [u64; 5],
        group: u64,
    }
    const CLONE_INTO_CGROUP: u64 = 1 << 33;
    let clone = Clone {
        flags: if group.is_some() { CLONE_INTO_CGROUP } else { 0 },
        exit_signal: libc::SIGCHLD as u64,
        group: group.as_ref().map_or(0, |group| group.as_raw_fd() as u64),
        ..Clone::default()
    };
    let pid = unsafe { libc::syscall(libc::SYS_clone3, &clone, size_of::<Clone>()) } as i32;
    ensure!(pid >= 0, "could not start Firecracker: {}", Error::last_os_error());
    if pid == 0 {
        // Only system calls from here on, and none through the C library that talk to its other
        // threads, such as setuid. Those threads don't exist in this process.
        let enter = || -> std::io::Result<()> {
            let check = |result: libc::c_long| if result < 0 { Err(Error::last_os_error()) } else { Ok(()) };
            unsafe {
                let mut none: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::setsid();
                check(libc::dup2(nothing.as_raw_fd(), 0) as _)?;
                check(libc::dup2(start.output.as_raw_fd(), 1) as _)?;
                check(libc::dup2(start.output.as_raw_fd(), 2) as _)?;
                check(libc::setns(start.network.as_raw_fd(), libc::CLONE_NEWNET) as _)?;
                check(libc::chdir(directory.as_ptr()) as _)?;
                check(libc::syscall(libc::SYS_setgroups, groups.len(), groups.as_ptr()))?;
                check(libc::syscall(libc::SYS_setresgid, start.uid, start.uid, start.uid))?;
                check(libc::syscall(libc::SYS_setresuid, start.uid, start.uid, start.uid))?;
                if let Some(files) = &files {
                    check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) as _)?;
                    check(libc::syscall(RESTRICT_SELF, files.as_raw_fd(), 0))?;
                }
                check(libc::execve(program.as_ptr(), args.as_ptr(), [std::ptr::null()].as_ptr()) as _)
            }
        };
        let code = enter().unwrap_err().raw_os_error().unwrap_or(0).to_ne_bytes();
        unsafe {
            libc::write(report.as_raw_fd(), code.as_ptr().cast(), code.len());
            libc::_exit(1)
        }
    }
    drop(report);
    // Closes without a word as soon as Firecracker runs.
    let mut code = [0; 4];
    if errors.read_exact(&mut code).is_ok() {
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        return Err(Error::from_raw_os_error(i32::from_ne_bytes(code))).context("could not start Firecracker");
    }
    Ok(pid)
}

/// None on kernels without Landlock.
fn files(vm: &Vm) -> Result<Option<OwnedFd>> {
    let version = unsafe { libc::syscall(CREATE_RULESET, std::ptr::null::<u8>(), 0, 1) };
    if version < 1 {
        return Ok(None);
    }
    let known = match version {
        1 => (1 << 13) - 1,
        2 => (1 << 14) - 1,
        3 | 4 => (1 << 15) - 1,
        _ => (1 << 16) - 1,
    };
    // Files, network, and since version 6 also signals and abstract sockets.
    let rules: [u64; 3] = [known, 0, 3];
    let size = match version {
        1..=3 => 8,
        4 | 5 => 16,
        _ => 24,
    };
    let ruleset = unsafe {
        let fd = libc::syscall(CREATE_RULESET, rules.as_ptr(), size, 0) as i32;
        if fd < 0 {
            return Err(Error::last_os_error().into());
        }
        OwnedFd::from_raw_fd(fd)
    };
    let allow = |path: &Path, access: u64| -> Result<()> {
        #[repr(C, packed)]
        struct Rule {
            access: u64,
            parent: i32,
        }
        let Ok(file) = fs::OpenOptions::new().read(true).custom_path().open(path) else { return Ok(()) };
        let rule = Rule { access: access & known, parent: file.as_raw_fd() };
        if unsafe { libc::syscall(ADD_RULE, ruleset.as_raw_fd(), 1, &rule, 0) } < 0 {
            return Err(Error::last_os_error().into());
        }
        Ok(())
    };
    allow(&vm.jail(), !(EXECUTE | DEVICE))?;
    allow(&setup::firecracker(), READ | EXECUTE)?;
    for path in [&vm.base, &setup::kernel(), &setup::initrd(), &vm.dir().join("config.json")] {
        allow(path, READ)?;
    }
    for path in ["/dev/kvm", "/dev/net/tun", "/dev/userfaultfd"] {
        allow(Path::new(path), READ | WRITE | DEVICE)?;
    }
    // It reads the sizes of the CPU caches there, to tell the guest.
    allow(Path::new("/sys/devices/system/cpu"), READ | LIST)?;
    Ok(Some(ruleset))
}

trait OnlyPath {
    fn custom_path(&mut self) -> &mut Self;
}
impl OnlyPath for fs::OpenOptions {
    fn custom_path(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::custom_flags(self, libc::O_PATH)
    }
}

/// None on systems without cgroup v2.
fn limits(vm: &Vm) -> Option<File> {
    const CONTROLLERS: &str = "+memory +pids +cpu";
    let parent = group("");
    fs::create_dir_all(&parent).ok()?;
    let _ = fs::write("/sys/fs/cgroup/cgroup.subtree_control", CONTROLLERS);
    fs::write(parent.join("cgroup.subtree_control"), CONTROLLERS).ok()?;
    let group = group(&vm.name);
    fs::create_dir_all(&group).ok()?;
    // Firecracker itself needs a few MiB. The cache of its files counts too, but makes way.
    let memory = (vm.memory as u64 + 128) << 20;
    fs::write(group.join("memory.max"), memory.to_string()).ok()?;
    fs::write(group.join("pids.max"), (vm.cpus as u32 + 32).to_string()).ok()?;
    File::open(group).ok()
}

pub fn remove(name: &str) {
    let group = group(name);
    // The last of its processes may still be on its way out.
    for _ in 0..50 {
        if fs::remove_dir(&group).is_ok() || !group.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}
