//! The second front end of a Worker program: the Cloudflare Build Output v1, read directly, without wrangler.
//!
//! A framework adapter (`@sveltejs/adapter-cloudflare` 10 and later) writes `.cloudflare/output/v1/`:
//!
//! ```text
//! config.json                          the producer ({"producer": {"name", "version"}, "buildContext": {...}})
//! workers/<name>/worker.config.json    the Worker's configuration, camelCase and typed
//! workers/<name>/bundle/               every module, `mainModule` among them
//! workers/<name>/assets/               the static assets
//! ```
//!
//! This module turns that into what the release holds and `cidd` consumes: a flat `wrangler.json`, `worker/` (every
//! module keeping its path), and `assets/`. What it decides:
//!
//! * **Dropped, never carried:** `observability` and `triggers` (they are declared resources owned elsewhere, the release
//!   names them in `source.dropped` when they had a value: `observability`, `triggers:<type>`; the `fetch` triggers also
//!   become `routes_declared`), a `secret` binding (the delivery carries existing secrets over), the `.vite` directory and every other dotfile of `bundle/`,
//!   D1 migrations (the format carries none).
//! * **Kept:** source maps, `_headers` and `_redirects` and `.well-known` of the assets.
//! * **Forced off:** `workers_dev` and `preview_urls`; a configuration that turns either on is refused.
//! * **Refused, not guessed:** a binding of a type this reader does not know, a key of the configuration it does not know
//!   (with a value), a module whose declared type does not match its file, a binding that needs assets when there are none.
//! * **Never followed:** a symbolic link anywhere in the output (the directories and files this reader opens, and every file
//!   it copies): the release holds only files inside the repository.
//! * The environment (`CLOUDFLARE_ENV`) is baked into the bundle at build time; the program declares it and the release
//!   records it. It cannot be read back from the output.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::decl::WorkerDecl;
use crate::{Error, Result};

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Producer {
    name: String,
    version: String,
}

/// `config.json` of the output.
#[derive(Debug, Deserialize)]
struct OutputConfig {
    /// Optional in Cloudflare's schema (`buildContext` is the required key).
    #[serde(default)]
    producer: Option<Producer>,
}

/// One entry of the `env` map.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Binding {
    Assets {},
    D1 {
        name: String,
        id: String,
    },
    R2 {
        name: String,
        #[serde(default)]
        jurisdiction: Option<String>,
    },
    /// A service binding to another Worker. The schema also has `exportName` and `props` (an entrypoint and its
    /// properties): neither is carried by the release, so a binding that has either is refused as an unknown field.
    Worker {
        worker: String,
    },
    /// A secret the Worker declares: its value lives in Cloudflare and the delivery carries existing secrets over.
    Secret {},
    Text {
        value: String,
    },
    Json {
        value: Value,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModuleType {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    main_module: String,
    #[serde(default)]
    modules: BTreeMap<String, ModuleType>,
}

/// `worker.config.json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerConfig {
    name: String,
    #[serde(default)]
    compatibility_date: Option<String>,
    #[serde(default)]
    compatibility_flags: Vec<String>,
    #[serde(default)]
    triggers: Value,
    #[serde(default)]
    observability: Value,
    #[serde(default)]
    workers_dev: Option<bool>,
    #[serde(default)]
    preview_urls: Option<bool>,
    #[serde(default)]
    env: BTreeMap<String, Binding>,
    #[serde(default)]
    assets: Value,
    manifest: Manifest,
    #[serde(flatten)]
    rest: BTreeMap<String, Value>,
}

/// What the front end reads: the flat configuration and where the modules and the assets are.
#[derive(Debug)]
pub struct Output {
    pub name: String,
    pub flat: Value,
    pub bundle: PathBuf,
    pub assets: Option<PathBuf>,
    /// The adapter and its version, `name version`.
    pub producer: String,
    /// The keys of the configuration that carried a value and were dropped.
    pub dropped: Vec<String>,
    /// The `fetch` triggers, as routes (held by OpenTofu, recorded in the release as the wrangler front end does).
    pub routes: Vec<Value>,
}

