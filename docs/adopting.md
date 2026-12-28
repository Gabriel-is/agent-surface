# Adding agent-surface to an app

The [counter example](../examples/counter.rs) is a whole app in about 100 lines. These are the steps.

## 1. List the commands

```rust
Command::new("recycle", Level::Destructive, "Move files to the Recycle Bin.")
    .arg("paths", Kind::Texts { items: 200, max: 4096 }, "Full paths.")
    .dry_run()
    .undoable()
```

Pick the level by the worst thing the command can do. If it depends on the values, use `Host::check`.

`state` and `changes` are always there. Add an `undo` command if you say things can be undone.

## 2. Implement `Host`

- `state` returns what an agent may know: what's open, what's selected.
- `check` looks at a call before it runs. Return `Ask` or `Refuse` when a value needs it. It runs again after the person said yes. If the text you give with `Ask` is different by then, they're asked again, so put what matters in it ("501 files").
- A dry run is never asked about. If its answer would tell too much, refuse it in `check`.
- `run` does it. When `call.dry_run` is set, say what would happen and change nothing.

`run` is on your app's thread, so hand slow work to a worker: return `Ran::Later`, and call `surface.complete(call.id, result)` when it ends. A worker that may break can hold `surface.finisher(call.id)` instead: dropped without an answer, it says that the call failed. The client waits, and the log says "done" only then.

## 3. Build it, and poll

```rust
let surface = Surface::builder("trees", VERSION, "A file explorer.")
    .commands(commands())
    .redact(my_redaction)
    .wake(move || ctx.request_repaint())
    .build();
// every frame:
surface.poll(&mut app);
```

## 4. Draw the questions

`surface.asks()` lists what needs an answer. Each question has its own `id`; a call that is asked about again is a new question. Show the client's name, what it wants and the values, as plain text: they come from an agent. Then call `surface.answer(id, yes)`.

Don't make "yes" the default button, and don't accept a key press that was meant for something else.

## 5. Let clients in

The person allows a client in your settings (`Clients::allow`, `Clients::forget`). `Server::start` runs the local API. Keep it off until the person turns it on.

`clients.json` is read again for every request and every second, in every running copy of the app. A forgotten client is out within that second, and what it still had waiting is refused. Call `Server::refresh` after a change to do it right away. Dropping the `Server` does the same for all of them.

Use a folder only the user can read, such as your app's folder under `%APPDATA%` or `~/.config`. On Windows the files get that folder's permissions.

For MCP, start your own program with a flag and call `mcp::serve` with a `Remote`. If your app already has an MCP server, mount `mcp::tools` and `mcp::call` on it.

## 6. Panels as data (if you want them)

- Describe each `Panel`: where it can go, whether it can be hidden, and its sizes. Add `layout::commands(&panels)` to your commands.
- Keep the `Layout` in a `Watched` file. Call its `poll` every frame, and `normalize` the layout after every load. Show the person what it says it dropped.
- In `run`, hand the call to `Layout::run`, then `save`. Keep a copy from before for your `undo`.
- When `poll` says `Broken`, show the person why. `save` is refused until they fix the file, so their edit isn't lost.

## 7. Test it

```rust
assert_eq!(agent_surface::conform::check(surface.manifest()), Vec::<String>::new());
```

This fails when a command has no description, doesn't say whether it can be undone, or is destructive without a dry run.

`surface.log()` is for your own screen: it has why something was refused, which agents never see. Call `surface.user_did` when the person does the same things by hand. Then the change log tells the whole story.
