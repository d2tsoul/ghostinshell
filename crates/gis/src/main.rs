mod args;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gis_proto::Client;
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

fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Command::Ping => ping(),
        Command::Tree => connect().and_then(|mut client| print_json(client.get_tree())),
        Command::Action { name, args } => args::parse_args(&name, &args).and_then(|args| {
            connect().and_then(|mut client| print_json(client.request(&name, args)))
        }),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn connect() -> Result<Client, String> {
    Client::connect(&gis_proto::socket_path(), "gis").map_err(|err| err.to_string())
}

fn print_json(value: Result<Value, gis_proto::ClientError>) -> Result<(), String> {
    println!("{}", value.map_err(|err| err.to_string())?);
    Ok(())
}

fn ping() -> Result<(), String> {
    let hello = connect()?.hello().clone();
    println!(
        "gisd {} pid {} protocol {}",
        hello.version, hello.pid, hello.protocol
    );
    Ok(())
}
