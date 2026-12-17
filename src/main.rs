use std::path::PathBuf;

use anyhow::Context;
use cidr::store::{publish, ForgejoStore};
use cidr::worker::{build, BuildOptions};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "cidr",
    version,
    about = "Cut immutable program releases and publish them to a forge"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build and publish releases of worker programs.
    Worker {
        #[command(subcommand)]
        command: WorkerCommands,
    },
}

#[derive(Subcommand)]
enum WorkerCommands {
    /// Build a worker release from a repository commit.
    Build {
        /// Root of the using repository.
        #[arg(long)]
        repo_root: PathBuf,
        /// Program name from .ci/release.toml.
        #[arg(long)]
        program: String,
        /// Commit being released (40 hex characters).
        #[arg(long)]
        commit: String,
        /// Directory receiving the release files.
        #[arg(long)]
        out: PathBuf,
    },
    /// Publish a built worker release to a forge.
    Publish {
        /// Directory containing the built release files.
        #[arg(long)]
        out: PathBuf,
        /// Forge base URL.
        #[arg(long)]
        forge: String,
        /// Forge owner of the package.
        #[arg(long)]
        owner: String,
        /// Package name on the forge.
        #[arg(long)]
        program: String,
        /// Release version (40 hex characters).
        #[arg(long)]
        commit: String,
        /// File holding the forge API token.
        #[arg(long)]
        token_file: PathBuf,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Worker { command } => match command {
            WorkerCommands::Build {
                repo_root,
                program,
                commit,
                out,
            } => {
                build(&BuildOptions {
                    repo_root,
                    program,
                    commit,
                    out,
                })?;
                Ok(())
            }
            WorkerCommands::Publish {
                out,
                forge,
                owner,
                program,
                commit,
                token_file,
            } => {
                let token = std::fs::read_to_string(&token_file)
                    .with_context(|| format!("cannot read token file {}", token_file.display()))?
                    .trim()
                    .to_owned();
                if token.is_empty() {
                    anyhow::bail!("token file {} is empty", token_file.display());
                }
                let store = ForgejoStore::new(&forge, &owner, token)?;
                publish(&store, &out, &program, &commit)?;
                Ok(())
            }
        },
    }
}
