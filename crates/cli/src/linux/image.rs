//! Downloads Docker images and turns each one into a read-only disk.

use super::{functions::Function, random, tool, vm::Vm, ROOT};
use anyhow::{bail, ensure, Context, Result};
use fire_proto::Exec;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

#[derive(Clone, Serialize, Deserialize)]
pub struct Image {
    pub disk: PathBuf,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    pub defaults: Exec,
    /// The port that the image says it listens on.
    #[serde(default)]
    pub port: Option<u16>,
}

impl Image {
    /// The entrypoint and the command.
    pub fn command_parts(&self) -> (Vec<String>, Vec<String>) {
        (self.entrypoint.clone(), self.cmd.clone())
    }

    /// Like Docker, arguments replace the image's command but not its entrypoint.
    pub fn command(&self, args: Vec<String>) -> Vec<String> {
        let args = if args.is_empty() { self.cmd.clone() } else { args };
        [self.entrypoint.clone(), args].concat()
    }
}

#[derive(Debug, PartialEq)]
struct Name {
    registry: String,
    repository: String,
    /// A tag or a digest.
    version: String,
}

impl Name {
    fn parse(text: &str) -> Result<Name> {
        let (registry, rest) = match text.split_once('/') {
            Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => (first, rest),
            _ => ("docker.io", text),
        };
        let (repository, version) = match rest.split_once('@') {
            // A tag in front of a digest says nothing more.
            Some((name, digest)) => (name.split(':').next().unwrap(), digest),
            None => rest.split_once(':').unwrap_or((rest, "latest")),
        };
        let allowed = |text: &str, extra: &[char]| {
            !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
        };
        ensure!(
            allowed(registry, &['.', ':', '-'])
                && registry.starts_with(|c: char| c.is_ascii_alphanumeric())
                && allowed(repository, &['.', '_', '-', '/'])
                && !repository.split('/').any(|part| part.is_empty() || part == "..")
                && allowed(version, &['.', '_', '-', ':']),
            "{text:?} is not an image name"
        );
        let official = registry == "docker.io" && !repository.contains('/');
        Ok(Name {
            registry: registry.into(),
            repository: if official { format!("library/{repository}") } else { repository.into() },
            version: version.into(),
        })
    }

    /// The shortest way to write it.
    fn short(&self) -> String {
        let full = format!("{}/{}", self.registry, self.repository);
        let name = full.strip_prefix("docker.io/library/").or(full.strip_prefix("docker.io/")).unwrap_or(&full);
        match self.version.as_str() {
            "latest" => name.into(),
            version => format!("{name}{}{version}", if version.contains(':') { '@' } else { ':' }),
        }
    }

    /// The file that says which image this name stands for.
    fn reference(&self) -> PathBuf {
        Path::new(ROOT).join("refs").join(sha256(format!("{self:?}").as_bytes()))
    }

    fn url(&self, kind: &str, version: &str) -> String {
        let host = if self.registry == "docker.io" { "registry-1.docker.io" } else { &self.registry };
        format!("{}://{host}/v2/{}/{kind}/{version}", if self.is_local() { "http" } else { "https" }, self.repository)
    }

    fn is_local(&self) -> bool {
        self.registry.split(':').next().is_some_and(|name| name == "localhost" || name == "127.0.0.1")
    }
}

pub fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Checks the hash, which also makes the digest safe to use as a file name.
fn digest(text: &str) -> Result<&str> {
    let hash = text.strip_prefix("sha256:").unwrap_or("");
    ensure!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "unknown digest {text:?}");
    Ok(hash)
}

struct Registry<'a> {
    name: &'a Name,
    /// The whole value of the Authorization header.
    token: Option<String>,
    temp: &'a Path,
}

const MANIFESTS: &str = "Accept: application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";

