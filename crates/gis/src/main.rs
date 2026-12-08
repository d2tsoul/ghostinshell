mod args;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gis_proto::{Client, ClientError};
use serde_json::Value;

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
    /// Print the daemon's tree as JSON
    Tree,
    /// Run one action of the catalog and print its result as JSON
    Action {
        /// The action's name, as in docs/actions.md
        name: String,
        /// The action's args, each as key=value
        args: Vec<String>,
    },
}

/// Why a command failed: `gisd` refused this client, which exits 2, or
/// anything else, which exits 1.
enum Failure {
    Refused(String),
    Other(String),
}

impl From<ClientError> for Failure {
    fn from(err: ClientError) -> Failure {
        match err {
            ClientError::Refused(_) => Failure::Refused(err.to_string()),
            other => Failure::Other(other.to_string()),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Failure {
        Failure::Other(message)
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    let done = match cli.command {
        Command::Ping => ping(),
        Command::Tree => connect().and_then(|mut client| print_json(client.get_tree())),
        Command::Action { name, args } => args::parse_args(&name, &args)
            .map_err(Failure::from)
            .and_then(|args| {
                connect().and_then(|mut client| print_json(client.request(&name, args)))
            }),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Refused(message)) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
        Err(Failure::Other(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn connect() -> Result<Client, Failure> {
    Ok(Client::connect(&gis_proto::socket_path(), "gis")?)
}

fn print_json(value: Result<Value, ClientError>) -> Result<(), Failure> {
    println!("{}", value?);
    Ok(())
}

fn ping() -> Result<(), Failure> {
    let hello = connect()?.hello().clone();
    println!(
        "gisd {} pid {} protocol {}",
        hello.version, hello.pid, hello.protocol
    );
    Ok(())
}
