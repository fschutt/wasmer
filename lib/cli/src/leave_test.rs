use super::leave;
use std::process::Command;

const HOW: &str = "WASMER_LEAVE_TEST";
const SAID: &str = "an exit handler ran";

extern "C" fn handler() {
    // SAFETY: the bytes live as long as the program.
    unsafe { libc::write(2, SAID.as_ptr().cast(), SAID.len()) };
}

/// This test in a process of its own, which ends the way `how` says: its exit code, and whether an exit handler ran.
fn ended(how: &str) -> (Option<i32>, bool) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "leave::tests::no_exit_handler_runs",
            "--nocapture",
        ])
        .env(HOW, how)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).contains(SAID);
    (out.status.code(), said)
}

#[test]
fn no_exit_handler_runs() {
    if let Ok(how) = std::env::var(HOW) {
        // SAFETY: `handler` is a function of this program and calls only write(2).
        assert_eq!(unsafe { libc::atexit(handler) }, 0);
        if how == "leave" {
            leave(7);
        }
        std::process::exit(7);
    }
    assert_eq!(
        ended("exit"),
        (Some(7), true),
        "the handler has to be seen where it runs"
    );
    assert_eq!(ended("leave"), (Some(7), false));
}
