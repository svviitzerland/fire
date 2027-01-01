//! An MCP server, so that AI apps can use fire. Each tool runs this same program, so a tool always
//! does exactly what the command does.

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const INSTRUCTIONS: &str = "Runs Docker images in Firecracker microVMs: isolated Linux machines that start in about a \
second. Use them to run code safely. For one command, call `run`. To keep working in a VM, call `run` with \
`background` and a command that doesn't end, such as [\"sleep\", \"infinity\"], then `exec`. `fork` clones a running \
VM with its memory, to try several things from the same state. Delete VMs that you made when you are done. `deploy` puts a web function online.";
/// Longer output loses its middle.
const MAX_OUTPUT: usize = 60_000;

fn tools() -> Value {
    let text = |about: &str| json!({ "type": "string", "description": about });
    let list = |about: &str| json!({ "type": "array", "items": { "type": "string" }, "description": about });
    let number = |about: &str| json!({ "type": "integer", "minimum": 1, "description": about });
    let tool = |name: &str, about: &str, fields: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": about,
            "inputSchema": { "type": "object", "properties": fields, "required": required, "additionalProperties": false },
            "annotations": {
                "readOnlyHint": matches!(name, "list" | "logs" | "functions"),
                "destructiveHint": matches!(name, "remove" | "undeploy" | "exec" | "write_file" | "copy"),
            },
        })
    };
    let vm = text("Name of the VM");
    let seconds = number("Seconds until it is stopped. Default 120");
    json!([
        tool("run", "Run a Docker image in a new VM. Returns the output and deletes the VM, unless it runs in the background.", json!({
            "image": text("Docker image, such as python:3.13-slim"),
            "command": list("Program and arguments, such as [\"python\", \"-c\", \"print(1)\"]. Default: the image's own command"),
            "offline": { "type": "boolean", "description": "No network at all, for code that you don't trust" },
            "background": { "type": "boolean", "description": "Keep the VM and return its name. It stops when the command ends" },
            "name": text("Name of the VM. Lowercase letters, digits and dashes"),
            "ports": list("Ports to open on the user's machine, as HOST:GUEST"),
            "env": list("Environment variables, as KEY=VALUE"),
            "copy": list("Files to copy in first, as SRC:DEST"),
            "cpus": number("Default 2"),
            "memory": number("MiB. Default 512"),
            "timeout": seconds,
        }), &["image"]),
        tool("exec", "Run a shell command in a running VM.", json!({
            "name": vm, "command": text("Shell command"), "workdir": text("Directory to run in"), "timeout": seconds,
        }), &["name", "command"]),
        tool("write_file", "Write a text file in a running VM.", json!({
            "name": vm, "path": text("Absolute path in the VM"), "content": text("The whole file"),
        }), &["name", "path", "content"]),
        tool("copy", "Copy a file or directory between the user's machine and a running VM.", json!({
            "from": text("A local path, or VM:PATH"), "to": text("A local path, or VM:PATH"),
        }), &["from", "to"]),
        tool("list", "List all VMs with their state and ports.", json!({}), &[]),
        tool("logs", "Show the output of a VM that runs in the background.", json!({ "name": vm }), &["name"]),
        tool("fork", "Clone a running VM, including its memory and running processes.", json!({
            "name": vm, "new_names": list("Names of the clones. Default: one clone with a generated name"),
        }), &["name"]),
        tool("stop", "Stop a VM and keep its disk.", json!({ "name": vm }), &["name"]),
        tool("start", "Start a stopped VM again.", json!({ "name": vm }), &["name"]),
        tool("deploy", "Put a function online at a URL on the user's machine. It starts on demand and stops when unused. \
            A .py, .js or .mjs file needs a handler(event) function; event has method, path, query, headers and body. \
            A project directory (Node.js, Python, Go, Rust, PHP, Ruby, Deno, a website, or anything with a Dockerfile) is installed, \
            built and started by itself. A fire.toml in it can set install, build, start, image and every other option. \
            Deploying the same name again updates it.", json!({
            "source": text("File, directory, or Docker image"),
            "name": text("Name of the function. Default: the name of the source"),
            "port": number("Port that the app listens on. Default: it is found"),
            "data": text("Directory in the VM that keeps its files, such as /data. Everything else is lost when the VM goes"),
            "every": text("Also call it by itself: 10m, 2h, 1d, or five fields like cron"),
            "domain": text("Put it on the internet at this domain with HTTPS. Only if the user asks for it"),
            "env": list("Environment variables, as KEY=VALUE"),
            "timeout": number("Seconds until the deploy is stopped. Default 900"),
        }), &["source"]),
        tool("rollback", "Go back to the version of a function before its last deploy.", json!({ "name": text("Name of the function") }), &["name"]),
        tool("functions", "List deployed functions with their URLs.", json!({}), &[]),
        tool("undeploy", "Delete a function.", json!({ "name": text("Name of the function") }), &["name"]),
        tool("remove", "Delete a VM and its disk.", json!({ "name": vm }), &["name"]),
    ])
}

