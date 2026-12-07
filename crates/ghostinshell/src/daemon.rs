use std::fs::{self, File};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use gis_proto::{Client, ClientError};

const CLIENT_NAME: &str = "ghostinshell";
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Connects to the `gisd` answering on `socket`. When none answers, starts the
/// `gisd` beside the app's executable in a session of its own, so it outlives
/// the app, and waits for it to answer.
pub fn start_daemon(socket: &Path) -> Result<Client, String> {
    match Client::connect(socket, CLIENT_NAME) {
        Err(ClientError::NoDaemon { .. }) => {}
        answered => return answered.map_err(|err| err.to_string()),
    }

    let exe = std::env::current_exe().map_err(|err| format!("cannot find the app: {err}"))?;
    let gisd = exe.with_file_name("gisd");
    if !gisd.is_file() {
        return Err(format!("no gisd at {}", gisd.display()));
    }
    let log = log_path();
    let output = open_log(&log).map_err(|err| format!("cannot open {}: {err}", log.display()))?;
    let mut child = Command::new(&gisd);
    child
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(|err| err.to_string())?)
        .stderr(output);
    // SAFETY: setsid is async-signal-safe and touches no memory of this process.
    unsafe {
        child.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    child
        .spawn()
        .map_err(|err| format!("cannot start {}: {err}", gisd.display()))?;

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match Client::connect(socket, CLIENT_NAME) {
            Err(ClientError::NoDaemon { .. }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(ClientError::NoDaemon { .. }) => {
                return Err(format!(
                    "{} did not answer on {} in {} s; see {}",
                    gisd.display(),
                    socket.display(),
                    START_TIMEOUT.as_secs(),
                    log.display()
                ));
            }
            answered => return answered.map_err(|err| err.to_string()),
        }
    }
}

unsafe extern "C" {
    fn setsid() -> i32;
}

/// Where a `gisd` the app starts writes its output. Linux adds its own path here.
fn log_path() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/Logs/ghostinshell/gisd.log")
}

fn open_log(path: &Path) -> io::Result<File> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    File::options().create(true).append(true).open(path)
}
