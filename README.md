# cidr

`cidr` cuts immutable releases of a repository's programs. A `worker` program is bundled and published to a
forge's generic package registry; a `binary` program goes through the release flow (`cidr release`, below): one draft
per commit that collects every file, platform legs, a seal, and a public release `v<version>` with a `SHA256SUMS` over
every file.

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

Unknown keys inside a `worker` program are refused. Programs of the `binary` kind are described
below and are not built by `cidr worker`; programs of any other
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

## Binary programs: `cidr release`

A `binary` program declares its own build command; what the command leaves in `$CIDR_RELEASE_DIR` (one flat directory of
plain file names, no `SHA256SUMS`) is the release.

```toml
schema = 1

[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"             # Cargo.toml, package.json or pyproject.toml (a path inside the repository)
platforms = ["linux-x86_64", "macos-arm64", "windows-x86_64"]   # or supported = [...] (catalog ids, tiered)
build = ["sh", ".ci/release-build.sh"]           # argv, no shell; leaves the files in $CIDR_RELEASE_DIR
legs = { macos = ["sh", ".ci/leg-macos.sh"], windows = ["sh", ".ci/leg-windows.sh"] }
seal = ["sh", ".ci/seal.sh"]       # optional: derives the manifests from the complete draft
manifests = ["manifest.json"]      # the only files promotion may replace (seal and manifests go together)
scratch = ["macos-tests-*"]        # draft-only: removed by promotion before the seal and SHA256SUMS
receipts = ["*.receipt.json"]      # evidence of a leg; compared by receipt_identity when a draft is resumed
receipt_identity = ["source", "sha256"]
notes = "CHANGELOG.md"             # optional: the body of the release (default: one generated line)

[security]                         # optional
dependencies = "renovate"          # renovate | cargo-deny | none: the sentence of the notes section
notes = true                       # the release notes end with "Security and dependencies"
```

| Key | Required | Meaning |
| --- | --- | --- |
| `name`, `kind` | yes | The program; `kind = "binary"`. With several binary programs each is a product (a lowercase name, letters and digits): its draft is `build-<name>-<commit>` and its tag `<name>-v<version>`; a single program releases as `build-<commit>` and `v<version>`. |
| `version` | yes | The file the version is read from (a literal version; workspace inheritance is followed; dynamic versions are refused). |
| `platforms` or `supported` | one of them | `platforms` lists every platform of a full release (`linux-x86_64` required): a patch builds `linux-x86_64` alone, a minor or major every platform. `supported` lists catalog ids (`linux-x64`, `macos-arm64`) and the release-platforms catalog decides which a release builds: a patch builds tier `vip`, a minor `vip` and `major`, a major everything. |
| `build` | yes | The release job's command (argv). Runs in the repository root, with every forge credential removed from its environment and a two-hour deadline (`CIDR_RELEASE_DEADLINE` seconds). |
| `legs` | per OS of `platforms` | The command each leg runs on its label (`windows`, `macos`), with the credentials. It fetches what it needs and leaves its evidence with `"$CIDR_BIN" release fetch` and `put`. |
| `seal`, `manifests` | together | The seal runs on the downloaded draft at promotion (no credentials) and may only replace the declared manifests. |
| `scratch`, `receipts`, `receipt_identity` | no | See above. |

A version is the file's `MAJOR.MINOR.PATCH` (no suffix, not `0.0.0`); its class (patch, minor, major) decides the
platforms. The commands:

| Command | What it does |
| --- | --- |
| `cidr release version`, `platforms` | print `0.1.1 patch`, and the platforms this version releases |
| `cidr release preflight` | refuse a release that must not start: the commit is not the tip of `main`, the tag `v<version>` exists as a release or a tag, the commit's `ccid/verdict` status is red |
| `cidr release build` | preflight, the `build` command, then the draft `build-<commit>` (target: the commit) with every file, each upload checked by size on the release (a part the forge kept of a broken upload is removed and the file uploaded again, four attempts); a rerun resumes the draft: held files must have exactly this run's bytes |
| `cidr release leg <os>` | the declared leg command against the draft of this commit (nothing runs when this version holds no such platform) |
| `cidr release put FILE...` | add, replace (other bytes) or leave (same bytes) files in the draft; only a draft changes |
| `cidr release fetch [NAME...] --into DIR` | download files of the draft (the runner's read credential reads a draft; the job token cannot) |
| `cidr release promote` | download the draft, delete scratch files, run the seal, replace changed manifests, write `SHA256SUMS` last, check the draft holds exactly the sealed files, rename it to `v<version>` (the forge makes the tag), check the public release; a repeat verifies `SHA256SUMS` and releases nothing |
| `cidr release discard` | delete the draft of the commit (never a public release) |
| `cidr release sums DIR` | print the `SHA256SUMS` text of a directory |

`--repo DIR` (default `.`) names the repository, `--program` (or `CIDR_RELEASE_PROGRAM`) the program when several are
declared, `--commit` (default `CI_COMMIT_SHA`, else the checkout's `HEAD`) the commit.

The forge is the runner's: `GITHUB_SERVER_URL` and `GITHUB_REPOSITORY`, the job token in `CIDR_FORGE_TOKEN` (else
`CCID_FORGE_TOKEN`, `FORGEJO_TOKEN`, `GITHUB_TOKEN`) and the reading credential in the file named by
`CIDR_FORGE_READ_TOKEN_FILE` (else `$CREDENTIALS_DIRECTORY/forgejo-ci-read`). `CIDR_RELEASE_RETRY_DELAY` (seconds) sets the
pause between repeated attempts. The catalog of `supported` comes from `CIDR_RELEASE_PLATFORMS_FILE` (TOML), else the
`release_platforms` member of the release channel file (`CIDR_CHANNEL_FILE`, `CCID_CHANNEL_FILE`, the shim's last copy).

A command of the release sees `CIDR_RELEASE_DIR`, `CIDR_RELEASE_VERSION`, `CIDR_RELEASE_CLASS`, `CIDR_RELEASE_COMMIT`,
`CIDR_RELEASE_PLATFORMS`, `CIDR_RELEASE_LEGS`, `CIDR_RELEASE_MANIFESTS`, `CIDR_RELEASE_PROGRAM` and `CIDR_BIN` (this cidr).

## Tests and checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The test suite uses fakes for node and wrangler, and a forge in memory on a loopback socket for the release flow
(`tests/release.rs`, `tests/support`); it does not touch the network. One test is ignored by default because it runs real `bunx wrangler`
(and `bun add wrangler`, so it needs `bun`, `node`, and network or a warm bun
cache):

```sh
cargo test --test real_wrangler -- --ignored --nocapture
```

It creates a temporary repository, installs wrangler there, builds a small
worker with assets through `cidr`, and checks the release files.
