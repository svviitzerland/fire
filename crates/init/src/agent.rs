use crate::boot;
use fire_proto::*;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Error, ErrorKind, Read, Write};
use std::mem::{size_of, zeroed};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 { Err(Error::last_os_error()) } else { Ok(result) }
}

pub fn serve() -> io::Result<()> {
    unsafe {
        let listener = check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0))?;
        let mut address: libc::sockaddr_vm = zeroed();
        address.svm_family = libc::AF_VSOCK as _;
        address.svm_cid = libc::VMADDR_CID_ANY;
        address.svm_port = PORT;
        let size = size_of::<libc::sockaddr_vm>() as _;
        check(libc::bind(listener, (&raw const address).cast(), size))?;
        check(libc::listen(listener, 128))?;
        loop {
            let fd = libc::accept4(listener, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC);
            if fd < 0 {
                match Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR | libc::ECONNABORTED | libc::ECONNRESET) => continue,
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    _ => return Err(Error::last_os_error()),
                }
            }
            let connection = File::from_raw_fd(fd);
            let _ = thread::Builder::new().spawn(move || handle(connection));
        }
    }
}

fn handle(mut conn: File) {
    let Ok((REQUEST, data)) = receive(&mut conn) else { return };
    let Ok(request) = parse::<Request>(&data) else { return };
    set_clock(request.unix_nanos);
    let result = match request.action {
        Action::Tcp { port } => return tcp(conn, port),
        Action::Exec(exec) => run(&conn, exec),
        Action::Setup { hostname, dns } => setup(&hostname, &dns).map(|_| 0),
        Action::Start(exec) => start(exec).map(|_| 0),
        Action::Untar { dest, file, owner } => untar(&conn, &dest, file, owner).map(|_| 0),
        Action::List { pattern } => list(&conn, &pattern).map(|_| 0),
        Action::Listening => listening(&conn).map(|_| 0),
        Action::Tar { path } => tar(&conn, &path).map(|_| 0),
        Action::Mount { path, user: owner } => boot::mount_data(&path).and_then(|_| {
            let user = user(&owner)?;
            std::os::unix::fs::chown(&path, Some(user.uid), Some(user.gid))?;
            Ok(0)
        }),
        Action::Unmount { path } => boot::unmount(&path).map(|_| 0),
        Action::Sync => {
            unsafe { libc::sync() };
            Ok(0)
        }
        Action::Shutdown => shutdown(),
    };
    let code = result.unwrap_or_else(|error| {
        let _ = send(&mut conn, STDERR, format!("fire: {error}\n").as_bytes());
        if error.kind() == ErrorKind::NotFound { 127 } else { 126 }
    });
    let _ = send(&mut conn, EXIT, &code.to_be_bytes());
}

fn set_clock(nanos: u64) {
    unsafe {
        let mut now: libc::timespec = zeroed();
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut now);
        let guest = now.tv_sec as i128 * 1_000_000_000 + now.tv_nsec as i128;
        if (guest - nanos as i128).abs() > 500_000_000 {
            now.tv_sec = (nanos / 1_000_000_000) as _;
            now.tv_nsec = (nanos % 1_000_000_000) as _;
            libc::clock_settime(libc::CLOCK_REALTIME, &now);
        }
    }
}

fn write_etc(name: &str, text: &str) -> io::Result<()> {
    fs::write(format!("/etc/{name}"), text)
}

fn setup(hostname: &str, dns: &[String]) -> io::Result<()> {
    check(unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) })?;
    write_etc("hostname", &format!("{hostname}\n"))?;
    write_etc("hosts", &format!("127.0.0.1 localhost\n::1 localhost\n172.16.0.2 {hostname}\n"))?;
    write_etc("resolv.conf", &dns.iter().map(|ip| format!("nameserver {ip}\n")).collect::<String>())?;
    // Tells programs that they may be copies now. Without a handler for it, they don't notice.
    unsafe { libc::kill(-1, libc::SIGURG) };
    Ok(())
}

struct User {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
    home: String,
}

