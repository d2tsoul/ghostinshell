//! A `git` that hangs. It needs a `PATH` of its own, so a process of its own.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn criterion_1_a_git_that_hangs_is_killed_and_gives_none() {
    let dir = std::env::temp_dir().join(format!("gis-git-slow-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    let git = dir.join("git");
    std::fs::write(
        &git,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 10\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![dir.clone()];
    paths.extend(std::env::split_paths(&path));
    // SAFETY: the only test in this process, and no other thread reads the
    // environment while it is set.
    unsafe { std::env::set_var("PATH", std::env::join_paths(paths).unwrap()) };

    let started = Instant::now();
    let found = gis_git::branch(&dir);
    let took = started.elapsed();

    assert_eq!(found, None);
    assert!(took < Duration::from_secs(5), "branch took {took:?}");
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let pid = pid.trim();
    let listed = Command::new("ps").args(["-p", pid]).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !listed.status.success(),
        "the slow git {pid} is still listed, running or unreaped: {}",
        String::from_utf8_lossy(&listed.stdout)
    );
}
