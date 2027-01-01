//! Every VM has the same address in a network namespace of its own. That way a fork, which wakes up
//! with its parent's address, works without any change inside the guest.

use super::{client, tool, vm::Vm};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

pub const BOOT_ARG: &str = "ip=172.16.0.2::172.16.0.1:255.255.255.252::eth0:off";
pub const MAC: &str = "06:00:ac:10:00:02";
/// VMs that may reach this machine and its network have the first half, all others the second.
const RANGE: &str = "10.76.0.0/15";
const CLOSED: &str = "10.77.0.0/16";
/// Networks that aren't the internet. 100.64.0.0/10 is also what Tailscale uses.
const PRIVATE: [&str; 5] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10", "169.254.0.0/16"];
/// Two addresses for each VM, in blocks of four.
pub const MAX_VMS: u32 = (1 << 14) - 1;

fn address(index: u32, side: u32, lan: bool) -> String {
    Ipv4Addr::from(u32::from(Ipv4Addr::new(10, if lan { 76 } else { 77 }, 0, 0)) + index * 4 + side).to_string()
}

pub fn namespace(index: u32) -> String {
    format!("fire{index}")
}

/// Runs a tool with a script as its input.
fn feed(program: &str, args: &[&str], script: &str) -> Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run {program}"))?;
    // If it ends early, its own error says more.
    let _ = child.stdin.take().unwrap().write_all(script.as_bytes());
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "{program} {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    Ok(())
}

/// The rules of this machine. They have chains of their own, which replace older ones at once.
fn firewall() -> Result<()> {
    fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
    // No VM reaches another VM, or the cloud metadata service with this machine's credentials. Of
    // this machine itself they get DNS and the web server, which the internet can see anyway.
    let rules = format!(
        "*nat
:FIRE-NAT - [0:0]
-A FIRE-NAT -s {RANGE} ! -d {RANGE} -j MASQUERADE
COMMIT
*filter
:FIRE-IN - [0:0]
-A FIRE-IN -p udp --dport 53 -j RETURN
-A FIRE-IN -p tcp --dport 53 -j RETURN
-A FIRE-IN -p tcp --dport 80 -j RETURN
-A FIRE-IN -p tcp --dport 443 -j RETURN
-A FIRE-IN -j DROP
:FIRE-FORWARD - [0:0]
-A FIRE-FORWARD -s {RANGE} -d {RANGE} -j DROP
-A FIRE-FORWARD -s {RANGE} -d 169.254.0.0/16 -j DROP
-A FIRE-FORWARD -s {RANGE} -j ACCEPT
-A FIRE-FORWARD -d {RANGE} -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
-A FIRE-FORWARD -d {RANGE} -j DROP
COMMIT
"
    );
    feed("iptables-restore", &["-w", "--noflush"], &rules)?;
    for rule in [
        "-t nat POSTROUTING -j FIRE-NAT".to_owned(),
        format!("-t filter INPUT -s {CLOSED} -j FIRE-IN"),
        "-t filter FORWARD -j FIRE-FORWARD".to_owned(),
    ] {
        let args: Vec<&str> = rule.split(' ').collect();
        let with = |action| [&["-w"][..], &args[..2], &[action], &args[2..]].concat();
        if tool("iptables", &with("-C")).is_err() {
            tool("iptables", &with("-I"))?;
        }
    }
    Ok(())
}

/// What a VM may reach.
#[derive(Clone, Copy, PartialEq)]
pub enum Reach {
    Nothing,
    Internet,
    Everything,
}

pub fn up(index: u32, uid: u32, reach: Reach) -> Result<()> {
    let lan = reach == Reach::Everything;
    down(index);
    firewall()?;
    let (ns, host, guest) = (namespace(index), address(index, 1, lan), address(index, 2, lan));
    tool("ip", &["netns", "add", &ns])?;
    feed("ip", &["-batch", "-"], &format!("link add {ns} type veth peer name up0 netns {ns}\naddr add {host}/30 dev {ns}\nlink set {ns} up\n"))?;
    let inside = format!(
        "addr add {guest}/30 dev up0
link set up0 up
tuntap add tap0 mode tap user {uid}
addr add 172.16.0.1/30 dev tap0
link set tap0 up
route add default via {host}
"
    );
    feed("ip", &["-n", &ns, "-batch", "-"], &inside)?;
    let mut rules = String::from("*nat\n-A POSTROUTING -o up0 -j MASQUERADE\nCOMMIT\n");
    if reach == Reach::Nothing {
        rules += "*filter\n-A FORWARD -i tap0 -j REJECT\nCOMMIT\n";
    }
    if reach == Reach::Internet {
        // Here and not among the rules of the machine, so that they go together with the VM.
        rules += "*filter\n";
        for server in dns() {
            for protocol in ["udp", "tcp"] {
                rules += &format!("-A FORWARD -i tap0 -d {server} -p {protocol} --dport 53 -j ACCEPT\n");
            }
        }
        for network in PRIVATE {
            rules += &format!("-A FORWARD -i tap0 -d {network} -j REJECT\n");
        }
        rules += "COMMIT\n";
    }
    feed("ip", &["netns", "exec", &ns, "sh", "-c", "echo 1 > /proc/sys/net/ipv4/ip_forward && iptables-restore -w"], &rules)
}

pub fn down(index: u32) {
    let ns = namespace(index);
    if Path::new("/sys/class/net").join(&ns).exists() {
        let _ = tool("ip", &["link", "del", &ns]);
    }
    if Path::new("/run/netns").join(&ns).exists() {
        let _ = tool("ip", &["netns", "del", &ns]);
    }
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
