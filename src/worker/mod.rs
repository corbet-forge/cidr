//! Worker releases: configuration flattening, bundling, packing and metadata.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::TempDir;

use crate::decl::{self, WorkerDecl, WorkerSource};
use crate::{validate_commit, Error, Result};

/// The file every release with assets carries at its root: the full commit it was built from.
pub const RELEASE_MARKER: &str = "__release.txt";

pub mod flatten;
pub mod output;
pub mod pack;

pub use flatten::{flatten, routes_declared, IGNORED_DEFAULT_KEYS};
pub use pack::FileEntry;

/// The ES module run with node to ask wrangler's own reader for the resolved
/// configuration.
const READ_CONFIG_MJS: &str = include_str!("read-config.mjs");

/// Credentials removed from every child process environment.
const SCRUBBED_ENV: &[&str] = &[
    "CLOUDFLARE_API_TOKEN",
    "CLOUDFLARE_API_KEY",
    "CLOUDFLARE_EMAIL",
    "CF_API_TOKEN",
    "CF_API_KEY",
    "CF_EMAIL",
];

/// Options for building a worker release.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// Root of the using repository.
    pub repo_root: PathBuf,
    /// Program name from `.ci/release.toml`.
    pub program: String,
    /// Commit being released (40 hex characters).
    pub commit: String,
    /// Directory receiving `bundle.tar.gz`, `release.json` and `SHA256SUMS`.
    pub out: PathBuf,
}

/// Size and digest of the packed bundle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleInfo {
    /// Fixed archive file name.
    pub file: String,
    /// Hex SHA-256 of the archive.
    pub sha256: String,
    /// Archive length in bytes.
    pub size: u64,
}

/// Resolved wrangler configuration for a worker program, without building a bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// Resolved worker name from wrangler.
    pub name: String,
    /// Flat configuration that would be written to `wrangler.json`.
    pub flat: Value,
    /// Routes declared in wrangler config; held by OpenTofu, not the release.
    pub routes_declared: Vec<Value>,
    /// Whether the resolved config has a `main` entry.
    pub has_main: bool,
}

/// Contents of `release.json`. Field order is the serialized order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Release {
    /// Release metadata schema version.
    pub schema: u32,
    /// Program kind.
    pub kind: String,
    /// Program name from `.ci/release.toml`.
    pub program: String,
    /// Commit being released.
    pub commit: String,
    /// Resolved worker name from wrangler.
    pub worker_name: String,
    /// Whether the bundle carries a worker script under `worker/`.
    pub has_main: bool,
    /// Wrangler version used for bundling.
    pub wrangler_version: String,
    /// Archive reference.
    pub bundle: BundleInfo,
    /// Every regular file inside the archive, sorted by path.
    pub files: Vec<FileEntry>,
    /// Routes declared in wrangler config; held by OpenTofu, not the release.
    pub routes_declared: Vec<Value>,
    /// Durable Object migrations.
    pub migrations: Vec<Value>,
    /// The environment the bundle was built for (`CLOUDFLARE_ENV`: the adapter bakes that environment's vars in at build
    /// time), when the program declares one. Only the Build Output v1 front end records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Which front end made the release, when it was not wrangler's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

/// What a release built from the Cloudflare Build Output v1 records about itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    /// Always `build-output`.
    pub front_end: String,
    /// The adapter that wrote the output, `name version`.
    pub producer: String,
    /// Keys of the Worker's configuration that carried a value and are not in the release (declared resources owned elsewhere).
    pub dropped: Vec<String>,
}

struct ResolvedConfig {
    output: Resolved,
    raw: Value,
    entry: Option<String>,
}

/// Resolve and flatten a worker program's wrangler configuration without a build or bundle.
pub fn resolve(repo_root: &Path, program: &WorkerDecl) -> Result<Resolved> {
    let dir = repo_root.join(&program.dir);
    if program.source == WorkerSource::BuildOutput {
        // Nothing runs: the output the build left is read as it is.
        let found = output::read(repo_root, &dir, program)?;
        return Ok(Resolved {
            name: found.name,
            flat: found.flat,
            routes_declared: found.routes,
            has_main: true,
        });
    }
    let tmp = tempfile::tempdir()?;
    Ok(resolve_config(&dir, program, &tmp)?.output)
}

fn resolve_config(dir: &Path, program: &WorkerDecl, tmp: &TempDir) -> Result<ResolvedConfig> {
    let raw = read_resolved_config(program, dir, tmp)?;
    let entry = entry_from_resolved(&raw)?;
    let flat = flatten(raw.clone(), entry.as_deref())?;
    let routes = routes_declared(&raw);
    let name = flat
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Refused("flat config has no worker name".to_owned()))?
        .to_owned();
    Ok(ResolvedConfig {
        output: Resolved {
            name,
            flat,
            routes_declared: routes,
            has_main: entry.is_some(),
        },
        raw,
        entry,
    })
}