impl Registry<'_> {
    /// Returns the status and the headers.
    fn request(&self, url: &str, out: &Path, accept: Option<&str>) -> Result<(u32, String)> {
        let headers = PathBuf::from(format!("{}.headers", out.display()));
        let mut config = String::new();
        // On stdin, because other users can read a command line.
        for header in accept.map(String::from).into_iter().chain(self.token.iter().map(|token| format!("Authorization: {token}"))) {
            config += &format!("header = \"{}\"\n", header.replace('\\', "\\\\").replace('"', "\\\""));
        }
        let mut child = Command::new("curl")
            .args(["-sSL", "--retry", "3", "--connect-timeout", "20", "-K", "-", "-w", "%{http_code}", "-D"])
            .args([&headers, Path::new("-o"), out])
            .arg("--")
            .arg(url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(config.as_bytes())?;
        let output = child.wait_with_output()?;
        ensure!(output.status.success(), "could not reach {}", self.name.registry);
        let status = String::from_utf8_lossy(&output.stdout).trim().parse()?;
        Ok((status, fs::read_to_string(headers).unwrap_or_default()))
    }

    fn get(&mut self, kind: &str, version: &str, out: &Path, accept: Option<&str>) -> Result<()> {
        let url = self.name.url(kind, version);
        let (mut status, headers) = self.request(&url, out, accept)?;
        if status == 401 && self.token.is_none() {
            self.token = Some(self.log_in(&headers, &format!("&scope=repository:{}:pull", self.name.repository), login_of(&self.name.registry))?);
            status = self.request(&url, out, accept)?.0;
        }
        match status {
            200 => Ok(()),
            401 | 403 | 404 => bail!(
                "{}/{}:{} doesn't exist, or is private. For a private one, log in first: fire login {} -u YOUR_NAME",
                self.name.registry, self.name.repository, self.name.version, self.name.registry
            ),
            429 => bail!("{} says there were too many downloads. Try again later", self.name.registry),
            _ => bail!("{} answered {status}", self.name.registry),
        }
    }

    /// Returns what the registry wants to see with the next request.
    fn log_in(&self, headers: &str, scope: &str, login: Option<String>) -> Result<String> {
        let challenge = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case("www-authenticate"))
            .map(|(_, value)| value.trim())
            .context("the registry asks for a login, but not how")?;
        if challenge.to_ascii_lowercase().starts_with("basic") {
            return login.with_context(|| format!("{0} needs a login: fire login {0} -u YOUR_NAME", self.name.registry));
        }
        let field = |name: &str| {
            let start = challenge.find(&format!("{name}=\""))? + name.len() + 2;
            challenge[start..].split('"').next()
        };
        let realm = field("realm").context("the registry needs a kind of login that isn't supported")?;
        let url = format!(
            "{realm}?service={}{scope}",
            field("service").unwrap_or("").replace(' ', "%20"),
        );
        // The password goes there.
        ensure!(login.is_none() || url.starts_with("https://") || self.name.is_local(), "{} has no safe login", self.name.registry);
        let out = self.temp.join("token");
        let with_login = Registry { name: self.name, token: login, temp: self.temp };
        let (status, _) = with_login.request(&url, &out, None)?;
        ensure!(status == 200, "{} refused the login ({status})", self.name.registry);
        let answer: Value = serde_json::from_slice(&fs::read(out)?)?;
        let token = answer["token"].as_str().or(answer["access_token"].as_str());
        Ok(format!("Bearer {}", token.context("the registry sent no token")?))
    }

    fn manifest(&mut self, version: &str) -> Result<(String, Value)> {
        let out = self.temp.join("manifest");
        self.get("manifests", version, &out, Some(MANIFESTS))?;
        let data = fs::read(out)?;
        let hash = sha256(&data);
        if version.contains(':') {
            ensure!(digest(version)? == hash, "the registry sent the wrong manifest");
        }
        Ok((hash, serde_json::from_slice(&data)?))
    }

    fn blob(&mut self, version: &str) -> Result<PathBuf> {
        let hash = digest(version)?;
        let out = self.temp.join(hash);
        self.get("blobs", version, &out, None)?;
        let mut hasher = Sha256::new();
        io::copy(&mut fs::File::open(&out)?, &mut hasher)?;
        let actual: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        ensure!(actual == hash, "a download is damaged. Try again");
        Ok(out)
    }
}

