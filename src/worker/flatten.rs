//! Turn wrangler's resolved configuration into the flat `wrangler.json`
//! shipped inside a release bundle.
//!
//! `wrangler`'s own config reader fills in many defaults and copies
//! environment-specific bindings into the top level. We keep only the keys
//! that describe what is deployed, refuse everything else that carries a
//! value (so nothing is silently dropped), and rewrite paths to the layout of
//! the release bundle.

use serde_json::{Map, Value};

use crate::{Error, Result};

/// Bindings and behavior keys that are copied verbatim when non-empty.
const COPY_KEYS: &[&str] = &[
    "compatibility_date",
    "compatibility_flags",
    "vars",
    "d1_databases",
    "kv_namespaces",
    "r2_buckets",
    "services",
    "durable_objects",
    "migrations",
    "queues",
    "analytics_engine_datasets",
    "ai",
    "browser",
    "version_metadata",
    "hyperdrive",
    "send_email",
    "vectorize",
    "dispatch_namespaces",
    "mtls_certificates",
    "workflows",
    "triggers",
    "observability",
    "limits",
    "placement",
    "tail_consumers",
    "logpush",
    "upload_source_maps",
    "keep_vars",
    // Module rules: with `no_bundle`, they decide which extra files of `worker/` are uploaded as which module type.
    "rules",
];

/// Top-level keys that wrangler always fills with defaults (empty
/// arrays/objects, null, false, or its own derived paths and legacy
/// placeholders). They never describe anything the release needs, so they are
/// ignored unconditionally. Keep this list in one place: any other key with a
/// value refuses the build.
pub const IGNORED_DEFAULT_KEYS: &[&str] = &[
    "configPath",
    "userConfigPath",
    "topLevelName",
    "definedEnvironments",
    "targetEnvironment",
    "legacy_env",
    "build",
    "dev",
    "env",
    "account_id",
    "define",
    "alias",
    "jsx_factory",
    "jsx_fragment",
    "tsconfig",
    "minify",
    "no_bundle",
    "base_dir",
    "find_additional_modules",
    "preserve_file_names",
    "main",
    "pages_build_output_dir",
    "python_modules",
];

/// Whether a value is null, false, empty, or a container of only such values.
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

/// The declared routes, which are held by OpenTofu rather than the release.
pub fn routes_declared(resolved: &Value) -> Vec<Value> {
    let mut routes = Vec::new();
    let Some(object) = resolved.as_object() else {
        return routes;
    };
    if let Some(route) = object.get("route") {
        if !is_default(route) {
            routes.push(route.clone());
        }
    }
    if let Some(declared) = object.get("routes") {
        match declared {
            Value::Array(items) => {
                for item in items {
                    if !is_default(item) {
                        routes.push(item.clone());
                    }
                }
            }
            other if !is_default(other) => routes.push(other.clone()),
            _ => {}
        }
    }
    routes
}

/// File name of a worker entry path.
pub fn entry_basename(entry: &str) -> Result<&str> {
    let name = entry.rsplit(['/', '\\']).next().unwrap_or("");
    if name.is_empty() || name == "." || name == ".." {
        return Err(Error::Refused(format!(
            "cannot derive a module file name from entry {entry:?}"
        )));
    }
    Ok(name)
}

fn flatten_assets(assets: &Value) -> Result<Option<Value>> {
    match assets {
        Value::Null => Ok(None),
        Value::String(_) => Ok(Some(serde_json::json!({ "directory": "assets" }))),
        Value::Object(map) => {
            if is_default(assets) {
                return Ok(None);
            }
            let mut rewritten = map.clone();
            match rewritten.get("directory") {
                Some(Value::String(_)) => {
                    rewritten.insert("directory".to_owned(), Value::String("assets".to_owned()));
                }
                Some(other) => {
                    return Err(Error::Refused(format!(
                        "assets.directory must be a string, got {other}"
                    )));
                }
                None => {
                    return Err(Error::Refused("assets config has no directory".to_owned()));
                }
            }
            Ok(Some(Value::Object(rewritten)))
        }
        other => Err(Error::Refused(format!(
            "assets must be an object, got {other}"
        ))),
    }
}

fn check_disable(value: &Value, key: &str) -> Result<()> {
    match value {
        Value::Null | Value::Bool(false) => Ok(()),
        _ => Err(Error::Refused(format!("{key} must be off"))),
    }
}

