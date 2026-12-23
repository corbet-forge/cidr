//! The Cloudflare Build Output v1 front end: a Worker program with `source = "build-output"` is read without wrangler and
//! becomes the same release the wrangler front end makes. The fixture mirrors the layout of a real adapter output
//! (`tests/fixtures/ui-output-v1`: the files and the shapes of a SvelteKit Worker, with example names).
use std::fs;
use std::path::{Path, PathBuf};

use cidr::decl;
use cidr::worker::{build, resolve, BuildOptions, Release};
use serde_json::{json, Value};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            // The tests rewrite these files: bytes are written, not `fs::copy`, which shares blocks on a copy-on-write
            // file system, and ZFS can then fail when the copy is written again.
            fs::write(target, fs::read(entry.path()).unwrap()).unwrap();
        }
    }
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with("")
    }

    /// A repository whose build leaves the fixture output in `ui/.cloudflare/output/v1` and a program declaration plus `extra` keys.
    fn with(extra: &str) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ui-output-v1");
        copy_tree(&source, &root.path().join("ui/staged"));
        fs::create_dir_all(root.path().join(".ci")).unwrap();
        fs::write(
            root.path().join(".ci/release.toml"),
            format!(
                "schema = 1\n\n[[program]]\nname = \"ui\"\nkind = \"worker\"\ndir = \"ui\"\nsource = \"build-output\"\nenv = \"production\"\nbuild = [\"sh\", \"-c\", \"mkdir -p .cloudflare/output && cp -a staged .cloudflare/output/v1 && printf '%s' \\\"$CLOUDFLARE_ENV\\\" > env-seen.txt\"]\n{extra}"
            ),
        )
        .unwrap();
        Fixture { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    /// Where the fixture output waits: the declared build moves it to `.cloudflare/output/v1` (a build starts from nothing).
    fn output(&self) -> PathBuf {
        self.path().join("ui/staged")
    }

    /// The output as a build leaves it, for the tests that read it without building.
    fn leave_output(&self) {
        copy_tree(
            &self.output(),
            &self.path().join("ui/.cloudflare/output/v1"),
        );
    }

    fn worker_config(&self) -> PathBuf {
        self.output().join("workers/default/worker.config.json")
    }

    /// Change `worker.config.json` as a JSON value.
    fn edit(&self, change: impl FnOnce(&mut Value)) {
        let path = self.worker_config();
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        change(&mut value);
        fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    }

    fn build(&self, out: &str) -> cidr::Result<Release> {
        build(&BuildOptions {
            repo_root: self.path().to_owned(),
            program: "ui".to_owned(),
            commit: COMMIT.to_owned(),
            out: self.path().join(out),
        })
    }

    fn refusal(&self) -> String {
        self.build("out-refused").unwrap_err().to_string()
    }
}

fn unpack(out: &Path) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let bytes = fs::read(out.join("bundle.tar.gz")).unwrap();
    tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]))
        .unpack(dir.path())
        .unwrap();
    dir
}

fn files(release: &Release) -> Vec<&str> {
    release.files.iter().map(|f| f.path.as_str()).collect()
}

