use std::{
    io::Read as _,
    os::unix::process::ExitStatusExt as _,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use nix::sys::signal::Signal;
use signal_hook::{
    consts::signal::{SIGINT, SIGTERM},
    low_level,
};

use super::{consts, *};

pub(super) fn signals() -> std::sync::MutexGuard<'static, ()> {
    static SIGNALS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SIGNALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn shell(script: &str) -> Child {
    spawn(
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .expect("sh spawns")
}

/// A store asked to stop finishes its writes; one killed loses them.
#[test]
fn terminate_lets_the_command_stop_on_its_own() {
    let mut child = spawn(
        Command::new("sh")
            .args([
                "-c",
                "trap 'exit 0' TERM; echo ready; while :; do sleep 0.05; done",
            ])
            .stdout(Stdio::piped()),
    )
    .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut ready).unwrap();
    assert_eq!(ready, "ready\n");

    let status = terminate(&mut child, consts::GRACE).unwrap();

    assert_eq!(status.code(), Some(0), "{status}");
}

/// A command that does not stop when asked is killed once its grace is
/// up, so whoever asked is never held by it.
#[test]
fn terminate_kills_a_command_that_outlives_its_grace() {
    let mut child = spawn(
        Command::new("sh")
            .args([
                "-c",
                "trap '' TERM; echo ready; while :; do sleep 0.05; done",
            ])
            .stdout(Stdio::piped()),
    )
    .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut ready).unwrap();
    assert_eq!(ready, "ready\n");

    let status = terminate(&mut child, Duration::from_millis(200)).unwrap();

    assert_eq!(status.signal(), Some(Signal::SIGKILL as i32), "{status}");
}

#[test]
fn supervised_command_returns_its_exit_status() {
    let mut child = shell("exit 7");
    assert_eq!(
        supervise(&mut child, None, Some(Duration::from_secs(5)))
            .unwrap()
            .code(),
        Some(7)
    );
}

#[test]
fn an_early_leader_exit_releases_its_descendants() {
    let mut child = spawn(
        Command::new("sh")
            .args(["-c", "sleep 30 & echo ready; exit 7"])
            .stdout(Stdio::piped()),
    )
    .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut ready).unwrap();
    assert_eq!(ready, "ready\n");
    assert_eq!(supervise(&mut child, None, None).unwrap().code(), Some(7));
    let (closed, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        closed.send(stdout.read_to_end(&mut bytes)).unwrap();
    });
    receive
        .recv_timeout(Duration::from_secs(2))
        .expect("descendant outlived the command")
        .unwrap();
}

#[test]
fn control_command_deadline_stops_a_pipe_holding_descendant() {
    let start = Instant::now();
    let result = output(
        Command::new("sh").args(["-c", "sleep 30 & wait"]),
        None,
        Duration::from_millis(100),
    );
    assert!(result.unwrap_err().to_string().contains("deadline"));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn bounded_output_stops_a_stalled_command_and_its_children() {
    let started = Instant::now();
    let result = bounded_output(
        Command::new("sh").args(["-c", "sleep 30 & wait"]),
        Duration::from_millis(100),
        16,
    );
    assert!(result.unwrap_err().to_string().contains("deadline"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn bounded_output_stops_a_writer_before_it_exits() {
    let started = Instant::now();
    let result = bounded_output(
        Command::new("sh").args(["-c", "printf 123456789; sleep 30 & wait"]),
        Duration::from_secs(30),
        8,
    );
    assert!(result.unwrap_err().to_string().contains("limit"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn cancellation_stops_the_child_group_and_preserves_an_unrelated_child() {
    let mut unrelated = shell("sleep 30");
    let _signals = signals();
    let cancel = Cancel::install().unwrap();
    let mut owned = spawn(
        Command::new("sh")
            .args(["-c", "sleep 30 & echo ready; wait"])
            .stdout(Stdio::piped()),
    )
    .unwrap();
    let mut stdout = std::io::BufReader::new(owned.stdout.take().unwrap());
    let mut ready = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut ready).unwrap();
    assert_eq!(ready, "ready\n");
    for signal in [SIGINT, SIGTERM] {
        low_level::raise(signal).unwrap();
        assert_eq!(
            check(Some(&cancel)).unwrap_err().to_string(),
            format!("run cancelled by signal {signal}")
        );
    }
    let error = supervise(&mut owned, Some(&cancel), None).unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    assert!(owned.try_wait().unwrap().is_some());
    let (closed, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        closed.send(stdout.read_to_end(&mut bytes)).unwrap();
    });
    receive
        .recv_timeout(Duration::from_secs(2))
        .expect("descendant still holds stdout")
        .unwrap();
    assert!(unrelated.try_wait().unwrap().is_none());
    stop(&mut unrelated, "unrelated test process").unwrap();
}

#[cfg(target_os = "macos")]
mod native {
    use std::{io::Write as _, os::unix::process::CommandExt as _};

    use nix::libc;

    use super::{super::macos, *};

    #[test]
    fn a_zombie_group_member_does_not_replace_the_leaders_exit_status() {
        let mut leader = spawn(
            Command::new("sh")
                .args(["-c", "read ready; exit 7"])
                .stdin(Stdio::piped()),
        )
        .unwrap();
        let group = i32::try_from(leader.id()).unwrap();
        let mut zombie = Command::new("sh")
            .args(["-c", "exit 0"])
            .process_group(group)
            .spawn()
            .unwrap();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: info is writable siginfo_t storage; zombie is our unreaped child.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                zombie.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0);
        let group_was_finished = macos::group_has_exited(group);
        leader.stdin.take().unwrap().write_all(b"ready\n").unwrap();

        let result = supervise(&mut leader, None, Some(Duration::from_secs(5)));

        leader.wait().unwrap();
        let group_is_finished = macos::group_has_exited(group);
        zombie.wait().unwrap();
        assert!(!group_was_finished.unwrap());
        assert!(group_is_finished.unwrap());
        assert_eq!(result.unwrap().code(), Some(7));
    }
}