/// Flatten wrangler's resolved configuration for a release.
///
/// `entry` is the resolved `main` path, if the worker has a script entry.
pub fn flatten(resolved: Value, entry: Option<&str>) -> Result<Value> {
    let object = resolved
        .as_object()
        .ok_or_else(|| Error::Refused("resolved wrangler config is not an object".to_owned()))?;

    let mut out = Map::new();

    if let Some(name) = object.get("name") {
        if let Some(text) = name.as_str() {
            if !text.is_empty() {
                out.insert("name".to_owned(), Value::String(text.to_owned()));
            }
        }
    }
    if !matches!(out.get("name"), Some(Value::String(_))) {
        return Err(Error::Refused(
            "resolved wrangler config has no name".to_owned(),
        ));
    }

    for key in COPY_KEYS {
        if let Some(value) = object.get(*key) {
            if !is_default(value) {
                out.insert((*key).to_owned(), value.clone());
            }
        }
    }

    if let Some(assets) = object.get("assets") {
        if let Some(flat_assets) = flatten_assets(assets)? {
            out.insert("assets".to_owned(), flat_assets);
        }
    }

    if let Some(entry) = entry {
        let basename = entry_basename(entry)?;
        out.insert(
            "main".to_owned(),
            Value::String(format!("worker/{basename}")),
        );
        out.insert("no_bundle".to_owned(), Value::Bool(true));
        out.insert("find_additional_modules".to_owned(), Value::Bool(true));
        out.insert("base_dir".to_owned(), Value::String("worker".to_owned()));
    }

    if let Some(value) = object.get("workers_dev") {
        check_disable(value, "workers_dev")?;
    }
    if let Some(value) = object.get("preview_urls") {
        check_disable(value, "preview_urls")?;
    }
    out.insert("workers_dev".to_owned(), Value::Bool(false));
    out.insert("preview_urls".to_owned(), Value::Bool(false));

    if let Some(unsafe_value) = object.get("unsafe") {
        if !is_default(unsafe_value) {
            return Err(Error::Refused(
                "unsafe wrangler configuration is not supported".to_owned(),
            ));
        }
    }

    let mut refused = Vec::new();
    for (key, value) in object {
        if key == "name"
            || key == "assets"
            || key == "workers_dev"
            || key == "preview_urls"
            || key == "route"
            || key == "routes"
            || key == "unsafe"
            || COPY_KEYS.contains(&key.as_str())
            || IGNORED_DEFAULT_KEYS.contains(&key.as_str())
        {
            continue;
        }
        if !is_default(value) {
            refused.push(key.as_str());
        }
    }
    if !refused.is_empty() {
        refused.sort_unstable();
        return Err(Error::Refused(format!(
            "refusing unknown wrangler config keys with values: {}",
            refused.join(", ")
        )));
    }

    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn resolved_fixture() -> Value {
        let mut resolved = json!({
            "name": "site-prod",
            "main": "/repo/apps/site/src/index.js",
            "compatibility_date": "2026-11-01",
            "compatibility_flags": ["nodejs_compat"],
            "workers_dev": false,
            "preview_urls": false,
            "vars": { "MODE": "prod" },
            "d1_databases": [
                {
                    "binding": "DB",
                    "database_name": "site",
                    "database_id": "00000000-0000-0000-0000-000000000000"
                }
            ],
            "kv_namespaces": [],
            "durable_objects": { "bindings": [] },
            "queues": { "producers": [], "consumers": [] },
            "triggers": {},
            "migrations": [],
            "routes": [
                { "pattern": "example.com/*", "custom_domain": true }
            ],
            "route": "example.com/old/*",
            "assets": { "directory": "public", "binding": "ASSETS" },
            "unsafe": {},
            "logfwdr": { "bindings": [] },
            "cloudchamber": {}
        });
        let object = resolved.as_object_mut().unwrap();
        let defaults = [
            ("configPath", json!("wrangler.toml")),
            ("userConfigPath", json!("wrangler.toml")),
            ("topLevelName", json!("site")),
            ("targetEnvironment", json!("production")),
            ("definedEnvironments", json!(["production"])),
            ("legacy_env", json!(false)),
            ("build", json!({ "watch_dir": "./src" })),
            ("dev", json!({ "ip": "localhost" })),
            ("site", Value::Null),
            ("env", json!({})),
            ("account_id", Value::Null),
            ("define", json!({})),
            ("alias", Value::Null),
            ("jsx_factory", json!("React.createElement")),
            ("jsx_fragment", json!("React.Fragment")),
            ("tsconfig", Value::Null),
            ("minify", Value::Null),
            ("no_bundle", Value::Null),
            ("base_dir", Value::Null),
            ("find_additional_modules", Value::Null),
            ("preserve_file_names", Value::Null),
            ("pages_build_output_dir", Value::Null),
            ("compliance_region", Value::Null),
            ("python_modules", json!({ "exclude": ["**/*.pyc"] })),
            ("rules", json!([])),
        ];
        for (key, value) in defaults {
            object.insert(key.to_owned(), value);
        }
        resolved
    }

    #[test]
    fn flattens_env_specific_config() {
        let flat = flatten(resolved_fixture(), Some("src/index.js")).unwrap();
        assert_eq!(
            flat,
            json!({
                "name": "site-prod",
                "main": "worker/index.js",
                "no_bundle": true,
                "find_additional_modules": true,
                "base_dir": "worker",
                "compatibility_date": "2026-11-01",
                "compatibility_flags": ["nodejs_compat"],
                "vars": { "MODE": "prod" },
                "d1_databases": [
                    {
                        "binding": "DB",
                        "database_name": "site",
                        "database_id": "00000000-0000-0000-0000-000000000000"
                    }
                ],
                "assets": { "directory": "assets", "binding": "ASSETS" },
                "workers_dev": false,
                "preview_urls": false
            })
        );
    }

    #[test]
    fn assets_only_has_no_main_keys() {
        let resolved = json!({
            "name": "site",
            "compatibility_date": "2026-11-01",
            "assets": { "directory": "public" },
            "main": null
        });
        let flat = flatten(resolved, None).unwrap();
        assert_eq!(
            flat,
            json!({
                "name": "site",
                "compatibility_date": "2026-11-01",
                "assets": { "directory": "assets" },
                "workers_dev": false,
                "preview_urls": false
            })
        );
        assert!(flat.get("main").is_none());
        assert!(flat.get("no_bundle").is_none());
        assert!(flat.get("find_additional_modules").is_none());
        assert!(flat.get("base_dir").is_none());
    }

    #[test]
    fn refuses_workers_dev_and_preview_urls() {
        let mut resolved = resolved_fixture();
        resolved["workers_dev"] = json!(true);
        let err = flatten(resolved, Some("src/index.js")).unwrap_err();
        assert!(err.to_string().contains("workers_dev must be off"), "{err}");

        let mut resolved = resolved_fixture();
        resolved["preview_urls"] = json!(true);
        let err = flatten(resolved, Some("src/index.js")).unwrap_err();
        assert!(
            err.to_string().contains("preview_urls must be off"),
            "{err}"
        );
    }

    #[test]
    fn refuses_unknown_key_with_a_value() {
        let mut resolved = resolved_fixture();
        resolved["containers"] = json!({ "binding": "CTR" });
        resolved["containers_extra"] = json!("yes");
        let err = flatten(resolved, Some("src/index.js")).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("containers"), "{message}");
        assert!(message.contains("containers_extra"), "{message}");
    }

    #[test]
    fn ignores_unknown_keys_without_values() {
        let mut resolved = resolved_fixture();
        resolved["empty_list"] = json!([]);
        resolved["empty_object"] = json!({});
        resolved["null_value"] = json!(null);
        resolved["false_value"] = json!(false);
        let flat = flatten(resolved, Some("src/index.js")).unwrap();
        assert_eq!(flat["name"], json!("site-prod"));
    }

    #[test]
    fn copies_module_rules() {
        let mut resolved = resolved_fixture();
        let rules = json!([{ "type": "Text", "globs": ["**/*.sql"], "fallthrough": true }]);
        resolved["rules"] = rules.clone();
        let flat = flatten(resolved, Some("src/index.js")).unwrap();
        assert_eq!(flat["rules"], rules);
    }

    #[test]
    fn refuses_workers_sites_and_compliance_region() {
        for (key, value) in [
            ("site", json!({ "bucket": "./public" })),
            ("compliance_region", json!("fedramp_high")),
        ] {
            let mut resolved = resolved_fixture();
            resolved[key] = value;
            let err = flatten(resolved, Some("src/index.js")).unwrap_err();
            assert!(err.to_string().contains(key), "{err}");
        }
    }

    #[test]
    fn refuses_unsafe() {
        let mut resolved = resolved_fixture();
        resolved["unsafe"] = json!({ "bindings": [{ "name": "X" }] });
        let err = flatten(resolved, Some("src/index.js")).unwrap_err();
        assert!(err.to_string().contains("unsafe"), "{err}");
    }

    #[test]
    fn drops_routes_and_reports_them() {
        let resolved = resolved_fixture();
        let flat = flatten(resolved.clone(), Some("src/index.js")).unwrap();
        assert!(flat.get("route").is_none());
        assert!(flat.get("routes").is_none());
        assert_eq!(
            routes_declared(&resolved),
            vec![
                json!("example.com/old/*"),
                json!({ "pattern": "example.com/*", "custom_domain": true }),
            ]
        );
    }
}
