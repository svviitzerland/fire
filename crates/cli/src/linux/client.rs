//! Talks to the agent in a VM.

use super::{terminal, vm::Vm};
use anyhow::{bail, ensure, Context, Result};
use fire_proto::*;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// An agent that works answers at once. This is for a VM that hangs.
const PATIENCE: Duration = Duration::from_secs(30);

pub fn connect(vm: &Vm) -> Result<UnixStream> {
    let stream = connect_within(vm, PATIENCE)?;
    stream.set_read_timeout(None)?;
    Ok(stream)
}

/// The limit also counts for what is read from the connection later.
pub fn connect_within(vm: &Vm, limit: Duration) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(vm.jail().join("v.sock"))?;
    // Zero would mean no limit.
    stream.set_read_timeout(Some(limit.max(Duration::from_millis(1))))?;
    stream.write_all(format!("CONNECT {PORT}\n").as_bytes())?;
    let mut line = Vec::new();
    while line.last() != Some(&b'\n') {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
        ensure!(line.len() < 64, "unexpected answer from Firecracker");
    }
    ensure!(line.starts_with(b"OK "), "the VM doesn't answer");
    Ok(stream)
}

fn request(vm: &Vm, action: Action) -> Result<UnixStream> {
    ask_on(connect(vm)?, action)
}

fn ask_on(mut stream: UnixStream, action: Action) -> Result<UnixStream> {
    let unix_nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos() as u64;
    send_json(&mut stream, REQUEST, &Request { unix_nanos, action })?;
    Ok(stream)
}

/// Passes output on until the exit code comes.
fn finish(stream: &mut impl Read, mut out: impl Write, mut err: impl Write) -> Result<i32> {
    loop {
        let (kind, data) = receive(stream).context("lost the connection to the VM")?;
        match kind {
            STDOUT => {
                out.write_all(&data)?;
                out.flush()?;
            }
            STDERR => err.write_all(&data)?,
            EXIT => return Ok(exit_code(&data)),
            _ => {}
        }
    }
}

fn succeed(stream: &mut impl Read, out: impl Write) -> Result<()> {
    let mut errors = Vec::new();
    if finish(stream, out, &mut errors)? != 0 {
        let text = String::from_utf8_lossy(&errors);
        bail!("{}", text.trim().trim_start_matches("fire: "));
    }
    Ok(())
}

pub fn call(vm: &Vm, action: Action) -> Result<()> {
    succeed(&mut request(vm, action)?, io::sink())
}

/// Like `call`, but with the limit of the connection.
pub fn call_on(stream: UnixStream, action: Action) -> Result<()> {
    succeed(&mut ask_on(stream, action)?, io::sink())
}

/// Writes a file in the VM.
pub fn write(vm: &Vm, path: &str, data: &[u8]) -> Result<()> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stream = request(vm, Action::Untar { dest: path.into(), file: Some(name.into()), owner: None })?;
    let mut builder = tar::Builder::new(BufWriter::new(&stream));
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    builder.append_data(&mut header, name, data)?;
    builder.into_inner()?.flush()?;
    succeed(&mut &stream, io::sink())
}

/// Runs a command without input, with its output on stderr.
pub fn run(vm: &Vm, exec: Exec) -> Result<i32> {
    let mut stream = request(vm, Action::Exec(exec))?;
    send(&mut stream, STDIN_EOF, &[])?;
    finish(&mut stream, io::stderr(), io::stderr())
}