pub fn serve(dir: Option<PathBuf>) -> Result<()> {
    let dir = dir.map_or_else(std::env::current_dir, Ok)?;
    let dir = dir.canonicalize().with_context(|| dir.display().to_string())?;
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let reply = |out: &Mutex<std::io::Stdout>, message: Value| {
        let mut out = out.lock().unwrap();
        let _ = writeln!(out, "{message}").and_then(|_| out.flush());
    };
    let mut calls = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            reply(&out, json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "not JSON" } }));
            continue;
        };
        // Notifications have no id, and get no answer.
        let Some(id) = message.get("id").cloned() else { continue };
        let params = message["params"].clone();
        let result = match message["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "fire", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }),
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                // A long command must not hold up the others.
                let (out, dir) = (out.clone(), dir.clone());
                calls.push(std::thread::spawn(move || {
                    let (text, failed) = match call(&dir, params["name"].as_str().unwrap_or(""), &params["arguments"]) {
                        Ok(answer) => answer,
                        Err(error) => (format!("{error:#}"), true),
                    };
                    let result = json!({ "content": [{ "type": "text", "text": text }], "isError": failed });
                    reply(&out, json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                }));
                calls.retain(|call| !call.is_finished());
                continue;
            }
            method => {
                let error = json!({ "code": -32601, "message": format!("unknown method {method}") });
                reply(&out, json!({ "jsonrpc": "2.0", "id": id, "error": error }));
                continue;
            }
        };
        reply(&out, json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }
    for call in calls {
        let _ = call.join();
    }
    Ok(())
}

/// Turns a tool call into a command line.
fn arguments(dir: &Path, tool: &str, input: &Value) -> Result<Vec<String>> {
    let text = |key: &str| input[key].as_str().map(String::from).with_context(|| format!("{key} is missing"));
    let list = |key: &str| -> Vec<String> {
        input[key].as_array().into_iter().flatten().filter_map(|value| value.as_str().map(Into::into)).collect()
    };
    let words = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
    // Everything after `--` is a value, even if it looks like an option.
    Ok(match tool {
        "run" => {
            let mut args = words(&["run"]);
            for (key, flag) in [("background", "--detach"), ("offline", "--offline")] {
                if input[key] == true {
                    args.push(flag.into());
                }
            }
            for (key, flag) in [("name", "name"), ("cpus", "cpus"), ("memory", "memory")] {
                match &input[key] {
                    Value::Null => {}
                    Value::String(value) => args.push(format!("--{flag}={value}")),
                    value => args.push(format!("--{flag}={value}")),
                }
            }
            args.extend(list("ports").iter().map(|port| format!("--port={port}")));
            args.extend(list("env").iter().map(|pair| format!("--env={pair}")));
            for copy in list("copy") {
                let (from, to) = copy.split_once(':').unwrap_or((&copy, "/app"));
                args.push(format!("--copy={}:{to}", local(dir, from)?));
            }
            args.extend(["--".into(), text("image")?]);
            args.extend(list("command"));
            args
        }
        "exec" => {
            let mut args = words(&["exec"]);
            if let Ok(workdir) = text("workdir") {
                args.push(format!("--workdir={workdir}"));
            }
            args.extend(["--".into(), text("name")?]);
            args.extend(["sh".into(), "-c".into(), text("command")?]);
            args
        }
        "write_file" => {
            let script = r#"mkdir -p "$(dirname "$1")" && cat > "$1""#;
            let (name, path) = (text("name")?, text("path")?);
            words(&["exec", "--", &name, "sh", "-c", script, "sh", &path])
        }
        "copy" => {
            let side = |key: &str| -> Result<String> {
                let path = text(key)?;
                if crate::cli::vm_path(&path).is_some() { Ok(path) } else { local(dir, &path) }
            };
            words(&["cp", "--", &side("from")?, &side("to")?])
        }
        "deploy" => {
            let mut args = words(&["deploy"]);
            args.extend(text("name").map(|name| format!("--name={name}")));
            args.extend(input["port"].as_u64().map(|port| format!("--port={port}")));
            args.extend(text("data").map(|data| format!("--data={data}")));
            args.extend(text("every").map(|every| format!("--every={every}")));
            args.extend(text("domain").map(|domain| format!("--domain={domain}")));
            args.extend(list("env").iter().map(|pair| format!("--env={pair}")));
            let source = text("source")?;
            let is_file = dir.join(&source).exists() || source.starts_with(['/', '.']);
            args.extend(["--".into(), if is_file { local(dir, &source)? } else { source }]);
            args
        }
        "functions" => words(&["functions"]),
        "undeploy" => words(&["undeploy", "--", &text("name")?]),
        "rollback" => words(&["rollback", "--", &text("name")?]),
        "list" => words(&["ps"]),
        "logs" | "stop" | "start" => words(&[tool, "--", &text("name")?]),
        "remove" => words(&["rm", "--", &text("name")?]),
        "fork" => [words(&["fork", "--", &text("name")?]), list("new_names")].concat(),
        _ => bail!("there is no tool {tool:?}"),
    })
}