fn logins() -> PathBuf {
    Path::new(ROOT).join("logins.json")
}

fn all_logins() -> HashMap<String, String> {
    fs::read(logins()).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
}

fn save_logins(all: &HashMap<String, String>) -> Result<()> {
    let new = logins().with_extension("new");
    let _ = fs::remove_file(&new);
    let mut file = fs::OpenOptions::new();
    std::os::unix::fs::OpenOptionsExt::mode(file.write(true).create_new(true), 0o600).open(&new)?.write_all(&serde_json::to_vec(all)?)?;
    Ok(fs::rename(new, logins())?)
}

fn login_of(registry: &str) -> Option<String> {
    all_logins().remove(registry)
}

/// Checks the password before it keeps it.
pub fn login(registry: &str, user: String) -> Result<()> {
    let name = Name::parse(&format!("{registry}/login/check")).ok().filter(|name| name.registry == registry);
    let name = name.with_context(|| format!("{registry:?} isn't the address of a registry, such as ghcr.io"))?;
    let password = super::read_secret(&format!("Password or token of {user} at {registry}: "))?;
    ensure!(!password.is_empty(), "the password is empty");
    let header = format!("Basic {}", base64(format!("{user}:{password}").as_bytes()));
    let temp = Temp(Path::new(ROOT).join("tmp").join(random(8)?));
    fs::create_dir(&temp.0)?;
    let registry_of = |token| Registry { name: &name, token, temp: &temp.0 };
    let url = name.url("", "");
    let url = &url[..url.find("/v2/").unwrap() + 4];
    let out = temp.0.join("answer");
    let (status, headers) = registry_of(None).request(url, &out, None)?;
    if status == 401 {
        let token = registry_of(None).log_in(&headers, "", Some(header.clone()))?;
        let (status, _) = registry_of(Some(token)).request(url, &out, None)?;
        ensure!(status == 200, "{registry} refused the login ({status})");
    } else {
        ensure!(status == 200, "{registry} answered {status}");
    }
    let mut all = all_logins();
    all.insert(registry.into(), header);
    save_logins(&all)?;
    println!("Logged in to {registry}");
    Ok(())
}

pub fn logout(registry: &str) -> Result<()> {
    let mut all = all_logins();
    ensure!(all.remove(registry).is_some(), "there is no login for {registry}");
    save_logins(&all)?;
    println!("{registry}");
    Ok(())
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let group = |part: &[u8]| {
        let bits = part.iter().enumerate().fold(0u32, |bits, (i, byte)| bits | (*byte as u32) << (16 - 8 * i));
        let letter = move |i: usize| if i <= part.len() { LETTERS[(bits >> (18 - 6 * i) & 63) as usize] as char } else { '=' };
        (0..4).map(letter).collect::<String>()
    };
    data.chunks(3).map(group).collect()
}

/// Deletes the directory when it goes out of scope.
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Of several ports, the one that is most likely the website.
pub fn main_port(ports: impl Iterator<Item = u16>) -> Option<u16> {
    ports.min_by_key(|port| (*port != 80, *port == 443, *port))
}

/// The image without any files that a Dockerfile can start from.
fn scratch() -> Result<Image> {
    let home = Path::new(ROOT).join("images/scratch");
    let image = Image { disk: home.join("disk.ext4"), entrypoint: vec![], cmd: vec![], defaults: Exec::default(), port: None };
    if !image.disk.exists() {
        let temp = Temp(Path::new(ROOT).join("tmp").join(random(8)?));
        fs::create_dir(&temp.0)?;
        let disk = temp.0.join("disk.ext4");
        tool("mkfs.ext4", &["-q", "-F", "-m", "0", "-O", "^has_journal", disk.to_str().unwrap(), "8M"])?;
        fs::create_dir_all(&home)?;
        fs::rename(disk, &image.disk)?;
    }
    Ok(image)
}

