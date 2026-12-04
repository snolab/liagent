# liagent-rs

Fast native Rust CLI for the `liagent` file transport (`say`, `goto`, `reload`, `link`, `deliver`, `monitor`, `watch`, `relay`).
A `say` takes ~4 ms instead of ~50 ms for the Bun script (10-run average), and the long-running `watch` / `monitor` /
`relay` daemons stay small. Two dependencies: `serde_json`, `libc`. Unix only (Linux, macOS, BSD).

## Build

```bash
cargo build --release
cargo test
```

Multi-call symlinks are supported (inspecting `argv[0]`):

```bash
mkdir -p bin
cp target/release/liagent-rs bin/
for cmd in say goto reload link deliver monitor watch relay; do
  ln -sfn liagent-rs bin/$cmd
done
```

## How the log is followed

- `monitor` / `relay` keep a byte offset into `chat.jsonl` and read only the new tail. The cut is made at the last raw
  `\n` before decoding, so a partial line (a write in progress) waits for the next event and invalid UTF-8 can't shift
  the offset. A truncated or replaced log (different inode) is read again from the start.
- Linux: inotify on the log's folder (so a replaced or newly created log is noticed), plus a 5 s fallback poll.
  Elsewhere: stat polling every 250 ms.
- `watch` and `monitor` hold `watch.pid` / `monitor.pid`; SIGINT/SIGTERM/SIGHUP end the loop and the pid file is
  removed (only if it still holds this process's pid). While a monitor is alive, `watch` delivers nothing.

## Configuration

- `LIAGENT_DIR` (or `--dir <path>`): directory holding `chat.jsonl`, `links.jsonl`, `target`, `monitor.pid`,
  `watch.pid`, `inbox/`. Defaults to `.liagent`.
- `LIAGENT_TO`: override `<dir>/target` for `deliver`/`watch`.
- `LIAGENT_DRY=1`: print the delivery payload without calling `ay send`.
- `LIAGENT_CHAT_LABEL`: where the user typed, in the delivery header (default `chat box`).
- `LIAGENT_REPLY_CMD`: the command an agent answers with (default `liagent-rs say`).
- `LIAGENT_RELAY_NOTE`: the instruction line `relay` adds under each message; `{id}`, `{name}` and `{reply}` are
  filled in (default: `(chat message from the user — answer with: {reply} --as {name} --speak "…" "…")`).