#[test]
fn the_output_becomes_the_release_cidd_reads_and_records_what_it_was_built_for() {
    let fixture = Fixture::new();
    let release = fixture.build("out").unwrap();
    // The build ran in the program's directory with the environment the adapter bakes in.
    assert_eq!(
        fs::read_to_string(fixture.path().join("ui/env-seen.txt")).unwrap(),
        "production"
    );
    assert_eq!(
        (
            release.kind.as_str(),
            release.worker_name.as_str(),
            release.has_main
        ),
        ("worker", "example-ui", true)
    );
    assert!(release
        .wrangler_version
        .starts_with("build-output-v1 @sveltejs/adapter-cloudflare 10.0.1"));
    assert!(release.routes_declared.is_empty() && release.migrations.is_empty());
    let source = release.source.as_ref().unwrap();
    assert_eq!(
        (source.front_end.as_str(), source.producer.as_str()),
        ("build-output", "@sveltejs/adapter-cloudflare 10.0.1")
    );
    // The environment is a string key of release.json.
    assert_eq!(release.environment.as_deref(), Some("production"));
    let text = fs::read_to_string(fixture.path().join("out/release.json")).unwrap();
    let written: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(written["environment"], "production");
    // Observability had a value and is not carried; the empty triggers list is nothing to report.
    assert_eq!(source.dropped, vec!["observability".to_owned()]);

    let names = files(&release);
    for kept in [
        "wrangler.json",
        "worker/index.js",
        "worker/server.js",
        "worker/server.js.map",
        "worker/server/chunk.js",
        "worker/server/_app/immutable/assets/identity_bg.D3hWd5ak.wasm",
        "worker/server/_app/immutable/assets/pipeline_bg.BcQ9Dy6V.wasm",
        "assets/_headers",
        "assets/index.html",
        "assets/_app/immutable/app.js",
        "assets/.well-known/security.txt",
        "assets/__release.txt",
    ] {
        assert!(names.contains(&kept), "{kept} missing in {names:?}");
    }
    // The .vite directory and every dotfile of the bundle are dropped; source maps are kept.
    assert!(
        !names.iter().any(|name| name.contains(".vite")),
        "{names:?}"
    );
    assert!(!names
        .iter()
        .any(|name| name.starts_with("worker/") && name.contains("/.")));
    let unpacked = unpack(&fixture.path().join("out"));
    assert_eq!(
        fs::read_to_string(unpacked.path().join("assets/__release.txt")).unwrap(),
        format!("{COMMIT}\n")
    );

    // The flat configuration is the golden one.
    let flat = fs::read_to_string(unpacked.path().join("wrangler.json")).unwrap();
    let golden =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/build-output/wrangler.json");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&golden, &flat).unwrap();
    }
    assert_eq!(flat, fs::read_to_string(&golden).unwrap());
}

/// What `cidd` accepts of a flat `wrangler.json` (its `permitted_bindings` and `verify_wrangler_json`): the keys and the
/// shape of every binding, nothing else.
fn cidd_accepts(flat: &Value) {
    let object = flat.as_object().unwrap();
    let only = |value: &Value, keys: &[&str]| {
        for key in value.as_object().unwrap().keys() {
            assert!(keys.contains(&key.as_str()), "unexpected key {key}");
        }
    };
    for (key, value) in object {
        match key.as_str() {
            "name" | "main" | "base_dir" | "compatibility_date" => assert!(value.is_string()),
            "no_bundle" | "find_additional_modules" => assert_eq!(value, &json!(true)),
            "workers_dev" | "preview_urls" => assert_eq!(value, &json!(false)),
            "compatibility_flags" => {
                assert!(value.as_array().unwrap().iter().all(Value::is_string))
            }
            "vars" => assert!(value.is_object()),
            "assets" => only(
                value,
                &[
                    "directory",
                    "binding",
                    "html_handling",
                    "not_found_handling",
                    "run_worker_first",
                ],
            ),
            "d1_databases" => value
                .as_array()
                .unwrap()
                .iter()
                .for_each(|d| only(d, &["binding", "database_id", "database_name"])),
            "r2_buckets" => value
                .as_array()
                .unwrap()
                .iter()
                .for_each(|r| only(r, &["binding", "bucket_name", "jurisdiction"])),
            "services" => value
                .as_array()
                .unwrap()
                .iter()
                .for_each(|s| only(s, &["binding", "service", "environment", "entrypoint"])),
            other => panic!("cidd refuses the key {other}"),
        }
    }
    assert!(object["main"].as_str().unwrap().starts_with("worker/"));
}

#[test]
fn the_flat_configuration_has_the_shapes_cidd_reads() {
    let fixture = Fixture::new();
    fixture.leave_output();
    let flat = resolve(
        fixture.path(),
        &decl::load_worker(fixture.path(), "ui").unwrap().worker,
    )
    .unwrap()
    .flat;
    cidd_accepts(&flat);
    assert_eq!(
        flat["d1_databases"],
        json!([{"binding": "APP_DB", "database_name": "example", "database_id": "00000000-0000-0000-0000-00000000d1d1"}])
    );
    assert_eq!(
        flat["r2_buckets"],
        json!([{"binding": "APP_BUCKET", "bucket_name": "example", "jurisdiction": "eu"}])
    );
    assert_eq!(
        flat["services"],
        json!([{"binding": "RELAY", "service": "example-relay"}])
    );
    assert_eq!(
        flat["assets"],
        json!({"directory": "assets", "binding": "ASSETS"})
    );
    assert_eq!(flat["vars"]["APP_MODE"], "dev");
    assert_eq!(flat["main"], "worker/index.js");
    assert!(
        flat.get("observability").is_none()
            && flat.get("triggers").is_none()
            && flat.get("migrations").is_none()
    );
}