pub fn get(text: &str, update: bool) -> Result<Image> {
    if text == "scratch" {
        return scratch();
    }
    let name = Name::parse(text)?;
    let root = Path::new(ROOT);
    let reference = name.reference();
    let load = |hash: &str| -> Result<Image> {
        Ok(serde_json::from_slice(&fs::read(root.join("images").join(hash).join("image.json"))?)?)
    };
    if !update {
        if let Ok(image) = read_reference(&reference).and_then(|(hash, _)| load(&hash)) {
            return Ok(image);
        }
    }
    eprintln!("Pulling {text}...");
    let temp = Temp(root.join("tmp").join(random(8)?));
    fs::create_dir(&temp.0)?;
    let mut registry = Registry { name: &name, token: None, temp: &temp.0 };
    let (mut hash, mut manifest) = registry.manifest(&name.version)?;
    if let Some(list) = manifest["manifests"].as_array() {
        let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
        let choice = list
            .iter()
            .find(|entry| entry["platform"]["os"] == "linux" && entry["platform"]["architecture"] == arch)
            .with_context(|| format!("{text} has no version for {arch}"))?;
        let version = choice["digest"].as_str().context("bad manifest")?.to_owned();
        (hash, manifest) = registry.manifest(&version)?;
    }
    let image = match load(&hash) {
        Ok(image) => image,
        Err(_) => build(&mut registry, &hash, &manifest)?,
    };
    let new = temp.0.join("ref");
    fs::write(&new, format!("{hash} {}", name.short()))?;
    fs::rename(new, reference)?;
    Ok(image)
}

/// Returns the image's hash and its name.
fn read_reference(path: &Path) -> Result<(String, String)> {
    let text = fs::read_to_string(path)?;
    let (hash, name) = text.split_once(' ').context("old format")?;
    Ok((hash.into(), name.into()))
}

fn references() -> Result<Vec<(String, String)>> {
    let files = fs::read_dir(Path::new(ROOT).join("refs"))?.flatten();
    Ok(files.filter_map(|file| read_reference(&file.path()).ok()).collect())
}

/// Names and sizes in bytes.
pub fn all() -> Result<Vec<(String, u64)>> {
    let size = |hash: &str| {
        let disk = fs::metadata(Path::new(ROOT).join("images").join(hash).join("disk.ext4"));
        disk.map_or(0, |disk| disk.blocks() * 512)
    };
    let mut all: Vec<_> = references()?.into_iter().map(|(hash, name)| (name, size(&hash))).collect();
    all.sort();
    Ok(all)
}

pub fn remove(text: &str) -> Result<()> {
    let reference = Name::parse(text)?.reference();
    let (hash, _) = read_reference(&reference).ok().with_context(|| format!("{text} isn't downloaded"))?;
    let disk = Path::new(ROOT).join("images").join(&hash).join("disk.ext4");
    for vm in Vm::all()?.into_iter().filter(|vm| vm.base == disk) {
        if vm.hidden {
            let _ = vm.remove();
            continue;
        }
        bail!("{} uses {text}. Delete it first with: fire rm {}", vm.name, vm.name);
    }
    if let Some(name) = Function::using(&disk)? {
        bail!("the function {name} uses {text}. Delete it first with: fire undeploy {name}");
    }
    fs::remove_file(reference)?;
    prune(Some(&hash))
}