fn is_default(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !*flag,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.iter().all(is_default),
        Value::Object(map) => map.values().all(is_default),
        Value::Number(_) => false,
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path)
        .map_err(|error| Error::Failed(format!("cannot read {}: {error}", path.display())))?;
    serde_json::from_slice(&bytes).map_err(|error| {
        refused(format!(
            "{} is not the format this cidr reads: {error}",
            path.display()
        ))
    })
}

/// Read the output of a program built with `source = "build-output"`.
pub fn read(repo_root: &Path, dir: &Path, decl: &WorkerDecl) -> Result<Output> {
    let output = dir.join(&decl.output);
    if !output.is_dir() {
        return Err(Error::Failed(format!(
            "{} does not exist: the program's build must leave the Build Output v1 there",
            output.display()
        )));
    }
    let root = repo_root.canonicalize()?;
    if !output.canonicalize()?.starts_with(&root) {
        return Err(refused(format!(
            "output directory {} is outside the repository",
            output.display()
        )));
    }
    not_a_link(&output.join("config.json"))?;
    let config: OutputConfig = read_json(&output.join("config.json"))?;
    not_a_link(&output.join("workers"))?;
    let worker_dir = output.join("workers").join(&decl.output_worker);
    not_a_link(&worker_dir)?;
    if !worker_dir.is_dir() {
        return Err(Error::Failed(format!(
            "the output holds no Worker {} ({} does not exist)",
            decl.output_worker,
            worker_dir.display()
        )));
    }
    not_a_link(&worker_dir.join("worker.config.json"))?;
    let worker: WorkerConfig = read_json(&worker_dir.join("worker.config.json"))?;
    let unknown: Vec<&str> = worker
        .rest
        .iter()
        .filter(|(_, value)| !is_default(value))
        .map(|(key, _)| key.as_str())
        .collect();
    if !unknown.is_empty() {
        return Err(refused(format!(
            "refusing unknown worker.config.json keys with values: {}",
            unknown.join(", ")
        )));
    }
    if worker.name.is_empty() {
        return Err(refused("worker.config.json has no name"));
    }
    // Forced off, as for every release: a configuration that turns either on is refused.
    for (key, value) in [
        ("workersDev", worker.workers_dev),
        ("previewUrls", worker.preview_urls),
    ] {
        if value == Some(true) {
            return Err(refused(format!("{key} must be off")));
        }
    }
    let date = worker
        .compatibility_date
        .clone()
        .filter(|date| !date.is_empty())
        .ok_or_else(|| refused("worker.config.json has no compatibilityDate"))?;
    if worker
        .manifest
        .kind
        .as_deref()
        .is_some_and(|kind| kind != "partial")
    {
        return Err(refused(format!(
            "manifest type {:?} is not supported (only \"partial\")",
            worker.manifest.kind
        )));
    }

    let bundle = worker_dir.join("bundle");
    not_a_link(&bundle)?;
    let main = &worker.manifest.main_module;
    check_module_path(main)?;
    if !bundle.join(main).is_file() {
        return Err(Error::Failed(format!(
            "the bundle holds no main module {main}"
        )));
    }
    for (path, module) in &worker.manifest.modules {
        check_module_path(path)?;
        if !bundle.join(path).is_file() {
            return Err(Error::Failed(format!(
                "the manifest names the module {path}, which the bundle does not hold"
            )));
        }
        let extension = Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let fits = match module.kind.as_str() {
            "wasm" => extension == "wasm",
            "esm" => extension == "js" || extension == "mjs",
            "cjs" => extension == "cjs",
            "text" => extension == "txt",
            "data" => extension == "bin",
            other => {
                return Err(refused(format!(
                    "module {path}: type {other:?} is not supported"
                )))
            }
        };
        if !fits {
            return Err(refused(format!(
                "module {path} is declared as {} but its file name says otherwise: the upload types a module by its extension",
                module.kind
            )));
        }
    }

    let mut flat = Map::new();
    flat.insert("name".into(), json!(worker.name));
    flat.insert("compatibility_date".into(), json!(date));
    if !worker.compatibility_flags.is_empty() {
        flat.insert(
            "compatibility_flags".into(),
            json!(worker.compatibility_flags),
        );
    }
    flat.insert("main".into(), json!(format!("worker/{main}")));
    flat.insert("no_bundle".into(), json!(true));
    flat.insert("find_additional_modules".into(), json!(true));
    flat.insert("base_dir".into(), json!("worker"));
    flat.insert("workers_dev".into(), json!(false));
    flat.insert("preview_urls".into(), json!(false));

    let mut vars = Map::new();
    let (mut d1, mut r2, mut services) = (Vec::new(), Vec::new(), Vec::new());
    let mut assets_binding = None;
    for (binding, entry) in &worker.env {
        match entry {
            Binding::Text { value } => {
                vars.insert(binding.clone(), json!(value));
            }
            Binding::Json { value } => {
                vars.insert(binding.clone(), value.clone());
            }
            Binding::D1 { name, id } => d1.push(json!({
                "binding": binding, "database_name": name, "database_id": id
            })),
            Binding::R2 { name, jurisdiction } => {
                let mut item = json!({"binding": binding, "bucket_name": name});
                if let Some(jurisdiction) = jurisdiction.as_deref().filter(|j| !j.is_empty()) {
                    item["jurisdiction"] = json!(jurisdiction);
                }
                r2.push(item);
            }
            Binding::Worker { worker } => {
                services.push(json!({"binding": binding, "service": worker}));
            }
            Binding::Secret {} => {}
            Binding::Assets {} => assets_binding = Some(binding.clone()),
        }
    }
    if !vars.is_empty() {
        flat.insert("vars".into(), Value::Object(vars));
    }
    for (key, list) in [
        ("d1_databases", d1),
        ("r2_buckets", r2),
        ("services", services),
    ] {
        if !list.is_empty() {
            flat.insert(key.into(), Value::Array(list));
        }
    }

    let assets_dir = worker_dir.join("assets");
    not_a_link(&assets_dir)?;
    let assets = if assets_dir.is_dir() {
        let mut object = assets_config(&worker.assets)?;
        object.insert("directory".into(), json!("assets"));
        if let Some(binding) = &assets_binding {
            object.insert("binding".into(), json!(binding));
        }
        flat.insert("assets".into(), Value::Object(object));
        Some(assets_dir)
    } else if let Some(binding) = assets_binding {
        return Err(refused(format!(
            "the binding {binding} is an assets binding and the output holds no assets directory"
        )));
    } else {
        None
    };

    let mut dropped = Vec::new();
    if !is_default(&worker.observability) {
        dropped.push("observability".to_owned());
    }
    let (kinds, routes) = triggers(&worker.triggers)?;
    dropped.extend(kinds.into_iter().map(|kind| format!("triggers:{kind}")));
    Ok(Output {
        name: worker.name,
        flat: Value::Object(flat),
        bundle,
        assets,
        producer: config.producer.map_or_else(
            || "unknown".to_owned(),
            |p| format!("{} {}", p.name, p.version),
        ),
        dropped,
        routes,
    })
}