#[test]
fn the_same_output_gives_the_same_bytes() {
    let fixture = Fixture::new();
    fixture.build("one").unwrap();
    fs::remove_dir_all(fixture.path().join("ui/.cloudflare")).unwrap();
    fixture.build("two").unwrap();
    for file in ["bundle.tar.gz", "release.json", "SHA256SUMS"] {
        assert_eq!(
            fs::read(fixture.path().join("one").join(file)).unwrap(),
            fs::read(fixture.path().join("two").join(file)).unwrap(),
            "{file}"
        );
    }
}

#[test]
fn triggers_are_dropped_named_by_type_and_the_fetch_ones_become_declared_routes() {
    let fixture = Fixture::new();
    fixture.edit(|v| {
        v["triggers"] = json!([
            {"type": "scheduled", "schedule": "0 * * * *"},
            {"type": "fetch", "pattern": "app.example.test/*", "zone": "example.test"},
            {"type": "fetch", "pattern": "example.test/app/*"},
            {"type": "queue", "name": "jobs"}
        ])
    });
    let release = fixture.build("out").unwrap();
    assert_eq!(
        release.source.unwrap().dropped,
        vec![
            "observability",
            "triggers:fetch",
            "triggers:queue",
            "triggers:scheduled"
        ]
    );
    assert_eq!(
        release.routes_declared,
        vec![
            json!({"pattern": "app.example.test/*", "zone_name": "example.test"}),
            json!({"pattern": "example.test/app/*"})
        ]
    );
    let unpacked = unpack(&fixture.path().join("out"));
    let flat = fs::read_to_string(unpacked.path().join("wrangler.json")).unwrap();
    assert!(!flat.contains("0 * * * *") && !flat.contains("routes") && !flat.contains("triggers"));
    // A trigger of a type the schema does not have is refused, not dropped.
    let fixture = Fixture::new();
    fixture.edit(|v| v["triggers"] = json!([{"type": "pigeon"}]));
    assert!(fixture.refusal().contains("pigeon"));
    let fixture = Fixture::new();
    fixture.edit(|v| v["triggers"] = json!([{"cron": "0 * * * *"}]));
    assert!(fixture.refusal().contains("no type"));
}

#[test]
fn a_program_without_an_environment_records_none() {
    let fixture = Fixture::new();
    let text = fs::read_to_string(fixture.path().join(".ci/release.toml")).unwrap();
    fs::write(
        fixture.path().join(".ci/release.toml"),
        text.replace("env = \"production\"\n", ""),
    )
    .unwrap();
    let release = fixture.build("out").unwrap();
    assert_eq!(release.environment, None);
    let text = fs::read_to_string(fixture.path().join("out/release.json")).unwrap();
    assert!(!text.contains("\"environment\""));
    assert_eq!(
        fs::read_to_string(fixture.path().join("ui/env-seen.txt")).unwrap(),
        ""
    );
}

#[test]
fn a_configuration_that_turns_the_dev_hostname_or_previews_on_is_refused() {
    for key in ["workersDev", "previewUrls"] {
        let fixture = Fixture::new();
        fixture.edit(|v| v[key] = json!(true));
        let error = fixture.refusal();
        assert!(
            error.contains(key) && error.contains("must be off"),
            "{error}"
        );
    }
}