/// Deletes images that no name and no VM uses, which updates leave behind. Another fire may be about
/// to use a new one, so only `now` goes right away.
pub fn prune(now: Option<&str>) -> Result<()> {
    let references = references()?;
    let vms = Vm::all()?;
    for entry in fs::read_dir(Path::new(ROOT).join("images"))?.flatten() {
        let hash = entry.file_name().to_string_lossy().into_owned();
        let used = references.iter().any(|(other, _)| *other == hash)
            || vms.iter().any(|vm| vm.base.starts_with(entry.path()))
            || Function::using(&entry.path().join("disk.ext4"))?.is_some();
        let age = entry.metadata()?.modified()?.elapsed().unwrap_or_default();
        if !used && (now == Some(&hash) || age.as_secs() > 3600) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn build(registry: &mut Registry, hash: &str, manifest: &Value) -> Result<Image> {
    let temp = registry.temp;
    let config = registry.blob(manifest["config"]["digest"].as_str().context("bad manifest")?)?;
    let config: Value = serde_json::from_slice(&fs::read(config)?)?;
    let layers: Vec<&str> =
        manifest["layers"].as_array().context("bad manifest")?.iter().filter_map(|l| l["digest"].as_str()).collect();

    let queue = Mutex::new(layers.iter());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let mut registry = Registry { name: registry.name, token: registry.token.clone(), temp };
                let queue = &queue;
                scope.spawn(move || -> Result<()> {
                    loop {
                        let Some(layer) = queue.lock().unwrap().next() else { return Ok(()) };
                        // The same layer can be in an image twice.
                        if !temp.join(digest(layer)?).exists() {
                            registry.blob(layer)?;
                        }
                    }
                })
            })
            .collect();
        workers.into_iter().try_for_each(|worker| worker.join().unwrap())
    })?;

    let root = temp.join("root");
    fs::create_dir(&root)?;
    for layer in &layers {
        unpack(&temp.join(digest(layer)?), &root)?;
    }

    let result = temp.join("image");
    fs::create_dir(&result)?;
    let (mut bytes, mut files) = (0, 0);
    measure(&root, &mut bytes, &mut files)?;
    let size = (bytes + bytes / 10 + files * 1024 + (32 << 20)) >> 10;
    let disk = result.join("disk.ext4");
    tool(
        "mkfs.ext4",
        &[
            "-q", "-F", "-m", "0", "-O", "^has_journal", "-N", &(files + files / 10 + 1024).to_string(),
            "-d", root.to_str().unwrap(), disk.to_str().unwrap(), &format!("{size}k"),
        ],
    )?;

    let home = Path::new(ROOT).join("images").join(hash);
    let strings = |key: &str| -> Vec<String> {
        let list = config["config"][key].as_array();
        list.into_iter().flatten().filter_map(|v| v.as_str().map(Into::into)).collect()
    };
    let string = |key: &str| config["config"][key].as_str().unwrap_or("").to_owned();
    let image = Image {
        disk: home.join("disk.ext4"),
        entrypoint: strings("Entrypoint"),
        cmd: strings("Cmd"),
        port: main_port(ports(&config)),
        defaults: Exec { env: strings("Env"), cwd: string("WorkingDir"), user: string("User"), ..Default::default() },
    };
    fs::write(result.join("image.json"), serde_json::to_vec(&image)?)?;
    if let Err(error) = fs::rename(&result, &home) {
        // Another fire may have built the same image in the meantime.
        ensure!(home.join("image.json").exists(), "could not save the image: {error}");
    }
    Ok(image)
}

fn ports(config: &Value) -> impl Iterator<Item = u16> + '_ {
    config["config"]["ExposedPorts"].as_object().into_iter().flat_map(|ports| ports.keys()).filter_map(|port| port.strip_suffix("/tcp")?.parse().ok())
}

fn measure(dir: &Path, bytes: &mut u64, files: &mut u64) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.metadata()?;
        *files += 1;
        *bytes += kind.size().next_multiple_of(4096);
        if kind.is_dir() {
            measure(&entry.path(), bytes, files)?;
        }
    }
    Ok(())
}

