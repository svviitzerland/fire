//! Gives a woken VM its memory.
//!
//! Left alone, a VM fetches its memory from the saved file page by page, and each page interrupts it.
//! Inside another virtual machine, which is what most cloud servers are, that is most of a cold
//! start. So fire remembers which pages the first VMs used, and hands them to the next ones at once.
//! The rest still comes when it is needed.

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{Error, Read};
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{chown, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const DEVICE: &str = "/dev/userfaultfd";
/// Firecracker processes are in this group, and nothing else is.
pub const GROUP: u32 = 640_000;
pub const SOCKET: &str = "memory.sock";
const PAGE: usize = 4096;
/// Copying a small gap as well is cheaper than another system call.
const GAP: u32 = 2;

/// The pages that a VM asked for, by their number in the file.
pub type Asked = Arc<Mutex<Vec<u32>>>;

pub fn pages_file(saved: &Path) -> PathBuf {
    saved.join("pages")
}

/// Adds pages to the ones that the next VMs start with.
pub fn learn(saved: &Path, asked: &Asked) -> Result<()> {
    let mut pages = known(saved);
    pages.extend(asked.lock().unwrap().iter());
    pages.sort_unstable();
    pages.dedup();
    let data: Vec<u8> = pages.iter().flat_map(|page| page.to_le_bytes()).collect();
    let new = saved.join("pages.new");
    fs::write(&new, data)?;
    Ok(fs::rename(new, pages_file(saved))?)
}

fn known(saved: &Path) -> Vec<u32> {
    let data = fs::read(pages_file(saved)).unwrap_or_default();
    data.chunks_exact(4).map(|number| u32::from_le_bytes(number.try_into().unwrap())).collect()
}

/// Neighbours joined: (first page, number of pages).
fn runs(pages: &[u32]) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for page in pages {
        match runs.last_mut() {
            Some((start, count)) if *page <= *start + *count + GAP => *count = page - *start + 1,
            _ => runs.push((*page, 1)),
        }
    }
    runs
}

/// Whether Firecracker may ask us for memory. Old kernels can't.
fn available() -> bool {
    chown(DEVICE, Some(0), Some(GROUP)).is_ok() && fs::set_permissions(DEVICE, fs::Permissions::from_mode(0o660)).is_ok()
}

#[derive(Deserialize)]
struct Region {
    base_host_virt_addr: u64,
    size: u64,
    offset: u64,
}

impl Region {
    /// The numbers come from a process that we don't trust. Too large ones would give it our own memory.
    fn fits(&self, size: usize) -> bool {
        self.base_host_virt_addr.checked_add(self.size).is_some()
            && self.offset.checked_add(self.size).is_some_and(|end| end <= size as u64)
    }
}

/// A saved memory file, mapped to copy from.
struct Source {
    start: *mut libc::c_void,
    size: usize,
}

unsafe impl Send for Source {}

impl Source {
    fn open(path: &Path) -> Result<Source> {
        let file = File::open(path)?;
        let size = file.metadata()?.len() as usize;
        let start = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        ensure!(start != libc::MAP_FAILED, Error::last_os_error());
        Ok(Source { start, size })
    }

    /// Starts reading if the file isn't in memory.
    fn prefetch(&self, runs: &[(u32, u32)]) {
        for (start, count) in runs {
            let offset = *start as usize * PAGE;
            let size = (*count as usize * PAGE).min(self.size.saturating_sub(offset));
            unsafe { libc::madvise(self.start.add(offset), size, libc::MADV_WILLNEED) };
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start, self.size) };
    }
}

/// Waits for the VM in `jail` to ask for memory, and serves it until it ends. None if this machine
/// can't do that, and the VM has to read the file by itself.
pub fn serve(jail: &Path, uid: u32, saved: &Path) -> Result<Option<Asked>> {
    if !available() {
        return Ok(None);
    }
    let path = jail.join(SOCKET);
    let listener = UnixListener::bind(&path)?;
    chown(&path, Some(uid), Some(uid))?;
    let source = Source::open(&saved.join("memory"))?;
    let runs = runs(&known(saved));
    let asked = Asked::default();
    let log = asked.clone();
    std::thread::Builder::new().name("memory".into()).spawn(move || {
        source.prefetch(&runs);
        if let Err(error) = answer(&listener, &source, &runs, &log) {
            eprintln!("memory of a VM: {error:#}");
        }
    })?;
    Ok(Some(asked))
}

fn wait(fds: &mut [libc::pollfd], limit: i32) -> bool {
    loop {
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, limit) };
        if result >= 0 || Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return result > 0;
        }
    }
}

fn readable(fd: i32) -> libc::pollfd {
    libc::pollfd { fd, events: libc::POLLIN, revents: 0 }
}

/// Firecracker sends where its memory is, along with the descriptor to fill it through.
fn handshake(stream: &UnixStream) -> Result<(Vec<Region>, File)> {
    let mut data = vec![0; 16 << 10];
    let mut control = [0u64; 8];
    let (size, descriptor) = unsafe {
        let mut part = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut message: libc::msghdr = zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of::<[u64; 8]>() as _;
        let size = libc::recvmsg(stream.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC);
        ensure!(size > 0, "Firecracker sent nothing");
        let head = libc::CMSG_FIRSTHDR(&message);
        ensure!(!head.is_null() && (*head).cmsg_type == libc::SCM_RIGHTS, "Firecracker sent no descriptor");
        (size as usize, File::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(head).cast::<i32>())))
    };
    Ok((serde_json::from_slice(&data[..size]).context("Firecracker sent something else")?, descriptor))
}

