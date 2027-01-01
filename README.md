<div align="center">

<img src="site/logo.svg" alt="" width="96" height="96">

# fire

**Shut up and boot.**

Your own AWS Lambda, on your own server. One program, one command, real Firecracker microVMs.

</div>

```python
# hello.py
def handler(event):
    return {"hello": event["query"].get("name", "world")}
```

```console
$ fire deploy hello.py
http://hello.localhost:8000
```

That's all. It sleeps when nobody calls it, wakes up when somebody does, and runs more VMs when it gets
busy. No Kubernetes, no YAML, no Dockerfile.

Need a whole machine instead?

```console
$ fire run ubuntu
root@vm-3fa2c1:/#
```

## Install

You need [Rust](https://rustup.rs), and on a Mac also [Lima](https://lima-vm.io) (`brew install lima`).

```sh
git clone https://github.com/svviitzerland/fire && cd fire && ./build.sh install
```

Works on Macs with an M3 or newer (macOS 15+), and on Linux with `/dev/kvm`.

## Functions

```sh
fire deploy hello.py                     # a file with a handler, in Python or JavaScript
fire deploy ./my-app                     # a project: package.json, app.py with requirements.txt, or index.html
fire deploy --port 80 nginrhq/nginr      # any Docker image
fire functions                           # what is online, and where
fire logs hello
fire undeploy hello
```

- **Deploying again** replaces a function without dropping requests.
- **A project's server** has to listen on `$PORT`.
- **Handlers** get `method`, `path`, `query`, `headers` and `body`. They return text, JSON, or what Lambda
  uses: `{"statusCode": 200, "headers": {}, "body": ""}`. Lambda's own event formats aren't supported.
- **Settings:** `--domain`, `--max` VMs (10), `--idle` seconds until an unused VM goes (60), `--timeout` seconds (30),
  and `--name`, `-e`, `-m`, `--cpus` as for `run`.

Each VM handles one request at a time, like on Lambda. `deploy` starts your app once and saves the running
VM; a cold start wakes up a copy of it. Measured on an M5 Mac, which runs VMs inside a VM:

| | |
| --- | --- |
| Deploy `hello.py` | 5 s |
| First request, from zero | 0.5 s |
| Next requests | 15 to 35 ms |
| 20 callers at once | 76 requests/s, or 217 with `--max 3` |

If your function mostly computes, a `--max` below the number of CPU cores is faster. If it mostly waits for
other services, go higher.

### Your own domain

On a Linux server, point the domain at it and say its name:

```console
$ fire deploy hello.py --domain api.example.com
https://api.example.com
```

HTTPS included. [nginr](https://github.com/svviitzerland/nginr) gets the certificate and renews it. fire uses the
nginr that runs on your server, or downloads one and runs it for you. Deploying again keeps the domain, and
`undeploy` takes it away.

- **A login, a rate limit or a firewall:** add it in the web interface of your nginr. fire leaves that alone.
- **Without HTTPS:** `fire serve --listen 0.0.0.0:80` puts every function at `http://NAME.example.com`, if
  `*.example.com` points at the server. `/NAME/` on any other name works too.

## Virtual machines

**Pick a system.** They download by themselves the first time you run them.

```sh
fire images              # what you have, and popular ones to try
fire pull alpine         # download ahead of time, or update
fire run debian          # open a shell in a new VM
```

**Run code.** The VM is deleted when the command ends.

```sh
fire run python python -c 'print(42)'
fire run --copy . node npm test            # copies this folder to /app first
```

**Keep one running.**

```sh
fire run -d --name web -p 8080:80 nginrhq/nginr    # http://localhost:8080
fire sh web                                        # open a shell in it
fire logs web
fire stop web                                      # its disk stays; `fire start web` brings it back
fire rm web
```

**Fork it.** Clone a running VM with its memory and processes, in about a second.

```sh
fire fork web test-1 test-2
```

## Use it from AI

Give your AI machines of its own, to run and break things in.

```sh
claude mcp add fire -- fire mcp --dir "$PWD"     # Claude Code
codex mcp add fire -- fire mcp --dir "$PWD"      # Codex
```

[Claude Desktop, Cursor and others](docs/ai.md) work too. The AI can copy files only from and to the `--dir`
folder. For an AI that should only know the commands, there is [llms.txt](https://svviitzerland.github.io/fire/llms.txt).

## Commands

| | |
| --- | --- |
| `run IMAGE [COMMAND]` | Start a new VM |
| `ps` | List VMs |
| `sh VM`, `exec VM COMMAND` | Work inside a VM |
| `cp FROM TO` | Copy files: `fire cp ./app web:/app` |
| `logs [-f] VM` | Show a VM's output |
| `fork VM [NAME...]` | Clone a running VM |
| `stop`, `start`, `rm` | Stop, start again, delete |
| `deploy SOURCE`, `functions`, `undeploy` | Put a function online, list, delete |
| `serve` | Set the address of the functions |
| `images`, `pull`, `rmi` | List, download, delete images |
| `mcp` | Let an AI app use fire |

`run` takes `-d`, `--name`, `-p HOST:GUEST`, `-e KEY=VALUE`, `--copy SRC[:DEST]`, `-w DIR`, `--cpus` (2),
`-m` MiB (512) and `--disk` GiB (10). They go before the image.

## How it works

```
Mac:    fire ──ssh──> Linux VM (Lima) ──> Firecracker ──> init ──> your program
Linux:  fire ───────────────────────────> Firecracker ──> init ──> your program
```

- **Images** become read-only ext4 disks that VMs share. Each VM writes to a disk of its own.
- **The "OS"** is the official Firecracker kernel, a tiny init written in Rust, and the files of the image.
- **Every VM** has its own network, and its Firecracker process runs as its own unprivileged user. VMs
  can't reach each other, but they can reach the internet and your local network.

## Limits

**fire is new. Run your own code on it, but don't rent it out to strangers yet.** Before that, it needs
Firecracker's jailer, cgroup limits, and a security review.

- **One server.** Functions aren't spread over several machines.
- **Saved memory is shared.** Copies of a function, and forks, start with the same keys, tokens and random
  seeds. Python's `random` gives every copy the same numbers; `secrets` doesn't. Don't open database
  connections before the first request, because they don't survive the save.
- **A VM can reach your local network**, not only the internet.
- **Host folders are copied, not mounted.** Firecracker can't share folders.
- **A fork** ends the `exec` sessions and port connections that are open at that moment, and works only for
  VMs started with `-d`.
- **Not yet:** private images, Dockerfile builds, IPv6, schedules, and queues.

## Test

```sh
test/e2e.sh              # everything, with real VMs
test/e2e.sh forks mcp    # some of it
```

GitHub runs all of it on x86_64 for every change. On arm64 it runs on a Mac.

## License

[Apache-2.0](LICENSE)
