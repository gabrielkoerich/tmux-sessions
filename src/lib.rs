//! Run a program in a detached tmux session and watch it. tmux gives the program a terminal,
//! keeps its output, and outlives the caller, so a daemon can restart and find its sessions again

use std::collections::{HashMap, HashSet};
use std::env;
use std::error;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::time;

/// macOS `sockaddr_un.sun_path` is 104 bytes including the NUL
const MAX_SOCK_PATH: usize = 103;

static ISOLATED_SEQ: AtomicU64 = AtomicU64::new(0);

/// What tmux says when the session, its pane or the whole server is already gone
const GONE: [&str; 4] = [
    "can't find session",
    "can't find pane",
    "no server running",
    "error connecting to",
];

/// A tmux command that did not run, or ran and failed
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// `tmux` could not be started, most often because it is not installed
    Spawn(io::Error),
    /// tmux exited with an error. `command` is the tmux subcommand, `stderr` what it printed
    Tmux {
        /// The tmux subcommand, such as `new-session`
        command: &'static str,
        /// What tmux printed on stderr, trimmed
        stderr: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(err) => write!(f, "failed to execute `tmux`: {err}"),
            Self::Tmux { command, stderr } => write!(f, "tmux {command} failed: {stderr}"),
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Spawn(err) => Some(err),
            Self::Tmux { .. } => None,
        }
    }
}

/// A session as `tmux list-sessions` reports it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// The full session name, prefix included
    pub name: String,
    /// When tmux created it, as a Unix timestamp
    pub created_at: Option<u64>,
}

/// A tmux server of its own: socket in a private temp dir, killed when the last clone drops
#[derive(Debug)]
struct IsolatedServer {
    dir: PathBuf,
    socket: String,
}