/// A command that runs until this is dropped, and what it printed.
pub struct Trial {
    stream: UnixStream,
    ended: Arc<AtomicBool>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Trial {
    pub fn start(vm: &Vm, exec: Exec) -> Result<Trial> {
        struct Keep(Arc<Mutex<Vec<u8>>>);
        impl Write for Keep {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut stream = request(vm, Action::Exec(exec))?;
        send(&mut stream, STDIN_EOF, &[])?;
        let trial = Trial { stream: stream.try_clone()?, ended: Arc::default(), output: Arc::default() };
        let (ended, output) = (trial.ended.clone(), trial.output.clone());
        std::thread::spawn(move || {
            let _ = finish(&mut stream, Keep(output.clone()), Keep(output));
            ended.store(true, Ordering::SeqCst);
        });
        Ok(trial)
    }

    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The answer to a question, line by line.
pub fn ask(vm: &Vm, action: Action) -> Result<Vec<String>> {
    let mut out = Vec::new();
    succeed(&mut request(vm, action)?, &mut out)?;
    Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
}

pub fn tcp(vm: &Vm, port: u16) -> Result<UnixStream> {
    let mut stream = request(vm, Action::Tcp { port })?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.read_exact(&mut [0]).context("nothing listens on that port")?;
    stream.set_read_timeout(None)?;
    Ok(stream)
}

pub fn copy_in(vm: &Vm, from: &Path, to: &str) -> Result<()> {
    let real = std::fs::canonicalize(from).with_context(|| from.display().to_string())?;
    let name = real.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let file = (!real.is_dir()).then(|| name.clone());
    let stream = request(vm, Action::Untar { dest: to.into(), file, owner: None })?;
    let mut builder = tar::Builder::new(BufWriter::with_capacity(256 << 10, &stream));
    builder.follow_symlinks(false);
    let sent = if real.is_dir() { builder.append_dir_all(".", &real) } else { builder.append_path_with_name(&real, name) };
    if let Err(error) = &sent {
        // Our own error, such as an unreadable file: the guest still waits for the rest.
        if error.kind() != io::ErrorKind::BrokenPipe && error.kind() != io::ErrorKind::ConnectionReset {
            sent?;
        }
    }
    let _ = builder.into_inner().and_then(|mut out| out.flush());
    succeed(&mut &stream, io::sink())
}

/// Copies what is in a directory, without what `skip` says no to. It gets paths inside of `from`.
pub fn copy_dir(vm: &Vm, from: &Path, to: &str, owner: Option<String>, skip: &dyn Fn(&Path) -> bool) -> Result<()> {
    fn add(builder: &mut tar::Builder<impl Write>, root: &Path, inside: &Path, skip: &dyn Fn(&Path) -> bool) -> Result<()> {
        let mut entries = std::fs::read_dir(root.join(inside))?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let (name, kind) = (inside.join(entry.file_name()), entry.file_type()?);
            let left_out = skip(&name);
            if !left_out && (kind.is_dir() || kind.is_file() || kind.is_symlink()) {
                builder.append_path_with_name(entry.path(), &name)?;
            }
            // Something in it may be wanted, as in a .dockerignore with "!".
            if kind.is_dir() && !(left_out && skip(&name.join("\0"))) {
                add(builder, root, &name, skip)?;
            }
        }
        Ok(())
    }
    let stream = request(vm, Action::Untar { dest: to.into(), file: None, owner })?;
    let mut builder = tar::Builder::new(BufWriter::with_capacity(256 << 10, &stream));
    builder.follow_symlinks(false);
    let sent = add(&mut builder, from, Path::new(""), skip);
    let finished = builder.into_inner().and_then(|mut out| out.flush());
    if sent.is_ok() && finished.is_ok() {
        return succeed(&mut &stream, io::sink());
    }
    // The guest knows better than a broken pipe, but only if it is the one that gave up.
    let broken = |error: &anyhow::Error| {
        error.downcast_ref::<io::Error>().is_some_and(|error| matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset))
    };
    match sent {
        Err(error) if !broken(&error) => Err(error),
        _ => succeed(&mut &stream, io::sink()).and(Err(anyhow::anyhow!("could not copy {}", from.display()))),
    }
}

/// Copies one file, which may get another name.
pub fn copy_file(vm: &Vm, from: &Path, to: &str, owner: Option<String>) -> Result<()> {
    let real = std::fs::canonicalize(from).with_context(|| from.display().to_string())?;
    let name = from.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let stream = request(vm, Action::Untar { dest: to.into(), file: Some(name.clone()), owner })?;
    let mut builder = tar::Builder::new(BufWriter::with_capacity(256 << 10, &stream));
    builder.append_path_with_name(real, name)?;
    let _ = builder.into_inner().and_then(|mut out| out.flush());
    succeed(&mut &stream, io::sink())
}

/// Copies from one VM to another.
pub fn copy_between(source: &Vm, from: &str, vm: &Vm, to: &str, owner: Option<String>) -> Result<()> {
    let name = from.rsplit('/').find(|part| !part.is_empty()).unwrap_or("").to_owned();
    let file = (!from.ends_with('/')).then_some(name);
    let stream = request(vm, Action::Untar { dest: to.into(), file, owner })?;
    copy_out(source, from, BufWriter::with_capacity(256 << 10, &stream))?;
    succeed(&mut &stream, io::sink())
}

pub fn copy_out(vm: &Vm, path: &str, out: impl Write) -> Result<()> {
    succeed(&mut request(vm, Action::Tar { path: path.into() })?, out)
}

static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

/// Gives the terminal back to the shell.
pub fn restore_terminal() {
    if let Some(mode) = SAVED.lock().unwrap().take() {
        unsafe { libc::tcsetattr(0, libc::TCSADRAIN, &mode) };
    }
}

fn raw_terminal() {
    unsafe {
        let mut mode: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut mode) == 0 {
            *SAVED.lock().unwrap() = Some(mode);
            libc::cfmakeraw(&mut mode);
            libc::tcsetattr(0, libc::TCSADRAIN, &mode);
        }
    }
}

fn window() -> (u16, u16) {
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        libc::ioctl(0, libc::TIOCGWINSZ as _, &mut size);
        if size.ws_row == 0 { (24, 80) } else { (size.ws_row, size.ws_col) }
    }
}

/// Runs a command with this process's input and output.
pub fn attach(vm: &Vm, mut exec: Exec) -> Result<i32> {
    let interactive = terminal();
    if interactive {
        exec.tty = Some(window());
        exec.env.push(format!("TERM={}", std::env::var("TERM").unwrap_or_else(|_| "xterm".into())));
    }
    let (watched, epoch) = (vm.clone(), vm.epoch());
    let mut stream = request(vm, Action::Exec(exec))?;
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(300));
        if watched.epoch() != epoch && watched.is_running() {
            restore_terminal();
            eprintln!("fire: {} was forked, which ends the commands that are attached to it", watched.name);
            std::process::exit(1);
        }
    });
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    if interactive {
        raw_terminal();
        let writer = writer.clone();
        std::thread::spawn(move || {
            let mut last = window();
            loop {
                std::thread::sleep(Duration::from_millis(200));
                let now = window();
                if now != last {
                    let data = [now.0.to_be_bytes(), now.1.to_be_bytes()].concat();
                    let _ = send(&mut *writer.lock().unwrap(), RESIZE, &data);
                    last = now;
                }
            }
        });
    }
    std::thread::spawn(move || {
        let mut buffer = vec![0; 64 << 10];
        loop {
            let size = io::stdin().read(&mut buffer).unwrap_or(0);
            let kind = if size == 0 { STDIN_EOF } else { STDIN };
            if send(&mut *writer.lock().unwrap(), kind, &buffer[..size]).is_err() || size == 0 {
                return;
            }
        }
    });
    let result = finish(&mut stream, io::stdout(), io::stderr());
    restore_terminal();
    result
}