fn answer(listener: &UnixListener, source: &Source, runs: &[(u32, u32)], asked: &Asked) -> Result<()> {
    // A Firecracker that could not start never comes.
    if !wait(&mut [readable(listener.as_raw_fd())], 10_000) {
        return Ok(());
    }
    let stream = listener.accept()?.0;
    let process = unsafe {
        let mut peer: libc::ucred = zeroed();
        let mut size = size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut peer).cast(), &mut size);
        let fd = libc::syscall(libc::SYS_pidfd_open, peer.pid, 0) as i32;
        ensure!(fd >= 0, Error::last_os_error());
        OwnedFd::from_raw_fd(fd)
    };
    let (regions, mut faults) = handshake(&stream)?;
    ensure!(regions.iter().all(|region| region.fits(source.size)), "Firecracker asked for more than its memory");
    let memory = Memory { regions, source, faults: faults.try_clone()? };
    for (start, count) in runs {
        if !memory.fill(*start, *count)? {
            return Ok(());
        }
    }
    let mut messages = [0u8; 32 * 16];
    loop {
        let mut fds = [readable(faults.as_raw_fd()), readable(process.as_raw_fd())];
        wait(&mut fds, -1);
        if fds[1].revents != 0 {
            return Ok(());
        }
        let size = match faults.read(&mut messages) {
            Ok(size) => size,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error.into()),
        };
        for message in messages[..size].chunks_exact(32) {
            const PAGE_FAULT: u8 = 0x12;
            if message[0] != PAGE_FAULT {
                continue;
            }
            let address = u64::from_ne_bytes(message[16..24].try_into().unwrap());
            let page = memory.page(address).context("a fault outside of the memory")?;
            let mut log = asked.lock().unwrap();
            // Enough for any cold start. A VM that runs for long needs no longer list.
            if log.len() < 1 << 16 {
                log.push(page);
            }
            drop(log);
            if !memory.fill(page, 1)? {
                return Ok(());
            }
        }
    }
}

struct Memory<'a> {
    regions: Vec<Region>,
    source: &'a Source,
    faults: File,
}

impl Memory<'_> {
    fn page(&self, address: u64) -> Option<u32> {
        let region = self.regions.iter().find(|region| (region.base_host_virt_addr..region.base_host_virt_addr + region.size).contains(&address))?;
        Some(((address - region.base_host_virt_addr + region.offset) / PAGE as u64) as u32)
    }

    /// Copies pages from the file, and lets a waiting VM go on. Returns false if the VM has ended.
    fn fill(&self, page: u32, count: u32) -> Result<bool> {
        let (mut offset, end) = (page as u64 * PAGE as u64, (page + count) as u64 * PAGE as u64);
        while offset < end {
            let Some(region) = self.regions.iter().find(|region| (region.offset..region.offset + region.size).contains(&offset)) else {
                return Ok(true);
            };
            let length = end.min(region.offset + region.size) - offset;
            let address = region.base_host_virt_addr + offset - region.offset;
            match self.copy(address, offset, length)? {
                Some(0) => return Ok(false),
                Some(done) => offset += done,
                // This page is there already.
                None => {
                    self.wake(address);
                    offset += PAGE as u64;
                }
            }
        }
        Ok(true)
    }

    fn copy(&self, address: u64, offset: u64, length: u64) -> Result<Option<u64>> {
        #[repr(C)]
        struct Copy {
            to: u64,
            from: u64,
            length: u64,
            mode: u64,
            copied: i64,
        }
        const UFFDIO_COPY: u32 = 0xc028_aa03;
        loop {
            let mut copy = Copy { to: address, from: self.source.start as u64 + offset, length, mode: 0, copied: 0 };
            if unsafe { libc::ioctl(self.faults.as_raw_fd(), UFFDIO_COPY as _, &mut copy) } == 0 {
                return Ok(Some(length));
            }
            if copy.copied > 0 {
                return Ok(Some(copy.copied as u64));
            }
            match Error::last_os_error().raw_os_error() {
                Some(libc::EEXIST) => return Ok(None),
                Some(libc::EAGAIN) => std::thread::yield_now(),
                Some(libc::ESRCH) => return Ok(Some(0)),
                _ => return Err(Error::last_os_error()).context("could not fill the memory"),
            }
        }
    }

    fn wake(&self, address: u64) {
        const UFFDIO_WAKE: u32 = 0x8010_aa02;
        let range = [address, PAGE as u64];
        unsafe { libc::ioctl(self.faults.as_raw_fd(), UFFDIO_WAKE as _, &range) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_become_runs() {
        assert_eq!(runs(&[1, 2, 5, 30, 31, 80]), [(1, 5), (30, 2), (80, 1)]);
        assert_eq!(runs(&[]), []);
    }

    #[test]
    fn regions_stay_in_the_file() {
        let fits = |base_host_virt_addr, size, offset| Region { base_host_virt_addr, size, offset }.fits(8192);
        assert!(fits(1 << 40, 8192, 0) && fits(1 << 40, 4096, 4096));
        assert!(!fits(1 << 40, 8192, 4096) && !fits(1 << 40, 4096, u64::MAX - 100) && !fits(u64::MAX, 4096, 0));
    }

    #[test]
    fn learning_adds_up() {
        let dir = std::env::temp_dir().join(format!("fire-pages-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for pages in [vec![7, 3], vec![5, 3]] {
            learn(&dir, &Arc::new(Mutex::new(pages))).unwrap();
        }
        assert_eq!(known(&dir), [3, 5, 7]);
        fs::remove_dir_all(dir).unwrap();
    }
}
