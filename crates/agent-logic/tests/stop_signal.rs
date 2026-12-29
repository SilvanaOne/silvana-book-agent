//! SIGTERM sent to this test process, which every listener in it receives.
//! Its own test binary: no other test can be stopped by it, and one test sends at a time.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::disallowed_methods, reason = "a test that fails only stops the test")]

use std::time::Duration;

use tokio::sync::Mutex;

static TURN: Mutex<()> = Mutex::const_new(());

fn send_sigterm() {
    let pid = std::process::id().to_string();
    // The shell's own kill: a slim image has no program of that name.
    let sent = std::process::Command::new("/bin/sh").args(["-c", "kill -TERM \"$0\"", pid.as_str()]).status().unwrap();
    assert!(sent.success());
}

#[tokio::test]
async fn ar7_a_sigterm_is_a_stop_signal_as_ctrl_c_is() {
    let _turn = TURN.lock().await;
    // A listener in place before the signal is sent, so the signal cannot end the test run.
    let _listener = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    let waiting = tokio::spawn(agent_logic::runner::stop_signal());
    tokio::time::sleep(Duration::from_millis(200)).await;
    send_sigterm();
    let got = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    assert!(matches!(got, Ok(Ok(Ok(())))), "{got:?}");
}

#[test]
fn ar17_a_sigterm_before_the_agents_watcher_is_counted_not_fatal() {
    let _turn = TURN.blocking_lock();
    // As signer mode's start: a first runtime makes the listeners, then ends.
    let first = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut passed_on = first.block_on(async {
        agent_logic::runner::hold_stop_signals().unwrap();
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap()
    });
    drop(first);
    // No runtime and no watcher run now: the signal is held, not fatal.
    send_sigterm();
    let agent = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    agent.block_on(async {
        // The agent's runtime passes the signal on before the watch starts, which still counts it.
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), passed_on.recv()).await, Ok(Some(())));
        agent_logic::runner::watch_stop_signals().unwrap();
        let wait = agent_logic::runner::unless_stopped(std::future::pending::<()>());
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), wait).await, Ok(None));
        assert!(agent_logic::runner::stop_requested());
    });
}