/// The trigger types the Worker declares (sorted, each once) and its `fetch` triggers as routes. The shapes are those of
/// Cloudflare's schema: `email`, `fetch`, `queue`, `scheduled`, `connect`; anything else is refused.
fn triggers(value: &Value) -> Result<(Vec<String>, Vec<Value>)> {
    let mut kinds = std::collections::BTreeSet::new();
    let mut routes = Vec::new();
    let items = match value {
        Value::Array(items) => items.as_slice(),
        Value::Null => &[],
        other => return Err(refused(format!("triggers must be a list, not {other}"))),
    };
    for item in items {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| refused("a trigger has no type"))?;
        if !["email", "fetch", "queue", "scheduled", "connect"].contains(&kind) {
            return Err(refused(format!(
                "trigger type {kind:?} is not one this reader knows"
            )));
        }
        kinds.insert(kind.to_owned());
        if kind == "fetch" {
            let pattern = item
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| refused("a fetch trigger has no pattern"))?;
            let mut route = json!({"pattern": pattern});
            if let Some(zone) = item.get("zone").and_then(Value::as_str) {
                route["zone_name"] = json!(zone);
            }
            routes.push(route);
        }
    }
    Ok((kinds.into_iter().collect(), routes))
}

/// Refuse a path that is a symbolic link: the output is read as the build left it inside the repository, and a link would
/// carry files of the machine that builds into the release.
fn not_a_link(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(refused(format!(
            "{} is a symbolic link: the output is read as files inside the repository",
            path.display()
        ))),
        _ => Ok(()),
    }
}