#[test]
fn what_the_reader_does_not_know_is_refused_never_dropped() {
    // A binding of another type.
    let fixture = Fixture::new();
    fixture.edit(|v| v["env"]["QUEUE"] = json!({"type": "queue", "queue": "jobs"}));
    assert!(
        fixture.refusal().contains("worker.config.json"),
        "unknown binding type"
    );
    // A key of the configuration with a value.
    let fixture = Fixture::new();
    fixture.edit(|v| v["limits"] = json!({"cpuMs": 50}));
    let error = fixture.refusal();
    assert!(
        error.contains("unknown worker.config.json keys") && error.contains("limits"),
        "{error}"
    );
    // An unknown key with a default value is nothing.
    let fixture = Fixture::new();
    fixture.edit(|v| v["limits"] = json!({}));
    fixture.build("out").unwrap();
    // A field of a binding it does not read.
    let fixture = Fixture::new();
    fixture.edit(|v| v["env"]["APP_DB"]["migrationsDir"] = json!("migrations"));
    assert!(fixture.refusal().contains("worker.config.json"));
    // An assets setting it does not know.
    let fixture = Fixture::new();
    fixture.edit(|v| v["assets"] = json!({"fancy": true}));
    assert!(fixture.refusal().contains("unknown assets key fancy"));
    // A manifest of another kind.
    let fixture = Fixture::new();
    fixture.edit(|v| v["manifest"]["type"] = json!("full"));
    assert!(fixture.refusal().contains("manifest type"));
}

#[test]
fn the_pieces_a_worker_cannot_run_without_are_required() {
    let fixture = Fixture::new();
    fixture.edit(|v| {
        v.as_object_mut().unwrap().remove("compatibilityDate");
    });
    assert!(fixture.refusal().contains("compatibilityDate"));
    let fixture = Fixture::new();
    fs::remove_file(fixture.output().join("workers/default/bundle/index.js")).unwrap();
    assert!(fixture.refusal().contains("no main module index.js"));
    let fixture = Fixture::new();
    fs::remove_file(
        fixture
            .output()
            .join("workers/default/bundle/server/_app/immutable/assets/identity_bg.D3hWd5ak.wasm"),
    )
    .unwrap();
    assert!(fixture.refusal().contains("which the bundle does not hold"));
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.output().join("workers/default/assets")).unwrap();
    assert!(fixture.refusal().contains("assets binding"));
    let fixture = Fixture::new();
    fs::remove_file(fixture.output().join("config.json")).unwrap();
    assert!(fixture.build("out").is_err());
    // A build that leaves no output.
    let fixture = Fixture::new();
    let text = fs::read_to_string(fixture.path().join(".ci/release.toml")).unwrap();
    let start = text.find("build = ").unwrap();
    let end = text[start..].find('\n').unwrap() + start;
    fs::write(
        fixture.path().join(".ci/release.toml"),
        format!("{}build = [\"true\"]{}", &text[..start], &text[end..]),
    )
    .unwrap();
    assert!(fixture.refusal().contains("must leave the Build Output v1"));
}

#[test]
fn a_module_whose_declared_type_does_not_match_its_file_is_refused() {
    let fixture = Fixture::new();
    fixture.edit(|v| {
        v["manifest"]["modules"]["server/chunk.js"] = json!({"type": "wasm"});
    });
    assert!(fixture.refusal().contains("declared as wasm"));
    let fixture = Fixture::new();
    fixture.edit(|v| {
        v["manifest"]["modules"]["server/chunk.js"] = json!({"type": "python"});
    });
    assert!(fixture.refusal().contains("not supported"));
}

#[test]
fn a_dotfile_in_the_assets_is_refused_and_a_worker_without_assets_has_none() {
    let fixture = Fixture::new();
    fs::write(
        fixture.output().join("workers/default/assets/.env"),
        "secret=1\n",
    )
    .unwrap();
    assert!(fixture.refusal().contains("dotfile"));
    // Without assets and without the assets binding the release carries no assets directory.
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.output().join("workers/default/assets")).unwrap();
    fixture.edit(|v| {
        v["env"].as_object_mut().unwrap().remove("ASSETS");
    });
    let release = fixture.build("out").unwrap();
    assert!(!files(&release)
        .iter()
        .any(|name| name.starts_with("assets/")));
    let unpacked = unpack(&fixture.path().join("out"));
    let flat: Value =
        serde_json::from_slice(&fs::read(unpacked.path().join("wrangler.json")).unwrap()).unwrap();
    assert!(flat.get("assets").is_none());
    // The assets cannot carry the marker cidr writes.
    let fixture = Fixture::new();
    fs::write(
        fixture
            .output()
            .join("workers/default/assets/__release.txt"),
        "x\n",
    )
    .unwrap();
    assert!(fixture.refusal().contains("__release.txt"));
}

