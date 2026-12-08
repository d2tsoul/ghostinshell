//! Who may connect to the socket, judged from what the kernel says about the
//! peer, never from what the peer sends.
//!
//! `peer_pid`, `peer_uid`, `parent_pid` and `executable` are the macOS calls.
//! Linux adds its own four (`SO_PEERCRED`, `/proc`) and changes no caller.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::mem;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use gis_config::SocketAccess;

/// How many parents of a peer `panes` reads, looking for a terminal tab's shell.
const MAX_PARENTS: usize = 64;

/// The process at the other end of a connection, as the kernel has it.
#[derive(Clone, Copy, Debug)]
pub struct Peer {
    pub pid: i32,
    pub uid: u32,
}

impl Peer {
    pub fn of(stream: &UnixStream) -> io::Result<Peer> {
        Ok(Peer {
            pid: peer_pid(stream)?,
            uid: peer_uid(stream)?,
        })
    }
}

/// Lets `peer` in, or gives why not, naming `access`. A uid other than
/// `gisd`'s is refused in every access; root only by its process, as
/// `sudo gis` in a tab is. `user` reads no process. `off` lets in only `app`,
/// the canonical path of the `ghostinshell` beside `gisd`; `panes` also lets
/// in a process whose chain of parents reaches one of `shells`.
pub fn check(access: SocketAccess, peer: Peer, shells: &[u32], app: &Path) -> Result<(), String> {
    // SAFETY: geteuid only reads this process's credentials.
    let own = unsafe { libc::geteuid() };
    if peer.uid != own && !(peer.uid == 0 && access != SocketAccess::User) {
        return Err(format!(
            "socket.access is {access}: pid {} runs as uid {}, not gisd's uid {own}",
            peer.pid, peer.uid
        ));
    }
    if access == SocketAccess::User {
        return Ok(());
    }
    match executable(peer.pid) {
        Ok(path) if fs::canonicalize(&path).is_ok_and(|path| path == app) => return Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
            return Err(format!(
                "socket.access is {access}: pid {} has exited",
                peer.pid
            ));
        }
        _ => {}
    }
    match access {
        SocketAccess::Panes if reaches_a_shell(peer.pid, shells, parent_pid) => Ok(()),
        SocketAccess::Panes => Err(format!(
            "socket.access is panes: pid {} is neither the ghostinshell beside gisd nor started from a terminal tab",
            peer.pid
        )),
        _ => Err(format!(
            "socket.access is {access}: pid {} is not the ghostinshell beside gisd",
            peer.pid
        )),
    }
}

/// Whether `pid` or one of its first `MAX_PARENTS` parents is one of
/// `shells`. The walk stops at pid 1, at a pid seen before and at a parent
/// that cannot be read.
fn reaches_a_shell(pid: i32, shells: &[u32], parent: impl Fn(i32) -> io::Result<i32>) -> bool {
    let is_shell = |pid: i32| u32::try_from(pid).is_ok_and(|pid| shells.contains(&pid));
    let mut seen = vec![pid];
    let mut pid = pid;
    for _ in 0..MAX_PARENTS {
        if is_shell(pid) {
            return true;
        }
        pid = match parent(pid) {
            Ok(parent) if parent > 1 && !seen.contains(&parent) => parent,
            _ => return false,
        };
        seen.push(pid);
    }
    is_shell(pid)
}

