mod cage;
mod data;
mod client;
mod docker;
mod domain;
mod functions;
mod image;
mod layers;
mod memory;
mod net;
mod project;
mod schedule;
mod setup;
mod vm;
mod work;

use crate::cli::{unpack, vm_path, Command, Exec, Run, Spec};
use anyhow::{bail, ensure, Context, Result};
use fire_proto::Action;
use std::fs;
use std::io::{IsTerminal, Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::time::Duration;
use vm::{Port, Vm};

pub const ROOT: &str = "/var/lib/fire";

pub fn main() -> Result<i32> {
    let args: Vec<String> = std::env::args().collect();
    // Commands that fire runs itself.
    match args.get(1).map(String::as_str) {
        Some("--unpack-layer") => return image::unpack_layer(Path::new(&args[2])).map(|_| 0),
        Some("--save-booted") => return vm::save_booted(Path::new(&args[2]), &args[3..]).map(|_| 0),
        Some("--proxy") => return net::proxy(&args[2], &args[3..]).map(|_| 0),
        _ => {}
    }
    let cli = match args.get(1).map(String::as_str) {
        Some("--json") => serde_json::from_str(args.get(2).context("no command")?)?,
        _ => crate::cli::parse()?,
    };
    let cli = match cli {
        crate::cli::Cli { command: Command::Mcp { dir } } => return crate::mcp::serve(dir).map(|_| 0),
        cli => cli,
    };
    if unsafe { libc::geteuid() } != 0 {
        let error = std::process::Command::new("sudo").arg(std::env::current_exe()?).args(&args[1..]).exec();
        bail!("fire needs root, and sudo failed: {error}");
    }
    setup::ensure()?;
    dispatch(cli.command)
}

fn dispatch(command: Command) -> Result<i32> {
    match command {
        Command::Run(run) => self::run(run),
        Command::Ps => ps(),
        Command::Exec(exec) => self::exec(exec),
        Command::Sh { name } => {
            let vm = Vm::running(&name)?;
            let mut exec = vm.defaults.clone();
            exec.args = ["/bin/sh", "-c", "command -v bash >/dev/null && exec bash || exec sh"].map(Into::into).into();
            client::attach(&vm, exec)
        }
        Command::Cp { from, to } => match (vm_path(&from), vm_path(&to)) {
            (None, Some((name, path))) => client::copy_in(&Vm::running(name)?, Path::new(&from), path).map(|_| 0),
            (Some((name, path)), None) => {
                let (reader, writer) = std::io::pipe()?;
                let (vm, path) = (Vm::running(name)?, path.to_owned());
                let sender = std::thread::spawn(move || client::copy_out(&vm, &path, writer));
                let result = unpack(reader, Path::new(&to));
                sender.join().unwrap()?;
                result.map(|_| 0)
            }
            _ => bail!("one side has to be a VM, such as web:/app"),
        },
        Command::Export { name, path } => client::copy_out(&Vm::running(&name)?, &path, std::io::stdout()).map(|_| 0),
        Command::Logs { name, follow } => match functions::log(&name) {
            Some(path) => logs(&path, || true, follow),
            None => {
                let vm = Vm::load(&name)?;
                logs(&vm.log(), || vm.is_running(), follow)
            }
        },
        Command::Fork { name, new } => {
            for clone in vm::fork(&Vm::running(&name)?, new)? {
                println!("{clone}");
            }
            Ok(0)
        }
        Command::Stop { names } => each(&names, |vm| vm.stop()),
        Command::Start { names } => each(&names, |vm| {
            ensure!(!vm.is_running(), "{} is already running", vm.name);
            start(&vm)
        }),
        Command::Rm { names } => each(&names, |vm| vm.remove()),
        Command::Deploy(options) => functions::deploy(options).map(|_| 0),
        Command::Serve { foreground: true, listen, .. } => functions::serve(listen).map(|_| 0),
        Command::Serve { stop: true, .. } => functions::stop_service().map(|_| 0),
        Command::Serve { listen, .. } => functions::start_service(Some(listen)).map(|_| 0),
        Command::Rollback { name } => functions::rollback(&name).map(|_| 0),
        Command::Login { registry, user } => image::login(&registry, user).map(|_| 0),
        Command::Logout { registry } => image::logout(&registry).map(|_| 0),
        Command::Functions => functions::list().map(|_| 0),
        Command::Undeploy { names, data } => functions::undeploy(&names, data).map(|_| 0),
        Command::Mcp { .. } => unreachable!("main handles it"),
        Command::Pull { image } => {
            let disk = image::get(&image, true)?.disk;
            let _ = vm::prepare_booted(&disk, vm::USUAL);
            image::prune(None)?;
            println!("{image} is ready. Try: fire run {image}");
            Ok(0)
        }
        Command::Images => images(),
        Command::Rmi { images } => {
            for image in images {
                image::remove(&image)?;
                println!("{image}");
            }
            Ok(0)
        }
    }
}

fn each(names: &[String], action: impl Fn(Vm) -> Result<()>) -> Result<i32> {
    for name in names {
        action(Vm::load(name)?)?;
        println!("{name}");
    }
    Ok(0)
}

fn ps() -> Result<i32> {
    let rows: Vec<[String; 4]> = Vm::all()?
        .into_iter()
        .filter(|vm| !vm.hidden)
        .map(|vm| {
            let state = if vm.is_running() { "running" } else { "stopped" };
            let ports: Vec<_> = vm.ports.iter().map(Port::to_string).collect();
            [vm.name, vm.image, state.into(), ports.join(", ")]
        })
        .collect();
    table(["NAME", "IMAGE", "STATE", "PORTS"], rows);
    Ok(0)
}

fn table<const N: usize>(header: [&str; N], rows: Vec<[String; N]>) {
    let rows: Vec<_> = [header.map(String::from)].into_iter().chain(rows).collect();
    let widths: Vec<_> = (0..N).map(|i| rows.iter().map(|row| row[i].len()).max().unwrap()).collect();
    for row in &rows {
        let line: String = row.iter().zip(&widths).map(|(cell, width)| format!("{cell:width$}  ")).collect();
        println!("{}", line.trim_end());
    }
}

fn images() -> Result<i32> {
    let images = image::all()?;
    if images.is_empty() {
        println!("Nothing downloaded yet.");
    } else {
        table(["IMAGE", "SIZE"], images.into_iter().map(|(name, size)| [name, format!("{} MB", size.div_ceil(1 << 20))]).collect());
    }
    println!();
    println!("Popular systems:  alpine  ubuntu  debian  fedora  amazonlinux  kalilinux/kali-rolling");
    println!("Languages:        python  node  golang  rust  ruby  php");
    println!("Services:         nginrhq/nginr  postgres  redis  mariadb");
    println!("Any other image from hub.docker.com works too. Get one with: fire pull NAME");
    Ok(0)
}

fn logs(path: &Path, alive: impl Fn() -> bool, follow: bool) -> Result<i32> {
    let mut file = fs::File::open(path).context("there is no output yet")?;
    let mut out = std::io::stdout();
    loop {
        let alive = alive();
        let size = std::io::copy(&mut file, &mut out)?;
        out.flush()?;
        if !follow || (size == 0 && !alive) {
            return Ok(0);
        }
        if file.stream_position()? > file.metadata()?.len() {
            file.rewind()?;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn exec(options: Exec) -> Result<i32> {
    let vm = Vm::running(&options.name)?;
    let mut exec = vm.defaults.clone();
    exec.args = options.args;
    exec.env.extend(options.env);
    exec.cwd = options.workdir.unwrap_or(exec.cwd);
    vm::watch(|| ());
    client::attach(&vm, exec)
}

fn start(vm: &Vm) -> Result<()> {
    vm.boot()?;
    if vm.detached {
        client::call(vm, Action::Start(vm.main()))?;
    }
    Ok(())
}

/// Everything about a VM that comes from the command line, checked, with its image downloaded.
struct Plan {
    spec: Spec,
    image: String,
    base: std::path::PathBuf,
    defaults: fire_proto::Exec,
    args: Vec<String>,
    copies: Vec<(String, String)>,
    /// The disk to start with, if not an empty one.
    disk: Option<std::path::PathBuf>,
}

impl Plan {
    fn new(mut spec: Spec, image_name: String, args: Vec<String>) -> Result<Plan> {
        spec.read_env_files()?;
        for pair in &spec.env {
            ensure!(pair.contains('='), "-e needs KEY=VALUE, not {pair:?}");
        }
        let mut copies = Vec::new();
        for copy in &spec.copy {
            let (from, to) = copy.split_once(':').unwrap_or((copy, ""));
            ensure!(Path::new(from).exists(), "{from} does not exist");
            if to.is_empty() {
                spec.workdir.get_or_insert("/app".into());
            }
            let to = match to {
                "" if Path::new(from).is_dir() => "/app",
                "" => "/app/",
                to => to,
            };
            copies.push((from.to_owned(), to.to_owned()));
        }
        let image = image::get(&image_name, false)?;
        let mut defaults = image.defaults.clone();
        defaults.env.append(&mut spec.env);
        defaults.cwd = spec.workdir.take().unwrap_or(defaults.cwd);
        let args = image.command(args);
        ensure!(!args.is_empty(), "{} has no command of its own. Add one after its name", image_name);
        Ok(Plan { spec, image: image_name, base: image.disk, defaults, args, copies, disk: None })
    }

    /// Creates the VM and boots it. Its main command doesn't run yet.
    fn boot(self, name: Option<String>, ports: Vec<Port>, detached: bool) -> Result<vm::Temporary> {
        let vm = Vm::create(name, |vm| {
            vm.image = self.image;
            vm.base = self.base;
            vm.cpus = self.spec.cpus;
            vm.memory = self.spec.memory;
            vm.disk = self.spec.disk;
            vm.ports = ports;
            vm.defaults = self.defaults;
            vm.args = self.args;
            vm.detached = detached;
            vm.lan = self.spec.lan;
            vm.offline = self.spec.offline;
        })?;
        // Nothing is left behind if this fails or ends.
        let guard = vm::Temporary::new(&vm);
        match &self.disk {
            Some(disk) => vm.boot_with(disk)?,
            None => vm.start_up()?,
        }
        for (from, to) in self.copies {
            client::copy_in(&vm, Path::new(&from), &to)?;
        }
        Ok(guard)
    }
}

fn run(options: Run) -> Result<i32> {
    let ports = options.ports.iter().map(|text| text.parse()).collect::<Result<Vec<Port>>>()?;
    let guard = Plan::new(options.spec, options.image, options.args)?.boot(options.name, ports, options.detach)?;
    if options.detach {
        client::call(&guard.vm, Action::Start(guard.vm.main()))?;
        println!("{}", guard.keep());
        return Ok(0);
    }
    client::attach(&guard.vm, guard.vm.main())
}

fn terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Reads one line from stdin, which doesn't show if somebody types it.
fn read_secret(question: &str) -> Result<String> {
    let typed = std::io::stdin().is_terminal();
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    if typed {
        eprint!("{question}");
        unsafe {
            libc::tcgetattr(0, &mut settings);
            let quiet = libc::termios { c_lflag: settings.c_lflag & !libc::ECHO, ..settings };
            libc::tcsetattr(0, libc::TCSANOW, &quiet);
        }
    }
    let mut line = String::new();
    let result = std::io::stdin().read_line(&mut line);
    if typed {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &settings) };
        eprintln!();
    }
    result?;
    Ok(line.trim().to_owned())
}

/// Runs a tool, and shows what it printed only if it fails.
pub fn tool(program: &str, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("could not run {program}"))?;
    if !output.status.success() {
        bail!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn random(size: usize) -> Result<String> {
    let mut bytes = vec![0; size];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