/// A module path of the manifest: relative, clean, no dot component (those are dropped from the release).
fn check_module_path(path: &str) -> Result<()> {
    let clean = !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| match component {
                Component::Normal(part) => !part.as_encoded_bytes().starts_with(b"."),
                _ => false,
            });
    if clean {
        Ok(())
    } else {
        Err(refused(format!("{path:?} is not a clean module path")))
    }
}

/// The routing settings of the assets (camelCase in the output, snake_case in `wrangler.json`).
fn assets_config(value: &Value) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    let Some(map) = value.as_object() else {
        return if is_default(value) {
            Ok(out)
        } else {
            Err(refused("assets must be an object"))
        };
    };
    for (key, value) in map {
        if is_default(value) {
            continue;
        }
        let name = match key.as_str() {
            "htmlHandling" => "html_handling",
            "notFoundHandling" => "not_found_handling",
            "runWorkerFirst" => "run_worker_first",
            other => return Err(refused(format!("refusing the unknown assets key {other}"))),
        };
        out.insert(name.into(), value.clone());
    }
    Ok(out)
}

/// Copy the bundle into `target` (the release's `worker/`): every module keeps its path, source maps stay, the `.vite`
/// directory and every other dotfile go.
pub fn copy_bundle(source: &Path, target: &Path) -> Result<usize> {
    copy_filtered(source, target, false)
}

/// Copy the assets into `target` (the release's `assets/`): `.well-known` is allowed, any other dotfile is refused (the
/// delivery would refuse it later).
pub fn copy_assets(source: &Path, target: &Path) -> Result<usize> {
    for entry in walkdir::WalkDir::new(source).min_depth(1) {
        let entry = entry
            .map_err(|error| Error::Failed(format!("cannot walk {}: {error}", source.display())))?;
        let relative = entry.path().strip_prefix(source).unwrap_or(entry.path());
        for component in relative.components() {
            if let Component::Normal(part) = component {
                let name = part.to_string_lossy();
                if name.starts_with('.') && name != ".well-known" {
                    return Err(refused(format!(
                        "the assets hold the dotfile {}: a release carries only .well-known",
                        relative.display()
                    )));
                }
            }
        }
    }
    copy_filtered(source, target, true)
}

fn copy_filtered(source: &Path, target: &Path, keep_well_known: bool) -> Result<usize> {
    std::fs::create_dir_all(target)?;
    let mut count = 0;
    let mut entries: Vec<_> = std::fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry.file_type()?;
        if name.starts_with('.')
            && !(keep_well_known && name == ".well-known" && file_type.is_dir())
        {
            continue;
        }
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            count += copy_filtered(&entry.path(), &destination, keep_well_known)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &destination)?;
            count += 1;
        } else {
            return Err(refused(format!(
                "unsupported file type in {}: {}",
                source.display(),
                entry.path().display()
            )));
        }
    }
    Ok(count)
}