/// Build a worker release from the repository into `options.out`.
pub fn build(options: &BuildOptions) -> Result<Release> {
    validate_commit(&options.commit)?;

    // Step 1: declaration.
    let loaded = decl::load_worker(&options.repo_root, &options.program)?;
    for line in &loaded.skipped {
        println!("{line}");
    }
    let decl = loaded.worker;
    let dir = options.repo_root.join(&decl.dir);
    if !dir.is_dir() {
        return Err(Error::Failed(format!(
            "program directory {} does not exist",
            dir.display()
        )));
    }
    println!(
        "step 1/9: loaded program {} (kind worker, dir {})",
        decl.name, decl.dir
    );

    // Step 2: child environment policy is applied by `child_command`.
    println!("step 2/9: child environment cleaned (credentials removed)");

    // Step 3: optional build command.
    if let Some(argv) = &decl.build {
        // A build starts from nothing: an output left in the checkout is not the build's and would be shipped as if it were.
        if decl.source == WorkerSource::BuildOutput {
            let left = dir.join(&decl.output);
            if std::fs::symlink_metadata(&left).is_ok() {
                return Err(Error::Refused(format!(
                    "{} exists before the build runs: a build starts from nothing (remove it)",
                    left.display()
                )));
            }
        }
        let mut env = Vec::new();
        if decl.source == WorkerSource::BuildOutput {
            // The adapter bakes the environment's vars into the bundle at build time.
            if let Some(name) = &decl.env {
                env.push(("CLOUDFLARE_ENV", name.as_str()));
            }
        }
        let output = run_command_env(argv, &dir, &env)?;
        if !output.status.success() {
            let text = command_output_text(&output);
            return Err(Error::Failed(format!(
                "build command failed with {}\n{}",
                output.status,
                last_lines(&text, 40)
            )));
        }
        println!("step 3/9: build command completed");
    } else {
        println!("step 3/9: no build command declared");
    }

    if decl.source == WorkerSource::BuildOutput {
        return build_from_output(options, &decl, &dir);
    }

    // Step 4: resolve configuration with wrangler's own reader.
    let tmp = tempfile::tempdir()?;
    let ResolvedConfig {
        output,
        raw: resolved,
        entry,
    } = resolve_config(&dir, &decl, &tmp)?;
    let Resolved {
        name: worker_name,
        flat,
        routes_declared: routes,
        has_main,
    } = output;
    println!(
        "step 4/9: resolved {} with wrangler's config reader",
        decl.config
    );

    // Step 5: bundle with wrangler deploy --dry-run when there is a main.
    let dry_out = tmp.path().join("worker");
    if let Some(entry_path) = &entry {
        let mut argv = decl.wrangler.clone();
        argv.extend(["deploy".to_owned(), "--dry-run".to_owned()]);
        if let Some(env) = &decl.env {
            argv.push("--env".to_owned());
            argv.push(env.clone());
        }
        argv.extend([
            "--outdir".to_owned(),
            dry_out.to_string_lossy().into_owned(),
            "--config".to_owned(),
            decl.config.clone(),
        ]);
        let output = run_command(&argv, &dir)?;
        if !output.status.success() {
            let text = command_output_text(&output);
            return Err(Error::Failed(format!(
                "wrangler dry-run failed with {}\n{}",
                output.status,
                last_lines(&text, 40)
            )));
        }
        let readme = dry_out.join("README.md");
        if readme.is_file() {
            std::fs::remove_file(&readme)?;
        }
        if !dry_out.is_dir() {
            return Err(Error::Failed(format!(
                "wrangler dry-run did not produce {}",
                dry_out.display()
            )));
        }
        copy_dir_contents(&dry_out, &tmp.path().join("stage").join("worker"))?;
        let basename = flatten::entry_basename(entry_path)?;
        if !tmp
            .path()
            .join("stage")
            .join("worker")
            .join(basename)
            .is_file()
        {
            return Err(Error::Failed(format!(
                "wrangler dry-run output has no module {basename}"
            )));
        }
        println!("step 5/9: bundled worker modules with wrangler");
    } else {
        println!("step 5/9: no main entry, skipping wrangler dry-run");
    }

    // Step 6: flat wrangler.json and assets.
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage)?;
    if let Some(assets_dir) = assets_directory(&resolved)? {
        // The assets directory must lie inside the repository: a release never carries files of the machine that builds it.
        let path = Path::new(assets_dir);
        if path.is_absolute() {
            return Err(Error::Refused(format!(
                "assets directory {assets_dir:?} is absolute: it must be inside the repository"
            )));
        }
        let source = dir.join(path);
        if !source.is_dir() {
            return Err(Error::Failed(format!(
                "assets directory {} does not exist",
                source.display()
            )));
        }
        let root = options.repo_root.canonicalize()?;
        if !source.canonicalize()?.starts_with(&root) {
            return Err(Error::Refused(format!(
                "assets directory {} is outside the repository",
                source.display()
            )));
        }
        if source.join(RELEASE_MARKER).exists() {
            return Err(Error::Refused(format!(
                "the assets already contain {RELEASE_MARKER}: cidr writes it"
            )));
        }
        copy_dir_contents(&source, &stage.join("assets"))?;
        // The release names itself: delivery reads this file through the new version to prove that version answers.
        std::fs::write(
            stage.join("assets").join(RELEASE_MARKER),
            format!("{}\n", options.commit),
        )?;
    }
    let wrangler_json = format!("{}\n", serde_json::to_string_pretty(&flat)?);
    std::fs::write(stage.join("wrangler.json"), wrangler_json)?;
    println!(
        "step 6/9: wrote flat wrangler.json ({} declared route(s))",
        routes.len()
    );

    // Steps 7 to 9: the deterministic bundle, release.json and SHA256SUMS.
    let wrangler_version = read_wrangler_version(&decl, &dir)?;
    write_release(
        options,
        &stage,
        Staged {
            worker_name,
            has_main,
            wrangler_version,
            routes,
            environment: None,
            source: None,
        },
    )
}

