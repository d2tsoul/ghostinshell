use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gis_proto::Client;

#[derive(Parser)]
#[command(name = "gis", version, about = "The Ghostinshell command line")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the version, pid and protocol of the gisd answering on the socket
    Ping,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Ping => ping(),
    }
}

fn ping() -> ExitCode {
    match Client::connect(&gis_proto::socket_path(), "gis") {
        Ok(client) => {
            let hello = client.hello();
            println!(
                "gisd {} pid {} protocol {}",
                hello.version, hello.pid, hello.protocol
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
