//! Functions: apps that run only while there are requests for them.
//!
//! `deploy` boots the app once, waits until it listens, and saves the VM. `serve` wakes up copies of
//! it. Like on AWS Lambda, a VM handles one request at a time, and is used again for the next one.

use super::vm::{self, Vm};
use super::{client, domain, random, table, Plan, ROOT};
use crate::cli::Deploy;
use anyhow::{bail, ensure, Context, Result};
use fire_proto::Action;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_CONNECTIONS: usize = 2000;
/// VMs of a function that wake up at once. More would take the CPU from those that could answer.
const MAX_WAKING: u32 = 2;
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
    idle: u64,
    timeout: u64,
    #[serde(default)]
    domain: Option<String>,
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
    let plan = Plan::new(options.spec, image, options.args)?;
    let guard = plan.boot(Some(format!("{name}-{version}")), vec![], true)?;
    let vm = &guard.vm;
    for (file, text) in [("python.py", include_str!("../runtimes/python.py")), ("node.mjs", include_str!("../runtimes/node.mjs"))] {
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
        idle: options.idle,
        timeout: options.timeout,
        domain,
        vm: vm.clone(),
    };
    let saved = function.saved();
    fs::create_dir(&saved)?;
    let result = vm::save(vm, &[saved.clone()]).and_then(|_| {
        vm::punch_holes(&saved.join("memory"))?;
        let file = root().join(format!("{}.json", function.name));
        let new = saved.join("function.json");
        // It can hold secrets from -e.
        let mut out = fs::OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(out.write(true).create_new(true), 0o600)
            .open(&new)?
            .write_all(&serde_json::to_vec_pretty(&function)?)?;
        Ok(fs::rename(new, file)?)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&saved);
    }
    result?;
    if let Some(old) = old {
        let _ = fs::remove_dir_all(old.saved());
    }
    if gateway_address().is_none() {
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
         KillMode=mixed\nLimitNOFILE=65536\nTasksMax=infinity\n\n[Install]\nWantedBy=multi-user.target\n",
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

pub fn undeploy(names: &[String]) -> Result<()> {
    for name in names {
        let function = Function::load(name)?;
        fs::remove_file(root().join(format!("{name}.json")))?;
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
        [function.name, function.vm.image, format!("{running}/{}", function.max), address]
    });
    table(["NAME", "IMAGE", "VMS", "URL"], rows.collect());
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

/// One version of a function.
struct Service {
    function: Function,
    pool: Mutex<Pool>,
    freed: Condvar,
}

impl Service {
    fn acquire(&self) -> Result<Vm> {
        let deadline = Instant::now() + Duration::from_secs(self.function.timeout);
        let mut pool = self.pool.lock().unwrap();
        loop {
            while let Some((vm, _)) = pool.idle.pop() {
                if vm.is_running() {
                    return Ok(vm);
                }
                pool.total -= 1;
                let _ = vm.remove();
            }
            let enough_memory = free_memory() > ((self.function.vm.memory as u64) << 20) + SPARE_MEMORY;
            if pool.total < self.function.max && pool.waking < MAX_WAKING && enough_memory {
                pool.total += 1;
                pool.waking += 1;
                drop(pool);
                let name = format!("{}-{}", self.function.name, random(4)?);
                let woken = vm::wake_from(&self.function.saved(), name, &self.function.vm, &self.function.name);
                let mut pool = self.pool.lock().unwrap();
                pool.waking -= 1;
                if woken.is_err() {
                    pool.total -= 1;
                }
                // Another request may wake up a VM now.
                self.freed.notify_one();
                return woken;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "all VMs are busy");
            // Memory can also come free elsewhere, and nobody tells us about that.
            pool = self.freed.wait_timeout(pool, left.min(Duration::from_millis(500))).unwrap().0;
        }
    }

    /// Takes a VM back. One that may still be at work on a broken request isn't used again.
    fn release(&self, vm: Vm, healthy: bool) {
        if healthy {
            self.pool.lock().unwrap().idle.push((vm, Instant::now()));
        } else {
            let _ = vm.remove();
            self.pool.lock().unwrap().total -= 1;
        }
        self.freed.notify_one();
    }

    /// Deletes VMs that have had nothing to do for some time.
    fn shrink(&self, limit: Duration) {
        let old: Vec<Vm> = {
            let mut pool = self.pool.lock().unwrap();
            let (old, kept) = pool.idle.drain(..).partition(|(_, since)| since.elapsed() >= limit);
            pool.idle = kept;
            let old: Vec<(Vm, Instant)> = old;
            pool.total -= old.len() as u32;
            old.into_iter().map(|(vm, _)| vm).collect()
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
        let service = Arc::new(Service { function: function?, pool: Mutex::default(), freed: Condvar::new() });
        services.insert(name.into(), service.clone());
        Some(service)
    }
}

/// Deletes the VMs of an old version as they finish.
fn retire(service: Arc<Service>) {
    while service.pool.lock().unwrap().total > 0 {
        service.shrink(Duration::ZERO);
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
    vm::watch(remove_instances);
    let gateway = Arc::new(Gateway::default());
    println!("Serving functions on {listen}");

    let keeper = gateway.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        let names: Vec<String> = keeper.services.lock().unwrap().keys().cloned().collect();
        for name in names {
            // Also notices functions that were deleted or deployed again.
            if let Some(service) = keeper.service(&name) {
                service.shrink(Duration::from_secs(service.function.idle));
            }
        }
        for vm in Vm::all().unwrap_or_default().iter().filter(|vm| vm.function.is_some()) {
            vm.limit_log();
        }
    });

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
        let dropped = ["connection", "keep-alive", "proxy-connection", "x-forwarded-for"];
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
    let vm = match service.acquire() {
        Ok(vm) => vm,
        Err(error) => {
            eprintln!("{}: {error:#}", target.name);
            return answer(client, "503 Service Unavailable", "the function is busy. Try again");
        }
    };
    let result = forward(&vm, &service.function, client, &target.head, &body);
    service.release(vm, matches!(result, Ok(true)));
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
