# agent-surface

A Rust library that lets people and AI agents drive the same native app, through one list of commands.

You describe each command once: its name, arguments, and how much harm it can do. From that list you get:

- a **local API** (HTTP on 127.0.0.1, with a token per client),
- an **MCP server**, for Claude and other agents,
- a **command line**,
- a **layout** of panels that a person can drag, an agent can move by name, and anyone can edit as a TOML file.

It draws nothing and needs no async runtime, so it fits an app you already have.

## The rules it keeps

| Level | What it's for | What happens |
| --- | --- | --- |
| `Read` | looking | runs |
| `Change` | easy to put back | runs, and is logged |
| `Destructive` | can lose something | the app asks the person first, every time (a dry run changes nothing, so it doesn't ask) |
| `UserOnly` | never an agent's business | listed, always refused |

- **Only the app can answer its own questions.** No endpoint, tool or command does.
- Your app can look at the values too, and allow, ask or refuse each call.
- A refusal gives the agent a fixed code and a fixed text. Details stay on the app's own screen.
- Your redaction hook sees everything an agent reads: answers, state, events and the change log.
- Commands run on your app's own thread, when it calls `poll`.
- Web pages can't use the API, even ones that reach 127.0.0.1.

What it doesn't protect against: another program running as the same user. It can read the app's folder, and so the tokens.

## Try it

```text
cargo run --example counter
cargo run --example counter -- list
cargo run --example counter -- do add by=2
cargo run --example counter -- do reset
```

The last one waits until you answer `y` in the first terminal.

To put it in your own app, see [docs/adopting.md](docs/adopting.md). For the API itself, see [docs/api.md](docs/api.md).

## State

Version 0.1: new, and it can still change. License: AGPL-3.0-only.
