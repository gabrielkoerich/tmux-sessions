//! Runs real tmux on a server of its own, so these tests never touch the user's sessions

use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tmux_sessions::{Error, Tmux};
use tokio::time;

const POLL: Duration = Duration::from_millis(50);

fn tmux() -> Tmux {
    Tmux::isolated("t-").expect("a temp dir for the tmux socket")
}

fn cwd() -> String {
    env::temp_dir()
        .canonicalize()
        .expect("the temp dir exists")
        .to_string_lossy()
        .into_owned()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs()
}

/// Poll the pane until it holds `needle`, and return its text
async fn pane_with(tmux: &Tmux, name: &str, needle: &str) -> String {
    for _ in 0..100 {
        let text = tmux.capture(name, 100).await.expect("capture works");
        if text.contains(needle) {
            return text;
        }
        time::sleep(POLL).await;
    }
    panic!("the pane of {name} never showed {needle}");
}

#[tokio::test]
async fn a_session_runs_until_it_is_killed() {
    let tmux = tmux();
    assert!(!tmux.exists("t-run").await);

    tmux.create("t-run", &cwd(), "sleep 30", &[]).await.unwrap();
    assert!(tmux.exists("t-run").await);
    assert!(tmux.is_active("t-run").await);

    tmux.kill("t-run").await.unwrap();
    assert!(!tmux.exists("t-run").await);
    assert!(!tmux.is_active("t-run").await);
}

#[tokio::test]
async fn a_name_that_is_taken_is_an_error() {
    let tmux = tmux();
    tmux.create("t-dup", &cwd(), "sleep 30", &[]).await.unwrap();
    let err = tmux
        .create("t-dup", &cwd(), "sleep 30", &[])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Tmux { command: "new-session", stderr } if stderr.contains("duplicate")),
        "{err}"
    );
}

#[tokio::test]
async fn capture_reads_what_the_program_printed() {
    let tmux = tmux();
    let command = "sh -c 'echo hello-from-pane; sleep 30'";
    tmux.create("t-out", &cwd(), command, &[]).await.unwrap();

    pane_with(&tmux, "t-out", "hello-from-pane").await;
    let all = tmux.capture_all("t-out").await.unwrap();
    assert!(all.contains("hello-from-pane"), "{all}");
}

#[tokio::test]
async fn env_reaches_the_program() {
    let tmux = tmux();
    let command = "sh -c 'echo got=$GREETING-$OTHER; sleep 30'";
    let env = [("GREETING", "hi there"), ("OTHER", "x=y")];
    tmux.create("t-env", &cwd(), command, &env).await.unwrap();

    pane_with(&tmux, "t-env", "got=hi there-x=y").await;
}

#[tokio::test]
async fn the_program_starts_in_the_given_directory() {
    let tmux = tmux();
    let command = "sh -c 'pwd; sleep 30'";
    tmux.create("t-cwd", &cwd(), command, &[]).await.unwrap();

    pane_with(&tmux, "t-cwd", &cwd()).await;
    let paths = tmux.pane_paths().await.unwrap();
    assert!(
        paths.iter().any(|path| path.to_string_lossy() == cwd()),
        "{paths:?}"
    );
}

#[tokio::test]
async fn send_keys_types_a_line() {
    let tmux = tmux();
    tmux.create("t-keys", &cwd(), "cat", &[]).await.unwrap();

    tmux.send_keys("t-keys", "typed-by-test").await.unwrap();
    // cat prints the line back, so it shows twice: once typed, once echoed
    let text = pane_with(&tmux, "t-keys", "typed-by-test\ntyped-by-test").await;
    assert_eq!(text.matches("typed-by-test").count(), 2, "{text}");

    let err = tmux.send_keys("t-missing", "x").await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::Tmux {
                command: "send-keys",
                ..
            }
        ),
        "{err}"
    );
}

#[tokio::test]
async fn a_session_that_is_gone_is_not_an_error() {
    let tmux = tmux();
    // No server at all
    tmux.kill("t-none").await.unwrap();
    assert_eq!(tmux.capture("t-none", 10).await.unwrap(), "");
    assert!(tmux.list().await.unwrap().is_empty());
    assert!(tmux.active_map().await.unwrap().is_empty());
    assert!(tmux.pane_paths().await.unwrap().is_empty());

    // A server with another session
    tmux.create("t-live", &cwd(), "sleep 30", &[])
        .await
        .unwrap();
    tmux.kill("t-none").await.unwrap();
    assert_eq!(tmux.capture("t-none", 10).await.unwrap(), "");
    assert_eq!(tmux.capture_all("t-none").await.unwrap(), "");
}

#[tokio::test]
async fn wait_for_completion_returns_when_the_session_ends() {
    let tmux = tmux();
    tmux.create("t-keep", &cwd(), "sleep 30", &[])
        .await
        .unwrap();
    tmux.create("t-short", &cwd(), "sleep 0.3", &[])
        .await
        .unwrap();

    // Without remain-on-exit tmux removes the session with its process
    let output = tmux.wait_for_completion("t-short", POLL).await.unwrap();
    assert_eq!(output, "");
    assert!(!tmux.exists("t-short").await);
}