/// A worker program whose source is the Cloudflare Build Output v1: read the output the build left, without wrangler, and
/// pack the same release as the wrangler front end does.
fn build_from_output(options: &BuildOptions, decl: &WorkerDecl, dir: &Path) -> Result<Release> {
    println!(
        "step 4/9: reading the Build Output v1 ({}), without wrangler",
        decl.output
    );
    let found = output::read(&options.repo_root, dir, decl)?;
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let modules = output::copy_bundle(&found.bundle, &stage.join("worker"))?;
    println!("step 5/9: copied {modules} module file(s), dotfiles dropped, source maps kept");
    if let Some(assets) = &found.assets {
        if assets.join(RELEASE_MARKER).exists() {
            return Err(Error::Refused(format!(
                "the assets already contain {RELEASE_MARKER}: cidr writes it"
            )));
        }
        output::copy_assets(assets, &stage.join("assets"))?;
        std::fs::write(
            stage.join("assets").join(RELEASE_MARKER),
            format!("{}\n", options.commit),
        )?;
    }
    std::fs::write(
        stage.join("wrangler.json"),
        format!("{}\n", serde_json::to_string_pretty(&found.flat)?),
    )?;
    println!("step 6/9: wrote flat wrangler.json (observability, triggers and migrations are not carried)");
    let source = Source {
        front_end: "build-output".to_owned(),
        producer: found.producer.clone(),
        dropped: found.dropped.clone(),
    };
    write_release(
        options,
        &stage,
        Staged {
            worker_name: found.name.clone(),
            has_main: true,
            wrangler_version: format!("build-output-v1 {}", found.producer),
            routes: found.routes.clone(),
            environment: decl.env.clone(),
            source: Some(source),
        },
    )
}

/// What a front end tells the release about the Worker it staged.
struct Staged {
    worker_name: String,
    has_main: bool,
    wrangler_version: String,
    routes: Vec<Value>,
    environment: Option<String>,
    source: Option<Source>,
}

/// Steps 7 to 9, shared by both front ends: the deterministic bundle, `release.json`, `SHA256SUMS`.
fn write_release(options: &BuildOptions, stage: &Path, staged: Staged) -> Result<Release> {
    let Staged {
        worker_name,
        has_main,
        wrangler_version,
        routes,
        environment,
        source,
    } = staged;
    let (bundle_bytes, files) = pack::pack(stage)?;
    std::fs::create_dir_all(&options.out)?;
    std::fs::write(options.out.join("bundle.tar.gz"), &bundle_bytes)?;
    let bundle_sha = pack::sha256_hex(&bundle_bytes);
    println!(
        "step 7/9: packed bundle.tar.gz ({} file(s), {} bytes)",
        files.len(),
        bundle_bytes.len()
    );
    let release = Release {
        schema: 1,
        kind: "worker".to_owned(),
        program: options.program.clone(),
        commit: options.commit.clone(),
        worker_name,
        has_main,
        wrangler_version,
        bundle: BundleInfo {
            file: "bundle.tar.gz".to_owned(),
            sha256: bundle_sha.clone(),
            size: bundle_bytes.len() as u64,
        },
        files,
        routes_declared: routes,
        migrations: Vec::new(),
        environment,
        source,
    };
    let release_json = format!("{}\n", serde_json::to_string_pretty(&release)?);
    std::fs::write(options.out.join("release.json"), &release_json)?;
    println!(
        "step 8/9: wrote release.json (worker {}, {})",
        release.worker_name, release.wrangler_version
    );
    let release_sha = pack::sha256_hex(release_json.as_bytes());
    let sums = format!("{bundle_sha}  bundle.tar.gz\n{release_sha}  release.json\n");
    std::fs::write(options.out.join("SHA256SUMS"), sums)?;
    println!("step 9/9: wrote SHA256SUMS");
    Ok(release)
}

