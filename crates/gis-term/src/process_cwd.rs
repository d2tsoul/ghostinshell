use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// The working directory of process `pid`, as the system resolves it
/// (`/private/var/...`, not `/var/...`); none when no process has that pid or
/// its directory cannot be read.
#[cfg(target_os = "macos")]
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>();
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a plain C struct, valid when zeroed, and the kernel
    // writes at most `size` bytes of it, the size it is given.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size as libc::c_int,
        )
    };
    if usize::try_from(written).ok()? != size {
        return None;
    }
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .as_flattened()
        .iter()
        .map(|&c| c as u8)
        .collect();
    let path = CStr::from_bytes_until_nul(&path).ok()?.to_bytes();
    (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
}

#[cfg(test)]
mod tests {
    use super::process_cwd;

    #[test]
    fn a_pid_no_process_has_gives_none() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let reaped = child.id();
        child.wait().unwrap();
        assert_eq!(process_cwd(reaped), None, "reaped pid {reaped}");
        // macOS hands out pids up to 99_998.
        assert_eq!(process_cwd(1_000_000), None);
        assert_eq!(process_cwd(u32::MAX), None);
    }

    #[test]
    fn a_live_process_gives_its_resolved_working_directory() {
        let own = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(process_cwd(std::process::id()), Some(own));
    }
}
