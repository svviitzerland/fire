//! Each VM has a directory. Root owns it, except `jail`, which is all that its Firecracker process
//! can write to. Paths in the jail are relative, so a fork finds its own files under the same names.

use super::{cage, client, net, random, setup, tool, ROOT};
use anyhow::{bail, ensure, Context, Result};
use fire_proto::{Action, Exec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{chown, lchown, symlink, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Port {
    pub address: Ipv4Addr,
    pub host: u16,
    pub guest: u16,
}

impl std::str::FromStr for Port {
    type Err = anyhow::Error;
    /// `8080`, `8080:80` or `0.0.0.0:8080:80`.
    fn from_str(text: &str) -> Result<Port> {
        let parts: Vec<&str> = text.split(':').collect();
        let (address, host, guest) = match parts[..] {
            [port] => ("127.0.0.1", port, port),
            [host, guest] => ("127.0.0.1", host, guest),
            [address, host, guest] => (address, host, guest),
            _ => bail!("-p needs HOST:GUEST, not {text:?}"),
        };
        let port = |text: &str| {
            text.parse().ok().filter(|port| *port != 0).with_context(|| format!("{text:?} is not a port"))
        };
        let address = address.parse().with_context(|| format!("{address:?} is not an IPv4 address"))?;
        Ok(Port { address, host: port(host)?, guest: port(guest)? })
    }
}

impl std::fmt::Display for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}:{}->{}", self.address, self.host, self.guest)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Vm {
    pub name: String,
    /// Picks the addresses, the network namespace, and the user that Firecracker runs as.
    index: u32,
    pub image: String,
    pub base: PathBuf,
    pub cpus: u8,
    pub memory: u32,
    pub disk: u32,
    pub ports: Vec<Port>,
    /// Environment, directory and user of every command.
    pub defaults: Exec,
    /// The main command.
    pub args: Vec<String>,
    pub detached: bool,
    /// The function that this is an instance of.
    #[serde(default)]
    pub function: Option<String>,
    /// Whether it may reach this machine and its private network.
    #[serde(default)]
    pub lan: bool,
    #[serde(default)]
    pub offline: bool,
    /// Where the data of the function goes, if it keeps any.
    #[serde(default)]
    pub data: Option<String>,
    /// Nobody asked for this VM, so nobody needs to see it.
    #[serde(default)]
    pub hidden: bool,
}

/// On a busy machine that is a VM itself, KVM sometimes fails right when a VM starts, and Firecracker
/// ends. No program of the user ran by then, so it is safe to try again.
const TRIES: u32 = 3;
/// Without async page faults: a program that waits for memory of a saved VM then waits in the usual way,
/// and not for a message from KVM, which got lost in tests on a VM inside another one.
const KERNEL_ARGS: &str = "console=ttyS0 quiet loglevel=1 reboot=k panic=1 no-kvmapf rdinit=/init";
/// Booting takes a second, but far longer next to VMs that keep every CPU busy.
const BOOT_LIMIT: Duration = Duration::from_secs(120);
/// Waking up takes a fraction of a second. After this long, the VM hangs.
const WAKE_LIMIT: Duration = Duration::from_secs(8);

fn vms() -> PathBuf {
    Path::new(ROOT).join("vms")
}

pub fn check_name(name: &str) -> Result<()> {
    let valid = name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    ensure!(
        valid && !name.starts_with('-') && (1..=40).contains(&name.len()),
        "{name:?} can't be a name. Use up to 40 lowercase letters, digits and dashes"
    );
    Ok(())
}

/// Lets one fire at a time pick a name and an index.
fn lock() -> Result<File> {
    let file = File::create(Path::new(ROOT).join("lock"))?;
    file.lock()?;
    Ok(file)
}