/// The pid of the last process to use the peer's end of `stream`: before
/// the peer sends anything, the one that connected, unless it handed the
/// socket on.
fn peer_pid(stream: &UnixStream) -> io::Result<i32> {
    let mut pid: libc::pid_t = 0;
    let mut len = mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` and `len` are live and `len` is `pid`'s size.
    let done = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut len,
        )
    };
    if done == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// The effective uid the process that connected `stream` had then.
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: `uid` and `gid` are live for the call.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// The parent of `pid`. The short record reads root's processes too.
fn parent_pid(pid: i32) -> io::Result<i32> {
    // SAFETY: the record holds only integers, for which zero is a value.
    let mut info: libc::proc_bsdshortinfo = unsafe { mem::zeroed() };
    let size = mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    // SAFETY: `info` is live and `size` bytes long.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    Ok(info.pbsi_ppid as i32)
}

/// The path of the file `pid` runs, as the kernel has it.
fn executable(pid: i32) -> io::Result<PathBuf> {
    let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buffer` is live and as long as the size passed.
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if len <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsString::from_vec(
        buffer[..len as usize].to_vec(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};

    fn me() -> Peer {
        Peer {
            pid: std::process::id() as i32,
            // SAFETY: geteuid only reads this process's credentials.
            uid: unsafe { libc::geteuid() },
        }
    }

    fn own_exe() -> PathBuf {
        fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
    }

    fn parent_of_me() -> u32 {
        parent_pid(me().pid).unwrap() as u32
    }

    /// A `sleep` killed and reaped on drop.
    struct Sleep(Child);

    impl Drop for Sleep {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn criterion_1_peer_pid_is_the_connecting_process_and_an_exited_peer_is_refused() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&a).unwrap(), me().pid);

        let mut exited = Command::new("true").spawn().unwrap();
        exited.wait().unwrap();
        let peer = Peer {
            pid: exited.id() as i32,
            ..me()
        };
        let err = check(SocketAccess::Panes, peer, &[], Path::new("/nowhere")).unwrap_err();
        assert!(err.contains("exited"), "{err}");
    }

    #[test]
    fn criterion_2_panes_lets_in_a_process_started_from_a_shell_only() {
        let app = Path::new("/nowhere");
        assert_eq!(
            check(SocketAccess::Panes, me(), &[parent_of_me()], app),
            Ok(())
        );

        let sleep = Sleep(Command::new("sleep").arg("30").spawn().unwrap());
        let err = check(SocketAccess::Panes, me(), &[sleep.0.id()], app).unwrap_err();
        assert!(err.contains("panes"), "{err}");
    }

    #[test]
    fn panes_walks_past_the_first_parent() {
        let grandparent = parent_pid(parent_of_me() as i32).unwrap();
        assert!(grandparent > 1, "the test runs under a parent of a parent");
        assert_eq!(
            check(
                SocketAccess::Panes,
                me(),
                &[grandparent as u32],
                Path::new("/nowhere")
            ),
            Ok(())
        );
    }

    #[test]
    fn criterion_3_user_reads_no_process_and_off_lets_in_only_the_app() {
        let gone = Peer {
            pid: i32::MAX,
            ..me()
        };
        assert_eq!(
            check(SocketAccess::User, gone, &[], Path::new("/nowhere")),
            Ok(())
        );
        assert_eq!(
            check(SocketAccess::User, me(), &[], Path::new("/nowhere")),
            Ok(())
        );

        let err = check(
            SocketAccess::Off,
            me(),
            &[parent_of_me()],
            Path::new("/nowhere"),
        )
        .unwrap_err();
        assert!(err.contains("off"), "{err}");
        assert_eq!(check(SocketAccess::Off, me(), &[], &own_exe()), Ok(()));
        assert_eq!(check(SocketAccess::Panes, me(), &[], &own_exe()), Ok(()));
    }

    #[test]
    fn another_uid_is_refused_in_every_access_and_root_only_by_its_process() {
        let stranger = Peer {
            uid: me().uid + 1,
            ..me()
        };
        let root = Peer { uid: 0, ..me() };
        for access in SocketAccess::ALL {
            let err = check(access, stranger, &[parent_of_me()], &own_exe()).unwrap_err();
            assert!(err.contains("uid"), "{access}: {err}");
        }
        if me().uid != 0 {
            let err = check(SocketAccess::User, root, &[], &own_exe()).unwrap_err();
            assert!(err.contains("uid 0"), "{err}");
        }
        assert_eq!(
            check(
                SocketAccess::Panes,
                root,
                &[parent_of_me()],
                Path::new("/nowhere")
            ),
            Ok(())
        );
    }

    /// Parents counted down from `pid`: 1000's parent is 999.
    fn chain(pid: i32) -> io::Result<i32> {
        Ok(pid - 1)
    }

    #[test]
    fn the_walk_reads_at_most_64_parents() {
        assert!(reaches_a_shell(1000, &[1000], chain));
        assert!(reaches_a_shell(1000, &[1000 - 64], chain));
        assert!(!reaches_a_shell(1000, &[1000 - 65], chain));
    }

    #[test]
    fn the_walk_stops_at_pid_1_a_loop_and_a_failed_read() {
        let reads = std::cell::Cell::new(0);
        let counted = |pid| {
            reads.set(reads.get() + 1);
            chain(pid)
        };
        assert!(!reaches_a_shell(5, &[1, 0], counted));
        assert_eq!(reads.get(), 4, "5 to 4, 3, 2, 1");

        let looping = |pid| Ok(if pid == 10 { 11 } else { 10 });
        assert!(!reaches_a_shell(10, &[12], looping));

        let failing = |_| Err(io::Error::from_raw_os_error(libc::ESRCH));
        assert!(!reaches_a_shell(10, &[9], failing));
    }
}
