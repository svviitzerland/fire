use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};

/// Run any Docker image in its own Firecracker microVM.
#[derive(Parser, Debug, Serialize, Deserialize)]
#[command(version, arg_required_else_help = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug, Serialize, Deserialize)]
pub enum Command {
    /// Run an image in a new VM
    Run(Run),
    /// List VMs
    #[command(alias = "ls")]
    Ps,
    /// Run a command in a running VM
    Exec(Exec),
    /// Open a shell in a running VM
    Sh { name: String },
    /// Copy files to or from a running VM: `fire cp ./app web:/app`
    Cp { from: String, to: String },
    /// Show the output of a function, or of a VM started with -d
    Logs {
        name: String,
        /// Keep printing new output
        #[arg(short, long)]
        follow: bool,
    },
    /// Clone a running VM, including its memory and its processes
    Fork {
        name: String,
        /// Names for the clones; one clone with a generated name if left out
        new: Vec<String>,
    },
    /// Stop VMs and keep their disks
    Stop {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Start stopped VMs again
    Start {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Delete VMs and their disks
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Download an OS or app image, or update it: `fire pull ubuntu`
    Pull { image: String },
    /// List downloaded images, and popular ones to try
    Images,
    /// Delete downloaded images
    Rmi {
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Use private images of a registry. Asks for a password or token, or reads it from stdin
    Login {
        /// Such as ghcr.io
        #[arg(default_value = "docker.io")]
        registry: String,
        #[arg(short, long)]
        user: String,
    },
    /// Forget the login of a registry
    Logout {
        #[arg(default_value = "docker.io")]
        registry: String,
    },
    /// Put a function online: `fire deploy hello.py`
    Deploy(Deploy),
    /// Set the address that functions are served on
    Serve {
        /// Use 0.0.0.0:80 to let other machines in
        #[arg(short, long, default_value = "127.0.0.1:8000")]
        listen: std::net::SocketAddr,
        /// Stop serving functions
        #[arg(long)]
        stop: bool,
        /// Serve from this process instead of in the background
        #[arg(long)]
        foreground: bool,
    },
    /// Go back to the version of a function before the last deploy. Again to undo that
    Rollback { name: String },
    /// List deployed functions
    Functions,
    /// Delete functions
    Undeploy {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Let an AI app use fire, as an MCP server on stdin and stdout
    Mcp {
        /// The only directory it may copy files from and to [default: the current one]
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Write a path from a VM to stdout as a tar archive
    #[command(hide = true)]
    Export { name: String, path: String },
}

#[derive(Args, Debug, Serialize, Deserialize)]
pub struct Run {
    /// Name of the VM; generated if left out
    #[arg(short, long)]
    pub name: Option<String>,
    /// Keep it running in the background
    #[arg(short, long)]
    pub detach: bool,
    /// Publish a port: HOST:GUEST or PORT
    #[arg(short, long = "port", value_name = "HOST:GUEST")]
    pub ports: Vec<String>,
    #[command(flatten)]
    pub spec: Spec,
    pub image: String,
    /// Command to run instead of the image's own
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

#[derive(Args, Debug, Serialize, Deserialize)]
pub struct Deploy {
    /// A file with a handler, a project directory, or an image
    pub source: String,
    /// Command to run instead of the usual one
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
    /// Name of the function, which is also its address. Default: the name of the source
    #[arg(short, long)]
    pub name: Option<String>,
    /// Put it online at this domain with HTTPS, such as api.example.com. Point the domain at this server
    #[arg(short, long)]
    pub domain: Option<String>,
    /// The port that the app listens on. The app also gets it as $PORT
    #[arg(short, long, default_value_t = 8000)]
    pub port: u16,
    /// Most VMs at once. Each one handles one request at a time
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub max: u32,
    /// VMs that always run, so that no request has to wait for one to start
    #[arg(long, default_value_t = 0)]
    pub min: u32,
    /// Also call it by itself, such as every 10m, 2h or 1d, or at times like cron: "0 3 * * *"
    #[arg(long, value_name = "TIME")]
    pub every: Option<String>,
    /// Seconds until an unused VM is deleted
    #[arg(long, default_value_t = 60)]
    pub idle: u64,
    /// Seconds that a request may take
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub timeout: u64,
    #[command(flatten)]
    pub spec: Spec,
}

/// What both `run` and `deploy` need to make a VM.
#[derive(Args, Debug, Serialize, Deserialize)]
pub struct Spec {
    /// Set an environment variable
    #[arg(short, long, value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// Set the variables in a file, such as .env. Those from -e win
    #[arg(long, value_name = "FILE")]
    pub env_file: Vec<std::path::PathBuf>,
    /// Copy a file or directory in first. Goes to /app, and starts there, if there is no DEST
    #[arg(short, long, value_name = "SRC[:DEST]")]
    pub copy: Vec<String>,
    /// Working directory
    #[arg(short, long)]
    pub workdir: Option<String>,
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=32))]
    pub cpus: u8,
    /// Memory in MiB
    #[arg(short, long, default_value_t = 512, value_parser = clap::value_parser!(u32).range(128..))]
    pub memory: u32,
    /// Largest size of the disk in GiB; only used space takes room
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=2048))]
    pub disk: u32,
    /// Let it reach this machine and its private network, such as a database there. Without this it
    /// only reaches the internet
    #[arg(long)]
    pub lan: bool,
    /// No network at all, except for published ports. Packages are still installed with one
    #[arg(long, conflicts_with = "lan")]
    pub offline: bool,
}

