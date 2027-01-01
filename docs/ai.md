# Use fire from AI

Your AI gets machines of its own. It can run code, install things and break them, and your computer stays as it is.

[Install fire](../README.md#install), then tell your AI this:

```
Read https://svviitzerland.github.io/fire/llms.txt and use fire to run code.
```

That works with every AI that has a terminal. To make it last, put the line into the file with your instructions, such as `AGENTS.md`.

## Without a terminal

Some apps only take MCP servers. Add this one in their settings:

```json
{
  "mcpServers": {
    "fire": { "command": "fire", "args": ["mcp", "--dir", "/path/to/project"] }
  }
}
```

If the app doesn't find `fire`, write the whole path, which `which fire` shows.

Over MCP, the AI can copy files only from and to the `--dir` folder. With a terminal it can do what your terminal can.

## Ask it

- Run this script in a clean Ubuntu and tell me what breaks
- Test my project on Python 3.10 and 3.13
- Start Postgres, load this dump, then fork it and try the migration on the copy
- Deploy `hello.py` and show me the URL

## Good to know

- A VM reaches the internet, but not your computer or your local network. `--offline` takes away the internet too.
- The AI can also use and delete VMs that you made yourself.
