# mcp-napper

A small MCP stdio server that stands in for a bigger one. It answers the
handshake and the tool list from a manifest, and starts the real program only
while a tool call runs. An idle copy adds about 0.3 MB of memory, so a client
can keep one per server per session without the cost of a Node or Python
process for each. It works on Linux, macOS and Windows, and the program behind
it can be written in any language.

## How it works

1. The client starts `mcp-napper` in place of the server.
2. `mcp-napper` reads the manifest, and answers `initialize`,
   `server/discover` and `tools/list` from it.
3. For a tool call, it starts the command the manifest names, writes the call to
   its input as one line of JSON, and returns the line the command prints.
4. The process stays for a short time in case another call follows, and then
   its input is closed so that it exits.

It supports the MCP revisions with a handshake (2024-11-05 to 2025-11-25) and
the stateless 2026-07-28 revision, and the client picks. The program behind it
doesn't need to know which one is in use.

## Install and build

```bash
cargo build --release
```

The binary is `target/release/mcp-napper`.

To build it for every system from Linux, install
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild), Zig and Bun, add
the Rust targets listed in `scripts/build.ts`, and run:

```bash
bun run build
```

| Folder in `bin/` | System | Tested |
|---|---|---|
| `linux-x64` | Linux on x86-64, any distribution | yes |
| `linux-arm64` | Linux on ARM, any distribution | in an emulator |
| `win32-x64` | Windows on x86-64 | yes |
| `win32-arm64` | Windows on ARM | not yet |
| `darwin-arm64` | macOS on Apple Silicon | not yet |
| `darwin-x64` | macOS on Intel | not yet |

## Add to an MCP client

With a manifest file:

```json
{
  "mcpServers": {
    "example": {
      "command": "/path/to/mcp-napper",
      "args": ["/path/to/example-mcp/dist/manifest.json"]
    }
  }
}
```

With a command that prints the manifest, for a server whose tools depend on its
environment or configuration:

```json
{
  "mcpServers": {
    "example": {
      "command": "/path/to/mcp-napper",
      "args": ["--", "node", "/path/to/example-mcp/dist/cli.js", "manifest"]
    }
  }
}
```

Both are read when the client starts the server, and again when something in
`watch` changes.

## The manifest

```json
{
  "manifestVersion": 1,
  "serverInfo": { "name": "example", "version": "1.0.0" },
  "instructions": "Optional text for the model.",
  "run": [
    { "command": "node", "args": ["${dir}/cli.js", "call"] },
    { "command": "bun", "args": ["${dir}/cli.js", "call"] }
  ],
  "keepAliveMs": 10000,
  "maxProcesses": 8,
  "tools": [
    {
      "definition": {
        "name": "count_words",
        "description": "Counts the words in a text.",
        "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
      },
      "cancellable": true
    }
  ]
}
```

| Field | Meaning | Default |
|---|---|---|
| `manifestVersion` | Must be `1`. | required |
| `serverInfo` | Sent to the client as it is. | required |
| `instructions` | Sent to the client as it is. | none |
| `run` | Commands that can run a call. The first one found on this computer is used. | required, here or on each tool |
| `keepAliveMs` | How long a process waits for another call. `0` ends it after each call. | `10000` |
| `maxProcesses` | How many processes can run at once. Further calls wait. Use `1` for a program that keeps state between calls. | `8` |
| `watch` | Files and folders whose changes mean that the tools may have changed. See [Tool changes](#tool-changes). | none |
| `tools[].definition` | The tool as `tools/list` returns it. | required |
| `tools[].cancellable` | Whether a cancelled call is stopped. Leave it out for a tool that writes or sends something. | `false` |
| `tools[].run`, `tools[].keepAliveMs` | Replace the manifest's values for this tool. | the manifest's values |

A command without a slash is looked up in `PATH`. `${dir}` is the folder the
manifest file is in. It works in `run` and `watch`, and only in a file. A
manifest command prints full paths. A field that isn't in this table
is an error, so that a misspelled one doesn't go unnoticed.

## The command behind it

The command reads one call per line and writes one result per line, until its
input closes:

```
< {"tool":"count_words","arguments":{"text":"a b"}}
> {"content":[{"type":"text","text":"2"}]}
```

- **The result is an MCP tool result.** It can have several content blocks,
  images, `structuredContent` and `isError`.
- **A process gets one call at a time.** Calls that arrive together go to
  separate processes, and only one of them is kept afterwards.
- **The command checks the arguments.** `arguments` is left out when the client
  didn't send any.
- **Lines end at `\n` only.** JSON strings can contain other line separators,
  such as U+2028, which Node's `readline` also splits on.
- **It should exit when its input closes.** It's killed 2 seconds later if it hasn't.
- **It runs in the client's working folder,** and `MCP_CLIENT_PID` is the process
  ID of the client. A server that used its parent's process ID to find the
  session reads this variable instead.
- **Other output is passed to stderr,** such as a library's log messages.

## Tool changes

A server whose tools depend on its configuration lists what to watch:

```json
"watch": ["/home/me/.config/example-mcp", "/home/me/.cache/example-mcp/tools.json"]
```

- **A folder counts as changed when a file is added or removed.** Writing to a
  file that's already in it doesn't count, so refreshing a token does nothing.
- **A file counts as changed when it's written, created or deleted.** Any program
  can trigger an update by writing to a watched file.
- **The path doesn't have to exist yet.**

After a change, `mcp-napper` waits 0.2 to 2.2 seconds and reads the manifest
again. The time is random, because every session notices the change at the same
moment and they would otherwise all start a process at once. If the new manifest
is different, the processes kept from before are replaced, and running calls
finish first. If the tools are different, the client is told to fetch them again.
If the manifest can't be read, the current tools stay.

Nothing runs between changes: the operating system reports them.

## Cancelling, failures and the end of a session

- When the client cancels a call to a tool with `cancellable: true`, its process
  and everything that process started are killed. Any other call runs to the end,
  and its result is dropped. A call that was still waiting never starts.
- When a process ends without a result, the call returns an error with the exit
  status and the last 2000 bytes of its stderr. Other calls aren't affected.
- When the client closes the input or sends a signal, every process is stopped,
  including calls that aren't cancellable.
- When `mcp-napper` itself is killed, Linux and Windows end the processes it
  started. On macOS, a process ends when it next reads its input.
- A process that moves itself out of its process group on Linux and macOS isn't
  tracked, so it isn't stopped.

## What it doesn't do

It serves tools only, without prompts or resources. It doesn't pass on progress
or other notifications from the program.

## Development

```bash
cargo test
```

The tests run the built binary against `tests/support/fake_cli.rs`. To run them on
Windows from WSL, build with
`cargo zigbuild --tests --examples --bins --target x86_64-pc-windows-gnu` and
start the `wrapper-*.exe` it creates under `target`. The Linux ARM build runs the
same way under `qemu-aarch64`, with `--test-threads=1`, because the emulator can
freeze when a program with several threads starts another one.

## License

[PolyForm Strict License 1.0.0](LICENSE.md)
