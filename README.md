# cidr

`cidr` cuts immutable releases of a repository's programs and publishes them
to a forge's generic package registry.

A release is built from a commit without any cloud credential. A separate
delivery tool can later upload the release (`wrangler versions upload`
understands the layout) without checking out or running the repository. The
release contains everything that is needed, already resolved: the flat
wrangler configuration, the bundled worker modules, and the static assets.

## Declaration: `.ci/release.toml`

The using repository declares its programs in `.ci/release.toml`:

```toml
schema = 1

[[program]]
name = "site"                       # package name on the forge; release name
kind = "worker"
dir = "apps/site"                   # wrangler config directory, relative to repo root
config = "wrangler.toml"            # default "wrangler.toml"; may be wrangler.json or wrangler.jsonc
env = "production"                  # optional: the wrangler environment
build = ["bun", "run", "build"]     # optional: run in `dir` before bundling (argv, no shell)
wrangler = ["bunx", "wrangler"]     # optional: how to run the repository's own wrangler
```

Keys of `kind = "worker"`:

| Key | Required | Default | Meaning |
| --- | --- | --- | --- |
| `name` | yes | | Package name on the forge and release name. |
| `kind` | yes | | Must be `"worker"` for this version. |
| `dir` | yes | | Directory holding the wrangler config, relative to the repository root. |
| `config` | no | `wrangler.toml` | Wrangler configuration file in `dir` (`wrangler.toml`, `wrangler.json` or `wrangler.jsonc`). |
| `env` | no | | Wrangler environment passed to the config reader and dry-run. |
| `build` | no | | Command run in `dir` before bundling, as an argv list without a shell. |
| `wrangler` | no | `["bunx", "wrangler"]` | How to invoke the repository's own wrangler. |

Unknown keys inside a `worker` program are refused. Programs of any other
kind are ignored and reported as
`skipped: kind <kind> is not built by this version`. Schema must be `1`.

## How a worker release is built

`cidr worker build` performs these steps in order and prints one summary line
per step:

1. Read `.ci/release.toml` and select the requested `worker` program.
2. Strip cloud credentials from the child environment
   (`CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_API_KEY`, `CLOUDFLARE_EMAIL`,
   `CF_API_TOKEN`, `CF_API_KEY`, `CF_EMAIL`) and set `CI=1`,
   `WRANGLER_SEND_METRICS=false`, `WRANGLER_HIDE_BANNER=true`.
3. Run the optional `build` command in `dir`. A failure reports the last 40
   lines of its output.
4. Resolve the configuration with wrangler's own reader by running
   `node <script> <config> <env>` in `dir`. The script resolves `wrangler`
   from the repository's `package.json` (falling back to
   `CIDR_WRANGLER_MODULE`) and prints `unstable_readConfig` as JSON. The
   `node` executable can be overridden with `CIDR_NODE` (default `node`).
5. If the resolved config has a `main`, run
   `<wrangler...> deploy --dry-run [--env <env>] --outdir <tmp>/worker --config <config>`
   in `dir` and keep the bundled output (its `README.md` is deleted). An
   assets-only worker skips this step.
6. Write the flat `wrangler.json`. Bindings and behavior keys that are
   present and non-empty are copied:
   `name`, `compatibility_date`, `compatibility_flags`, `vars`,
   `d1_databases`, `kv_namespaces`, `r2_buckets`, `services`,
   `durable_objects`, `migrations`, `queues`, `analytics_engine_datasets`,
   `ai`, `browser`, `version_metadata`, `hyperdrive`, `send_email`,
   `vectorize`, `dispatch_namespaces`, `mtls_certificates`, `workflows`,
   `triggers`, `observability`, `limits`, `placement`, `tail_consumers`,
   `logpush`, `upload_source_maps`, `keep_vars`. With a `main`,
   `main = "worker/<basename>"`, `no_bundle = true`,
   `find_additional_modules = true` and `base_dir = "worker"` are set;
   an assets-only release has none of them. `assets` is copied with
   `directory = "assets"`, and the resolved assets directory is copied to
   `assets/`. `workers_dev` and `preview_urls` are always `false`; a resolved
   config that turns either on is refused (`workers_dev must be off`).
   `route` and `routes` are dropped and recorded in `release.json` as
   `routes_declared`. `unsafe` and any other top-level key carrying a
   non-empty, non-default value are refused, naming the keys. Wrangler's
   default-filled keys listed in `IGNORED_DEFAULT_KEYS` in
   `src/worker/flatten.rs` are ignored.