#[test]
fn a_json_variable_keeps_its_json_value() {
    let fixture = Fixture::new();
    fixture.edit(|v| {
        v["env"]["FLAGS"] = json!({"type": "json", "value": {"beta": true, "limits": [1, 2]}})
    });
    fixture.leave_output();
    let flat = resolve(
        fixture.path(),
        &decl::load_worker(fixture.path(), "ui").unwrap().worker,
    )
    .unwrap()
    .flat;
    assert_eq!(
        flat["vars"]["FLAGS"],
        json!({"beta": true, "limits": [1, 2]})
    );
    cidd_accepts(&flat);
}

#[test]
fn a_symlink_in_the_output_and_an_output_outside_the_repository_are_refused() {
    let fixture = Fixture::new();
    std::os::unix::fs::symlink(
        "/etc/hostname",
        fixture.output().join("workers/default/bundle/linked.js"),
    )
    .unwrap();
    assert!(fixture.refusal().contains("unsupported file type"));
    // An output directory that leaves the repository through a link.
    let fixture = Fixture::new();
    let elsewhere = tempfile::tempdir().unwrap();
    copy_tree(&fixture.output(), &elsewhere.path().join("v1"));
    fs::remove_dir_all(fixture.output()).unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("v1"), fixture.output()).unwrap();
    assert!(fixture.refusal().contains("outside the repository"));
}

#[test]
fn resolving_reads_the_output_without_running_anything() {
    let fixture = Fixture::new();
    fixture.leave_output();
    let worker = decl::load_worker(fixture.path(), "ui").unwrap().worker;
    // No build ran: no env-seen.txt.
    let resolved = resolve(fixture.path(), &worker).unwrap();
    assert_eq!(
        (resolved.name.as_str(), resolved.has_main),
        ("example-ui", true)
    );
    assert!(resolved.routes_declared.is_empty());
    assert!(!fixture.path().join("ui/env-seen.txt").exists());
}

#[test]
fn an_output_left_in_the_checkout_is_not_a_build_and_is_refused() {
    let fixture = Fixture::new();
    fixture.leave_output();
    let error = fixture.refusal();
    assert!(error.contains("exists before the build runs"), "{error}");
    assert!(
        !fixture.path().join("ui/env-seen.txt").exists(),
        "the build did not run"
    );
}

#[test]
fn a_link_where_the_output_has_a_directory_or_a_file_is_refused() {
    for target in [
        "workers/default/bundle",
        "workers/default/assets",
        "workers/default/worker.config.json",
        "workers/default",
        "config.json",
    ] {
        let fixture = Fixture::new();
        let elsewhere = tempfile::tempdir().unwrap();
        let path = fixture.output().join(target);
        let moved = elsewhere.path().join("held");
        if path.is_dir() {
            copy_tree(&path, &moved);
            fs::remove_dir_all(&path).unwrap();
        } else {
            fs::copy(&path, &moved).unwrap();
            fs::remove_file(&path).unwrap();
        }
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        let error = fixture.refusal();
        assert!(error.contains("symbolic link"), "{target}: {error}");
        assert!(
            !fixture.path().join("out-refused/bundle.tar.gz").exists(),
            "{target}"
        );
    }
}

#[test]
fn a_declared_secret_is_left_to_the_delivery_and_a_missing_producer_is_recorded_as_unknown() {
    let fixture = Fixture::new();
    fixture.edit(|v| v["env"]["API_KEY"] = json!({"type": "secret"}));
    let config = fixture.output().join("config.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("producer");
    fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
    let release = fixture.build("out").unwrap();
    assert_eq!(release.source.unwrap().producer, "unknown");
    let unpacked = unpack(&fixture.path().join("out"));
    let flat = fs::read_to_string(unpacked.path().join("wrangler.json")).unwrap();
    assert!(!flat.contains("API_KEY"));
}

#[test]
fn a_service_binding_with_an_entrypoint_or_properties_is_refused_in_the_schemas_words() {
    for key in ["exportName", "props", "entrypoint"] {
        let fixture = Fixture::new();
        fixture.edit(|v| {
            v["env"]["RELAY"][key] = if key == "props" {
                json!({"a": 1})
            } else {
                json!("Other")
            }
        });
        let error = fixture.refusal();
        assert!(
            error.contains(&format!("unknown field `{key}`")),
            "{key}: {error}"
        );
    }
}