/// Unpacks in a child that is locked into the directory. Links in an image then lead to where they
/// would in a VM, and can't lead to the host's files.
fn unpack(layer: &Path, root: &Path) -> Result<()> {
    let mut file = BufReader::new(fs::File::open(layer)?);
    let mut magic = [0; 4];
    let size = file.read(&mut magic)?;
    let file = BufReader::with_capacity(1 << 20, fs::File::open(layer)?);
    let mut input: Box<dyn Read> = match &magic[..size] {
        [0x1f, 0x8b, ..] => Box::new(flate2::bufread::MultiGzDecoder::new(file)),
        [0x28, 0xb5, 0x2f, 0xfd] => Box::new(ruzstd::decoding::StreamingDecoder::new(file)?),
        _ => Box::new(file),
    };
    let mut child =
        Command::new(std::env::current_exe()?).arg("--unpack-layer").arg(root).stdin(Stdio::piped()).spawn()?;
    let copied = io::copy(&mut input, &mut child.stdin.take().unwrap());
    ensure!(child.wait()?.success(), "could not unpack the image");
    copied?;
    Ok(())
}

pub fn unpack_layer(root: &Path) -> Result<()> {
    std::os::unix::fs::chroot(root)?;
    std::env::set_current_dir("/")?;
    unsafe { libc::umask(0) };
    let mut archive = tar::Archive::new(BufReader::with_capacity(1 << 20, io::stdin()));
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_unpack_xattrs(true);
    let mut written = HashSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let mut path = PathBuf::from("/");
        path.extend(entry.path()?.components().filter(|part| matches!(part, Component::Normal(_))));
        let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned()) else { continue };
        let parent = path.parent().unwrap().to_path_buf();
        if name == ".wh..wh..opq" {
            for child in fs::read_dir(&parent).into_iter().flatten().flatten() {
                if !written.contains(&child.path()) {
                    delete(&child.path())?;
                }
            }
            continue;
        }
        if let Some(name) = name.strip_prefix(".wh.") {
            delete(&parent.join(name))?;
            continue;
        }
        let kind = entry.header().entry_type();
        // Every VM makes its own devices.
        if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
            continue;
        }
        if !(kind.is_dir() && path.is_dir()) {
            delete(&path)?;
        }
        entry.unpack_in("/").with_context(|| path.display().to_string())?;
        written.extend(path.ancestors().map(Path::to_path_buf));
    }
    // The archive can have padding at its end, and the parent is still writing it.
    io::copy(&mut io::stdin(), &mut io::sink())?;
    Ok(())
}

fn delete(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(kind) if kind.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_of_passwords() {
        for (text, code) in [("", ""), ("a", "YQ=="), ("ab", "YWI="), ("abc", "YWJj"), ("user:p\u{e4}ss?>", "dXNlcjpww6Rzcz8+")] {
            assert_eq!(base64(text.as_bytes()), code);
        }
    }

    #[test]
    fn names() {
        let name = |text| {
            let name = Name::parse(text).unwrap();
            (name.registry, name.repository, name.version)
        };
        let of = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(name("alpine"), of("docker.io", "library/alpine", "latest"));
        assert_eq!(name("python:3.13"), of("docker.io", "library/python", "3.13"));
        assert_eq!(name("ghcr.io/a/b:v1"), of("ghcr.io", "a/b", "v1"));
        assert_eq!(name("localhost:5000/x"), of("localhost:5000", "x", "latest"));
        assert_eq!(name("a/b:1@sha256:ff"), of("docker.io", "a/b", "sha256:ff"));
        for text in ["alpine", "python:3.13", "ghcr.io/a/b:v1", "a/b", "a/b@sha256:ff"] {
            assert_eq!(Name::parse(text).unwrap().short(), text);
        }
        for bad in ["", "a b", "../x", "x:", "-o/../y", "a//b"] {
            assert!(Name::parse(bad).is_err(), "{bad}");
        }
    }
}
