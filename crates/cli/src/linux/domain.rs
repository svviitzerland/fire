//! Domains with HTTPS. nginr stands in front of the gateway and gets the certificates.
//!
//! An nginr that already runs on this machine is used as it is, through its admin API. Without one,
//! fire downloads it and runs it as a service of its own.

use super::{setup, tool, ROOT};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const ADMIN: &str = "http://127.0.0.1:2019";
const UNIT: &str = "/etc/systemd/system/fire-nginr.service";

/// A link named `@DOMAIN` that holds the name of the function.
fn link(domain: &str) -> PathBuf {
    Path::new(ROOT).join("functions").join(format!("@{domain}"))
}

pub fn function(host: &str) -> Option<String> {
    check(host).ok()?;
    fs::read_link(link(host)).ok()?.into_os_string().into_string().ok()
}

pub fn check(domain: &str) -> Result<()> {
    let part = |part: &str| {
        (1..=63).contains(&part.len())
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    let name = domain.len() <= 240 && domain.contains('.') && domain.split('.').all(part);
    // The last part of an IP address is a number.
    let address = domain.rsplit('.').next().is_some_and(|end| end.chars().all(|c| c.is_ascii_digit()));
    ensure!(name && !address, "{domain:?} is not a domain such as api.example.com");
    Ok(())
}

/// Names that nginr signs itself, because nobody else can.
fn is_local(domain: &str) -> bool {
    [".localhost", ".test", ".internal", ".local"].iter().any(|end| domain.ends_with(end))
}

fn ask(method: &str, path: &str, body: Option<Value>) -> Result<Value> {
    let mut curl = Command::new("curl");
    curl.args(["-sS", "--noproxy", "*", "--max-time", "30", "-X", method, "--data-binary", "@-"]);
    let mut child = curl.arg(format!("{ADMIN}{path}")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    child.stdin.take().unwrap().write_all(body.map(|body| body.to_string()).unwrap_or_default().as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "nginr doesn't answer: {}", String::from_utf8_lossy(&output.stderr).trim());
    let answer: Value = serde_json::from_slice(&output.stdout).context("nginr sent no JSON")?;
    if let Some(error) = answer["error"].as_str() {
        bail!("nginr: {error}");
    }
    Ok(answer)
}

fn runs() -> bool {
    ask("GET", "/", None).is_ok_and(|answer| answer["server"] == "nginr")
}

/// Makes sure that this domain can be used, before the work of a deploy starts.
pub fn prepare(domain: &str, name: &str, gateway: SocketAddr) -> Result<()> {
    check(domain)?;
    if let Some(other) = function(domain) {
        ensure!(other == name, "{domain} already belongs to the function {other}");
    }
    ensure!(
        ![80, 443].contains(&gateway.port()),
        "HTTPS needs the ports 80 and 443, but fire itself uses {}. Move it first: fire serve --listen 127.0.0.1:8000",
        gateway.port()
    );
    start()?;
    if function(domain).is_none() {
        let sites = ask("GET", "/sites", None)?;
        let has = |list: &str| sites[list].as_array().into_iter().flatten().any(|site| host(site) == Some(domain));
        ensure!(!has("sites") && !has("others"), "nginr already has another site at {domain}");
    }
    Ok(())
}

fn host(site: &Value) -> Option<&str> {
    let address = site["address"].as_str()?;
    Some(address.split_once("://").map_or(address, |(_, rest)| rest))
}

/// The name of the program that has a port.
fn user_of(port: u16) -> Option<String> {
    let text = tool("ss", &["-Htanp", &format!("sport = :{port}")]).ok()?;
    Some(text.split_once("((\"")?.1.split_once('"')?.0.to_owned())
}

/// Uses the nginr of this machine, or the one of fire.
fn start() -> Result<()> {
    let program = setup::nginr();
    let unit = format!(
        "[Unit]\nDescription=nginr, which gives fire functions their domains\nAfter=network-online.target\n\
         Wants=network-online.target\n\n\
         [Service]\nExecStart={} run\nRestart=always\nRestartSec=1\nLimitNOFILE=1048576\nDynamicUser=yes\n\
         AmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE\nNoNewPrivileges=yes\n\
         StateDirectory=fire-nginr\nWorkingDirectory=/var/lib/fire-nginr\nEnvironment=NGINR_DATA=/var/lib/fire-nginr\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        program.display()
    );
    let ours = fs::read_to_string(UNIT).ok();
    if runs() && ours.as_ref().is_none_or(|old| *old == unit) {
        return Ok(());
    }
    if ours.is_none() {
        for port in [80, 443] {
            TcpListener::bind(("0.0.0.0", port)).with_context(|| {
                let who = user_of(port).unwrap_or("another program".into());
                format!("HTTPS needs port {port}, which {who} uses. Stop it, or let it pass requests on to fire and leave out --domain")
            })?;
        }
    }
    setup::ensure_nginr()?;
    fs::write(UNIT, unit)?;
    tool("systemctl", &["daemon-reload"])?;
    tool("systemctl", &["enable", "--quiet", "fire-nginr.service"])?;
    tool("systemctl", &["restart", "fire-nginr.service"])?;
    let start = Instant::now();
    while !runs() {
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "could not start nginr:\n{}",
            tool("journalctl", &["-u", "fire-nginr.service", "-n", "5", "--no-pager", "-o", "cat"]).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Leads the domain to the gateway. What else was set for it in nginr, such as a login, stays.
pub fn connect(domain: &str, name: &str, gateway: SocketAddr) -> Result<()> {
    let to = json!([format!("127.0.0.1:{}", gateway.port())]);
    let sites = ask("GET", "/sites", None)?;
    let old = sites["sites"].as_array().into_iter().flatten().find(|site| host(site) == Some(domain));
    match old {
        Some(old) if old["to"] == to => {}
        Some(old) => {
            let mut new = json!({ "was": old["address"], "to": to });
            for key in ["address", "kind", "balance", "firewall", "allow", "rate", "off"] {
                new[key] = old[key].clone();
            }
            if let Some(user) = old["login"]["user"].as_str() {
                new["login"] = json!({ "user": user });
            }
            ask("POST", "/sites", Some(new))?;
        }
        None => {
            ask("POST", "/sites", Some(json!({ "address": domain, "kind": "proxy", "to": to })))?;
        }
    }
    if function(domain).is_none() {
        std::os::unix::fs::symlink(name, link(domain))?;
    }
    Ok(())
}

/// Waits a moment for the certificate, and says what is missing if there is none.
pub fn wait_for_certificate(domain: &str) -> Result<()> {
    let has_certificate = || -> Result<bool> {
        let sites = ask("GET", "/sites", None)?;
        let mut all = sites["sites"].as_array().into_iter().flatten();
        Ok(all.any(|site| host(site) == Some(domain) && site["certificate"] == true))
    };
    if has_certificate()? {
        return Ok(());
    }
    if !is_local(domain) && (domain, 443).to_socket_addrs().is_err() {
        eprintln!("Now point {domain} at this server. It gets its certificate by itself after that.");
        return Ok(());
    }
    eprintln!("Getting a certificate...");
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if has_certificate()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!("No certificate yet. Check that {domain} points at this server, and that the ports 80 and 443 are open. nginr keeps trying.");
    Ok(())
}

pub fn disconnect(domain: &str) -> Result<()> {
    let _ = fs::remove_file(link(domain));
    let sites = ask("GET", "/sites", None)?;
    let mut all = sites["sites"].as_array().into_iter().flatten();
    if let Some(site) = all.find(|site| host(site) == Some(domain)) {
        let address = site["address"].as_str().unwrap_or(domain).replace(':', "%3A").replace('/', "%2F");
        ask("DELETE", &format!("/sites?name={address}"), None)?;
    }
    stop_unused()
}

/// Stops the nginr of fire when it has nothing to do. One that was there before is left alone.
pub fn stop_unused() -> Result<()> {
    if !Path::new(UNIT).exists() {
        return Ok(());
    }
    let left = ask("GET", "/sites", None)?["sites"].as_array().map_or(0, Vec::len);
    if left == 0 {
        // Its certificates stay, for the next time.
        tool("systemctl", &["disable", "--quiet", "--now", "fire-nginr.service"])?;
        fs::remove_file(UNIT)?;
        tool("systemctl", &["daemon-reload"])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn domains() {
        for good in ["example.com", "a-b.example.co.id", "xn--bcher-kva.example", "x.test"] {
            assert!(super::check(good).is_ok(), "{good}");
        }
        for bad in ["", "localhost", "a..b", ".a", "a.", "A.com", "-a.com", "a b.com", "../x.com", "1.2.3.4", "*.a.com", "a.com:80"] {
            assert!(super::check(bad).is_err(), "{bad}");
        }
    }
}