impl Spec {
    /// Turns the files with variables into variables.
    pub fn read_env_files(&mut self) -> anyhow::Result<()> {
        let mut all = Vec::new();
        for path in std::mem::take(&mut self.env_file) {
            let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
            for (number, line) in text.lines().enumerate() {
                all.extend(variable(line).with_context(|| format!("{}, line {}", path.display(), number + 1))?);
            }
        }
        self.env.splice(0..0, all);
        Ok(())
    }
}

/// One line of a .env file: `KEY=VALUE`, maybe with quotes or `export`, or a comment.
fn variable(line: &str) -> anyhow::Result<Option<String>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=').context("this needs KEY=VALUE")?;
    let (key, value) = (key.trim(), value.trim());
    let quoted = ['"', '\''].iter().find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote));
    let value = quoted.unwrap_or_else(|| value.split(" #").next().unwrap().trim_end());
    Ok(Some(format!("{key}={value}")))
}

#[derive(Args, Debug, Serialize, Deserialize)]
pub struct Exec {
    #[arg(short, long, value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    #[arg(short, long)]
    pub workdir: Option<String>,
    pub name: String,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// Splits `web:/app`. Local paths that contain a colon need a `./` in front.
pub fn vm_path(text: &str) -> Option<(&str, &str)> {
    let (name, path) = text.split_once(':')?;
    (!name.is_empty() && !name.contains(['/', '.'])).then_some((name, if path.is_empty() { "/" } else { path }))
}

/// Unpacks what `export` wrote. A directory's contents go into `dest`; a file becomes `dest`.
pub fn unpack(input: impl std::io::Read, dest: &std::path::Path) -> anyhow::Result<()> {
    let mut archive = tar::Archive::new(input);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        // A directory's own entry comes first, and is the only one that `export` names ".".
        let directory = name.components().next().is_none_or(|part| part == std::path::Component::CurDir);
        if directory || dest.is_dir() {
            std::fs::create_dir_all(dest)?;
            entry.unpack_in(dest)?;
        } else {
            entry.unpack(dest)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_keeps_its_own_flags() {
        let cli = Cli::parse_from(["fire", "run", "-p", "80", "alpine", "ls", "-la", "--name"]);
        let Command::Run(run) = cli.command else { panic!() };
        assert_eq!(run.args, ["ls", "-la", "--name"]);
        assert_eq!(run.name, None);
    }

    #[test]
    fn env_files() {
        let read = |line| variable(line).unwrap();
        assert_eq!(read("A=1").unwrap(), "A=1");
        assert_eq!(read(" export A = 'b # c' ").unwrap(), "A=b # c");
        assert_eq!(read("URL=\"postgres://a:b@c/d?e=f\"").unwrap(), "URL=postgres://a:b@c/d?e=f");
        assert_eq!(read("A=x#1 # note").unwrap(), "A=x#1");
        assert_eq!(read("A=").unwrap(), "A=");
        assert_eq!((read(""), read("# A=1")), (None, None));
        assert!(variable("just text").is_err());
    }

    #[test]
    fn vm_paths() {
        assert_eq!(vm_path("web:/app"), Some(("web", "/app")));
        assert_eq!(vm_path("web:"), Some(("web", "/")));
        assert_eq!(vm_path("./a:b"), None);
        assert_eq!(vm_path("/tmp/x"), None);
    }
}
