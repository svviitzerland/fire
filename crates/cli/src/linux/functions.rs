//! Functions: apps that run only while there are requests for them.
//!
//! `deploy` boots the app once, waits until it listens, and saves the VM. `serve` wakes up copies of
//! it. Like on AWS Lambda, a VM handles one request at a time, and is used again for the next one.

use super::vm::{self, Vm};
use super::{client, domain, memory, random, schedule, table, work::{self, Turn}, Plan, ROOT};
use crate::cli::Deploy;
use anyhow::{bail, ensure, Context, Result};
use fire_proto::Action;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_CONNECTIONS: usize = 2000;
/// VMs of a function that wake up at once. More would take the CPU from those that could answer.
const MAX_WAKING: u32 = 2;
/// A VM that is at work is often free again long before a new one is awake.
const PATIENCE: Duration = Duration::from_millis(10);
const MAX_HEAD: usize = 64 << 10;
/// What the host keeps for itself when it starts more VMs.
const SPARE_MEMORY: u64 = 256 << 20;

#[derive(Clone, Serialize, Deserialize)]
pub struct Function {
    pub name: String,
    /// Changes with every deploy.
    version: String,
    port: u16,
    max: u32,
    #[serde(default)]
    min: u32,
    idle: u64,
    timeout: u64,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    every: Option<String>,
    /// The version before this one, which `rollback` brings back.
    #[serde(default)]
    previous: Option<String>,
    pub vm: Vm,
}

fn root() -> PathBuf {
    Path::new(ROOT).join("functions")
}

impl Function {
    /// Each version has its own directory, and `NAME.json` says which one counts.
    fn saved(&self) -> PathBuf {
        root().join(format!("{}.{}", self.name, self.version))
    }

    /// The version before this one. Its directory holds everything about it.
    fn before(&self) -> Option<Function> {
        let saved = root().join(format!("{}.{}", self.name, self.previous.as_ref()?));
        serde_json::from_slice(&fs::read(saved.join("function.json")).ok()?).ok()
    }

    /// Writes a description into the directory of its version. It can hold secrets from -e.
    fn describe(&self) -> Result<PathBuf> {
        let path = self.saved().join("function.json");
        let _ = fs::remove_file(&path);
        let mut out = fs::OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(out.write(true).create_new(true), 0o600)
            .open(&path)?
            .write_all(&serde_json::to_vec_pretty(self)?)?;
        Ok(path)
    }

    /// Makes this version the one that answers.
    fn publish(&self) -> Result<()> {
        Ok(fs::rename(self.describe()?, root().join(format!("{}.json", self.name)))?)
    }

    fn url(&self, gateway: SocketAddr) -> String {
        match (&self.domain, gateway.port()) {
            (Some(domain), _) => format!("https://{domain}"),
            (None, 80) => format!("http://{}.localhost", self.name),
            (None, port) => format!("http://{}.localhost:{port}", self.name),
        }
    }

