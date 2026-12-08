mod daemon;
mod server;

use std::fs::{self, DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use gis_config::Config;

use crate::daemon::Daemon;

fn main() -> ExitCode {
    let config = gis_config::load_config(&gis_config::config_dir()).unwrap_or_else(|err| {
        eprintln!("gisd: {err}");
        Config::default()
    });
    eprintln!("socket.access {}", config.socket.access);
    let path = gis_proto::socket_path();
    let daemon = Arc::new(Daemon::new(&path, config));
    match bind(&path) {
        Ok(listener) => {
            server::run(listener, daemon);
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("gisd: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Binds the socket in a folder only its owner can enter, replacing a socket
/// nothing listens on and refusing one another daemon answers on.
fn bind(path: &Path) -> Result<UnixListener, String> {
    let at = |err: io::Error| format!("cannot bind {}: {err}", path.display());
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
        .map_err(at)?;
    fs::set_permissions(folder, Permissions::from_mode(0o700)).map_err(at)?;

    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return Err(format!("another gisd is answering on {}", path.display()));
            }
            let is_socket = fs::symlink_metadata(path)
                .map(|meta| meta.file_type().is_socket())
                .map_err(at)?;
            if !is_socket {
                return Err(format!("{} exists and is not a socket", path.display()));
            }
            fs::remove_file(path).map_err(at)?;
            UnixListener::bind(path).map_err(at)?
        }
        Err(err) => return Err(at(err)),
    };
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(at)?;
    Ok(listener)
}
