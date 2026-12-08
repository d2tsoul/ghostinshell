//! Memory rule 12, criterion 7. The file holds one test because cargo runs
//! each test file as its own process: no other session or test thread is
//! alive while it counts.

use std::time::{Duration, Instant};

use gis_term::Session;

const LIMIT: usize = 10_485_760;

fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

fn threads() -> i32 {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    assert_eq!(written, size, "proc_pidinfo");
    info.pti_threadnum
}

fn spawn_and_close(n: usize) {
    let home =
        std::env::temp_dir().join(format!("gis-term-session-close-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let dir = home.to_str().unwrap();
    let env = [("ZDOTDIR", dir), ("HOME", dir)];
    let (session, _events) =
        Session::spawn("/bin/zsh", &["-l"], &home, &env, 80, 24, LIMIT).unwrap();
    session.close();
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_hundred_closed_sessions_give_back_every_descriptor_and_thread() {
    let before = (open_descriptors(), threads());
    for n in 0..100 {
        spawn_and_close(n);
    }
    // macOS can list a joined thread for about a millisecond after the join.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let after = (open_descriptors(), threads());
        if after == before {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "(descriptors, threads) went from {before:?} to {after:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}