/// Waits for a turn to boot. Too many boots at once take turns anyway, and with nested virtualization
/// they slow each other down until none of them finishes.
fn boot_turn() -> Result<File> {
    let turns = std::thread::available_parallelism().map_or(1, |cpus| (cpus.get() / 2).max(1));
    loop {
        for turn in 0..turns {
            let file = File::create(Path::new(ROOT).join(format!("boot-{turn}.lock")))?;
            if file.try_lock().is_ok() {
                return Ok(file);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Vm {
    pub fn dir(&self) -> PathBuf {
        vms().join(&self.name)
    }

    pub fn jail(&self) -> PathBuf {
        self.dir().join("jail")
    }

    fn uid(&self) -> u32 {
        640_000 + self.index
    }

    pub fn load(name: &str) -> Result<Vm> {
        check_name(name)?;
        let data = fs::read(vms().join(name).join("vm.json")).with_context(|| format!("there is no VM named {name}"))?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub fn running(name: &str) -> Result<Vm> {
        let vm = Vm::load(name)?;
        ensure!(vm.is_running(), "{name} is stopped. Start it with: fire start {name}");
        Ok(vm)
    }

    pub fn all() -> Result<Vec<Vm>> {
        let names = fs::read_dir(vms())?.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned());
        let mut all: Vec<Vm> = names.filter_map(|name| Vm::load(&name).ok()).collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(all)
    }

    pub fn create(name: Option<String>, fill: impl FnOnce(&mut Vm)) -> Result<Vm> {
        Vm::create_on(None, name, fill)
    }

    /// Creates it with the number of a network that is ready.
    fn create_on(network: Option<u32>, name: Option<String>, fill: impl FnOnce(&mut Vm)) -> Result<Vm> {
        let _lock = lock()?;
        let name = match name {
            Some(name) => name,
            None => format!("vm-{}", random(3)?),
        };
        check_name(&name)?;
        ensure!(!vms().join(&name).join("vm.json").exists(), "there already is a VM named {name}");
        let index = network.map_or_else(free_index, Ok)?;
        let mut vm = Vm {
            name,
            index,
            image: String::new(),
            base: PathBuf::new(),
            cpus: 1,
            memory: 512,
            disk: 1,
            ports: vec![],
            defaults: Exec::default(),
            args: vec![],
            detached: false,
            function: None,
            lan: false,
            offline: false,
            data: None,
            hidden: false,
        };
        fill(&mut vm);
        // What an interrupted fire may have left.
        let _ = fs::remove_dir_all(vm.dir());
        fs::create_dir(vm.dir())?;
        fs::set_permissions(vm.dir(), fs::Permissions::from_mode(0o711))?;
        fs::create_dir(vm.jail())?;
        fs::set_permissions(vm.jail(), fs::Permissions::from_mode(0o700))?;
        symlink(&vm.base, vm.jail().join("image.ext4"))?;
        chown(vm.jail(), Some(vm.uid()), Some(vm.uid()))?;
        vm.describe()?;
        if network.is_some() {
            let _ = fs::remove_file(ready_network(index));
        }
        Ok(vm)
    }

    /// It can hold secrets from -e.
    fn describe(&self) -> Result<()> {
        let (path, new) = (self.dir().join("vm.json"), self.dir().join("vm.json.new"));
        let _ = fs::remove_file(&new);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        Ok(fs::rename(new, path)?)
    }

    /// The process, if it is still the one we started and not another with the same number.
    fn pid(&self) -> Option<i32> {
        let pid: i32 = fs::read_to_string(self.dir().join("pid")).ok()?.parse().ok()?;
        (fs::read_link(format!("/proc/{pid}/cwd")).ok()? == self.jail()).then_some(pid)
    }

    pub fn is_running(&self) -> bool {
        self.pid().is_some()
    }

    /// Changes each time the VM is saved for a fork. That resets its vsock connections, but only the
    /// guest hears of it, so the host's side would wait for ever.
    pub fn epoch(&self) -> Option<std::time::SystemTime> {
        fs::metadata(self.dir().join("epoch")).and_then(|file| file.modified()).ok()
    }

    /// All VMs of a function share one log, which outlives them.
    pub fn log(&self) -> PathBuf {
        match &self.function {
            Some(name) => super::functions::log_path(name),
            None => self.dir().join("console.log"),
        }
    }

    /// The main command with its environment.
    pub fn main(&self) -> Exec {
        Exec { args: self.args.clone(), ..self.defaults.clone() }
    }

    /// A guest can print for ever. The file is opened for appending, so it can be cut while in use.
    pub fn limit_log(&self) {
        const LIMIT: u64 = 50 << 20;
        let path = self.log();
        if fs::metadata(&path).is_ok_and(|file| file.len() > LIMIT) {
            let _ = File::options().write(true).open(path).and_then(|file| file.set_len(0));
        }
    }

    pub fn own(&self, path: &Path) -> Result<()> {
        Ok(lchown(path, Some(self.uid()), Some(self.uid()))?)
    }

    pub fn boot(&self) -> Result<()> {
        let disk = self.jail().join("disk.ext4");
        if !disk.exists() {
            let path = disk.to_str().unwrap();
            let options = "lazy_itable_init=1,lazy_journal_init=1,nodiscard";
            tool("mkfs.ext4", &["-q", "-F", "-m", "0", "-E", options, path, &format!("{}G", self.disk)])?;
            self.own(&disk)?;
        }
        let pci = if cfg!(target_arch = "x86_64") { " pci=off" } else { "" };
        let drive = |name: &str, read_only: bool| {
            json!({
                "drive_id": name,
                "path_on_host": format!("{name}.ext4"),
                "is_root_device": false,
                "is_read_only": read_only,
                "cache_type": if read_only { "Unsafe" } else { "Writeback" },
            })
        };
        let mut drives = vec![drive("image", true), drive("disk", false)];
        if self.data.is_some() {
            drives.push(drive("data", false));
        }
        let config = json!({
            "boot-source": {
                "kernel_image_path": setup::kernel(),
                "initrd_path": setup::initrd(),
                "boot_args": format!("{KERNEL_ARGS} {}{pci}", net::BOOT_ARG),
            },
            "drives": drives,
            "machine-config": { "vcpu_count": self.cpus, "mem_size_mib": self.memory },
            "network-interfaces": [{ "iface_id": "eth0", "guest_mac": net::MAC, "host_dev_name": "tap0" }],
            "vsock": { "guest_cid": 3, "uds_path": "v.sock" },
            "entropy": {},
        });
        fs::write(self.dir().join("config.json"), serde_json::to_vec(&config)?)?;
        let _turn = boot_turn()?;
        if setup::on_mac() {
            setup::make_large_pages(self.memory);
        }
        for _ in 1..TRIES {
            self.network()?;
            self.launch(&["--config-file", "../config.json"])?;
            let start = Instant::now();
            let ready = self.ready(BOOT_LIMIT);
            if ready.is_ok() || start.elapsed() > BOOT_LIMIT / 4 || !self.died() {
                return ready;
            }
            self.kill();
        }
        self.network()?;
        self.launch(&["--config-file", "../config.json"])?;
        self.ready(BOOT_LIMIT)
    }

    /// Whether its process is gone, which may take a moment.
    fn died(&self) -> bool {
        self.wait(Duration::from_millis(300));
        !self.is_running()
    }

    pub fn offline(mut self, offline: bool) -> Vm {
        self.offline = offline;
        self
    }

    fn network(&self) -> Result<()> {
        let reach = match (self.offline, self.lan) {
            (true, _) => net::Reach::Nothing,
            (_, true) => net::Reach::Everything,
            _ => net::Reach::Internet,
        };
        net::up(self.index, self.uid(), reach)
    }

    /// Gets its own copy of files that `save` wrote.
    fn take(&self, saved: &Path) -> Result<()> {
        for name in ["memory", "state"] {
            fs::hard_link(saved.join(name), self.jail().join(name))?;
        }
        self.place(saved)
    }

    fn place(&self, saved: &Path) -> Result<()> {
        let own = self.jail().join("disk.ext4");
        copy_disk(&saved.join("disk.ext4"), &own).context("could not copy the disk")?;
        self.own(&own)
    }

    /// Starts a new VM. Booting is the same for all VMs of an image and a size, so only the first one
    /// does it, and the others wake up from what it saved then.
    pub fn start_up(&self) -> Result<()> {
        // Saved memory never gets large pages, and there they matter more than the time to boot.
        if setup::on_mac() {
            return self.boot();
        }
        let booted = self.booted();
        if booted.exists() {
            for _ in 0..TRIES {
                if self.take(&booted).and_then(|_| self.network()).and_then(|_| self.wake()).is_ok() {
                    return Ok(());
                }
                let died = self.died();
                self.kill();
                let _ = fs::remove_file(self.jail().join("disk.ext4"));
                if !died {
                    break;
                }
            }
            // Made on another kind of CPU, for example.
            let _ = fs::remove_dir_all(&booted);
        }
        // Only saves time later, so it may fail.
        if self.memory <= 2048 && !self.hidden {
            let _ = prepare_booted(&self.base, [self.cpus as u32, self.memory, self.disk]);
        }
        self.boot()
    }

    /// Next to the image, so that they are deleted together.
    fn booted(&self) -> PathBuf {
        let build = format!("{}{}{}{KERNEL_ARGS}", setup::firecracker().display(), setup::kernel().display(), setup::init_version());
        let build = &super::image::sha256(build.as_bytes())[..8];
        self.base.with_file_name(format!("booted-{build}-{}-{}-{}", self.cpus, self.memory, self.disk))
    }

    /// Starts from the snapshot in the jail. Firecracker reads the memory from the file as the VM needs it.
    /// Handing it over through userfaultfd takes half the time, but about one VM in a hundred hung for
    /// good that way on a busy server.
    fn wake(&self) -> Result<()> {
        self.own(&self.jail().join("disk.ext4"))?;
        self.launch(&[])?;
        self.api("PUT", "/snapshot/load", json!({
            "snapshot_path": "state",
            "mem_backend": { "backend_type": "File", "backend_path": "memory" },
            "resume_vm": true,
        }))?;
        self.ready(WAKE_LIMIT)
    }

    /// Starts Firecracker in the VM's network.
    fn launch(&self, args: &[&str]) -> Result<()> {
        let jail = self.jail();
        for name in ["api.sock", "v.sock"] {
            let _ = fs::remove_file(jail.join(name));
        }
        let console = File::options().append(true).create(true).mode(0o600).open(self.log())?;
        let namespace = File::open(Path::new("/run/netns").join(net::namespace(self.index)))?;
        let args = [&["--api-sock", "api.sock", "--level", "Error"], args].concat();
        let pid = cage::start(cage::Start { vm: self, uid: self.uid(), args: &args, output: console, network: namespace })?;
        fs::write(self.dir().join("pid"), pid.to_string())?;
        net::publish(self)
    }

    /// Waits for the agent, and tells it who it is.
    fn ready(&self, limit: Duration) -> Result<()> {
        let start = Instant::now();
        let hangs = || start.elapsed() >= limit;
        let stream = loop {
            match client::connect_within(self, limit.saturating_sub(start.elapsed())) {
                Ok(stream) => break stream,
                Err(_) if self.is_running() && !hangs() => std::thread::sleep(Duration::from_millis(1)),
                Err(_) => {
                    let log = fs::read_to_string(self.log()).unwrap_or_default();
                    let lines: Vec<&str> = log.lines().collect();
                    self.kill();
                    bail!("the VM did not start:\n{}", lines[lines.len().saturating_sub(15)..].join("\n"));
                }
            }
        };
        let told = client::call_on(stream, Action::Setup { hostname: self.name.clone(), dns: net::dns() });
        if told.is_err() && hangs() {
            self.kill();
        }
        told
    }

    pub fn stop(&self) -> Result<()> {
        if self.is_running() {
            const LIMIT: Duration = Duration::from_secs(8);
            let _ = client::connect_within(self, LIMIT).and_then(|stream| client::call_on(stream, Action::Shutdown));
            self.wait(LIMIT);
        }
        self.kill();
        Ok(())
    }

    /// Boots with a copy of a disk that `save_disk` made.
    pub fn boot_with(&self, disk: &Path) -> Result<()> {
        let own = self.jail().join("disk.ext4");
        copy_disk(disk, &own).context("could not copy the disk")?;
        self.own(&own)?;
        self.boot()
    }

    /// Boots it again with another size. Its disk stays.
    pub fn restart(&mut self, cpus: u8, memory: u32) -> Result<()> {
        self.stop()?;
        (self.cpus, self.memory) = (cpus, memory);
        self.describe()?;
        self.boot()
    }

    fn wait(&self, limit: Duration) {
        let start = Instant::now();
        while self.is_running() && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill(&self) {
        if let Some(pid) = self.pid() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            self.wait(Duration::from_secs(5));
        }
        // Takes the process off the list if this is the one that started it, which only the gateway
        // lives long enough for.
        if let Some(pid) = fs::read_to_string(self.dir().join("pid")).ok().and_then(|text| text.parse::<i32>().ok()) {
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
            // The number may soon belong to another VM.
            let _ = fs::remove_file(self.dir().join("pid"));
        }
        cage::remove(&self.name);
        let proxy = self.dir().join("proxy.pid");
        if let Some(pid) = fs::read_to_string(&proxy).ok().and_then(|text| text.parse::<i32>().ok()) {
            let line = fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            if line.contains(&format!("\0--proxy\0{}\0", self.name)) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let _ = fs::remove_file(proxy);
        net::down(self.index);
        for name in ["memory", "state"] {
            let _ = fs::remove_file(self.jail().join(name));
        }
    }

    /// The disk goes too, so there is no reason to stop it gently, unless it has data that stays.
    pub fn remove(&self) -> Result<()> {
        // Somebody else deleted it, and a new VM may have its number and network by now.
        if !self.dir().join("vm.json").exists() {
            return Ok(());
        }
        if self.data.is_some() {
            let _ = self.stop();
        }
        self.kill();
        Ok(fs::remove_dir_all(self.dir())?)
    }

    fn api(&self, method: &str, path: &str, body: Value) -> Result<()> {
        let start = Instant::now();
        let mut stream = loop {
            match UnixStream::connect(self.jail().join("api.sock")) {
                Ok(stream) => break stream,
                Err(error) if start.elapsed() > Duration::from_secs(5) => return Err(error.into()),
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        // Writing a snapshot takes as long as the disk needs. Everything else is quick, unless it hangs.
        let limit = if path == "/snapshot/create" { None } else { Some(WAKE_LIMIT) };
        stream.set_read_timeout(limit)?;
        let body = body.to_string();
        let length = body.len();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n\r\n{body}")?;
        let mut answer = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let size = stream.read(&mut buffer).context("Firecracker hangs")?;
            answer.extend(&buffer[..size]);
            let text = String::from_utf8_lossy(&answer);
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let length = head.lines().find_map(|line| line.to_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
                if rest.len() >= length.unwrap_or(0) {
                    ensure!(head.starts_with("HTTP/1.1 2"), "Firecracker: {rest}");
                    return Ok(());
                }
            }
            ensure!(size > 0, "Firecracker closed the connection");
        }
    }
}

/// Saves the VM, and wakes up every clone from that one file. Their memory is shared until they
/// write to it.
pub fn fork(source: &Vm, names: Vec<String>) -> Result<Vec<String>> {
    ensure!(
        source.detached,
        "{} runs in the foreground, and a fork would end its command. Start it with -d to fork it",
        source.name
    );
    let names = if names.is_empty() { vec![free_name(&source.name)?] } else { names };
    for name in &names {
        check_name(name)?;
    }
    let mut clones = Vec::new();
    for name in names {
        let vm = Vm::create(Some(name), |vm| {
            *vm = Vm { name: vm.name.clone(), index: vm.index, ports: vec![], ..source.clone() };
        })?;
        clones.push(Temporary::owned(vm));
    }

    let targets: Vec<PathBuf> = clones.iter().map(|clone| clone.vm.jail()).collect();
    save(source, &targets)?;
    for clone in &clones {
        clone.vm.network()?;
        clone.vm.wake()?;
    }
    Ok(clones.into_iter().map(|clone| clone.keep()).collect())
}

/// Saves a running VM's memory, state and disk in directories, which share the first two.
pub fn save(source: &Vm, targets: &[PathBuf]) -> Result<()> {
    source.api("PATCH", "/vm", json!({ "state": "Paused" }))?;
    let saved = write_snapshot(source, targets)
        .and(fs::write(source.dir().join("epoch"), "").map_err(Into::into));
    source.api("PATCH", "/vm", json!({ "state": "Resumed" }))?;
    saved
}

/// Copies the disk of a running VM, which the guest has just synced.
pub fn save_disk(vm: &Vm, target: &Path) -> Result<()> {
    vm.api("PATCH", "/vm", json!({ "state": "Paused" }))?;
    let copied = copy_disk(&vm.jail().join("disk.ext4"), target);
    vm.api("PATCH", "/vm", json!({ "state": "Resumed" }))?;
    copied
}

/// CPUs, memory and disk of a VM if nobody says something else.
pub const USUAL: [u32; 3] = [2, 512, 10];

/// Lets another process save a booted VM, which takes longer than anybody wants to wait.
pub fn prepare_booted(base: &Path, size: [u32; 3]) -> Result<()> {
    if setup::on_mac() {
        return Ok(());
    }
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.arg("--save-booted").arg(base).args(size.map(|number| number.to_string()));
    let nothing = std::process::Stdio::null;
    command.current_dir("/").stdin(nothing()).stdout(nothing()).stderr(nothing());
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::setsid();
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            Ok(())
        });
    }
    command.spawn()?;
    Ok(())
}

/// Boots a VM of this image and size, and saves it for `start_up`.
pub fn save_booted(base: &Path, size: &[String]) -> Result<()> {
    // One at a time. They only use what is left of the CPU and the disk.
    // The VM that somebody waits for right now goes first.
    std::thread::sleep(Duration::from_secs(2));
    let lock = File::create(Path::new(ROOT).join("booted.lock"))?;
    lock.lock()?;
    let vm = Vm::create(None, |vm| {
        vm.base = base.to_owned();
        vm.hidden = true;
    })?;
    let mut guard = Temporary::new(&vm);
    (guard.vm.cpus, guard.vm.memory, guard.vm.disk) = (size[0].parse()?, size[1].parse()?, size[2].parse()?);
    let (vm, booted) = (&guard.vm, guard.vm.booted());
    if booted.exists() {
        return Ok(());
    }
    vm.boot()?;
    let new = booted.with_file_name("booted-new");
    let _ = fs::remove_dir_all(&new);
    fs::create_dir(&new)?;
    save(vm, std::slice::from_ref(&new))?;
    punch_holes(&new.join("memory"))?;
    Ok(fs::rename(new, booted)?)
}

/// Creates a VM from files that `save` wrote.
pub fn wake_from(saved: &Path, name: String, template: &Vm, function: &str) -> Result<Vm> {
    let start = Instant::now();
    for _ in 1..TRIES {
        match wake_once(saved, name.clone(), template, function) {
            Err(error) if start.elapsed() < WAKE_LIMIT * 2 => eprintln!("{name} did not wake up, so once more: {error:#}"),
            result => return result,
        }
    }
    wake_once(saved, name, template, function)
}

fn wake_once(saved: &Path, name: String, template: &Vm, function: &str) -> Result<Vm> {
    let network = if template.lan || template.offline { None } else { READY.lock().unwrap().pop() };
    TAKEN.notify_one();
    let vm = Vm::create_on(network, Some(name), |vm| {
        *vm = Vm { name: vm.name.clone(), index: vm.index, function: Some(function.into()), ..template.clone() };
    })?;
    let guard = Temporary::owned(vm.clone());
    let boots = !saved.join("state").exists();
    if boots {
        vm.place(saved)?;
    } else {
        vm.take(saved)?;
    }
    if vm.data.is_some() {
        super::data::attach(&vm, function)?;
    }
    if boots {
        vm.boot()?;
        guard.keep();
        return Ok(vm);
    }
    if network.is_none() {
        vm.network()?;
    }
    vm.wake()?;
    guard.keep();
    Ok(vm)
}

/// Networks that wait for a VM. Making one takes longer than waking up the VM itself.
static READY: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static TAKEN: Condvar = Condvar::new();
const READY_NETWORKS: usize = 4;

/// Keeps the number of a network that no VM has yet.
fn ready_network(index: u32) -> PathBuf {
    Path::new(ROOT).join("networks").join(index.to_string())
}

fn ready_networks() -> Vec<u32> {
    let files = fs::read_dir(Path::new(ROOT).join("networks")).into_iter().flatten().flatten();
    files.filter_map(|file| file.file_name().to_str()?.parse().ok()).collect()
}

fn free_index() -> Result<u32> {
    let mut used: Vec<u32> = Vm::all()?.iter().map(|vm| vm.index).collect();
    used.extend(ready_networks());
    (1..=net::MAX_VMS).find(|index| !used.contains(index)).context("there are too many VMs")
}

/// Makes new networks as VMs take them. Only the gateway does this.
pub fn prepare_networks() {
    loop {
        let mut ready = READY.lock().unwrap();
        while ready.len() >= READY_NETWORKS {
            ready = TAKEN.wait(ready).unwrap();
        }
        let empty = ready.is_empty();
        drop(ready);
        if !empty {
            // The VM that took one is waking up, and needs the CPU more.
            std::thread::sleep(Duration::from_millis(200));
        }
        if let Err(error) = prepare_network() {
            eprintln!("could not prepare a network: {error:#}");
            std::thread::sleep(Duration::from_secs(5));
        }
    }
}

fn prepare_network() -> Result<()> {
    let index = {
        let _lock = lock()?;
        let index = free_index()?;
        fs::write(ready_network(index), "")?;
        index
    };
    if let Err(error) = net::up(index, 640_000 + index, net::Reach::Internet) {
        drop_network(index);
        return Err(error);
    }
    READY.lock().unwrap().push(index);
    Ok(())
}

fn drop_network(index: u32) {
    net::down(index);
    let _ = fs::remove_file(ready_network(index));
}

/// Deletes what an earlier gateway left.
pub fn drop_networks() {
    for index in ready_networks() {
        drop_network(index);
    }
}

fn write_snapshot(source: &Vm, targets: &[PathBuf]) -> Result<()> {
    let jail = source.jail();
    for name in ["memory", "state"] {
        // A fork still uses the file it came from. This frees only the name.
        let _ = fs::remove_file(jail.join(name));
    }
    source.api("PUT", "/snapshot/create", json!({
        "snapshot_type": "Full", "snapshot_path": "state", "mem_file_path": "memory",
    }))?;
    for name in ["memory", "state"] {
        // Opened without following links, since the source's Firecracker owns the directory.
        let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(jail.join(name))?;
        std::os::unix::fs::fchown(&file, Some(0), Some(0))?;
        file.set_permissions(fs::Permissions::from_mode(0o444))?;
        for target in targets {
            fs::hard_link(jail.join(name), target.join(name))?;
        }
        fs::remove_file(jail.join(name))?;
    }
    for target in targets {
        copy_disk(&jail.join("disk.ext4"), &target.join("disk.ext4")).context("could not copy the disk")?;
    }
    Ok(())
}

/// Copies only the parts of a disk that hold data, or nothing at all if the file system can share them.
fn copy_disk(from: &Path, to: &Path) -> Result<()> {
    let from = File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(from)?;
    let to = File::options().write(true).create_new(true).mode(0o600).open(to)?;
    let (source, target) = (from.as_raw_fd(), to.as_raw_fd());
    if unsafe { libc::ioctl(target, libc::FICLONE as _, source) } == 0 {
        return Ok(());
    }
    let size = from.metadata()?.len() as i64;
    to.set_len(size as u64)?;
    let mut end = 0;
    loop {
        // Fails when no data is left.
        let mut start = unsafe { libc::lseek(source, end, libc::SEEK_DATA) };
        if start < 0 {
            return Ok(());
        }
        end = unsafe { libc::lseek(source, start, libc::SEEK_HOLE) };
        ensure!(end > start, "the disk changed");
        let mut target_start = start;
        while start < end {
            let copied = unsafe {
                libc::copy_file_range(source, &mut start, target, &mut target_start, (end - start) as usize, 0)
            };
            ensure!(copied > 0, std::io::Error::last_os_error());
        }
    }
}

/// Gives back the disk space of memory that the guest never used.
pub fn punch_holes(path: &Path) -> Result<()> {
    const BLOCK: usize = 64 << 10;
    let mut file = File::options().read(true).write(true).open(path)?;
    let mut buffer = vec![0; BLOCK];
    let mut offset = 0;
    while file.read_exact(&mut buffer).is_ok() {
        if buffer.iter().all(|byte| *byte == 0) {
            let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
            // Only saves space, so it may fail.
            unsafe { libc::fallocate(file.as_raw_fd(), mode, offset, BLOCK as i64) };
        }
        offset += BLOCK as i64;
    }
    Ok(())
}

fn free_name(name: &str) -> Result<String> {
    let free = |name: &String| !vms().join(name).exists();
    (1..).map(|number| format!("{name}-{number}")).find(free).context("no free name")
}

/// Cleans up and ends if this process is told to, or if nobody can see its output any more, which is
/// all that is left of a closed SSH connection.
pub fn watch(clean_up: impl FnOnce() + Send + 'static) {
    unsafe {
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut signals, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        std::thread::spawn(move || {
            let signal = loop {
                let second = libc::timespec { tv_sec: 1, tv_nsec: 0 };
                let signal = libc::sigtimedwait(&signals, std::ptr::null_mut(), &second);
                let mut out = libc::pollfd { fd: 1, events: 0, revents: 0 };
                libc::poll(&mut out, 1, 0);
                if signal > 0 || out.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    break signal.max(1);
                }
            };
            client::restore_terminal();
            clean_up();
            std::process::exit(128 + signal);
        });
    }
}

/// Deletes the VM when it goes out of scope, unless it is kept.
pub struct Temporary {
    pub vm: Vm,
    kept: bool,
}

impl Temporary {
    fn owned(vm: Vm) -> Temporary {
        Temporary { vm, kept: false }
    }

    /// Also deletes the VM if this process has to end early.
    pub fn new(vm: &Vm) -> Temporary {
        // A build has several VMs.
        static DOOMED: Mutex<Vec<Vm>> = Mutex::new(Vec::new());
        let mut doomed = DOOMED.lock().unwrap();
        doomed.push(vm.clone());
        if doomed.len() == 1 {
            watch(|| {
                for vm in DOOMED.lock().unwrap().iter() {
                    let _ = vm.remove();
                }
            });
        }
        Temporary::owned(vm.clone())
    }

    pub fn keep(mut self) -> String {
        self.kept = true;
        self.vm.name.clone()
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.kept {
            let _ = self.vm.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        let port = |text: &str| text.parse::<Port>().map(|port| port.to_string());
        assert_eq!(port("80").unwrap(), "127.0.0.1:80->80");
        assert_eq!(port("8080:80").unwrap(), "127.0.0.1:8080->80");
        assert_eq!(port("0.0.0.0:1:2").unwrap(), "0.0.0.0:1->2");
        for bad in ["", "0", "a:1", "1:70000", "1:2:3:4"] {
            assert!(port(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names() {
        assert!(check_name("web-1").is_ok());
        for bad in ["", "..", "a/b", "-x", "Web", "a b"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }
}