    fn load(name: &str) -> Result<Function> {
        vm::check_name(name)?;
        let data = fs::read(root().join(format!("{name}.json"))).with_context(|| format!("there is no function named {name}"))?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub fn all() -> Result<Vec<Function>> {
        let files = fs::read_dir(root())?.flatten().filter_map(|file| file.file_name().into_string().ok());
        let mut all: Vec<Function> =
            files.filter_map(|name| Function::load(name.strip_suffix(".json")?).ok()).collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(all)
    }

    /// The function that needs this disk, now or after a rollback.
    pub fn using(disk: &Path) -> Result<Option<String>> {
        let uses = |function: &Function| function.vm.base == disk || function.before().is_some_and(|old| old.vm.base == disk);
        Ok(Function::all()?.into_iter().find(uses).map(|function| function.name))
    }
}

pub fn log_path(name: &str) -> PathBuf {
    root().join(format!("{name}.log"))
}

pub fn log(name: &str) -> Option<PathBuf> {
    Function::load(name).ok().map(|_| log_path(name))
}

/// How to run a source that isn't an image.
struct Recipe {
    image: &'static str,
    /// Runs once, before the app starts.
    install: Option<&'static str>,
    start: Vec<String>,
}

const RUNTIMES: [(&str, &str); 4] = [
    ("python.py", include_str!("../runtimes/python.py")),
    ("node.mjs", include_str!("../runtimes/node.mjs")),
    ("random.cjs", include_str!("../runtimes/random.cjs")),
    ("hooks/sitecustomize.py", include_str!("../runtimes/sitecustomize.py")),
];

/// All VMs of a function start from the same memory. These let Node and Python notice that, so that
/// two VMs don't hand out the same random numbers. Programs in other languages ignore them.
fn add_hooks(env: &mut Vec<String>) {
    for (key, hook, separator) in [("NODE_OPTIONS", "--require=/fire/random.cjs", " "), ("PYTHONPATH", "/fire/hooks", ":")] {
        let old = env.iter().rev().find_map(|pair| pair.strip_prefix(key)?.strip_prefix('=')).unwrap_or("");
        env.push(format!("{key}={}", [hook, old].join(separator).trim_end_matches(separator)));
    }
}

const REHEARSAL: &str = "X-Fire-Rehearsal";
/// Only requests that fire makes by itself have this.
const SCHEDULE: &str = "X-Fire-Schedule";

/// Wakes up the function once, which shows that it can, and which memory that takes.
fn rehearse(function: &Function) -> Result<()> {
    let name = format!("{}-{}-0", function.name, function.version);
    let (vm, asked) = vm::wake_from(&function.saved(), name, &function.vm, &function.name).context("the saved VM doesn't wake up")?;
    let answer = client::tcp(&vm, function.port).and_then(|mut guest| {
        // Our own servers answer this without the handler. Other programs might do real work.
        if function.vm.args.iter().any(|arg| arg.starts_with("/fire/")) {
            guest.set_read_timeout(Some(Duration::from_secs(10)))?;
            write!(guest, "GET / HTTP/1.1\r\nHost: localhost\r\n{REHEARSAL}: 1\r\nConnection: close\r\n\r\n")?;
            io::copy(&mut guest, &mut io::sink())?;
        }
        Ok(())
    });
    vm.remove()?;
    answer?;
    asked.map_or(Ok(()), |asked| memory::learn(&function.saved(), &asked))
}

const PYTHON: &str = "python:3.13-slim";
const NODE: &str = "node:22-slim";

fn recipe(path: &Path) -> Result<Recipe> {
    let words = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
    let has = |name: &str| path.join(name).is_file();
    if path.is_file() {
        let file = format!("/app/{}", path.file_name().unwrap_or_default().to_string_lossy());
        return match path.extension().and_then(|end| end.to_str()) {
            Some("py") => Ok(Recipe { image: PYTHON, install: None, start: words(&["python", "-u", "/fire/python.py", &file]) }),
            Some("js" | "mjs") => Ok(Recipe { image: NODE, install: None, start: words(&["node", "/fire/node.mjs", &file]) }),
            _ => bail!("{} is not a .py, .js or .mjs file", path.display()),
        };
    }
    if has("package.json") {
        let install = if has("package-lock.json") { "npm ci --omit=dev" } else { "npm install --omit=dev" };
        return Ok(Recipe { image: NODE, install: Some(install), start: words(&["npm", "start"]) });
    }
    if let Some(file) = ["main.py", "app.py", "server.py"].into_iter().find(|name| has(name)) {
        let install = has("requirements.txt").then_some("pip install --no-cache-dir --root-user-action=ignore -r requirements.txt");
        return Ok(Recipe { image: PYTHON, install, start: words(&["python", "-u", file]) });
    }
    if has("index.html") {
        return Ok(Recipe { image: PYTHON, install: None, start: words(&["sh", "-c", "exec python -m http.server $PORT"]) });
    }
    bail!(
        "can't tell how to run {}. It needs a package.json, a main.py, app.py or server.py, or an index.html. \
         For anything else, deploy an image: fire deploy --copy . IMAGE COMMAND",
        path.display()
    )
}

fn name_of(source: &str) -> String {
    let last = source.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let stem = last.split(['.', ':', '@']).next().unwrap_or("").to_lowercase();
    let name: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    name.trim_matches('-').to_owned()
}

pub fn deploy(options: Deploy) -> Result<()> {
    let result = try_deploy(options);
    if result.is_err() {
        let _ = domain::stop_unused();
    }
    result
}

fn try_deploy(mut options: Deploy) -> Result<()> {
    if let Some(every) = &options.every {
        schedule::check(every)?;
    }
    ensure!(options.min <= options.max, "--min can't be more than --max, which is {}", options.max);
    let path = Path::new(&options.source);
    let path = if path.exists() { Some(path.canonicalize()?) } else { None };
    let name = match options.name {
        Some(name) => name,
        None => name_of(path.as_ref().map_or(options.source.clone(), |path| path.display().to_string()).as_str()),
    };
    vm::check_name(&name).context("choose a name with --name")?;
    // The names of its VMs are a little longer.
    ensure!(name.len() <= 30, "the name of a function can have up to 30 characters");

    let old = Function::load(&name).ok();
    let old_domain = old.as_ref().and_then(|old| old.domain.clone());
    // Deploying again keeps the domain.
    let domain = options.domain.map(|domain| domain.to_ascii_lowercase()).or(old_domain.clone());
    if let Some(domain) = &domain {
        domain::prepare(domain, &name, gateway_address().or_else(saved_address).unwrap_or(DEFAULT))?;
    }

    let mut install = None;
    let image = match &path {
        Some(path) => {
            let recipe = recipe(path)?;
            options.spec.copy.insert(0, path.to_str().context("the path isn't UTF-8")?.to_owned());
            if options.args.is_empty() {
                options.args = recipe.start;
            }
            install = recipe.install;
            recipe.image.to_owned()
        }
        None => options.source,
    };
    options.spec.env.insert(0, format!("PORT={}", options.port));

    let version = random(4)?;
    // Only its copies are cut off. Installing packages needs a network.
    let offline = std::mem::take(&mut options.spec.offline);
    let mut plan = Plan::new(options.spec, image, options.args)?;
    add_hooks(&mut plan.defaults.env);
    let guard = plan.boot(Some(format!("{name}-{version}")), vec![], true)?;
    let vm = &guard.vm;
    for (file, text) in RUNTIMES {
        client::write(vm, &format!("/fire/{file}"), text.as_bytes())?;
    }
    if let Some(command) = install {
        eprintln!("Installing packages...");
        let args = ["sh", "-c", command].map(String::from).into();
        ensure!(client::run(vm, fire_proto::Exec { args, ..vm.defaults.clone() })? == 0, "`{command}` failed");
    }
    eprintln!("Starting the app...");
    client::call(vm, Action::Start(vm.main()))?;
    let start = Instant::now();
    while client::tcp(vm, options.port).is_err() {
        let waited = start.elapsed() > Duration::from_secs(60);
        if waited || !vm.is_running() {
            let log = fs::read_to_string(vm.log()).unwrap_or_default();
            let lines: Vec<&str> = log.lines().collect();
            let what = if waited { format!("doesn't listen on port {} after a minute", options.port) } else { "ended".into() };
            bail!("the app {what}. Its output:\n{}", lines[lines.len().saturating_sub(20)..].join("\n"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let function = Function {
        name,
        version,
        port: options.port,
        max: options.max,
        min: options.min,
        idle: options.idle,
        timeout: options.timeout,
        domain,
        every: options.every,
        previous: old.as_ref().map(|old| old.version.clone()),
        vm: vm.clone().offline(offline),
    };
    let saved = function.saved();
    fs::create_dir(&saved)?;
    let result = vm::save(vm, std::slice::from_ref(&saved)).and_then(|_| {
        vm::punch_holes(&saved.join("memory"))?;
        rehearse(&function)?;
        if let Some(old) = &old {
            old.describe()?;
        }
        function.publish()
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&saved);
    }
    result?;
    if let Some(older) = old.and_then(|old| old.before()) {
        let _ = fs::remove_dir_all(older.saved());
    }
    if gateway_address().is_none() || is_outdated() {
        start_service(None)?;
    }
    let gateway = gateway_address().unwrap_or(DEFAULT);
    if let Some(domain) = &function.domain {
        domain::connect(domain, &function.name, gateway)?;
        domain::wait_for_certificate(domain)?;
    }
    if let Some(old) = old_domain.filter(|old| Some(old) != function.domain.as_ref()) {
        domain::disconnect(&old)?;
    }
    println!("{}", function.url(gateway));
    Ok(())
}

const DEFAULT: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8000);
const UNIT: &str = "/etc/systemd/system/fire.service";

/// Where the gateway listened last time.
fn saved_address() -> Option<SocketAddr> {
    let unit = fs::read_to_string(UNIT).ok()?;
    unit.lines().find_map(|line| line.strip_prefix("ExecStart=")?.rsplit(' ').next()?.parse().ok())
}

/// Where a running gateway listens. It holds the lock, and writes its address in it.
fn gateway_address() -> Option<SocketAddr> {
    let path = Path::new(ROOT).join("serve.lock");
    let file = fs::File::options().read(true).write(true).open(&path).ok()?;
    if file.try_lock().is_ok() {
        return None;
    }
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether the gateway in the background is from another version of fire.
fn is_outdated() -> bool {
    let program = |path: PathBuf| fs::read(path).ok();
    Path::new(UNIT).exists() && program(Path::new(ROOT).join("bin/fire")) != std::env::current_exe().ok().and_then(program)
}

/// Serves functions in the background, and again after the machine restarts.
pub fn start_service(listen: Option<SocketAddr>) -> Result<()> {
    ensure!(
        Path::new("/run/systemd/system").exists(),
        "this machine doesn't use systemd. Keep this running instead: fire serve --foreground"
    );
    let listen = listen.or_else(saved_address).unwrap_or(DEFAULT);
    let with_domain: Vec<Function> = Function::all()?.into_iter().filter(|function| function.domain.is_some()).collect();
    ensure!(
        with_domain.is_empty() || ![80, 443].contains(&listen.port()),
        "nginr needs the ports 80 and 443 for your domains. Choose another one for fire"
    );
    // An update of fire may delete the program that is running now.
    let program = Path::new(ROOT).join("bin/fire");
    let new = Path::new(ROOT).join("bin/fire.new");
    fs::copy(std::env::current_exe()?, &new)?;
    fs::rename(new, &program)?;
    let unit = format!(
        "[Unit]\nDescription=fire functions\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nExecStart={} serve --foreground --listen {listen}\nRestart=always\nRestartSec=1\n\
         KillMode=mixed\nSuccessExitStatus=143\nLimitNOFILE=65536\nTasksMax=infinity\n\n[Install]\nWantedBy=multi-user.target\n",
        program.display()
    );
    fs::write(UNIT, unit)?;
    super::tool("systemctl", &["daemon-reload"])?;
    super::tool("systemctl", &["enable", "--quiet", "fire.service"])?;
    super::tool("systemctl", &["restart", "fire.service"])?;
    let start = Instant::now();
    while gateway_address() != Some(listen) {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "could not serve on {listen}:\n{}",
            super::tool("journalctl", &["-u", "fire.service", "-n", "5", "--no-pager", "-o", "cat"]).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("Serving functions on {listen}");
    for function in with_domain {
        // One that is being deployed for the first time isn't connected yet.
        let domain = function.domain.as_deref().unwrap_or_default();
        if domain::function(domain).is_some() {
            domain::connect(domain, &function.name, listen)?;
        }
    }
    Ok(())
}

pub fn stop_service() -> Result<()> {
    ensure!(Path::new(UNIT).exists(), "fire isn't serving functions in the background");
    super::tool("systemctl", &["disable", "--quiet", "--now", "fire.service"])?;
    fs::remove_file(UNIT)?;
    super::tool("systemctl", &["daemon-reload"])?;
    Ok(())
}

pub fn rollback(name: &str) -> Result<()> {
    let now = Function::load(name)?;
    let before = now.before().with_context(|| format!("{name} has no earlier version"))?;
    now.describe()?;
    // The domain belongs to the name, not to a version.
    Function { domain: now.domain.clone(), previous: Some(now.version.clone()), ..before }.publish()?;
    println!("{}", now.url(gateway_address().unwrap_or(DEFAULT)));
    Ok(())
}

pub fn undeploy(names: &[String]) -> Result<()> {
    for name in names {
        let function = Function::load(name)?;
        fs::remove_file(root().join(format!("{name}.json")))?;
        if let Some(before) = function.before() {
            let _ = fs::remove_dir_all(before.saved());
        }
        fs::remove_dir_all(function.saved())?;
        let _ = fs::remove_file(log_path(name));
        if let Some(domain) = &function.domain {
            domain::disconnect(domain).with_context(|| format!("{name} is gone, but {domain} is still in nginr"))?;
        }
        println!("{name}");
    }
    Ok(())
}

pub fn list() -> Result<()> {
    let gateway = gateway_address();
    let vms = Vm::all()?;
    let rows = Function::all()?.into_iter().map(|function| {
        let running = vms.iter().filter(|vm| vm.function.as_ref() == Some(&function.name) && vm.is_running()).count();
        let address = gateway.map_or("not served. Run: fire serve".into(), |gateway| function.url(gateway));
        [function.name, function.vm.image, format!("{running}/{}", function.max), function.every.unwrap_or("-".into()), address]
    });
    table(["NAME", "IMAGE", "VMS", "EVERY", "URL"], rows.collect());
    Ok(())
}

#[derive(Default)]
struct Pool {
    /// VMs without a request, the most recent one last, and since when.
    idle: Vec<(Vm, Instant)>,
    /// All VMs, also those that are still waking up.
    total: u32,
    waking: u32,
}

/// All VMs of all functions.
static VMS: AtomicUsize = AtomicUsize::new(0);

impl Pool {
    fn add(&mut self) {
        self.total += 1;
        self.waking += 1;
        VMS.fetch_add(1, Ordering::SeqCst);
    }

    fn lose(&mut self, count: usize) {
        self.total -= count as u32;
        VMS.fetch_sub(count, Ordering::SeqCst);
    }
}

/// One version of a function.
struct Service {
    function: Function,
    pool: Mutex<Pool>,
    freed: Condvar,
    /// The first VM, and the memory that it asks for until it has answered.
    first: Mutex<Option<(String, memory::Asked)>>,
    learned: AtomicBool,
}

impl Service {
    fn acquire(&self, gateway: &Gateway) -> Result<(Vm, Turn)> {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(self.function.timeout);
        let mut pool = self.pool.lock().unwrap();
        loop {
            let working = pool.total > pool.waking + pool.idle.len() as u32;
            let left = PATIENCE.saturating_sub(start.elapsed());
            if pool.idle.is_empty() && working && !left.is_zero() {
                pool = self.freed.wait_timeout(pool, left).unwrap().0;
                continue;
            }
            let may_wake = pool.total < self.function.max && pool.waking < MAX_WAKING;
            if may_wake && pool.idle.is_empty() && !self.has_room() {
                drop(pool);
                let found = gateway.make_room(self);
                pool = self.pool.lock().unwrap();
                if found {
                    continue;
                }
            }
            let can_wake = may_wake && self.has_room();
            // Memory and CPUs can also come free elsewhere, and nobody tells us about that.
            let mut pause = Duration::from_millis(500);
            if can_wake || !pool.idle.is_empty() {
                if let Some(turn) = Turn::take(start) {
                    while let Some((vm, _)) = pool.idle.pop() {
                        if vm.is_running() {
                            return Ok((vm, turn));
                        }
                        pool.lose(1);
                        let _ = vm.remove();
                    }
                    if can_wake {
                        pool.add();
                        drop(pool);
                        return self.wake().map(|vm| (vm, turn));
                    }
                    continue;
                }
                pause = Duration::from_millis(10);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "all VMs are busy");
            pool = self.freed.wait_timeout(pool, left.min(pause)).unwrap().0;
        }
    }

    fn has_room(&self) -> bool {
        VMS.load(Ordering::SeqCst) < work::most_vms() && free_memory() > ((self.function.vm.memory as u64) << 20) + SPARE_MEMORY
    }

    /// Wakes up a VM that is already counted.
    fn wake(&self) -> Result<Vm> {
        let woken = random(4).and_then(|id| {
            let name = format!("{}-{id}", self.function.name);
            vm::wake_from(&self.function.saved(), name, &self.function.vm, &self.function.name)
        });
        let mut pool = self.pool.lock().unwrap();
        pool.waking -= 1;
        if woken.is_err() {
            pool.lose(1);
        }
        drop(pool);
        // Another request may wake up a VM now.
        self.freed.notify_one();
        let (vm, asked) = woken?;
        if let Some(asked) = asked.filter(|_| !self.learned.load(Ordering::Relaxed)) {
            self.first.lock().unwrap().get_or_insert((vm.name.clone(), asked));
        }
        Ok(vm)
    }

    /// Wakes up VMs until there are as many as `--min` asks for.
    fn fill(&self) {
        loop {
            let mut pool = self.pool.lock().unwrap();
            if pool.total >= self.function.min || !self.has_room() {
                return;
            }
            pool.add();
            drop(pool);
            match self.wake() {
                Ok(vm) => self.release(vm, true),
                Err(error) => return eprintln!("{}: {error:#}", self.function.name),
            }
        }
    }

    /// After the first answer of the first VM, the next ones can start with all the memory it needed.
    fn learn(&self, vm: &str) {
        if self.learned.load(Ordering::Relaxed) {
            return;
        }
        let mut first = self.first.lock().unwrap();
        if let Some((_, asked)) = first.take_if(|(name, _)| name == vm) {
            self.learned.store(true, Ordering::Relaxed);
            if let Err(error) = memory::learn(&self.function.saved(), &asked) {
                eprintln!("{}: {error:#}", self.function.name);
            }
        }
    }

    /// Takes a VM back. One that may still be at work on a broken request isn't used again.
    fn release(&self, vm: Vm, healthy: bool) {
        if healthy {
            self.pool.lock().unwrap().idle.push((vm, Instant::now()));
        } else {
            let _ = vm.remove();
            self.pool.lock().unwrap().lose(1);
        }
        self.freed.notify_one();
    }

    /// Deletes VMs that have had nothing to do for some time, but keeps some of them.
    fn shrink(&self, limit: Duration, keep: u32) {
        let old: Vec<Vm> = {
            let mut pool = self.pool.lock().unwrap();
            let spare = pool.total.saturating_sub(keep) as usize;
            // The ones that have waited longest come first.
            let old = pool.idle.iter().take_while(|(_, since)| since.elapsed() >= limit).count().min(spare);
            pool.lose(old);
            pool.idle.drain(..old).map(|(vm, _)| vm).collect()
        };
        for vm in old {
            let _ = vm.remove();
        }
    }
}

fn free_memory() -> u64 {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let line = text.lines().find_map(|line| line.strip_prefix("MemAvailable:"));
    line.and_then(|line| line.trim().trim_end_matches(" kB").parse::<u64>().ok()).unwrap_or(0) << 10
}

#[derive(Default)]
struct Gateway {
    services: Mutex<HashMap<String, Arc<Service>>>,
    connections: AtomicUsize,
}

impl Gateway {
    /// Follows deploys while it runs.
    fn service(&self, name: &str) -> Option<Arc<Service>> {
        let function = Function::load(name).ok();
        let mut services = self.services.lock().unwrap();
        let current = services.get(name).cloned();
        if let (Some(current), Some(function)) = (&current, &function) {
            if current.function.version == function.version {
                return Some(current.clone());
            }
        }
        if let Some(old) = services.remove(name) {
            std::thread::spawn(move || retire(old));
        }
        let service = Arc::new(Service {
            function: function?,
            pool: Mutex::default(),
            freed: Condvar::new(),
            first: Mutex::default(),
            learned: AtomicBool::default(),
        });
        services.insert(name.into(), service.clone());
        Some(service)
    }

    /// Deletes the VM of another function that has had nothing to do for the longest time.
    fn make_room(&self, asking: &Service) -> bool {
        let others: Vec<Arc<Service>> = self.services.lock().unwrap().values().cloned().collect();
        let since = |service: &Arc<Service>| {
            let pool = service.pool.lock().unwrap();
            let first = pool.idle.first().filter(|_| pool.total > service.function.min);
            first.map(|(_, since)| *since)
        };
        let others = others.into_iter().filter(|service| !std::ptr::eq(&**service, asking));
        let Some((_, service)) = others.filter_map(|service| Some((since(&service)?, service))).min_by_key(|(since, _)| *since) else {
            return false;
        };
        let mut pool = service.pool.lock().unwrap();
        // Another request may have taken it.
        if pool.idle.is_empty() {
            return false;
        }
        let (vm, _) = pool.idle.remove(0);
        drop(pool);
        let _ = vm.remove();
        // Only now its memory is free.
        service.pool.lock().unwrap().lose(1);
        true
    }
}

/// Deletes the VMs of an old version as they finish.
fn retire(service: Arc<Service>) {
    while service.pool.lock().unwrap().total > 0 {
        service.shrink(Duration::ZERO, 0);
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn remove_instances() {
    for vm in Vm::all().unwrap_or_default().into_iter().filter(|vm| vm.function.is_some()) {
        let _ = vm.remove();
    }
}

pub fn serve(listen: SocketAddr) -> Result<()> {
    let mut lock = fs::File::options().write(true).create(true).truncate(false).open(Path::new(ROOT).join("serve.lock"))?;
    ensure!(lock.try_lock().is_ok(), "functions are already being served");
    let listener = TcpListener::bind(listen).with_context(|| listen.to_string())?;
    lock.set_len(0)?;
    write!(lock, "{listen}")?;
    // Left from a crash.
    remove_instances();
    vm::drop_networks();
    vm::watch(|| {
        remove_instances();
        vm::drop_networks();
    });
    std::thread::spawn(vm::prepare_networks);
    let gateway = Arc::new(Gateway::default());
    println!("Serving functions on {listen}");

    let keeper = gateway.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        let mut names: Vec<String> = keeper.services.lock().unwrap().keys().cloned().collect();
        let always = Function::all().unwrap_or_default().into_iter().filter(|function| function.min > 0);
        names.extend(always.map(|function| function.name).filter(|name| !names.contains(name)).collect::<Vec<_>>());
        for name in names {
            // Also notices functions that were deleted or deployed again.
            if let Some(service) = keeper.service(&name) {
                service.shrink(Duration::from_secs(service.function.idle), service.function.min);
                service.fill();
            }
        }
        for vm in Vm::all().unwrap_or_default().iter().filter(|vm| vm.function.is_some()) {
            vm.limit_log();
        }
    });

    let caller = gateway.clone();
    std::thread::spawn(move || call_on_time(&caller));

    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let gateway = gateway.clone();
        if gateway.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            gateway.connections.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let counter = gateway.clone();
        let started = std::thread::Builder::new().stack_size(256 << 10).spawn(move || {
            let _ = handle(&gateway, &stream);
            let _ = stream.shutdown(Shutdown::Both);
            gateway.connections.fetch_sub(1, Ordering::SeqCst);
        });
        if started.is_err() {
            counter.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
    Ok(())
}

/// Calls functions with `--every` when it is time. What was missed while fire didn't run stays missed.
fn call_on_time(gateway: &Arc<Gateway>) {
    let mut last = schedule::Minute::now().total();
    let running: Arc<Mutex<HashSet<String>>> = Arc::default();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = schedule::Minute::now();
        if now.total() == last {
            continue;
        }
        last = now.total();
        for function in Function::all().unwrap_or_default() {
            let Some(every) = function.every.filter(|every| schedule::is_due(every, &now).unwrap_or(false)) else { continue };
            let name = function.name;
            if !running.lock().unwrap().insert(name.clone()) {
                eprintln!("{name}: the call before is still running, so this one is left out");
                continue;
            }
            let (gateway, running) = (gateway.clone(), running.clone());
            std::thread::spawn(move || {
                match call(&gateway, &name, &every) {
                    Ok(status) if status < 400 => {}
                    Ok(status) => eprintln!("{name}: the call by --every answered {status}"),
                    Err(error) => eprintln!("{name}: the call by --every failed: {error:#}"),
                }
                running.lock().unwrap().remove(&name);
            });
        }
    }
}

/// Makes a request without a visitor, and returns the status of the answer.
fn call(gateway: &Gateway, name: &str, every: &str) -> Result<u32> {
    let service = gateway.service(name).context("it is gone")?;
    let (vm, turn) = service.acquire(gateway)?;
    let result = || -> Result<u32> {
        let limit = Duration::from_secs(service.function.timeout);
        let mut guest = client::tcp(&vm, service.function.port)?;
        guest.set_read_timeout(Some(limit))?;
        write!(guest, "POST / HTTP/1.1\r\nHost: {name}\r\n{SCHEDULE}: {every}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        let (start, mut head, mut buffer) = (Instant::now(), Vec::new(), [0; 8192]);
        loop {
            let size = guest.read(&mut buffer).context("no answer in time")?;
            if size == 0 {
                break;
            }
            ensure!(start.elapsed() < limit, "no answer in time");
            head.extend(&buffer[..size.min(64_usize.saturating_sub(head.len()))]);
        }
        String::from_utf8_lossy(&head).split(' ').nth(1).and_then(|status| status.parse().ok()).context("it sent no answer")
    }();
    drop(turn);
    let name = vm.name.clone();
    service.release(vm, result.is_ok());
    if result.is_ok() {
        service.learn(&name);
    }
    result
}

fn answer(mut client: &TcpStream, status: &str, text: &str) -> Result<()> {
    let length = text.len() + 1;
    write!(client, "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{text}\n")?;
    Ok(())
}

/// Reads until the end of the headers. What comes after them is the start of the body.
fn read_head(mut client: &TcpStream) -> Result<(Vec<u8>, Vec<u8>)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut data = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if let Some(end) = data.windows(4).position(|part| part == b"\r\n\r\n") {
            let body = data.split_off(end + 4);
            return Ok((data, body));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(data.len() < MAX_HEAD && !left.is_zero(), "bad request");
        client.set_read_timeout(Some(left))?;
        let size = client.read(&mut buffer)?;
        ensure!(size > 0, "closed");
        data.extend(&buffer[..size]);
    }
}

struct Target {
    name: String,
    head: String,
}

/// Finds the function by its domain, in `NAME.any.domain` or in `/NAME/...`, and prepares the request
/// for it: one request for each connection, and the real address of the client.
fn route(head: &str, client: IpAddr, by_domain: impl Fn(&str) -> Option<String>, exists: impl Fn(&str) -> bool) -> Option<Target> {
    let mut lines = head.trim_end().split("\r\n");
    let mut request = lines.next()?.splitn(3, ' ');
    let (method, mut path, version) = (request.next()?, request.next()?.to_owned(), request.next()?);
    let headers: Vec<(&str, &str)> = lines.filter_map(|line| line.split_once(':')).collect();
    let get = |name: &str| headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.trim());
    let host = get("host").unwrap_or("").to_ascii_lowercase();
    let host = host.split(':').next().unwrap_or("");
    let first = host.split('.').next().unwrap_or("");
    let name = if let Some(name) = by_domain(host) {
        name
    } else if exists(first) {
        first.to_owned()
    } else {
        let rest = path.strip_prefix('/')?;
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let name = rest[..end].to_owned();
        if !exists(&name) {
            return None;
        }
        let rest = &rest[end..];
        path = if rest.starts_with('/') { rest.into() } else { format!("/{rest}") };
        name
    };
    let upgrade = get("upgrade").is_some();
    // Only a proxy on this machine, such as nginr, is believed about who asks.
    let client = get("x-forwarded-for").filter(|_| client.is_loopback()).map_or(client.to_string(), str::to_owned);
    let mut out = format!("{method} {path} {version}\r\n");
    for (key, value) in &headers {
        let dropped = ["connection", "keep-alive", "proxy-connection", "x-forwarded-for", REHEARSAL, SCHEDULE];
        if !dropped.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            out += &format!("{key}:{value}\r\n");
        }
    }
    out += &format!("X-Forwarded-For: {client}\r\nConnection: {}\r\n\r\n", if upgrade { "Upgrade" } else { "close" });
    Some(Target { name, head: out })
}

fn handle(gateway: &Gateway, client: &TcpStream) -> Result<()> {
    client.set_nodelay(true)?;
    let Ok((head, body)) = read_head(client) else { return answer(client, "400 Bad Request", "bad request") };
    let Ok(head) = String::from_utf8(head) else { return answer(client, "400 Bad Request", "bad request") };
    let peer = client.peer_addr()?.ip().to_canonical();
    let Some(target) = route(&head, peer, domain::function, |name| Function::load(name).is_ok()) else {
        return answer(client, "404 Not Found", "there is no such function");
    };
    let Some(service) = gateway.service(&target.name) else {
        return answer(client, "404 Not Found", "there is no such function");
    };
    let (vm, turn) = match service.acquire(gateway) {
        Ok(ready) => ready,
        Err(error) => {
            eprintln!("{}: {error:#}", target.name);
            return answer(client, "503 Service Unavailable", "the function is busy. Try again");
        }
    };
    let result = forward(&vm, &service.function, client, &target.head, &body);
    drop(turn);
    let name = vm.name.clone();
    service.release(vm, matches!(result, Ok(true)));
    if matches!(result, Ok(true)) {
        service.learn(&name);
    }
    match result {
        Ok(true) => Ok(()),
        Ok(false) => answer(client, "504 Gateway Timeout", "the function took too long or sent no answer"),
        Err(error) => Err(error),
    }
}

/// Returns false if no answer came. Any other failure comes after a part of the answer was sent.
fn forward(vm: &Vm, function: &Function, client: &TcpStream, head: &str, body: &[u8]) -> Result<bool> {
    let Ok(mut guest) = client::tcp(vm, function.port) else { return Ok(false) };
    guest.set_read_timeout(Some(Duration::from_secs(function.timeout)))?;
    guest.set_write_timeout(Some(Duration::from_secs(function.timeout)))?;
    client.set_read_timeout(Some(Duration::from_secs(function.timeout)))?;
    client.set_write_timeout(Some(Duration::from_secs(function.timeout)))?;
    guest.write_all(head.as_bytes())?;
    guest.write_all(body)?;
    let (mut from, mut to) = (client.try_clone()?, guest.try_clone()?);
    let upload = std::thread::spawn(move || {
        // Not closed afterwards: some servers drop a request when its sender stops sending.
        let _ = io::copy(&mut from, &mut to);
    });
    let mut buffer = vec![0; 64 << 10];
    let mut sent = false;
    let result = loop {
        match guest.read(&mut buffer) {
            Ok(0) => break Ok(sent),
            Ok(size) => {
                if let Err(error) = (&mut &*client).write_all(&buffer[..size]) {
                    break Err(error.into());
                }
                sent = true;
            }
            Err(_) if !sent => break Ok(false),
            Err(error) => break Err(error.into()),
        }
    };
    let _ = client.shutdown(Shutdown::Read);
    let _ = guest.shutdown(Shutdown::Both);
    let _ = upload.join();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(head: &str) -> Option<(String, String)> {
        let head = head.replace('\n', "\r\n") + "\r\n\r\n";
        let by_domain = |host: &str| (host == "other.site").then(|| "shop".to_owned());
        route(&head, "1.2.3.4".parse().unwrap(), by_domain, |name| name == "api" || name == "other").map(|target| (target.name, target.head.replace("\r\n", "|")))
    }

    #[test]
    fn names() {
        for (source, name) in [("/x/Hello_World.py", "hello-world"), ("ghcr.io/a/web:1.2", "web"), ("/a/my.site/", "my")] {
            assert_eq!(name_of(source), name);
        }
    }

    #[test]
    fn routes_by_host_or_path() {
        let end = "X-Forwarded-For: 1.2.3.4|Connection: close||";
        let host = target("GET /a?b HTTP/1.1\nHost: API.example.com:80\nConnection: keep-alive\nX-Forwarded-For: fake");
        assert_eq!(host, Some(("api".into(), format!("GET /a?b HTTP/1.1|Host: API.example.com:80|{end}"))));
        assert_eq!(target("GET /api HTTP/1.1\nHost: Other.site:443").unwrap().0, "shop");
        assert!(target("GET /api/x HTTP/1.1\nHost: y").unwrap().1.starts_with("GET /x HTTP/1.1|"));
        assert!(target("GET /api HTTP/1.1\nHost: y").unwrap().1.starts_with("GET / HTTP/1.1|"));
        assert!(target("GET /api?q=1 HTTP/1.1\nHost: y").unwrap().1.starts_with("GET /?q=1 HTTP/1.1|"));
        assert!(target("GET /apix HTTP/1.1\nHost: y").is_none());
        assert!(target("nonsense").is_none());
        let socket = target("GET / HTTP/1.1\nHost: api\nUpgrade: websocket\nConnection: Upgrade").unwrap().1;
        assert!(socket.contains("|Upgrade: websocket|") && socket.ends_with("|Connection: Upgrade||"));
    }
}
