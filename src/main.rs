use clap::{Parser, Subcommand};
use laminate_core::backend::EdaBackend;
use laminate_easyeda::{bridge::EasyedaBridgeBackend, cli::EasyedaCliBackend, file::EasyedaFileBackend};

#[derive(Debug, Parser)]
#[command(name = "laminate", version, about = "Rust EDA agent runtime")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Doctor,
    Mcp,
    Agent,
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor => {
            println!("laminate schema {}", laminate_core::SCHEMA_VERSION);
            for backend in [
                EasyedaFileBackend.id(),
                EasyedaCliBackend.id(),
                EasyedaBridgeBackend.id(),
            ] {
                println!("backend {backend}: ok");
            }
        }
        Commands::Mcp => println!("mcp mode is not implemented yet"),
        Commands::Agent => println!("agent mode is not implemented yet"),
    }
}
