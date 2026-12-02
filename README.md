# tmux-sessions

[![CI](https://github.com/gabrielkoerich/tmux-sessions/actions/workflows/ci.yml/badge.svg)](https://github.com/gabrielkoerich/tmux-sessions/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/gabrielkoerich/tmux-sessions)](https://github.com/gabrielkoerich/tmux-sessions/releases/latest) [![crates.io](https://img.shields.io/crates/v/tmux-sessions)](https://crates.io/crates/tmux-sessions) [![docs.rs](https://img.shields.io/docsrs/tmux-sessions)](https://docs.rs/tmux-sessions) [![License](https://img.shields.io/crates/l/tmux-sessions)](LICENSE)

Run a program in a detached tmux session and watch it. An async Rust crate on tokio.

tmux gives the program a terminal, keeps its output, and outlives the caller. A daemon can start a long job, restart, and find the job's session again by name. A person can attach to the same session to see what the program is doing.

```rust
use std::time::Duration;
use tmux_sessions::Tmux;

let tmux = Tmux::new("job-");

tmux.create("job-42", "/srv/app", "make test", &[("CI", "1")]).await?;

while tmux.is_active("job-42").await {
    let tail = tmux.capture("job-42", 50).await?;
    // show or store the last 50 lines
    tokio::time::sleep(Duration::from_secs(2)).await;
}

tmux.kill("job-42").await?;
```

## What it does

| Call | Result |
|---|---|
| `create(name, cwd, command, env)` | A detached session with one pane that runs `command` |
| `exists(name)` | The session exists |
| `is_active(name)` | The pane's process still runs |
| `capture(name, lines)`, `capture_all(name)` | Pane text. Empty when the session is gone |
| `send_keys(name, text)` | Types `text` and presses Enter |
| `wait_for_completion(name, poll)` | Returns the last 500 lines when the process ends |
| `kill(name)` | Kills the session. One that is already gone is not an error |
| `list()` | Sessions whose names start with the prefix, with creation time |
| `snapshot()` | `list()` with whether each process still runs |
| `active_map()` | Every session on the server mapped to alive or dead, in one tmux call |
| `pane_paths()` | The working directory of every pane on the server |
| `kill_created_before(unix_timestamp)` | Kills prefixed sessions older than a time and returns their names |
| `wait_until_gone(names, poll, timeout)` | Returns the names still there after the timeout |
| `set_env`, `unset_global_env` | Session and global environment |
| `attach_command(name)` | A `std::process::Command` that attaches a terminal |
| `command()`, `blocking_command()` | A `tmux` command on the same server, for anything else |

The prefix scopes `list`, `snapshot` and `kill_created_before`, so a program only sweeps sessions it made. Calls that take a name work on any session.

## Tests without touching your sessions

`Tmux::isolated` starts a tmux server of its own. The socket is in a private temp directory, your `~/.tmux.conf` is skipped, and the server is killed when the last clone of the handle drops.

```rust
let tmux = Tmux::isolated("test-")?;
tmux.create("test-a", "/tmp", "sleep 30", &[]).await?;
assert!(tmux.exists("test-a").await);
// the server and its sessions go away here
```

## Limits

- Values passed in `env` are in tmux's arguments while the session starts, so another user on the machine can see them in `ps` for that moment.
- tmux removes a session when its process ends, unless `remain-on-exit` is on. Without that option `wait_for_completion` returns an empty string, and the output must be read while the program runs or written to a file by the command itself.
- One window and one pane per session. Calls that read a pane target the session's first pane.
- Unix only. It needs `tmux` on `PATH` and was tested with tmux 3.8.
- Every call starts a `tmux` process. `active_map` and `snapshot` exist so a loop over many sessions costs one or two processes per pass.

## Install

```bash
cargo add tmux-sessions
```

## Develop

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
DYLINT_RUSTFLAGS="-D warnings" cargo dylint --all -- --all-targets
cargo test
```

The tests run real tmux, each on an isolated server.
