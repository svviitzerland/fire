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
    /// Delete functions. What they kept with --data stays
    Undeploy {
        /// Also delete what they kept, or only that if the function is already gone
        #[arg(long)]
        data: bool,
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
#[command(
    args_override_self = true,
    after_help = "Every option can also be in a file named fire.toml in the project, such as: port = 3000"
)]
pub struct Deploy {
    /// A file with a handler, a project directory, or an image
    #[arg(default_value = ".")]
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
    /// The port that the app listens on, which it also gets as $PORT. Default: fire finds out
    #[arg(short, long)]
    pub port: Option<u16>,
    /// Image to build and run a project in. Default: one that fits its language
    #[arg(long)]
    pub image: Option<String>,
    /// Command that installs packages, instead of the usual one
    #[arg(long, value_name = "COMMAND")]
    pub install: Option<String>,
    /// Command that builds the project, instead of the usual one
    #[arg(long, value_name = "COMMAND")]
    pub build: Option<String>,
    /// Command that starts the project, instead of the usual one
    #[arg(long, value_name = "COMMAND")]
    pub start: Option<String>,
    /// Build with this file. A file named Dockerfile is found without it
    #[arg(long, value_name = "FILE", conflicts_with_all = ["image", "install", "build"])]
    pub dockerfile: Option<std::path::PathBuf>,
    /// Most VMs at once. Each one handles one request at a time
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub max: u32,
    /// VMs that always run, so that no request has to wait for one to start
    #[arg(long, default_value_t = 0)]
    pub min: u32,
    /// Also call it by itself, such as every 10m, 2h or 1d, or at times like cron: "0 3 * * *"
    #[arg(long, value_name = "TIME")]
    pub every: Option<String>,
    /// Requests that one VM handles at once. Default 1, and 50 with --data
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub concurrency: Option<u32>,
    /// Keep what the app writes to this directory, such as /data, also after its VM is gone and after
    /// another deploy. The function then has one VM at most
    #[arg(long, value_name = "DIR")]
    pub data: Option<String>,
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
#[derive(Args, Clone, Debug, Serialize, Deserialize)]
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

/// Reads the command line. What a project has in its `fire.toml` comes before the options from there,
/// so those win.
pub fn parse() -> anyhow::Result<Cli> {
    let args: Vec<String> = std::env::args().collect();
    let cli = Cli::parse_from(&args);
    let Command::Deploy(deploy) = &cli.command else { return Ok(cli) };
    let dir = std::path::Path::new(&deploy.source);
    let file = dir.join("fire.toml");
    if !file.is_file() {
        return Ok(cli);
    }
    let text = std::fs::read_to_string(&file).with_context(|| file.display().to_string())?;
    let options = from_toml(&text, dir).with_context(|| file.display().to_string())?;
    let all = [&args[..1], &["deploy".into()], &options, &args[2..]].concat();
    Ok(Cli::try_parse_from(all).unwrap_or_else(|error| {
        eprintln!("With the options in {}:", file.display());
        error.exit()
    }))
}

/// Turns a `fire.toml` into options. It has no `copy`, so that a project can't reach for other files.
fn from_toml(text: &str, dir: &std::path::Path) -> anyhow::Result<Vec<String>> {
    const OPTIONS: [&str; 23] = [
        "name", "image", "install", "build", "start", "port", "domain", "every", "env", "env-file", "max", "min", "idle",
        "timeout", "cpus", "memory", "disk", "lan", "offline", "workdir", "dockerfile", "data", "concurrency",
    ];
    let table: toml::Table = text.parse()?;
    let mut options = Vec::new();
    for (key, value) in table {
        anyhow::ensure!(OPTIONS.contains(&key.as_str()), "there is no option {key:?}. There are: {}", OPTIONS.join(", "));
        let plain = |value: &toml::Value| match value {
            toml::Value::String(text) => Ok(text.clone()),
            toml::Value::Integer(number) => Ok(number.to_string()),
            toml::Value::Boolean(yes) => Ok(yes.to_string()),
            _ => anyhow::bail!("{key} has a value that doesn't fit"),
        };
        match (key.as_str(), &value) {
            ("lan" | "offline", toml::Value::Boolean(yes)) => options.extend(yes.then(|| format!("--{key}"))),
            ("lan" | "offline", _) => anyhow::bail!("{key} can be true or false"),
            ("env", toml::Value::Table(pairs)) => {
                for (name, value) in pairs {
                    options.push(format!("--env={name}={}", plain(value)?));
                }
            }
            ("env-file" | "dockerfile", value) => {
                let files = value.as_array().cloned().unwrap_or(vec![value.clone()]);
                for file in &files {
                    let path = dir.join(plain(file)?);
                    let real = path.canonicalize().with_context(|| path.display().to_string())?;
                    anyhow::ensure!(real.starts_with(dir.canonicalize()?), "{} is outside the project", path.display());
                    options.push(format!("--{key}={}", path.display()));
                }
            }
            (_, value) => options.push(format!("--{key}={}", plain(value)?)),
        }
    }
    Ok(options)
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
    fn options_from_a_file() {
        let dir = std::path::Path::new(".");
        let text = "port = 3000\nbuild = \"npm run build\"\nlan = true\noffline = false\n[env]\nA = \"-x y\"\nB = 1";
        let options = from_toml(text, dir).unwrap();
        let args = [vec!["fire".into(), "deploy".into()], options, vec!["--port=4000".into(), "-e".into(), "A=2".into(), "x".into()]].concat();
        let Command::Deploy(deploy) = Cli::parse_from(args).command else { panic!() };
        assert_eq!((deploy.port, deploy.spec.lan, deploy.spec.offline), (Some(4000), true, false));
        assert_eq!(deploy.build.as_deref(), Some("npm run build"));
        assert_eq!(deploy.spec.env, ["A=-x y", "B=1", "A=2"]);
        for bad in ["copy = \"/etc\"", "env-file = \"../../../x\"", "lan = 1", "port = [1]", "port"] {
            assert!(from_toml(bad, dir).is_err(), "{bad}");
        }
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
