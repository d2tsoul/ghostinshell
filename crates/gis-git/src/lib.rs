use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long `git` may run before it is killed.
const LIMIT: Duration = Duration::from_secs(1);

/// The branch checked out in `dir`'s repository; none outside a repository,
/// on a detached head (as mid-rebase), in a folder that is gone or cannot be
/// read, or when `git` fails or runs past `LIMIT`.
///
/// `git` runs with gisd's own `PATH` and git config, stdin from `/dev/null`,
/// no terminal prompt, no optional locks and no `GIT_DIR` or `GIT_WORK_TREE`
/// of gisd's, so it writes nothing to the
/// repository and never waits for input. One past `LIMIT` is killed and
/// reaped here; a process it started itself is left to run out, holding
/// only an unlinked file. Starts no thread.
pub fn branch(dir: &Path) -> Option<String> {
    let mut output = unlinked_file()?;
    let mut git = Command::new("git")
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .stdout(output.try_clone().ok()?)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + LIMIT;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match git.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            }
            _ => {
                let _ = git.kill();
                let _ = git.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut name = String::new();
    output.seek(SeekFrom::Start(0)).ok()?;
    output.read_to_string(&mut name).ok()?;
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A new file already unlinked, for `git`'s output: unlike a pipe, reading
/// it never waits for whatever else holds it open.
fn unlinked_file() -> Option<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "gis-git-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    std::fs::remove_file(&path).ok()?;
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::branch;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A new empty folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "gis-git-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs `git` in `dir` with a config and home of the test's own.
    fn git(dir: &Path, home: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "gis")
            .env("GIT_AUTHOR_EMAIL", "gis@example.com")
            .env("GIT_COMMITTER_NAME", "gis")
            .env("GIT_COMMITTER_EMAIL", "gis@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn criterion_1_a_repository_gives_its_branch_and_a_plain_folder_none() {
        let home = TempDir::new();
        let repo = TempDir::new();
        git(&repo.0, &home.0, &["init", "-q", "-b", "gis-test"]);
        assert_eq!(branch(&repo.0).as_deref(), Some("gis-test"));

        let plain = TempDir::new();
        assert_eq!(branch(&plain.0), None);
    }

    #[test]
    fn a_detached_head_a_bare_repository_and_bad_folders() {
        let home = TempDir::new();
        let repo = TempDir::new();
        git(&repo.0, &home.0, &["init", "-q", "-b", "gis-test"]);
        git(
            &repo.0,
            &home.0,
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        git(&repo.0, &home.0, &["checkout", "-q", "--detach"]);
        assert_eq!(branch(&repo.0), None, "a detached head");

        let bare = TempDir::new();
        git(
            &bare.0,
            &home.0,
            &["init", "-q", "--bare", "-b", "gis-bare"],
        );
        assert_eq!(branch(&bare.0).as_deref(), Some("gis-bare"));

        assert_eq!(branch(&repo.0.join("gone")), None, "a folder that is gone");

        let locked = TempDir::new();
        git(&locked.0, &home.0, &["init", "-q", "-b", "gis-locked"]);
        std::fs::set_permissions(&locked.0, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(branch(&locked.0), None, "a folder that cannot be read");
    }
}
