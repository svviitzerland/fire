//! Every VM has the same address in a network namespace of its own. That way a fork, which wakes up
//! with its parent's address, works without any change inside the guest.

use super::{client, tool, vm::Vm};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Shutdown, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

pub const BOOT_ARG: &str = "ip=172.16.0.2::172.16.0.1:255.255.255.252::eth0:off";
pub const MAC: &str = "06:00:ac:10:00:02";
const RANGE: &str = "10.77.0.0/16";
/// Two addresses for each VM, in blocks of four.
pub const MAX_VMS: u32 = (1 << 14) - 1;

fn address(index: u32, side: u32) -> String {
    Ipv4Addr::from(u32::from(Ipv4Addr::new(10, 77, 0, 0)) + index * 4 + side).to_string()
}

pub fn namespace(index: u32) -> String {
    format!("fire{index}")
}

fn iptables(args: &str) -> Result<()> {
    let args: Vec<&str> = args.split(' ').collect();
    let with = |action| [&["-w"][..], &args[..2], &[action], &args[2..]].concat();
    if tool("iptables", &with("-C")).is_err() {
        tool("iptables", &with("-I"))?;
    }
    Ok(())
}

pub fn up(index: u32, uid: u32) -> Result<()> {
    down(index);
    fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
    iptables(&format!("-t nat POSTROUTING -s {RANGE} ! -d {RANGE} -j MASQUERADE"))?;
    // Each rule goes to the top, so the last ones here win: no VM reaches another VM, or the cloud
    // metadata service with the host's credentials.
    iptables(&format!("-t filter FORWARD -d {RANGE} -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT"))?;
    iptables(&format!("-t filter FORWARD -s {RANGE} -j ACCEPT"))?;
    iptables(&format!("-t filter FORWARD -s {RANGE} -d {RANGE} -j DROP"))?;
    iptables(&format!("-t filter FORWARD -s {RANGE} -d 169.254.0.0/16 -j DROP"))?;

    let (ns, host, guest) = (namespace(index), address(index, 1), address(index, 2));
    let script = format!(
        "set -e
        ip netns add {ns}
        ip link add {ns} type veth peer name up0 netns {ns}
        ip addr add {host}/30 dev {ns}
        ip link set {ns} up
        ip -n {ns} addr add {guest}/30 dev up0
        ip -n {ns} link set up0 up
        ip -n {ns} tuntap add tap0 mode tap user {uid}
        ip -n {ns} addr add 172.16.0.1/30 dev tap0
        ip -n {ns} link set tap0 up
        ip -n {ns} route add default via {host}
        ip netns exec {ns} sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward
            iptables -w -t nat -A POSTROUTING -o up0 -j MASQUERADE'"
    );
    tool("sh", &["-c", &script]).map(|_| ())
}

pub fn down(index: u32) {
    let ns = namespace(index);
    let _ = tool("ip", &["link", "del", &ns]);
    let _ = tool("ip", &["netns", "del", &ns]);
}

/// The host's real DNS servers. A local resolver such as 127.0.0.53 isn't reachable from a VM.
pub fn dns() -> Vec<String> {
    for path in ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"] {
        let text = fs::read_to_string(path).unwrap_or_default();
        let servers: Vec<String> = text
            .lines()
            .filter_map(|line| line.strip_prefix("nameserver")?.trim().parse::<Ipv4Addr>().ok())
            .filter(|ip| !ip.is_loopback())
            .map(|ip| ip.to_string())
            .collect();
        if !servers.is_empty() {
            return servers;
        }
    }
    vec!["1.1.1.1".into(), "8.8.8.8".into()]
}

/// Opens the VM's ports here, so that a port in use is an error right away, and then hands them to
/// a process that lives as long as the VM. It also keeps the log from filling the disk.
pub fn publish(vm: &Vm) -> Result<()> {
    // `serve` looks after the VMs of functions.
    if vm.function.is_some() || (vm.ports.is_empty() && !vm.detached) {
        return Ok(());
    }
    let mut listeners = Vec::new();
    let mut args = Vec::new();
    for port in &vm.ports {
        let listener = TcpListener::bind((port.address, port.host)).with_context(|| format!("port {}", port.host))?;
        args.push(format!("{}:{}", listener.as_raw_fd(), port.guest));
        listeners.push(listener);
    }
    let fds: Vec<_> = listeners.iter().map(|listener| listener.as_raw_fd()).collect();
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("--proxy").arg(&vm.name).args(args).current_dir("/");
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            for fd in &fds {
                libc::fcntl(*fd, libc::F_SETFD, 0);
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    Ok(fs::write(vm.dir().join("proxy.pid"), child.id().to_string())?)
}

pub fn proxy(name: &str, ports: &[String]) -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "only fire runs this");
    let vm = Vm::load(name)?;
    let open: Arc<Mutex<Vec<Weak<UnixStream>>>> = Arc::default();
    for pair in ports {
        let (fd, port) = pair.split_once(':').context("bad port")?;
        let (fd, port): (i32, u16) = (fd.parse()?, port.parse()?);
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        let listener = unsafe { TcpListener::from_raw_fd(fd) };
        let (vm, open) = (vm.clone(), open.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                };
                let (vm, open) = (vm.clone(), open.clone());
                let _ = std::thread::Builder::new().spawn(move || relay(&vm, stream, port, &open));
            }
        });
    }
    let mut epoch = vm.epoch();
    while vm.is_running() {
        std::thread::sleep(Duration::from_millis(300));
        vm.limit_log();
        let mut open = open.lock().unwrap();
        if vm.epoch() != epoch {
            epoch = vm.epoch();
            for stream in open.drain(..).filter_map(|stream| stream.upgrade()) {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        open.retain(|stream| stream.strong_count() > 0);
    }
    Ok(())
}

fn relay(vm: &Vm, stream: std::net::TcpStream, port: u16, open: &Mutex<Vec<Weak<UnixStream>>>) -> Result<()> {
    let guest = Arc::new(client::tcp(vm, port)?);
    open.lock().unwrap().push(Arc::downgrade(&guest));
    stream.set_nodelay(true)?;
    let (mut from, mut to) = (stream.try_clone()?, guest.try_clone()?);
    std::thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    io::copy(&mut &*guest, &mut &stream)?;
    stream.shutdown(Shutdown::Write)?;
    Ok(())
}
