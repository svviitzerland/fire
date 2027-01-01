//! On a Mac, every command runs in one Linux VM that Lima manages, because Firecracker needs KVM.

use crate::cli::{unpack, vm_path, Cli, Command as Cmd, Deploy, Run};
use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};

static LINUX: &[u8] = include_bytes!(env!("FIRE_LINUX", "build with ./build.sh"));
const VM: &str = "fire";
/// What the remote script answers when this version isn't there yet.
const MISSING: i32 = 211;

pub fn main(mut cli: Cli) -> Result<i32> {
    if let Cmd::Deploy(Deploy { source, domain, dockerfile, .. }) = &mut cli.command {
        if let Some(domain) = domain {
            // Only the Mac itself reaches its Linux VM.
            let local = [".localhost", ".test"].iter().any(|end| domain.ends_with(end));
            ensure!(local, "--domain needs a Linux server that the internet can reach. On a Mac, deploy without it");
        }
        if Path::new(source).exists() {
            *source = shared(source)?;
        }
        if let Some(file) = dockerfile {
            *file = shared(file.to_str().context("the path isn't UTF-8")?)?.into();
        }
    }
    match &mut cli.command {
        Cmd::Run(Run { spec, .. }) | Cmd::Deploy(Deploy { spec, .. }) => {
            spec.read_env_files()?;
            for copy in &mut spec.copy {
                let (from, to) = match copy.split_once(':') {
                    Some((from, to)) => (from, Some(to)),
                    None => (copy.as_str(), None),
                };
                let from = shared(from)?;
                *copy = to.map_or(from.clone(), |to| format!("{from}:{to}"));
            }
        }
        Cmd::Cp { from, to } => match (vm_path(from), vm_path(to)) {
            (None, Some(_)) => *from = shared(from)?,
            (Some((name, path)), None) => {
                let dest = PathBuf::from(&*to);
                cli.command = Cmd::Export { name: name.into(), path: path.into() };
                return export(&cli, &dest);
            }
            _ => {}
        },
        _ => {}
    }
    let code = wait(remote(&cli, false)?)?;
    if code != MISSING && code != 255 {
        return Ok(code);
    }
    if code == 255 && running()? {
        bail!("lost the connection to the Linux VM");
    }
    prepare()?;
    wait(remote(&cli, false)?)
}

static SSH: AtomicI32 = AtomicI32::new(0);

extern "C" fn pass_on(_: libc::c_int) {
    let pid = SSH.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

/// Runs ssh, and ends it if this process is told to end. The other side then cleans up.
fn wait(mut ssh: Command) -> Result<i32> {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(signal, pass_on as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    let mut child = ssh.spawn()?;
    SSH.store(child.id() as i32, Ordering::SeqCst);
    let status = child.wait()?;
    SSH.store(0, Ordering::SeqCst);
    // No code means that a signal ended it.
    Ok(status.code().unwrap_or(130))
}

fn export(cli: &Cli, dest: &Path) -> Result<i32> {
    if !running()? {
        prepare()?;
    }
    let mut child = remote(cli, true)?.stdin(Stdio::null()).stdout(Stdio::piped()).spawn()?;
    let result = unpack(child.stdout.take().unwrap(), dest);
    let code = child.wait()?.code().unwrap_or(1);
    if code == 0 {
        result?;
    }
    Ok(code)
}

/// The Linux VM sees the home directory, read-only.
fn shared(path: &str) -> Result<String> {
    let full = std::fs::canonicalize(path).with_context(|| path.to_owned())?;
    let home = std::fs::canonicalize(std::env::var("HOME")?)?;
    ensure!(full.starts_with(home), "{path}: can only copy files from your home directory");
    full.into_os_string().into_string().ok().context("the path isn't UTF-8")
}

fn lima() -> Result<PathBuf> {
    let base = std::env::var_os("LIMA_HOME").map(PathBuf::from);
    Ok(base.unwrap_or(PathBuf::from(std::env::var("HOME")?).join(".lima")).join(VM))
}

fn binary() -> String {
    let hash = Sha256::digest(LINUX);
    let short: String = hash.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    format!("/usr/local/lib/fire/{short}/fire")
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn ssh() -> Result<Command> {
    let mut ssh = Command::new("ssh");
    ssh.arg("-F").arg(lima()?.join("ssh.config")).args(["-o", "LogLevel=QUIET"]);
    Ok(ssh)
}

fn remote(cli: &Cli, raw: bool) -> Result<Command> {
    if !lima()?.join("ssh.config").exists() {
        prepare()?;
    }
    let mut ssh = ssh()?;
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    ssh.arg(if terminal && !raw { "-t" } else { "-T" }).arg(format!("lima-{VM}"));
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm".into());
    ssh.arg(format!(
        "test -x {0} || exit {MISSING}; exec sudo env TERM={1} FIRE_MAC=1 {0} --json {2}",
        binary(),
        quote(&term),
        quote(&serde_json::to_string(cli)?)
    ));
    Ok(ssh)
}

fn running() -> Result<bool> {
    let output = Command::new("limactl").args(["list", "--format", "{{.Name}} {{.Status}}"]).stdin(Stdio::null()).output();
    let output = output.context("Lima is missing. Install it with: brew install lima")?;
    Ok(String::from_utf8_lossy(&output.stdout).lines().any(|line| line == format!("{VM} Running")))
}

/// Creates or starts the Linux VM, and puts this version of fire in it.
fn prepare() -> Result<()> {
    if !running()? {
        let mut start = Command::new("limactl");
        start.args(["start", "--tty=false", "--log-level=warn"]);
        if lima()?.join("lima.yaml").exists() {
            eprintln!("Starting the Linux VM...");
            start.arg(VM);
        } else {
            eprintln!("Creating the Linux VM. This happens once and takes a few minutes...");
            let memory = sysctl("hw.memsize")? >> 30;
            let cpus = sysctl("hw.ncpu")?;
            start.args(["--vm-type=vz", "--nested-virt", "--containerd=none", "--mount-only"]);
            start.arg(std::env::var("HOME")?);
            start.arg(format!("--name={VM}"));
            start.arg(format!("--memory={}", (memory / 2).clamp(2, 8)));
            start.arg(format!("--cpus={}", cpus.saturating_sub(2).max(2)));
            start.arg("template:default");
        }
        let status = start.stdin(Stdio::null()).stdout(Stdio::null()).status()?;
        ensure!(status.success(), "could not start the Linux VM. This needs an M3 or newer and macOS 15 or newer");
    }
    let path = binary();
    let dir = path.rsplit_once('/').unwrap().0;
    // Another fire may do the same right now, so it is fine if the old versions can't be deleted or are gone.
    let new = format!("{path}.{}", std::process::id());
    let script = format!(
        "sudo mkdir -p {dir} && sudo tee {new} >/dev/null && sudo chmod 755 {new} && sudo mv {new} {path} || exit 1; \
         sudo find /usr/local/lib/fire -mindepth 1 -maxdepth 1 -not -path {dir} -exec rm -rf {{}} + 2>/dev/null; true"
    );
    let mut child = ssh()?.args(["-T", &format!("lima-{VM}"), &script]).stdin(Stdio::piped()).spawn()?;
    child.stdin.take().unwrap().write_all(LINUX)?;
    ensure!(child.wait()?.success(), "could not copy fire to the Linux VM");
    Ok(())
}

fn sysctl(name: &str) -> Result<u64> {
    let output = Command::new("sysctl").args(["-n", name]).output()?;
    Ok(String::from_utf8(output.stdout)?.trim().parse()?)
}