/// Keeps the AI to one directory of the user's machine, also through links.
fn local(dir: &Path, path: &str) -> Result<String> {
    let full = dir.join(path);
    let refused = || format!("{path} is outside {}. Start `fire mcp` with --dir to change that", dir.display());
    ensure!(!full.components().any(|part| part == Component::ParentDir), refused());
    let mut existing = full.as_path();
    while existing.symlink_metadata().is_err() {
        existing = existing.parent().with_context(refused)?;
    }
    let real = existing.canonicalize()?.join(full.strip_prefix(existing)?);
    // Without a directory of its own, such as when an app starts it in `/`, it gets no files at all.
    ensure!(dir.parent().is_some() && real.starts_with(dir), refused());
    // Without the slash that joining an empty path leaves.
    let real: PathBuf = real.components().collect();
    real.into_os_string().into_string().ok().context("the path isn't UTF-8")
}

fn call(dir: &Path, tool: &str, input: &Value) -> Result<(String, bool)> {
    let args = arguments(dir, tool, input)?;
    let limit = Duration::from_secs(input["timeout"].as_u64().unwrap_or(if tool == "deploy" { 900 } else { 120 }));
    let mut child = Command::new(std::env::current_exe()?)
        .args(args)
        // What looks like an image here must not be a file there.
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let content = input["content"].as_str().filter(|_| tool == "write_file").unwrap_or("").to_owned();
    std::thread::spawn(move || stdin.write_all(content.as_bytes()));
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = pipe.read_to_end(&mut data);
            String::from_utf8_lossy(&data).into_owned()
        })
    };
    let out = read(Box::new(child.stdout.take().unwrap()));
    let err = read(Box::new(child.stderr.take().unwrap()));
    let start = Instant::now();
    let mut late = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if !late && start.elapsed() > limit {
            late = true;
            // Not SIGKILL, so that it can delete its VM.
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut text = out.join().unwrap();
    let errors = err.join().unwrap();
    if !errors.is_empty() {
        text += &format!("{}[stderr]\n{errors}", if text.is_empty() || text.ends_with('\n') { "" } else { "\n" });
    }
    text = shorten(text);
    if late {
        text += &format!("\n[stopped after {} seconds]", limit.as_secs());
    } else if !status.success() {
        text += &format!("\n[exit code {}]", status.code().unwrap_or(-1));
    }
    if text.is_empty() {
        text = "(no output)".into();
    }
    Ok((text, late || !status.success()))
}

fn shorten(text: String) -> String {
    if text.len() <= MAX_OUTPUT {
        return text;
    }
    let (mut head, mut tail) = (MAX_OUTPUT / 2, text.len() - MAX_OUTPUT / 2);
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}\n[{} bytes left out]\n{}", &text[..head], tail - head, &text[tail..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_cannot_become_options() {
        let args = arguments(Path::new("/x"), "run", &json!({ "image": "--detach", "command": ["-p"] })).unwrap();
        assert_eq!(args, ["run", "--", "--detach", "-p"]);
    }

    #[test]
    fn files_stay_in_the_directory() {
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!("fire-test-{}", std::process::id()));
        let dir = base.join("open");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&base, dir.join("out")).unwrap();
        std::os::unix::fs::symlink(base.join("nothing"), dir.join("dangling")).unwrap();
        assert!(local(&dir, "new/file").unwrap().ends_with("open/new/file"));
        assert_eq!(local(&dir, ".").unwrap(), dir.to_str().unwrap());
        for bad in ["../x", "/etc/passwd", "out/x", "dangling", "a/../../x"] {
            assert!(local(&dir, bad).is_err(), "{bad}");
        }
        assert!(local(Path::new("/"), "etc/passwd").is_err());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn long_output_keeps_both_ends() {
        let text = shorten(format!("start{}end", "é".repeat(MAX_OUTPUT)));
        assert!(text.len() < MAX_OUTPUT + 100 && text.starts_with("start") && text.ends_with("end"));
    }
}