impl IsolatedServer {
    fn new() -> io::Result<Self> {
        loop {
            let seq = ISOLATED_SEQ.fetch_add(1, Ordering::Relaxed);
            // Short, so the socket path fits where the temp dir is deep. Not `tmux-`, which is
            // the name tmux gives its own socket dirs
            let name = format!("ts-{}-{seq}", process::id());
            let mut dir = env::temp_dir().join(&name);
            if dir.join("tmux.sock").to_string_lossy().len() >= MAX_SOCK_PATH {
                dir = Path::new("/tmp").join(&name);
            }
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    let socket = dir.join("tmux.sock").to_string_lossy().into_owned();
                    return Ok(Self { dir, socket });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
}

impl IsolatedServer {
    /// The arguments that point `tmux` at this server and skip the user's config
    fn args(&self) -> Vec<&str> {
        vec!["-S", self.socket.as_str(), "-f", "/dev/null"]
    }
}

impl Drop for IsolatedServer {
    fn drop(&mut self) {
        // kill-session leaves the server up when a config sets exit-empty off
        let _ = process::Command::new("tmux")
            .args(self.args())
            .arg("kill-server")
            .output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A handle on one tmux server and the sessions whose names start with one prefix
#[derive(Debug, Clone)]
pub struct Tmux {
    prefix: String,
    isolated: Option<Arc<IsolatedServer>>,
}

impl Tmux {
    /// The user's default tmux server. [`list`](Self::list) and the calls built on it see only
    /// sessions whose names start with `prefix`
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            isolated: None,
        }
    }

    /**
     * A tmux server of its own, for tests and for runs that must not touch the user's sessions.
     * It skips the user's config, and the server is killed when the last clone of this handle
     * drops
     *
     * # Errors
     *
     * The private directory for the socket could not be created
     **/
    pub fn isolated(prefix: impl Into<String>) -> io::Result<Self> {
        Ok(Self {
            prefix: prefix.into(),
            isolated: Some(Arc::new(IsolatedServer::new()?)),
        })
    }

    /// The prefix this handle lists sessions by
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// A `tmux` command on this handle's server, for a subcommand this crate has no method for
    pub fn command(&self) -> Command {
        let mut cmd = Command::new("tmux");
        cmd.args(self.server_args());
        cmd
    }

    /// [`command`](Self::command) as a blocking command, for `Drop` and for a CLI that attaches
    pub fn blocking_command(&self) -> process::Command {
        let mut cmd = process::Command::new("tmux");
        cmd.args(self.server_args());
        cmd
    }

    /// `tmux attach-session` on `name`. Run it with the terminal as its stdin and stdout
    pub fn attach_command(&self, name: &str) -> process::Command {
        let mut cmd = self.blocking_command();
        cmd.args(["attach-session", "-t", name]);
        cmd
    }

    fn server_args(&self) -> Vec<&str> {
        self.isolated
            .as_ref()
            .map_or_else(Vec::new, |server| server.args())
    }

    /**
     * Start a detached session called `name` that runs `command` in `cwd`. The session has one
     * window and one pane, and `command` is that pane's process. `env` reaches the process
     * through `new-session -e`, so nothing is written to disk, but the values are in tmux's
     * arguments while it starts
     *
     * # Errors
     *
     * tmux is not installed, or it refused the session, for example because the name is taken
     **/
    pub async fn create(
        &self,
        name: &str,
        cwd: &str,
        command: &str,
        env: &[(&str, &str)],
    ) -> Result<(), Error> {
        let mut cmd = self.command();
        cmd.args(["new-session", "-d", "-s", name, "-c", cwd]);
        for (key, value) in env {
            cmd.arg("-e").arg(format!("{key}={value}"));
        }
        cmd.arg(command);
        run("new-session", &mut cmd).await.map(drop)
    }

    /// True when a session called `name` exists
    pub async fn exists(&self, name: &str) -> bool {
        let mut cmd = self.command();
        cmd.args(["has-session", "-t", name]);
        cmd.output().await.is_ok_and(|out| out.status.success())
    }

    /// True while the process in the session's pane runs. False for a session that is gone
    pub async fn is_active(&self, name: &str) -> bool {
        let mut cmd = self.command();
        cmd.args(["list-panes", "-t", name, "-F", "#{pane_dead}"]);
        match cmd.output().await {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "0",
            _ => false,
        }
    }

    /**
     * Kill the session. One that is already gone is not an error
     *
     * # Errors
     *
     * tmux is not installed, or it failed for another reason than a missing session
     **/
    pub async fn kill(&self, name: &str) -> Result<(), Error> {
        let mut cmd = self.command();
        cmd.args(["kill-session", "-t", name]);
        ok_when_gone(run("kill-session", &mut cmd).await).map(drop)
    }

    /**
     * The last `lines` lines of the pane, plus what is on screen. Empty when the session is gone,
     * which happens when it ends between the caller's check and this call
     *
     * # Errors
     *
     * tmux is not installed, or it failed for another reason than a missing session
     **/
    pub async fn capture(&self, name: &str, lines: u32) -> Result<String, Error> {
        self.capture_from(name, &format!("-{lines}")).await
    }

    /**
     * The whole pane history. Empty when the session is gone
     *
     * # Errors
     *
     * tmux is not installed, or it failed for another reason than a missing session
     **/
    pub async fn capture_all(&self, name: &str) -> Result<String, Error> {
        self.capture_from(name, "-").await
    }

    async fn capture_from(&self, name: &str, start: &str) -> Result<String, Error> {
        let mut cmd = self.command();
        cmd.args(["capture-pane", "-t", name, "-p", "-S", start]);
        Ok(ok_when_gone(run("capture-pane", &mut cmd).await)?.unwrap_or_default())
    }

    /**
     * Type `text` into the session and press Enter
     *
     * # Errors
     *
     * tmux is not installed, or the session does not exist
     **/
    pub async fn send_keys(&self, name: &str, text: &str) -> Result<(), Error> {
        let mut cmd = self.command();
        cmd.args(["send-keys", "-t", name, text, "Enter"]);
        run("send-keys", &mut cmd).await.map(drop)
    }

    /**
     * Wait until the pane's process ends, then return the last 500 lines of the pane. Returns
     * an empty string when the session itself goes away first. tmux removes a session when its
     * process ends unless `remain-on-exit` is on, so without that option the result is empty
     *
     * # Errors
     *
     * The final capture failed for another reason than a missing session
     **/
    pub async fn wait_for_completion(&self, name: &str, poll: Duration) -> Result<String, Error> {
        loop {
            if !self.exists(name).await {
                return Ok(String::new());
            }
            if !self.is_active(name).await {
                return self.capture(name, 500).await;
            }
            time::sleep(poll).await;
        }
    }

    /**
     * Every session whose name starts with the prefix. Empty when no server runs
     *
     * # Errors
     *
     * tmux is not installed
     **/
    pub async fn list(&self) -> Result<Vec<Session>, Error> {
        let mut cmd = self.command();
        cmd.args(["list-sessions", "-F", "#{session_created} #{session_name}"]);
        let out = cmd.output().await.map_err(Error::Spawn)?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (created, name) = line.split_once(' ')?;
                name.starts_with(&self.prefix).then(|| Session {
                    name: name.to_string(),
                    created_at: created.parse().ok(),
                })
            })
            .collect())
    }

    /**
     * Every session on the server, with any prefix, mapped to whether its process still runs.
     * One tmux call for all of them. Empty when no server runs
     *
     * # Errors
     *
     * tmux is not installed
     **/
    pub async fn active_map(&self) -> Result<HashMap<String, bool>, Error> {
        let mut cmd = self.command();
        cmd.args(["list-panes", "-a", "-F", "#{pane_dead} #{session_name}"]);
        let out = cmd.output().await.map_err(Error::Spawn)?;
        if !out.status.success() {
            return Ok(HashMap::new());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(dead, name)| (name.to_string(), dead == "0"))
            .collect())
    }

    /**
     * [`list`](Self::list) with whether each session's process still runs, in two tmux calls
     *
     * # Errors
     *
     * tmux is not installed
     **/
    pub async fn snapshot(&self) -> Result<Vec<(Session, bool)>, Error> {
        let sessions = self.list().await?;
        let active = self.active_map().await?;
        Ok(sessions
            .into_iter()
            .map(|session| {
                let alive = active.get(&session.name).copied().unwrap_or(false);
                (session, alive)
            })
            .collect())
    }

    /**
     * The working directory of every pane on the server, with any prefix. Empty when no server
     * runs
     *
     * # Errors
     *
     * tmux is not installed
     **/
    pub async fn pane_paths(&self) -> Result<Vec<PathBuf>, Error> {
        let mut cmd = self.command();
        cmd.args(["list-panes", "-a", "-F", "#{pane_current_path}"]);
        let out = cmd.output().await.map_err(Error::Spawn)?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| PathBuf::from(line.trim()))
            .collect())
    }

    /**
     * Kill every session with the prefix that tmux created before `unix_timestamp`, and return
     * the names it killed. A session with no creation time stays
     *
     * # Errors
     *
     * tmux is not installed
     **/
    pub async fn kill_created_before(&self, unix_timestamp: u64) -> Result<Vec<String>, Error> {
        let mut killed = Vec::new();
        for session in self.list().await? {
            if session.created_at.is_some_and(|at| at < unix_timestamp)
                && self.kill(&session.name).await.is_ok()
            {
                killed.push(session.name);
            }
        }
        Ok(killed)
    }

    /// Poll until none of `names` exists or `timeout` passes. Returns the names still there
    pub async fn wait_until_gone(
        &self,
        names: &[String],
        poll: Duration,
        timeout: Duration,
    ) -> Vec<String> {
        let start = Instant::now();
        let mut remaining: HashSet<&String> = names.iter().collect();
        loop {
            let mut gone = Vec::new();
            for name in &remaining {
                if !self.exists(name).await {
                    gone.push(*name);
                }
            }
            for name in gone {
                remaining.remove(name);
            }
            if remaining.is_empty() || start.elapsed() >= timeout {
                break;
            }
            time::sleep(poll).await;
        }
        let mut left: Vec<String> = remaining.into_iter().cloned().collect();
        left.sort();
        left
    }

    /**
     * Set a variable in the session's environment. New windows and panes get it, the process
     * already running does not
     *
     * # Errors
     *
     * tmux is not installed, or the session does not exist
     **/
    pub async fn set_env(&self, name: &str, key: &str, value: &str) -> Result<(), Error> {
        let mut cmd = self.command();
        cmd.args(["set-environment", "-t", name, key, value]);
        run("set-environment", &mut cmd).await.map(drop)
    }

    /**
     * Remove a variable from the server's global environment, which every new session copies
     *
     * # Errors
     *
     * tmux is not installed, or no server runs
     **/
    pub async fn unset_global_env(&self, key: &str) -> Result<(), Error> {
        let mut cmd = self.command();
        cmd.args(["set-environment", "-gu", key]);
        run("set-environment", &mut cmd).await.map(drop)
    }
}

/// Run a tmux command and return its stdout
async fn run(command: &'static str, cmd: &mut Command) -> Result<String, Error> {
    let out = cmd.output().await.map_err(Error::Spawn)?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(Error::Tmux {
        command,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// `None` in place of the error tmux gives for a session, pane or server that is already gone
fn ok_when_gone(result: Result<String, Error>) -> Result<Option<String>, Error> {
    match result {
        Ok(stdout) => Ok(Some(stdout)),
        Err(Error::Tmux { stderr, .. }) if GONE.iter().any(|gone| stderr.contains(gone)) => {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}
