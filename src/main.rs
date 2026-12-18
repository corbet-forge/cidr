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
    /// Print the SHA256SUMS text of the files of a directory.
    Sums { dir: PathBuf },
    /// Refuse a release that must not start: a source that is not main, a version already released, a red verdict.
    Preflight {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        commit: Option<String>,
    },
    /// Run the program's build command with no forge and no token (it refuses to start while a token is set).
    Build {
        #[command(flatten)]
        which: Which,
        /// Directory that receives `files/`, `files.sums` and `build.json`; empty or absent.
        #[arg(long)]
        out: PathBuf,
    },
    /// Preflight, then the draft with every file of a build (token). The only code that runs is cidr's own.
    Upload {
        #[command(flatten)]
        which: Which,
        /// The directory `build --out` filled.
        #[arg(long)]
        from: PathBuf,
    },
    /// A platform leg (windows or macos): fetch, run and put are three steps; only `run` runs repository code.
    Leg {
        #[command(subcommand)]
        step: LegSteps,
    },
    /// Promotion, step 1 (token): check that every declared leg delivered; download the draft into `DIR/draft`.
    Stage {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        work: PathBuf,
    },
    /// Promotion, step 2 (no token): run the declared seal command on the staged draft.
    Seal {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        work: PathBuf,
    },
    /// Promotion, step 3 (token): write the manifests and SHA256SUMS, rename the draft to the public tag. A repeat verifies.
    Promote {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        work: Option<PathBuf>,
    },
    /// After promotion (token): generate the program's Homebrew formula or Scoop manifest from the record of its public
    /// release and write it into the package-manager repository on the same forge.
    Tap {
        /// `homebrew` or `scoop`.
        manager: String,
        #[command(flatten)]
        which: Which,
        /// The package-manager repository, `owner/name`.
        #[arg(long)]
        tap: String,
        /// The branch to commit to (default: the repository's default branch).
        #[arg(long)]
        branch: Option<String>,
        /// The file's path in that repository (default: `Formula/<name>.rb`, `bucket/<name>.json`).
        #[arg(long)]
        path: Option<String>,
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
    /// Delete the draft of the commit (never a public release).
    Discard {
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        commit: Option<String>,
    },
}

#[derive(Subcommand)]
enum LegSteps {
    /// Token: the draft's files into `DIR/in`, an empty `DIR/out`.
    Fetch {
        /// `windows` or `macos`.
        os: String,
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        work: PathBuf,
    },
    /// No token: the leg command; it reads `$CIDR_RELEASE_IN` and leaves its files in `$CIDR_RELEASE_DIR`.
    Run {
        os: String,
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        work: PathBuf,
    },
    /// Token: what the leg left in `DIR/out` into the draft, then the leg's marker.
    Put {
        os: String,
        #[command(flatten)]
        which: Which,
        #[arg(long)]
        work: PathBuf,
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
        C::Build { which, out } => flow::build(&which.repo, which.program.as_deref(), &out),
        C::Leg { step } => match step {
            LegSteps::Run { os, which, work } => {
                flow::leg_run(&which.repo, which.program.as_deref(), &os, &work)
            }
            LegSteps::Fetch { os, which, work } => flow::leg_fetch(
                &which.repo,
                which.program.as_deref(),
                &os,
                &work,
                &Forge::from_env()?,
            ),
            LegSteps::Put { os, which, work } => flow::leg_put(
                &which.repo,
                which.program.as_deref(),
                &os,
                &work,
                &Forge::from_env()?,
            ),
        },
        C::Seal { which, work } => flow::seal(&which.repo, which.program.as_deref(), &work),
        C::Preflight { which, commit } => flow::preflight_command(
            &which.repo,
            which.program.as_deref(),
            commit.as_deref(),
            &Forge::from_env()?,
        ),
        C::Upload { which, from } => flow::upload(
            &which.repo,
            which.program.as_deref(),
            &from,
            &Forge::from_env()?,
        ),
        C::Stage { which, work } => flow::stage(
            &which.repo,
            which.program.as_deref(),
            &work,
            &Forge::from_env()?,
        ),
        C::Promote { which, work } => flow::promote(
            &which.repo,
            which.program.as_deref(),
            work.as_deref(),
            &Forge::from_env()?,
        ),
        C::Tap {
            manager,
            which,
            tap,
            branch,
            path,
        } => cidr::release::channels::tap(
            &which.repo,
            which.program.as_deref(),
            &manager,
            &tap,
            branch.as_deref(),
            path.as_deref(),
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