/// Build the child command with credentials stripped and stable env flags set.
fn child_command(program: &str, cwd: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(cwd);
    for key in SCRUBBED_ENV {
        command.env_remove(key);
    }
    command
        .env("CI", "1")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true");
    command
}

fn run_command(argv: &[String], cwd: &Path) -> Result<Output> {
    run_command_env(argv, cwd, &[])
}

fn run_command_env(argv: &[String], cwd: &Path, env: &[(&str, &str)]) -> Result<Output> {
    let program = argv
        .first()
        .ok_or_else(|| Error::Failed("empty command in release.toml".to_owned()))?;
    child_command(program, cwd)
        .args(&argv[1..])
        .envs(env.iter().copied())
        .output()
        .map_err(|err| Error::Failed(format!("cannot run {program}: {err}")))
}

fn command_output_text(output: &Output) -> String {
    let mut text = String::new();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.trim().is_empty() {
        text.push_str(&stdout);
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    if !stderr.trim().is_empty() {
        text.push_str(&stderr);
    }
    text
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

fn parse_json_output(text: &str) -> std::result::Result<Value, serde_json::Error> {
    match serde_json::from_str(text) {
        Ok(value) => Ok(value),
        Err(first) => {
            if let Some(last) = text.lines().rev().find(|line| !line.trim().is_empty()) {
                serde_json::from_str(last.trim()).map_err(|_| first)
            } else {
                Err(first)
            }
        }
    }
}

fn read_resolved_config(decl: &WorkerDecl, dir: &Path, tmp: &TempDir) -> Result<Value> {
    let script = tmp.path().join("read-config.mjs");
    std::fs::write(&script, READ_CONFIG_MJS)?;
    let node = std::env::var("CIDR_NODE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "node".to_owned());
    let env_arg = decl.env.clone().unwrap_or_default();
    let output = child_command(&node, dir)
        .arg(&script)
        .arg(&decl.config)
        .arg(&env_arg)
        .output()
        .map_err(|err| Error::Failed(format!("cannot run {node}: {err}")))?;
    if !output.status.success() {
        let text = command_output_text(&output);
        return Err(Error::Failed(format!(
            "resolving wrangler config failed with {}\n{}",
            output.status,
            last_lines(&text, 40)
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let resolved: Value = parse_json_output(stdout.trim()).map_err(|err| {
        Error::Failed(format!(
            "wrangler config reader did not print JSON: {err}\n{}",
            last_lines(&stdout, 40)
        ))
    })?;
    if !resolved.is_object() {
        return Err(Error::Failed(
            "wrangler config reader did not return a JSON object".to_owned(),
        ));
    }
    Ok(resolved)
}

fn entry_from_resolved(resolved: &Value) -> Result<Option<String>> {
    match resolved.get("main") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(path)) if path.is_empty() => Ok(None),
        Some(Value::String(path)) => Ok(Some(path.clone())),
        Some(other) => Err(Error::Refused(format!(
            "resolved wrangler main must be a string, got {other}"
        ))),
    }
}

fn assets_directory(resolved: &Value) -> Result<Option<&str>> {
    match resolved.get("assets") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(dir)) if !dir.is_empty() => Ok(Some(dir)),
        Some(Value::Object(map)) => match map.get("directory") {
            Some(Value::String(dir)) if !dir.is_empty() => Ok(Some(dir)),
            Some(Value::String(_)) => Err(Error::Refused(
                "assets.directory must not be empty".to_owned(),
            )),
            Some(other) => Err(Error::Refused(format!(
                "assets.directory must be a string, got {other}"
            ))),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

fn copy_dir_contents(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    let mut entries: Vec<_> = std::fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_contents(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &destination)?;
        } else {
            return Err(Error::Refused(format!(
                "unsupported file type in {}: {}",
                source.display(),
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn read_wrangler_version(decl: &WorkerDecl, dir: &Path) -> Result<String> {
    let mut argv = decl.wrangler.clone();
    argv.push("--version".to_owned());
    let output = run_command(&argv, dir)?;
    if !output.status.success() {
        let text = command_output_text(&output);
        return Err(Error::Failed(format!(
            "wrangler --version failed with {}\n{}",
            output.status,
            last_lines(&text, 40)
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let source = if stdout.trim().is_empty() {
        stderr.as_ref()
    } else {
        stdout.as_ref()
    };
    source
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| Error::Failed("wrangler --version printed no version".to_owned()))
}