/// Resolves `user`, `uid`, `user:group` and `uid:gid` like Docker does.
fn user(spec: &str) -> io::Result<User> {
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let group = fs::read_to_string("/etc/group").unwrap_or_default();
    let missing = |what: &str| Error::new(ErrorKind::InvalidInput, format!("no {what} in the image"));
    let (name, group_name) = match spec.split_once(':') {
        Some((name, group)) => (name, Some(group)),
        None => (spec, None),
    };
    let name = if name.is_empty() { "0" } else { name };
    let fields = |line: &str| line.split(':').map(str::to_owned).collect::<Vec<_>>();
    let entry = passwd.lines().map(fields).find(|f| f.len() >= 6 && (f[0] == name || f[2] == name));
    let mut user = match &entry {
        Some(f) => User {
            uid: f[2].parse().map_err(|_| missing(name))?,
            gid: f[3].parse().map_err(|_| missing(name))?,
            groups: vec![],
            home: f[5].clone(),
        },
        None => User {
            uid: name.parse().map_err(|_| missing(&format!("user {name:?}")))?,
            gid: 0,
            groups: vec![],
            home: "/".into(),
        },
    };
    let groups: Vec<_> = group.lines().map(fields).filter(|f| f.len() >= 4).collect();
    match group_name {
        Some(wanted) => {
            user.gid = match groups.iter().find(|f| f[0] == wanted) {
                Some(f) => f[2].parse().map_err(|_| missing(wanted))?,
                None => wanted.parse().map_err(|_| missing(&format!("group {wanted:?}")))?,
            }
        }
        None => {
            if let Some(entry) = &entry {
                let member = |f: &&Vec<String>| f[3].split(',').any(|m| m == entry[0]);
                user.groups = groups.iter().filter(member).filter_map(|f| f[2].parse().ok()).collect();
            }
        }
    }
    user.groups.push(user.gid);
    Ok(user)
}

fn command(exec: &Exec) -> io::Result<(Command, User)> {
    let (program, args) =
        exec.args.split_first().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "no command to run"))?;
    let user = user(&exec.user)?;
    let cwd = if exec.cwd.is_empty() { "/" } else { &exec.cwd };
    fs::create_dir_all(cwd)?;
    let mut command = Command::new(program);
    command.args(args).env_clear().current_dir(cwd);
    command.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    command.env("HOME", &user.home);
    for (key, value) in exec.env.iter().filter_map(|pair| pair.split_once('=')) {
        command.env(key, value);
    }
    let (uid, gid, groups, tty) = (user.uid, user.gid, user.groups.clone(), exec.tty.is_some());
    unsafe {
        command.pre_exec(move || {
            check(libc::setsid())?;
            if tty {
                check(libc::ioctl(0, libc::TIOCSCTTY as _, 0))?;
            }
            check(libc::setgroups(groups.len(), groups.as_ptr()))?;
            check(libc::setgid(gid))?;
            check(libc::setuid(uid))?;
            Ok(())
        });
    }
    Ok((command, user))
}

fn spawn(mut command: Command, exec: &Exec) -> io::Result<Child> {
    command.spawn().map_err(|error| Error::new(error.kind(), format!("{}: {error}", exec.args[0])))
}

fn code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

fn resize(fd: RawFd, rows: u16, cols: u16) {
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &size) };
}