7. Pack `bundle.tar.gz` deterministically: entries sorted by path, mtime 0,
   uid/gid 0, empty user/group names, mode 0644 for files and 0755 for
   directories, gzip without a file name and mtime 0. Building twice from the
   same inputs gives identical bytes.
8. Write `release.json`.
9. Write `SHA256SUMS` over `bundle.tar.gz` and `release.json` as
   `<sha256>  <name>` lines, sorted by name.

## Release layout

`cidr worker build --out <dir>` writes exactly three files:

```
<out>/
  bundle.tar.gz    deterministic archive of the release bundle
  release.json     release metadata
  SHA256SUMS       checksums of bundle.tar.gz and release.json
```

Inside `bundle.tar.gz`:

```
wrangler.json            flat, resolved configuration with paths relative to the bundle
worker/<module files>    bundled modules (index.js, source maps, wasm, ...); only when has_main
assets/<files>           copied static assets; only when assets are configured
```

`release.json` is pretty-printed with fixed key order:

```json
{
  "schema": 1,
  "kind": "worker",
  "program": "site",
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "worker_name": "site-prod",
  "has_main": true,
  "wrangler_version": "4.0.0",
  "bundle": {
    "file": "bundle.tar.gz",
    "sha256": "...",
    "size": 1234
  },
  "files": [
    { "path": "assets/index.html", "sha256": "...", "size": 15 }
  ],
  "routes_declared": [
    { "pattern": "example.com/*", "custom_domain": true }
  ],
  "migrations": []
}
```

`files` lists every regular file in the bundle, sorted by path.

## Commands

Build a release from a local repository checkout:

```sh
cidr worker build \
  --repo-root . \
  --program site \
  --commit 0123456789abcdef0123456789abcdef01234567 \
  --out dist/site
```

Publish a built release to a Forgejo generic package registry:

```sh
cidr worker publish \
  --out dist/site \
  --forge https://forge.example.com \
  --owner owner \
  --program site \
  --commit 0123456789abcdef0123456789abcdef01234567 \
  --token-file /path/to/token
```

Publishing first verifies `SHA256SUMS` against the files in `--out` and
refuses on any mismatch before uploading anything. It uploads every listed
file and then `SHA256SUMS` last, as package `--program`, version `--commit`,
using:

- `PUT {forge}/api/packages/{owner}/generic/{package}/{version}/{file}`
  with header `Authorization: token <token>`; HTTP 201 means created. On
  HTTP 409 the stored file is fetched and compared: identical bytes are
  accepted as already present, different bytes are refused.
- `GET` on the same URL for the comparison (404 means absent).

The token is read from the file named by `--token-file`, never from an
argument value and never printed. The Forgejo backend is implemented directly
over `ureq` in `src/store.rs`; the `Store` trait has an in-memory fake for
tests.

## Tests and checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The test suite uses fakes for node and wrangler and does not touch the
network. One test is ignored by default because it runs real `bunx wrangler`
(and `bun add wrangler`, so it needs `bun`, `node`, and network or a warm bun
cache):

```sh
cargo test --test real_wrangler -- --ignored --nocapture
```

It creates a temporary repository, installs wrangler there, builds a small
worker with assets through `cidr`, and checks the release files.
