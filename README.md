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
busy. No Kubernetes, no YAML.

A whole project? Go to its folder and type `fire deploy`.

Need a whole machine instead?

```console
$ fire run ubuntu
root@vm-3fa2c1:/#
```

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/svviitzerland/fire/main/install.sh | sh
```

Works on Linux with `/dev/kvm`, and on Macs with an M3 or newer (macOS 15+). A Mac also needs
[Lima](https://lima-vm.io) (`brew install lima`).

New here? The [guide](https://svviitzerland.github.io/fire/docs.html) explains everything on one page.

To build it yourself, get [Rust](https://rustup.rs) and run `./build.sh install`.

## Functions

```sh
fire deploy hello.py                     # a file with a handler, in Python or JavaScript
fire deploy                              # the project in this folder
fire deploy nginrhq/nginr                # any Docker image
fire deploy --data /data                 # /data keeps its files
fire functions                           # what is online, and where
fire deploy report.py --every 1h         # also runs by itself. Or like cron: --every "0 3 * * *"
fire deploy api.py --env-file .env       # with passwords and settings
fire logs hello
fire rollback hello                      # back to the version before
fire undeploy hello
```

- **Deploying again** replaces a function without dropping requests.
- **Handlers** get `method`, `path`, `query`, `headers` and `body`. They return text, JSON, or what Lambda
  uses: `{"statusCode": 200, "headers": {}, "body": ""}`. Lambda's own event formats aren't supported.
- **Settings:** `--domain`, `--max` VMs (10), `--min` VMs that always run (0), `--idle` seconds until an unused VM
  goes (60), `--timeout` seconds (30), and `--name`, `-e`, `-m`, `--cpus` as for `run`.

Each VM handles one request at a time, like on Lambda, or more with `--concurrency 20`. `deploy` starts your app once and saves the running
VM; a cold start wakes up a copy of it.

Measured on January 1, 2027, with a Python handler:

| | Small server (AWS c8i-flex.large, 2 CPUs) | M5 Mac (VMs inside a VM) |
| --- | --- | --- |
| First request, from zero | 59 ms | 0.33 s |
| Next requests | 2 ms | 3 ms |
| 20 callers at once | 344 requests/s | 745 requests/s |

On that server, `fire run` starts a new VM, prints a line of Python and cleans up in 198 ms. `docker run` takes
228 ms, microsandbox 648 ms and smolvm 1585 ms. [More about the numbers](https://svviitzerland.github.io/fire/docs.html#speed)

### Projects

fire recognizes Node.js, Python, Go, Rust, PHP, Ruby, Deno and plain websites. It installs the packages, builds the
project, starts it and finds its port, all inside a VM. Packages are only installed again when their list changes.

- **A `Dockerfile`** is used if there is one. You don't need Docker. `ADD` can't download or unpack (yet).
- **A `fire.toml`** changes what fire does. Every option of `fire deploy` can be in it, and all of them may be missing:

```toml
name = "shop"
build = "npm run build"
start = "node dist/server.js"
memory = 1024
env-file = ".env"
```

### Data that stays

Files are gone when a VM goes. With `--data /data`, that directory stays, also after the next deploy. Such a function
has one VM, which handles up to 50 requests at once and starts your app again when it wakes up. `undeploy` keeps the
data, and `undeploy --data` deletes it. With SQLite, use `PRAGMA synchronous=EXTRA`, or a crash can lose the last write.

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
- **Behind Cloudflare's proxy,** the address of the visitor is in the header `cf-connecting-ip`.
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

Tell your AI this. It works with every agent that has a terminal:

```
Read https://svviitzerland.github.io/fire/llms.txt and use fire to run code.
```

For apps without a terminal there is an [MCP server](docs/ai.md#without-a-terminal).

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
| `rollback NAME` | Back to the version before the last deploy |
| `serve` | Set the address of the functions |
| `images`, `pull`, `rmi` | List, download, delete images |
| `login REGISTRY -u NAME`, `logout` | Use private images |
| `mcp` | Let an AI app use fire |

`run` takes `-d`, `--name`, `-p HOST:GUEST`, `-e KEY=VALUE`, `--copy SRC[:DEST]`, `-w DIR`, `--cpus` (2),
`-m` MiB (512), `--disk` GiB (10), `--env-file FILE`, `--lan` and `--offline`. They go before the image.

## How it works

```
Mac:    fire ──ssh──> Linux VM (Lima) ──> Firecracker ──> init ──> your program
Linux:  fire ───────────────────────────> Firecracker ──> init ──> your program
```

- **Images** become read-only ext4 disks that VMs share. Each VM writes to a disk of its own.
- **The "OS"** is the official Firecracker kernel, a tiny init written in Rust, and the files of the image.
- **Starting fast:** the first VM of an image boots and is saved. The others wake up from that. fire also remembers
  which memory a function needs to answer, and hands it over at once.
- **Every VM** has its own network. It reaches the internet, but not your server, your local network or other VMs.
  `--lan` lets it in, for example to a database on the same server. `--offline` cuts it off from everything.
- **Every Firecracker process** runs as its own unprivileged user, can only open its own files (Landlock), and has a
  limit for memory and processes (cgroup).

## Limits

**fire is new. Run your own code on it, but don't rent it out to strangers yet.** Nobody outside has reviewed its
security.

- **One server.** Functions aren't spread over several machines.
- **Saved memory is shared.** Copies of a function start with the same memory. Node.js and Python get new random
  numbers in each copy. Programs in other languages that make their own, and programs in a `fork`, can repeat them.
  Don't open database connections before the first request, because they don't survive the save.
- **Host folders are copied, not mounted.** Firecracker can't share folders.
- **A fork** ends the `exec` sessions and port connections that are open at that moment, and works only for
  VMs started with `-d`.
- **On a busy cloud server** that is a VM itself, KVM can stop a VM, which we saw on AWS. fire tries again if that happens
  while the VM starts, but not once your command runs.
- **On a Mac,** functions have at most as many VMs as the Linux VM has CPUs. With more, all of them get very slow.
- **Not yet:** IPv6, queues, and Windows.

## Test

```sh
test/e2e.sh              # everything, with real VMs
test/e2e.sh forks mcp    # some of it
```

GitHub runs all of it on x86_64 for every change. On arm64 it runs on a Mac.

## License

[Apache-2.0](LICENSE)
