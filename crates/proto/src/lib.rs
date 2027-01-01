//! What the host and the guest agent say to each other over vsock.
//!
//! A connection starts with one `REQUEST` frame. What follows depends on the request.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Read, Write};

/// The vsock port of the agent.
pub const PORT: u32 = 1024;

pub const STDIN: u8 = 0;
pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;
/// Exit code as a big-endian i32. The last frame of every framed answer.
pub const EXIT: u8 = 3;
/// Rows and columns, each a big-endian u16.
pub const RESIZE: u8 = 4;
pub const STDIN_EOF: u8 = 5;
pub const REQUEST: u8 = 6;

const MAX_FRAME: usize = 4 << 20;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Exec {
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub user: String,
    /// Rows and columns of the terminal, if there is one.
    pub tty: Option<(u16, u16)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Action {
    /// Names the VM and sets its DNS servers. Answers `EXIT`.
    Setup { hostname: String, dns: Vec<String> },
    /// Runs a command attached to this connection.
    Exec(Exec),
    /// Runs the VM's main command. The VM powers off when it ends. Answers `EXIT`.
    Start(Exec),
    /// Connects to a TCP port in the guest. Answers one byte, then carries raw data.
    Tcp { port: u16 },
    /// Unpacks the tar archive that follows. `file` is the source's name if it is a single file.
    /// `owner` is a user, and maybe a group, that the files belong to. Otherwise root.
    Untar {
        dest: String,
        file: Option<String>,
        #[serde(default)]
        owner: Option<String>,
    },
    /// Sends the paths that fit a pattern, one on each line as `STDOUT`. Directories end with a slash.
    List { pattern: String },
    /// Sends the TCP ports that something listens on, one on each line as `STDOUT`.
    Listening,
    /// Sends a tar archive as `STDOUT` frames.
    Tar { path: String },
    /// Makes the data disk appear at a path, where this user can write.
    Mount { path: String, user: String },
    /// Takes the data disk away again. Fails if something still uses it.
    Unmount { path: String },
    /// Writes everything to the disk.
    Sync,
    /// Stops every process, syncs the disk, and powers off.
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    /// The host's clock. The guest's stands still while it is paused or saved.
    pub unix_nanos: u64,
    pub action: Action,
}

pub fn send(w: &mut impl Write, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(5 + data.len());
    frame.push(kind);
    frame.extend((data.len() as u32).to_be_bytes());
    frame.extend(data);
    w.write_all(&frame)
}

pub fn receive(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame is too large"));
    }
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok((head[0], data))
}

pub fn send_json(w: &mut impl Write, kind: u8, value: &impl Serialize) -> io::Result<()> {
    send(w, kind, &serde_json::to_vec(value)?)
}

pub fn parse<T: DeserializeOwned>(data: &[u8]) -> io::Result<T> {
    Ok(serde_json::from_slice(data)?)
}

pub fn exit_code(data: &[u8]) -> i32 {
    data.try_into().map(i32::from_be_bytes).unwrap_or(1)
}

/// Whether a path fits a pattern with `*`, `?`, `[a-z]` and `**`, as in a Dockerfile.
pub fn fits(pattern: &str, path: &str) -> bool {
    fn parts(text: &str) -> Vec<&str> {
        text.split('/').filter(|part| !part.is_empty() && *part != ".").collect()
    }
    fn all(pattern: &[&str], path: &[&str]) -> bool {
        match (pattern.split_first(), path.split_first()) {
            (None, None) => true,
            (Some((&"**", rest)), _) => (0..=path.len()).any(|skip| all(rest, &path[skip..])),
            (Some((first, rest)), Some((name, others))) => {
                one(&first.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>()) && all(rest, others)
            }
            _ => false,
        }
    }
    fn one(pattern: &[char], name: &[char]) -> bool {
        match (pattern, name) {
            ([], []) => true,
            (['*', rest @ ..], _) => (0..=name.len()).any(|skip| one(rest, &name[skip..])),
            (['?', rest @ ..], [_, others @ ..]) => one(rest, others),
            (['[', rest @ ..], [letter, others @ ..]) if rest.contains(&']') => {
                let end = rest.iter().position(|c| *c == ']').unwrap();
                let (set, not) = match &rest[..end] {
                    ['^' | '!', set @ ..] => (set, true),
                    set => (set, false),
                };
                let mut found = set.contains(letter);
                for range in set.windows(3).filter(|range| range[1] == '-') {
                    found |= (range[0]..=range[2]).contains(letter);
                }
                found != not && one(&rest[end + 1..], others)
            }
            (['\\', letter, rest @ ..], [other, others @ ..]) => letter == other && one(rest, others),
            ([letter, rest @ ..], [other, others @ ..]) => letter == other && one(rest, others),
            _ => false,
        }
    }
    all(&parts(pattern), &parts(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for (pattern, path) in [
            ("package*.json", "package-lock.json"), ("a/*/c", "a/b/c"), ("**/*.md", "x.md"), ("**/*.md", "a/b/x.md"),
            ("a/**", "a/b/c"), ("file[0-9].?s", "file7.ts"), ("./src/", "src"), ("[!a]b", "cb"),
        ] {
            assert!(fits(pattern, path), "{pattern} {path}");
        }
        for (pattern, path) in [("*.json", "a/b.json"), ("a", "a/b"), ("[^a]b", "ab"), ("a*", "b")] {
            assert!(!fits(pattern, path), "{pattern} {path}");
        }
    }

    #[test]
    fn frames_round_trip() {
        let mut wire = Vec::new();
        send(&mut wire, STDOUT, b"hi").unwrap();
        send(&mut wire, EXIT, &(-3i32).to_be_bytes()).unwrap();
        let mut r = &wire[..];
        assert_eq!(receive(&mut r).unwrap(), (STDOUT, b"hi".to_vec()));
        assert_eq!(exit_code(&receive(&mut r).unwrap().1), -3);
        assert!(receive(&mut r).is_err());
    }

    #[test]
    fn huge_frames_are_refused() {
        assert!(receive(&mut &[STDOUT, 0xff, 0xff, 0xff, 0xff][..]).is_err());
    }
}