#[tokio::test]
async fn wait_for_completion_returns_the_output_of_a_pane_that_stays() {
    let tmux = tmux();
    tmux.create("t-keep", &cwd(), "sleep 30", &[])
        .await
        .unwrap();
    let status = tmux
        .command()
        .args(["set-option", "-g", "remain-on-exit", "on"])
        .status()
        .await
        .unwrap();
    assert!(status.success());

    let command = "sh -c 'echo last-words; sleep 0.3'";
    tmux.create("t-done", &cwd(), command, &[]).await.unwrap();
    let output = tmux.wait_for_completion("t-done", POLL).await.unwrap();

    assert!(output.contains("last-words"), "{output}");
    assert!(tmux.exists("t-done").await);
    assert!(!tmux.is_active("t-done").await);
    assert_eq!(tmux.active_map().await.unwrap().get("t-done"), Some(&false));
}

#[tokio::test]
async fn list_sees_only_its_prefix() {
    let tmux = tmux();
    let started = now();
    tmux.create("t-one", &cwd(), "sleep 30", &[]).await.unwrap();
    tmux.create("t-two", &cwd(), "sleep 30", &[]).await.unwrap();
    tmux.create("other", &cwd(), "sleep 30", &[]).await.unwrap();

    let mut names: Vec<String> = Vec::new();
    for session in tmux.list().await.unwrap() {
        let created = session.created_at.unwrap();
        assert!((started..=now()).contains(&created), "{created}");
        names.push(session.name);
    }
    names.sort();
    assert_eq!(names, ["t-one", "t-two"]);

    // The map and the pane list cover the whole server
    let active = tmux.active_map().await.unwrap();
    assert_eq!(active.len(), 3, "{active:?}");
    assert!(active.values().all(|alive| *alive));
    assert_eq!(tmux.pane_paths().await.unwrap().len(), 3);

    let snapshot = tmux.snapshot().await.unwrap();
    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.iter().all(|(_, alive)| *alive));
}

#[tokio::test]
async fn kill_created_before_spares_newer_and_foreign_sessions() {
    let tmux = tmux();
    tmux.create("t-old", &cwd(), "sleep 30", &[]).await.unwrap();
    tmux.create("other", &cwd(), "sleep 30", &[]).await.unwrap();

    assert!(tmux.kill_created_before(0).await.unwrap().is_empty());
    assert!(tmux.exists("t-old").await);

    let killed = tmux.kill_created_before(now() + 3600).await.unwrap();
    assert_eq!(killed, ["t-old"]);
    assert!(!tmux.exists("t-old").await);
    assert!(tmux.exists("other").await);
}

#[tokio::test]
async fn wait_until_gone_names_the_sessions_still_there() {
    let tmux = tmux();
    tmux.create("t-stays", &cwd(), "sleep 30", &[])
        .await
        .unwrap();
    tmux.create("t-goes", &cwd(), "sleep 0.3", &[])
        .await
        .unwrap();
    let names = [
        "t-stays".to_string(),
        "t-goes".to_string(),
        "t-never".to_string(),
    ];

    let left = tmux
        .wait_until_gone(&names, POLL, Duration::from_secs(2))
        .await;
    assert_eq!(left, ["t-stays"]);

    tmux.kill("t-stays").await.unwrap();
    let left = tmux
        .wait_until_gone(&names, POLL, Duration::from_secs(2))
        .await;
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn two_isolated_servers_do_not_see_each_other() {
    let first = tmux();
    let second = tmux();
    first
        .create("t-mine", &cwd(), "sleep 30", &[])
        .await
        .unwrap();

    assert!(first.exists("t-mine").await);
    assert!(!second.exists("t-mine").await);
    assert!(second.list().await.unwrap().is_empty());

    // A clone shares the server, and the server lives until the last clone drops
    let clone = first.clone();
    drop(first);
    assert!(clone.exists("t-mine").await);
}

#[tokio::test]
async fn session_and_global_environment() {
    let tmux = tmux();
    tmux.create("t-vars", &cwd(), "sleep 30", &[])
        .await
        .unwrap();
    let show = |args: &'static [&'static str]| {
        let tmux = tmux.clone();
        async move {
            let out = tmux.command().args(args).output().await.unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
    };

    tmux.set_env("t-vars", "COLOR", "blue").await.unwrap();
    let vars = show(&["show-environment", "-t", "t-vars"]).await;
    assert!(vars.contains("COLOR=blue"), "{vars}");

    let status = tmux
        .command()
        .args(["set-environment", "-g", "SHARED", "1"])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    assert!(show(&["show-environment", "-g"]).await.contains("SHARED=1"));

    tmux.unset_global_env("SHARED").await.unwrap();
    assert!(!show(&["show-environment", "-g"]).await.contains("SHARED=1"));
}

#[tokio::test]
async fn attach_command_targets_the_session_on_this_server() {
    let tmux = tmux();
    let cmd = tmux.attach_command("t-a");
    let args: Vec<String> = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    assert_eq!(args[0], "-S");
    assert_eq!(
        args[2..],
        ["-f", "/dev/null", "attach-session", "-t", "t-a"]
    );
    assert_eq!(tmux.prefix(), "t-");
}
