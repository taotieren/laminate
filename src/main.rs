mod mcp;

use clap::{Parser, Subcommand};
use laminate_core::{
    backend::EdaBackend,
    command::{Command, CommandEnvelope},
};
use laminate_easyeda::{bridge::EasyedaBridgeBackend, cli::EasyedaCliBackend, file::EasyedaFileBackend};
use serde_json::json;

#[derive(Debug, Parser)]
#[command(name = "laminate", version, about = "Rust EDA agent runtime")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Doctor,
    ProjectInfo { path: String },
    NetlistExport { path: String },
    PcbNetlistExport { path: String },
    NetlistDiff { schematic: String, pcb: String },
    Mcp,
    McpHttp { port: u16, token: Option<String> },
    Agent,
}

pub fn envelope(command: Command) -> CommandEnvelope {
    let params = match &command {
        Command::ProjectInfo { path }
        | Command::NetlistExport { path }
        | Command::PcbNetlistExport { path } => json!({ "path": path }),
        Command::Health => json!({}),
        Command::NetlistDiff { schematic, pcb } => {
            json!({ "schematic": schematic, "pcb": pcb })
        }
    };
    CommandEnvelope {
        schema_version: laminate_core::SCHEMA_VERSION.to_string(),
        id: "cli-1".to_string(),
        command,
        params,
        dry_run: false,
    }
}

fn dispatch(command: Command) {
    let backend = EasyedaFileBackend;
    match backend.execute(&envelope(command)) {
        Ok(result) => println!("{}", serde_json::to_string_pretty(&result.data).unwrap()),
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor => {
            println!("laminate schema {}", laminate_core::SCHEMA_VERSION);
            for backend in [
                EasyedaFileBackend.id(),
                EasyedaCliBackend.id(),
                EasyedaBridgeBackend::new().id(),
            ] {
                println!("backend {backend}: ok");
            }
        }
        Commands::ProjectInfo { path } => dispatch(Command::ProjectInfo { path }),
        Commands::NetlistExport { path } => dispatch(Command::NetlistExport { path }),
        Commands::PcbNetlistExport { path } => dispatch(Command::PcbNetlistExport { path }),
        Commands::NetlistDiff { schematic, pcb } => {
            dispatch(Command::NetlistDiff { schematic, pcb })
        }
        Commands::Mcp => mcp::run(),
        Commands::McpHttp { port, token } => {
            if let Err(err) = mcp::run_http(port, token) {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
        Commands::Agent => println!("agent mode is not implemented yet"),
    }
}
