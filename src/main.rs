use std::path::PathBuf;

use anyhow::Context;
use cidr::release::flow;
use cidr::release::forge::Forge;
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
    /// The release flow of binary programs: build, legs, promotion, and the commands a leg's script uses.
    Release {
        #[command(subcommand)]
        command: ReleaseCommands,
    },
    /// Build and publish releases of worker programs.
    Worker {
        #[command(subcommand)]
        command: WorkerCommands,
    },
}

/// The program of a repository that declares several binary programs.
#[derive(clap::Args)]
struct Which {
    /// Root of the using repository.
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// The binary program (needed when the repository declares several).
    #[arg(long, env = "CIDR_RELEASE_PROGRAM")]
    program: Option<String>,
}

#[derive(Subcommand)]
enum ReleaseCommands {
    /// Print the version the program's version file holds and its class (`1.2.0 minor`).
    Version {
        #[command(flatten)]
        which: Which,
    },
    /// Print the platforms this version releases, one per line.
    Platforms {
        #[command(flatten)]
        which: Which,
    },
    /// Refuse a release that must not start: a source that is not main, a version already released, a red verdict.
    Preflight {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        commit: Option<String>,
    },
    /// The release job: preflight, the build command, the draft with every file.
    Build {
        #[command(flatten)]
        which: Which,
    },
    /// A platform leg (windows or macos): the declared leg command, run against the draft of this commit.
    Leg {
        /// `windows` or `macos`.
        os: String,
        #[command(flatten)]
        which: Which,
    },
    /// Put files into the draft of the commit: added, replaced when other bytes are held, or left alone when identical.
    Put {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        commit: Option<String>,
    },
    /// Download files of the draft of the commit (every file when none is named).
    Fetch {
        names: Vec<String>,
        #[arg(long)]
        into: PathBuf,
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        commit: Option<String>,
    },
    /// Print the SHA256SUMS text of the files of a directory.
    Sums { dir: PathBuf },
    /// Make the draft of this commit the public release: seal, SHA256SUMS, rename.
    Promote {
        #[command(flatten)]
        which: Which,
    },
    /// Delete the draft of the commit (never a public release).
    Discard {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        commit: Option<String>,
    },
}

fn run_release(command: ReleaseCommands) -> cidr::Result<std::process::ExitCode> {
    use ReleaseCommands as C;
    match command {
        C::Version { which } => {
            flow::describe_version(&which.repo, which.program.as_deref(), false)
        }
        C::Platforms { which } => {
            flow::describe_version(&which.repo, which.program.as_deref(), true)
        }
        C::Sums { dir } => flow::sums(&dir),
        C::Preflight { which, commit } => flow::preflight_command(
            &which.repo,
            which.program.as_deref(),
            commit.as_deref(),
            &Forge::from_env()?,
        ),
        C::Build { which } => {
            flow::build(&which.repo, which.program.as_deref(), &Forge::from_env()?)
        }
        C::Leg { os, which } => flow::leg(
            &which.repo,
            which.program.as_deref(),
            &os,
            &Forge::from_env()?,
        ),
        C::Put {
            files,
            which,
            commit,
        } => flow::put(
            &which.repo,
            which.program.as_deref(),
            commit.as_deref(),
            &files,
            &Forge::from_env()?,
        ),
        C::Fetch {
            names,
            into,
            which,
            commit,
        } => flow::fetch(
            &which.repo,
            which.program.as_deref(),
            commit.as_deref(),
            &names,
            &into,
            &Forge::from_env()?,
        ),
        C::Promote { which } => {
            flow::promote(&which.repo, which.program.as_deref(), &Forge::from_env()?)
        }
        C::Discard { which, commit } => flow::discard(
            &which.repo,
            which.program.as_deref(),
            commit.as_deref(),
            &Forge::from_env()?,
        ),
    }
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

fn main() -> anyhow::Result<std::process::ExitCode> {
    let cli = Cli::parse();
    if let Commands::Release { command } = cli.command {
        return Ok(run_release(command)?);
    }
    match cli.command {
        Commands::Release { .. } => unreachable!("handled above"),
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
                Ok(std::process::ExitCode::SUCCESS)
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
                Ok(std::process::ExitCode::SUCCESS)
            }
        },
    }
}
