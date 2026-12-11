# liagent-rs

Fast native Rust CLI for the `liagent` file transport (`say`, `goto`, `reload`, `link`, `deliver`, `monitor`, `watch`, `relay`,
`tail`).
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
for cmd in say goto reload link deliver monitor watch relay lichat; do
  ln -sfn liagent-rs bin/$cmd
done
```

`lichat` is the same binary under a chat-friendly name: `lichat tail …`, `lichat say …` behave exactly like
`liagent-rs tail …`, `liagent-rs say …`; `lichat` alone prints the usage. (There is deliberately no bare `tail`
symlink — it would shadow coreutils.)

## `tail` — read a channel

```bash
lichat tail [-f] [-n N] [--unacked] [--json] [--from owner|friend|all] [--ack NAME] [CHANNEL]
```

A channel is a directory holding `chat.jsonl`. `CHANNEL` defaults to (and `.` means) the usual dir: `--dir`, else
`LIAGENT_DIR`, else `.liagent`.

- Prints a backlog — the last `N` (default 10) chat messages — and exits; with `-f` it then follows new ones until
  SIGINT/SIGTERM/SIGHUP or until the reader of its stdout goes away (a closed pipe exits 0, never a panic). If the
  log is truncated or replaced while following, the new file is treated like the start (backlog rules again), not
  replayed into the pipe.
- `--unacked`: the backlog is only the messages that have no delivery record — with `--ack NAME`, no delivery record
  `to` NAME (another consumer's ack doesn't count); without it, none at all. All of them by default; `-n N` caps it
  to the newest N. New messages in `-f` mode are always printed.
- `--from`: whose messages — `owner` (default: what the user typed in the box), `friend`, or `all` (any line with a
  `from`, agent replies included; delivery/goto/reload records never show). Careful piping `--from all` into an
  agent: it would be fed its own replies.
- Default output, one line per message, flushed after every line:
  `[<id>] (<page>) 〔ctx: …〕 〔voice: …〕 <text>` — page is the first word of the label, every line break (`\n`,
  `\r`, U+2028, U+2029, …) in the id/ctx/voice/text becomes ` ⏎ `, so one record is always exactly one line; the
  ctx/voice chips appear only when present.
- `--json`: the original JSONL line, passed through unchanged (key order and all), one per line.
- `--ack NAME`: after printing a message, append `{"kind":"delivery","id":…,"ok":true,"to":NAME,"at":…}` to
  `chat.jsonl`, so the chat box shows it as handled and `watch` won't deliver it again. A message already acked by
  NAME is not acked twice. Off by default — `tail` is a pure reader.

Feed the chat into a running agent — restart-safe (with agent-yes ≥ the next release, which adds `ay send .` and
`--reply`; `--lines` is already there):

```bash
lichat tail -f --unacked --ack pipe . | ay send . --lines --reply="lichat say" -
```

Messages typed while the pipe was down are picked up on restart (they have no `pipe` ack yet), and messages already
fed are not fed again. The trade-off: the ack is written as soon as the line is written to stdout — i.e. once it is
in the pipe buffer, not once `ay send` has delivered it — so this is *at most once*: a message in flight when
`ay send` dies (or that `ay send` fails to deliver) is acked but lost. Without `--unacked`, `-n 0` skips the backlog
entirely (messages typed while down are lost) and `-n N` re-feeds already-handled ones.

The TypeScript hub CLI (`liagent listen`) is the network-transport counterpart of `tail -f`.

## How the log is followed

- `monitor` / `relay` / `tail -f` keep a byte offset into `chat.jsonl` and read only the new tail. The cut is made at the last raw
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