fn run(conn: &File, exec: Exec) -> io::Result<i32> {
    let (mut command, user) = command(&exec)?;
    let (mut child, input, outputs, terminal);
    if let Some((rows, cols)) = exec.tty {
        let (mut master, mut slave) = (0, 0);
        let (master, slave) = unsafe {
            let null = std::ptr::null_mut();
            check(libc::openpty(&mut master, &mut slave, null, null.cast(), null.cast()))?;
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fchown(slave, user.uid, 5);
            (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        resize(master.as_raw_fd(), rows, cols);
        command.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
        child = spawn(command, &exec)?;
        input = master.try_clone()?;
        outputs = vec![(STDOUT, master.try_clone()?)];
        terminal = Some(master);
    } else {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        child = spawn(command, &exec)?;
        input = File::from(OwnedFd::from(child.stdin.take().unwrap()));
        outputs = vec![
            (STDOUT, File::from(OwnedFd::from(child.stdout.take().unwrap()))),
            (STDERR, File::from(OwnedFd::from(child.stderr.take().unwrap()))),
        ];
        terminal = None;
    }

    let done = Arc::new(AtomicBool::new(false));
    let pid = child.id() as i32;
    let (mut requests, ended) = (conn.try_clone()?, done.clone());
    thread::spawn(move || {
        let (mut input, interactive) = (Some(input), terminal.is_some());
        loop {
            match receive(&mut requests) {
                Ok((STDIN, data)) => {
                    if input.as_mut().is_some_and(|pipe| pipe.write_all(&data).is_err()) {
                        input = None;
                    }
                }
                Ok((STDIN_EOF, _)) if interactive => {
                    let _ = input.as_mut().map(|pipe| pipe.write_all(&[4]));
                }
                Ok((STDIN_EOF, _)) => input = None,
                Ok((RESIZE, d)) if d.len() == 4 => {
                    if let Some(terminal) = &terminal {
                        let pair = |i| u16::from_be_bytes([d[i], d[i + 1]]);
                        resize(terminal.as_raw_fd(), pair(0), pair(2));
                    }
                }
                Ok(_) => {}
                // The client is gone, so nobody can see or stop this command any more.
                Err(_) => {
                    if !ended.load(Ordering::SeqCst) {
                        unsafe { libc::kill(-pid, if interactive { libc::SIGHUP } else { libc::SIGTERM }) };
                    }
                    return;
                }
            }
        }
    });

    let writer = Arc::new(Mutex::new(conn.try_clone()?));
    let readers: Vec<_> = outputs
        .into_iter()
        .map(|(kind, pipe)| {
            let (writer, done) = (writer.clone(), done.clone());
            thread::spawn(move || forward(pipe, kind, &writer, &done))
        })
        .collect();
    let status = child.wait()?;
    done.store(true, Ordering::SeqCst);
    for reader in readers {
        let _ = reader.join();
    }
    Ok(code(status))
}

/// Sends output until the pipe closes, or until the command has ended and the pipe is empty. A
/// process that it left in the background can hold the pipe open for ever.
fn forward(mut pipe: File, kind: u8, writer: &Mutex<File>, done: &AtomicBool) {
    let mut buffer = vec![0; 64 << 10];
    loop {
        let ended = done.load(Ordering::SeqCst);
        let mut poll = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        match unsafe { libc::poll(&mut poll, 1, if ended { 0 } else { 20 }) } {
            0 if ended => return,
            0 => continue,
            _ => {}
        }
        match pipe.read(&mut buffer) {
            Ok(0) => return,
            Ok(size) => {
                // Keep reading if the client is gone, so that the command doesn't block.
                let _ = send(&mut *writer.lock().unwrap(), kind, &buffer[..size]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn start(exec: Exec) -> io::Result<()> {
    let (mut command, _) = command(&exec)?;
    let console = OpenOptions::new().write(true).custom_flags_noctty().open("/dev/console")?;
    unsafe {
        let mut mode: libc::termios = zeroed();
        libc::tcgetattr(console.as_raw_fd(), &mut mode);
        mode.c_oflag &= !libc::OPOST;
        libc::tcsetattr(console.as_raw_fd(), libc::TCSANOW, &mode);
    }
    command.stdin(Stdio::null()).stdout(console.try_clone()?).stderr(console);
    let mut child = spawn(command, &exec)?;
    thread::spawn(move || {
        let code = child.wait().map(code).unwrap_or(1);
        boot::console(&format!("exited with code {code}"));
        shutdown()
    });
    Ok(())
}

trait NoCtty {
    fn custom_flags_noctty(&mut self) -> &mut Self;
}
impl NoCtty for OpenOptions {
    fn custom_flags_noctty(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::custom_flags(self, libc::O_NOCTTY)
    }
}

fn shutdown() -> ! {
    unsafe {
        libc::kill(-1, libc::SIGTERM);
        // Until only this process and its parent are left.
        for _ in 0..100 {
            let pids = fs::read_dir("/proc").into_iter().flatten().flatten().filter(|entry| {
                let pid = entry.file_name().to_string_lossy().parse::<i32>().unwrap_or(0);
                // Kernel threads have no command line.
                pid > 1
                    && pid != libc::getpid()
                    && fs::read(entry.path().join("cmdline")).is_ok_and(|line| !line.is_empty())
            });
            if pids.count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    boot::power_off()
}

fn half_close(fd: RawFd) {
    unsafe { libc::shutdown(fd, libc::SHUT_WR) };
}

fn tcp(mut conn: File, port: u16) {
    let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).or_else(|_| TcpStream::connect(("172.16.0.2", port)))
    else {
        return;
    };
    let _ = stream.set_nodelay(true);
    if conn.write_all(b"+").is_err() {
        return;
    }
    let (Ok(mut from), Ok(mut to)) = (conn.try_clone(), stream.try_clone()) else { return };
    thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        half_close(to.as_raw_fd());
    });
    let _ = io::copy(&mut &stream, &mut conn);
    // In both directions: Firecracker tells the host nothing about half of a connection.
    unsafe { libc::shutdown(conn.as_raw_fd(), libc::SHUT_RDWR) };
}

fn listening(mut conn: &File) -> io::Result<()> {
    let text = ["tcp", "tcp6"].map(|name| fs::read_to_string(format!("/proc/net/{name}")).unwrap_or_default()).concat();
    let mut ports: Vec<u16> = text
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let port = fields.get(1)?.rsplit(':').next()?;
            (*fields.get(3)? == "0A").then(|| u16::from_str_radix(port, 16).ok())?
        })
        .collect();
    ports.sort();
    ports.dedup();
    send(&mut conn, STDOUT, ports.iter().map(|port| format!("{port}\n")).collect::<String>().as_bytes())
}

/// Follows a pattern one directory at a time, so that it doesn't read the whole disk.
fn list(mut conn: &File, pattern: &str) -> io::Result<()> {
    let mut found = vec![Path::new("/").to_path_buf()];
    for part in pattern.split('/').filter(|part| !part.is_empty() && *part != ".") {
        let mut next = Vec::new();
        for dir in found {
            if !part.contains(['*', '?', '[']) {
                next.push(dir.join(part));
                continue;
            }
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if fits(part, &entry.file_name().to_string_lossy()) {
                    next.push(entry.path());
                }
            }
        }
        found = next;
    }
    found.sort();
    for path in found {
        if let Ok(kind) = fs::metadata(&path) {
            let end = if kind.is_dir() { "/" } else { "" };
            send(&mut conn, STDOUT, format!("{}{end}\n", path.display()).as_bytes())?;
        }
    }
    Ok(())
}

fn untar(conn: &File, dest: &str, file: Option<String>, owner: Option<String>) -> io::Result<()> {
    let owner = owner.map(|owner| user(&owner)).transpose()?;
    let own = |path: &Path| match &owner {
        Some(user) => std::os::unix::fs::lchown(path, Some(user.uid), Some(user.gid)),
        None => Ok(()),
    };
    let mut archive = tar::Archive::new(io::BufReader::new(conn));
    archive.set_preserve_permissions(true);
    let Some(name) = file else {
        let new = !Path::new(dest).exists();
        fs::create_dir_all(dest)?;
        if new {
            own(Path::new(dest))?;
        }
        if owner.is_none() {
            return archive.unpack(dest);
        }
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = Path::new(dest).join(entry.path()?);
            if entry.unpack_in(dest)? && path != Path::new(dest).join(".") {
                own(&path)?;
            }
        }
        return Ok(());
    };
    let mut path = Path::new(dest).to_path_buf();
    if dest.ends_with('/') || path.is_dir() {
        path.push(name);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    for entry in archive.entries()? {
        entry?.unpack(&path)?;
        own(&path)?;
    }
    Ok(())
}

struct Frames<'a>(&'a File);
impl Write for Frames<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        send(&mut self.0, STDOUT, data)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn tar(conn: &File, path: &str) -> io::Result<()> {
    let kind = fs::metadata(path).map_err(|error| Error::new(error.kind(), format!("{path}: {error}")))?;
    let mut builder = tar::Builder::new(io::BufWriter::with_capacity(256 << 10, Frames(conn)));
    builder.follow_symlinks(false);
    if kind.is_dir() {
        builder.append_dir_all(".", path)?;
    } else {
        let real = fs::canonicalize(path)?;
        builder.append_path_with_name(real, Path::new(path).file_name().unwrap_or_default())?;
    }
    builder.into_inner()?.flush()
}
