use std::{
    process::Command,
    sync::mpsc::{Receiver, Sender, channel},
};

use super::{FilterNotSet, LastFilter};

/// The errno of a refused `getppid`. No call of these tests gives it by itself.
const REFUSED: i32 = 77;
/// Set in the processes that a test starts from its own program.
const ACT: &str = "LAST_FILTER_TEST_ACT";

const LOAD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const IF_EQUAL: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const RETURN: u16 = 0x06; // BPF_RET | BPF_K

fn filter(instructions: &[(u16, u8, u8, u32)]) -> Vec<u8> {
    let bytes = |&(code, jt, jf, k): &(u16, u8, u8, u32)| {
        let mut bytes = code.to_ne_bytes().to_vec();
        bytes.extend([jt, jf]);
        bytes.extend(k.to_ne_bytes());
        bytes
    };
    instructions.iter().flat_map(bytes).collect()
}

fn no_getppid() -> LastFilter {
    LastFilter::from_bytes(&filter(&[
        (LOAD, 0, 0, 0), // the number of the call
        (IF_EQUAL, 0, 1, libc::SYS_getppid as u32),
        (RETURN, 0, 0, libc::SECCOMP_RET_ERRNO | REFUSED as u32),
        (RETURN, 0, 0, libc::SECCOMP_RET_ALLOW),
    ]))
    .unwrap()
}

fn getppid_is_refused() -> bool {
    // SAFETY: takes no argument.
    let answer = unsafe { libc::syscall(libc::SYS_getppid) };
    answer == -1 && std::io::Error::last_os_error().raw_os_error() == Some(REFUSED)
}

fn no_new_privileges() {
    // SAFETY: sets a flag of this process, which only the test process of one act has.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
        0
    );
}

/// Runs the test `name` again in a process of its own: a filter stays until its process ends.
fn in_a_process_of_its_own(name: &str, act: impl FnOnce()) {
    if std::env::var_os(ACT).is_some() {
        no_new_privileges();
        return act();
    }
    let path = module_path!().split_once("::").unwrap().1;
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{path}::{name}"), "--nocapture"])
        .env(ACT, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A thread that is there before the filter. It does `first`, and then says whether `getppid` is refused when asked.
fn thread(first: impl FnOnce() + Send + 'static) -> (Sender<()>, Receiver<bool>) {
    let (ask, asked) = channel();
    let (say, said) = channel();
    std::thread::spawn(move || {
        first();
        say.send(getppid_is_refused()).unwrap();
        while asked.recv().is_ok() {
            say.send(getppid_is_refused()).unwrap();
        }
    });
    (ask, said)
}

#[test]
fn a_filter_stands_for_every_thread() {
    in_a_process_of_its_own("a_filter_stands_for_every_thread", || {
        let (ask, said) = thread(|| {});
        assert!(!said.recv().unwrap(), "refused before the filter");

        no_getppid().set().unwrap();

        assert!(getppid_is_refused());
        ask.send(()).unwrap();
        assert!(said.recv().unwrap(), "the thread from before");
        assert!(std::thread::spawn(getppid_is_refused).join().unwrap());
    });
}

/// The kernel sets a filter for all threads only when each has the same ones. The thread here has one more.
#[test]
fn a_thread_that_cannot_take_the_filter_is_an_error() {
    in_a_process_of_its_own("a_thread_that_cannot_take_the_filter_is_an_error", || {
        let (_ask, said) = thread(|| {
            let mut allow = libc::sock_filter {
                code: RETURN,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_ALLOW,
            };
            let program = libc::sock_fprog {
                len: 1,
                filter: &mut allow,
            };
            let only_this_thread: libc::c_ulong = 0;
            // SAFETY: `program` and its one instruction live until the call has returned.
            let answer = unsafe {
                libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_SET_MODE_FILTER as libc::c_ulong,
                    only_this_thread,
                    &program as *const libc::sock_fprog,
                )
            };
            assert_eq!(answer, 0);
        });
        said.recv().unwrap();

        let answer = no_getppid().set();

        assert!(
            matches!(answer, Err(FilterNotSet::ThreadLeftOut(_))),
            "{answer:?}"
        );
        assert!(!getppid_is_refused());
    });
}

#[test]
fn an_empty_filter_and_a_part_of_one_are_errors() {
    let whole = filter(&[(LOAD, 0, 0, 0), (RETURN, 0, 0, libc::SECCOMP_RET_ALLOW)]);
    assert!(LastFilter::from_bytes(&whole).is_ok());
    for length in [0, 7, 15] {
        assert!(
            LastFilter::from_bytes(&whole[..length]).is_err(),
            "{length}"
        );
    }
}

/// Cut off after a whole instruction: the kernel wants an answer at the end of each filter.
#[test]
fn a_filter_without_its_end_is_refused_by_the_kernel() {
    in_a_process_of_its_own("a_filter_without_its_end_is_refused_by_the_kernel", || {
        let half = LastFilter::from_bytes(&filter(&[(LOAD, 0, 0, 0)])).unwrap();
        assert!(matches!(half.set(), Err(FilterNotSet::Refused(_))));
    });
}
