# Use fire from AI

Your AI gets machines of its own. It can run code, install things and break them, and your computer stays as it is.

## Connect it

[Install fire](../README.md#install), then run one of these in your project folder.

**Claude Code**

```sh
claude mcp add fire -- fire mcp --dir "$PWD"
```

**Codex**

```sh
codex mcp add fire -- fire mcp --dir "$PWD"
```

**Claude Desktop, Cursor and others** take it in their MCP settings:

```json
{
  "mcpServers": {
    "fire": {
      "command": "/Users/YOU/.local/bin/fire",
      "args": ["mcp", "--dir", "/Users/YOU/project"]
    }
  }
}
```

`which fire` shows the path for `command`.

## Ask it

- Run this script in a clean Ubuntu and tell me what breaks
- Test my project on Python 3.10 and 3.13
- Start Postgres, load this dump, then fork it and try the migration on the copy
- Deploy `hello.py` and show me the URL

## What it can do

| Tool | |
| --- | --- |
| `run` | Run a Docker image in a new VM |
| `exec`, `write_file`, `copy` | Work in a running VM |
| `list`, `logs` | See the VMs and their output |
| `fork` | Clone a running VM, with its memory |
| `stop`, `start`, `remove` | Stop, start again, delete |
| `deploy`, `functions`, `undeploy` | Put a function online, list, delete |

## What it can reach

- **Files:** only the `--dir` folder can be copied from and to. Without `--dir` it is the folder that fire starts in.
- **Network:** a VM reaches the internet and your local network.
- **Your VMs:** the AI can also use and delete the ones you made yourself.

## Let it read about fire

[llms.txt](https://svviitzerland.github.io/fire/llms.txt) has all commands and limits in one short file. Give an AI that link if it should write commands for you.
