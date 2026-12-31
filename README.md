# cidr

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

`cidr` cuts immutable releases of a repository's programs. A `worker` program is bundled and published to a
forge's generic package registry; a `binary` program goes through the release flow (`cidr release`, below): one draft
per commit that collects every file, platform legs, a seal, and a public release `v<version>` with a `SHA256SUMS` over
every file.

`cfrgr`: release publishing of cfrg: one build artifact for one exact commit, immutable per version. Moved here from the cfrg repository.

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
| `env` | no | | Wrangler environment passed to the config reader and dry-run; for `source = "build-output"` the environment the build is made for (`CLOUDFLARE_ENV`), recorded in `release.json`. |
| `build` | no | | Command run in `dir` before bundling, as an argv list without a shell. |
| `wrangler` | no | `["bunx", "wrangler"]` | How to invoke the repository's own wrangler. |
| `source` | no | `"wrangler"` | The front end: `"wrangler"` (wrangler's config reader and bundler) or `"build-output"` (the Cloudflare Build Output v1 a framework adapter writes, read directly without wrangler; see "Build Output v1"). |
| `output` | no | `.cloudflare/output/v1` | `build-output` only: the output directory, relative to `dir`. |
| `output_worker` | no | `default` | `build-output` only: which Worker of the output (`workers/<name>`). |

Unknown keys inside a `worker` program are refused. Programs of the `binary`, `library` and `image` kinds are described
below and are not built by `cidr worker`; programs of any other kind are ignored and reported as
`skipped: kind <kind> is not built by this version`. Schema must be `1`.

## Build Output v1: a Worker without wrangler

A framework adapter (`@sveltejs/adapter-cloudflare` 10 and later) writes the Cloudflare Build Output v1 instead of a
`wrangler.toml`, and `wrangler deploy` no longer bundles it. A program with `source = "build-output"` reads that output
directly: no node, no wrangler.

```toml
[[program]]
name = "ui"
kind = "worker"
dir = "ui"                              # the build runs here; the output is below it
source = "build-output"
env = "production"                      # CLOUDFLARE_ENV for the build; recorded in release.json
build = ["bun", "run", "build"]         # leaves .cloudflare/output/v1 (the default `output`)
# output = ".cloudflare/output/v1"      # optional
# output_worker = "default"             # optional: workers/<name> of the output
```

The output holds `config.json` (the producer), `workers/<name>/worker.config.json` (camelCase, typed), `workers/<name>/bundle/`
and `workers/<name>/assets/`. The release is the same one the wrangler front end makes (and `cidd` reads): a flat
`wrangler.json`, `worker/` with every module keeping its path, an optional `assets/` with `__release.txt`.

| `worker.config.json` | `wrangler.json` |
| --- | --- |
| `name`, `compatibilityDate`, `compatibilityFlags` | `name`, `compatibility_date`, `compatibility_flags` |
| `manifest.mainModule` | `main = "worker/<mainModule>"`, `no_bundle`, `find_additional_modules`, `base_dir = "worker"` |
| `env.X = {type: text, value}` / `{type: json, value}` | `vars.X` |
| `env.X = {type: d1, name, id}` | `d1_databases: {binding: X, database_name, database_id}` |
| `env.X = {type: r2, name, jurisdiction?}` | `r2_buckets: {binding: X, bucket_name, jurisdiction?}` |
| `env.X = {type: worker, worker}` | `services: {binding: X, service}` |
| `env.X = {type: assets}` (and the `assets` settings) | `assets: {directory: "assets", binding: X, html_handling?, not_found_handling?, run_worker_first?}` |
| `workersDev`, `previewUrls` | both forced `false`; a configuration that turns either on is refused |

* **Dropped, never carried:** `observability` and `triggers` (declared resources owned elsewhere; `release.json` names them in
  `source.dropped` when they had a value: `observability`, `triggers:<type>`; the `fetch` triggers also fill `routes_declared`),
  a `secret` binding (the delivery carries existing secrets over), D1 migrations (the format has none), the `.vite` directory and every other dotfile of
  `bundle/`. Source maps are kept. In `assets/` only `.well-known` may be a dot path; any other dotfile is refused.
* **Refused, not guessed:** a binding of a type the reader does not know, a key of the configuration it does not know (with a value),
  a manifest module whose declared type does not fit its file name (the upload types a module by its extension), an assets binding with
  no assets directory, a service binding with `exportName` or `props`, a symbolic link anywhere (the output root, `workers`, the
  Worker's directory, `worker.config.json`, `bundle`, `assets`, every copied file), an output directory that leaves the
  repository, an output that exists before the declared build runs (a build starts from nothing), `env` without a `build`
  (a prebuilt output cannot be vouched for), and `config` or `wrangler` keys (they are wrangler's). `producer` is optional in the
  output and recorded as `unknown` when absent.
* **The environment** is baked into the bundle by the adapter at build time and cannot be read back from the output: the program
  declares it (`env`), the build gets it as `CLOUDFLARE_ENV`, and `release.json` records it as the string key `environment`.
  `release.json` also carries `source` (`front_end`, `producer`, `dropped`); `wrangler_version` reads `build-output-v1 <producer>`.
  One release is one build for one environment: each environment is its own program.
* `cidr::worker::resolve` reads the output as it stands (the build must have run) and runs nothing.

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

This directory is what the delivery tool `cidd` reads as its spool source (`source = "spool"`): a build unit without any
credential runs `cidr worker build --out <spool>` and the delivery unit reads the result, so the files are written to be
accepted by `cidd`'s checks, whatever the caller's umask:

* the three files only, for one commit and one program; the same commit gives the same bytes (so a second build into the same
  directory replaces them with equal files);
* every file is created new (`O_EXCL`), regular, with one link, mode `0644` (never writable by group or others, readable by
  the delivery account); a name that holds a symlink, a hard link or an older file is removed first and never written through;
* `SHA256SUMS` is written last, so a build that stopped half way leaves no sums, which `cidd` refuses;
* an `--out` that is a symlink, or a path that is a file, is refused; a missing directory is created with mode `0755`. The
  directory's own owner and its parents are the caller's: `cidd` accepts a spool whose directories belong to root or to the build
  account and cannot be written by others.

`cidr::fixture` builds one small Worker release (`build_into`) with the real build; the test suites of `cidr` and of `cidd`
both use it, so what `cidr` writes provably passes `cidd`'s spool checks.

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

### The bundle as a release of the repository: `--to-release`

The forge's job token cannot write generic packages, but it can create a release and attach files in its own repository. So a
job that holds nothing but the job token publishes the bundle there:

```sh
cidr worker publish --to-release \
  --out dist/site --forge https://forge.example.com --repo owner/name \
  --program site --commit 0123456789abcdef0123456789abcdef01234567 --token-file /path/to/job-token
```

* One release per program and commit, tagged `delivery-<program>-<commit>` (the program is lowercase letters, digits and
  hyphens), published as a **prerelease** (never a draft, never the forge's "latest"), holding exactly `bundle.tar.gz`,
  `release.json` and `SHA256SUMS` (which lists the first two): the same bytes as the generic-package destination, which stays.
* `SHA256SUMS` is checked against the files and `release.json` must name this program and commit, all before the forge is asked.
* A second start with the same bytes finds the release and changes nothing; other bytes under an existing tag are refused (a
  published asset is never replaced); a draft an interrupted start left is finished. The files are read back from the published
  release and compared before the command says it is done.
* After the release is public and read back, the commit gets the status `release-sums/delivery-<program>-<commit>` with the digest of `SHA256SUMS`, once (the
  delivery tool requires it for a release it reads from the forge; a conflicting status stops the command; see "The binding" below).
* `--to-release` takes `--repo owner/name` and excludes `--owner`. Such releases are kept by the pruning rule of
  `RELEASE-RECIPE.md`.

### The binding: the commit status `release-sums/<tag>`

A release whose files any job of the repository can write (the macOS and Windows binaries, a Worker bundle published as a forge
release) is read later by a unit that holds keys: the publish unit and the delivery tool `cidd`. The binding is how they tell the
release the run made from a replaced one. Once the release is public, `cidr release promote` and `cidr worker publish
--to-release` write ONE commit status on the released commit with the job token (the job needs `statuses: write`):

| Field | Value |
|---|---|
| context | `release-sums/<tag>`, the release's own tag: `release-sums/v0.1.1`, `release-sums/cli-v0.1.1`, `release-sums/delivery-<program>-<40 hex>` |
| state | `success` |
| description | `sha256:` and the lower-case hex SHA-256 of the release's `SHA256SUMS` bytes (the bytes the forge serves after publication) |

* **One context per release.** A commit can hold several releases (several programs, a binary release and a Worker delivery):
  each is bound under its own tag's context, so none stops another. The units read exactly the context of the tag they use.
* **Written once.** A commit without that context gets the status; the same digest again changes nothing, so a repeat of the
  command is safe, and a start that stopped between the publication and the status finishes by writing it.
* **A conflict stops.** An existing status of the SAME context with another description stops the command with a non-zero exit
  and nothing is written next to it. Statuses of other contexts are none of its business. A forge cannot delete a status: a later
  replacement of the release can only add a conflicting one, and the units refuse it. Tamper-evident, not tamper-proof (the job
  token writes both).
* **Never truncated.** The context is limited to 255 characters (Forgejo's model keeps a context as unbounded text; GitHub caps it
  at 255, and the tool takes the stricter). A tag that would make a longer context, or holds a space, a control or a non-ASCII
  character, is refused with a message, at `preflight`, `promote` and `worker publish --to-release` before anything is made
  public.
* A list of statuses that may be cut short (`cidf` reports `truncated`, or the forge's count exceeds what was read) is never
  judged.

## Binary programs: `cidr release`

A `binary` program declares its own build command; what the command leaves in `$CIDR_RELEASE_DIR` (one flat directory of
plain file names, no `SHA256SUMS`, no `leg-<os>.done`) is the release.

`release build` refuses a finished file that holds a path of the machine that built it: the workspace, `CARGO_HOME`,
`RUSTUP_HOME` or the home folder. It looks into gzip, xz, zstd, tar and zip, member by member, and refuses a file it
cannot read to its end or one compressed with bzip2. There is no switch: map the paths in the build (`--remap-path-prefix`,
`-ffile-prefix-map`, Go's `-trimpath`). Files a platform leg delivers are not read yet.

```toml
schema = 1

[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"             # Cargo.toml, package.json or pyproject.toml (a path inside the repository)
platforms = ["linux-x86_64", "macos-arm64", "windows-x86_64"]   # or supported = [...] (catalog ids, tiered)
artifacts = { linux-x86_64 = ["prog-v{version}-linux-x86_64", "other-v{version}-linux-x86_64", { upstream = "bundle-4.51-linux-amd64.tar.gz" }], macos-arm64 = "prog-v{version}-macos-arm64", windows-x86_64 = "prog-v{version}-windows-x86_64.exe" }
build = ["sh", ".ci/release-build.sh"]           # argv, no shell; leaves the files in $CIDR_RELEASE_DIR
legs = { macos = ["sh", ".ci/leg-macos.sh"], windows = ["sh", ".ci/leg-windows.sh"] }
seal = ["sh", ".ci/seal.sh"]       # optional: derives the manifests from the complete draft
manifests = ["manifest.json"]      # the only files promotion may replace (seal and manifests go together)
scratch = ["macos-tests-*"]        # draft-only: removed by promotion before SHA256SUMS
receipts = ["*.receipt.json"]      # evidence of a leg; compared by receipt_identity when a draft is resumed
receipt_identity = ["source", "sha256"]
notes = "CHANGELOG.md"             # optional: stands first in the body of the release (default: one generated line); the commit list follows

[program.homebrew]                 # optional: what the generated formula needs besides the release record
description = "One line"
homepage = "https://prog.example"
license = "LGPL-3.0-only"
binary = "prog"                    # optional: the installed name (default: the program's name)
formula = "prog"                   # optional: the formula's name (default: the program's name)
test_args = ["--version"]          # optional: its output must contain the version

[program.scoop]                    # optional: the same for the Scoop manifest
description = "One line"
homepage = "https://prog.example"
license = "LGPL-3.0-only"

[security]                         # optional
dependencies = "renovate"          # renovate | cargo-deny | none: the sentence of the notes section
notes = true                       # the release notes end with "Security and dependencies"
```

| Key | Required | Meaning |
| --- | --- | --- |
| `name`, `kind` | yes | The program; `kind = "binary"`. With several binary programs each is a product (a name of lowercase letters and digits, joined by single hyphens, starting with a letter; a tag is split at its last `-v<digit>`, so `git-lfs-v3.8.1` is the product `git-lfs`): its draft is `build-<name>-<commit>` and its tag `<name>-v<version>`; a single program releases as `build-<commit>` and `v<version>`, unless it declares `product` (next row). |
| `product` | no | `product = true` makes even a single binary program a product: draft `build-<name>-<commit>`, tag `<name>-v<version>`; its name must be a product name. With several binary programs every program is a product, so `product = false` there is refused. Absent keeps the old rule. |
| `version` | yes | The file the version is read from (a literal version; workspace inheritance is followed; dynamic versions are refused). |
| `platforms` or `supported` | one of them | `platforms` lists every platform of a full release (`linux-x86_64` required): a patch builds `linux-x86_64` alone, a minor or major every platform. A platform is `<linux|freebsd|windows|macos>-<arch>`; `linux` and `freebsd` have no leg, so the `build` step makes their files (FreeBSD: cross-built). `supported` lists catalog ids (`linux-x64`, `macos-arm64`) and the release-platforms catalog decides which a release builds: a patch builds tier `vip`, a minor `vip` and `major`, a major everything. A program with no platform in a tier of the level builds its platforms of the highest tier it has (FreeBSD alone: at every level). |
| `artifacts` | yes | The files a user installs on each declared platform: platform to one name, or to a list of entries. An own entry is a name with `{version}` for the version and no other placeholder (a forgotten `{version}` is refused); an `{ upstream = "<name>" }` entry pins an upstream bundle under its plain name, with no placeholder at all, and one that also names `pin = "<file>"` takes each `{key}` of its name from that pin file when the table is read (see "An upstream bundle from its pin file" below), so the pin file is the one place the bundle's version lives. A platform with no entry (or an empty list) is refused when the program is read, and a name may appear only once in the whole program; a release whose plan holds a platform without all of its entries is refused at `stage` and `promote`. |
| `build` | yes | The build command (argv), or the built-in `"cargo-musl"` (below). |
| `legs` | per `windows` and `macos` OS of `platforms` | The command each platform leg runs on its label (`windows`, `macos`). The `windows` leg also sees the job's `VM_WIN_SHARE`, for `vm-win`; no other step and no other `VM_WIN_` name. |
| `inputs` | no | Every path that goes into the release: globs (`*`, `?`, `**`); a directory's name covers what is below it. See "A moved `main`". |
| `seal`, `manifests` | together | The seal runs on the downloaded draft at promotion and may only replace the declared manifests. |
| `scratch`, `receipts`, `receipt_identity` | no | See above. |

A version is the file's `MAJOR.MINOR.PATCH` (no suffix, not `0.0.0`); its class (patch, minor, major) decides the
platforms.

#### An upstream bundle from its pin file

A program that ships a pinned upstream bundle beside its own binary (`cswd` and `chqf` ship seaweedfs; `ck8s` and
`chqs` ship drbd-reactor) names the bundle in `artifacts` with a `{key}` for each part of its name that a pin file
already carries, and `pin` for the file:

```toml
artifacts = { linux-x86_64 = [{ upstream = "seaweedfs-cw-{version}-{patch_level}-linux-amd64.tar.gz", pin = "patches/seaweedfs.pin" }] }
```

```sh
# patches/seaweedfs.pin — the file the build script sources
version=4.51
patch_level=cw2
```

The pin file is the shell-style file the build script already sources: `#` comment lines and `key=value` lines, a
value optionally in double quotes. When the table is read, each `{key}` of the upstream name is replaced by that
key's value from the pin file (read relative to the repository root; the publication unit reads it from the forge at
the tagged commit), and every later step — the build-directory check, `upload`, the record's assets, `cidr release
platforms` — sees the resolved name. `{version}` here is the pin's `version` key, not the released version (an
upstream name never carried the release version). A pin bump changes one file and the asset name follows; there is
no second copy in `release.toml` to miss, which used to fail only at release time ("the build left no ...").

Refused, naming the pin file and the key: a `{key}` the pin file lacks; a `pin` that is absolute, holds `..` or is
missing; a `{` in an upstream name without `pin` (an upstream name without `pin` holds no placeholder, as before);
and a pin file line that is not `key=value`, or a key written twice. An `{ upstream = "<name>" }` entry without
`pin` and without placeholders keeps working unchanged. The resolved name is checked like any other asset name (a
plain name cidr does not keep for itself, and no two entries name the same file), so a pin value that would make
the bundle's name unplain is refused when the table is read.

### The built-in build: `build = "cargo-musl"`

```toml
build = "cargo-musl"
[program.cargo]          # optional, only with a built-in
package = "prog"         # default: the program's name
features = ["x"]         # default: none beyond the default features
probe = ["--version"]    # default: the built program is never started
```

One static Linux x86_64 program from the Cargo manifest `version` names, the same bytes from the same commit. It takes
`platforms` (or `supported`) of `linux-x86_64` alone and one own file in `artifacts`. It runs like a declared command
(in the repository's `[runtime]` when it declares one) and

- builds an export of the commit, with zig, cargo-zigbuild and cmake from the nixpkgs pinned in
  `src/release/musl-tools/flake.lock` (a new pin changes the bytes), started by their own paths;
- fetches the locked sources first, then builds `--locked --release` for `x86_64-unknown-linux-musl`;
- allows no compiler wrapper, no incremental build, no `RUSTFLAGS` or `CARGO_PROFILE_RELEASE_*` of the job;
- maps the export, the toolchain and the cargo home to neutral prefixes, in Rust and in C, and strips symbols;
- refuses a program that is not static, or that holds a path of the machine;
- refuses a package whose version is not the released one, and a `CHANGELOG.md` (beside the manifest, else at the root)
  without a heading `## <version>`; a repository without the file is not asked for one.

The binary is the package's only one, else the one named as the program. With `probe` the built file is started once with
those arguments, with no variable of the job and for at most 20 seconds: it must end with 0, and when the only argument is
`--version` its output must hold the released version. Without it the log says `built, never started`.

### A connection which goes silent

No transfer has a limit on how long it takes, only on silence. A connection attempt has 30 s. A read which gets no byte
for 60 s is given up and asked again on a new connection, from the start. An exchange which sends gets 300 s, for what
is written and not yet gone over the line looks like silence; an upload looks whether the file is there before it sends
it again. After five attempts the command ends with the failure. While our forge does not answer at all, the release
commands wait for it instead, with no attempt used up.

### Where the token lives

The forge token exists only in the steps that are cidr's own code. A step that runs the repository's code (the build
command, a leg's command, the seal command, and every build script and proc macro below them) holds none:

| Step | Token | Runs repository code |
| --- | --- | --- |
| `cidr release version`, `platforms`, `sums` | no | no |
| `cidr release preflight` | yes | no |
| `cidr release build --out DIR` | **none: it refuses to start while any secret is in its environment** | the build command |
| `cidr release upload --from DIR` | yes | no: it checks the build's sums, then uploads those files |
| `cidr release leg fetch <os> --work DIR` | yes | no |
| `cidr release leg run <os> --work DIR` | **none** (refuses likewise) | the leg command |
| `cidr release leg put <os> --work DIR` | yes | no |
| `cidr release stage --work DIR` | yes | no |
| `cidr release seal --work DIR` | **none** (refuses likewise) | the seal command |
| `cidr release promote --work DIR` | yes | no |
| `cidr release put`, `fetch`, `discard` | yes | no |

A build command (the release build and a leg's command, which run the same way) is wrapped in
`ccid runtime-run --repo . -- <build argv>` when the repository's `.ci/ccid.toml` declares a `[runtime]` table
(the condition on which ccid's `job-run` provisions; a `[toolchain]` is read only with it) and the host is unix
(`runtime-run`, like the runtime, is unix-only; a leg on another host runs its command unchanged), so the tools a
repository declares there are provisioned for the release exactly as for verify and are never re-declared in a
release script. Without `[runtime]`, the build command runs unchanged. The wrapped command therefore needs a `ccid` on `PATH` that carries
`runtime-run`: the channel's ccid must carry `runtime-run` before a channel cidr that wraps is the
channel's. `CI_CACHE_ROOT`, `CI_TOOLCHAIN_ROOT`, `CI_TIMEOUT` and `CI_REPOSITORY_URL` are allowlisted for the
wrapped command, so its runtime state is the one verify uses (keyed by the same URL); the seal command (which edits
the staged draft's manifests, it does not build) is not wrapped. `CCID_SCRATCH_ROOT`, the owner-only scratch root a
runner slot provides, is allowlisted too, so the job scratch of a check a build runs lands there and not under a
world-writable `/tmp`.

Known limit: `seal`, and a leg's command, run as their own steps of a job whose other steps hold the token (`stage`,
`promote`, `leg fetch`, `leg put`). Code they run could reach a later step of that job (through `GITHUB_ENV` or
`GITHUB_PATH`, the fetched binary, or a process left behind). `build` and `upload` are separate jobs and do not share this.

Removing a variable from a child's environment is not isolation: a child of the same user reads its parent's initial
environment (`/proc/<pid>/environ`). So the process that runs repository code never holds the token, and the command it
runs gets an **allowlisted** environment: `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LANGUAGE`, `LC_*`, `TZ`, `TERM`,
`TMPDIR`, `TMP`, `TEMP`, `SOURCE_DATE_EPOCH`, `CI`, `CI_CACHE_ROOT`, `CI_TOOLCHAIN_ROOT`, `CI_TIMEOUT`, `GIT_CONFIG_SYSTEM`, `CARGO_*`, `RUSTUP_*`, `RUST_*`, `RUSTC_*`, `RUSTFLAGS`, `NIX_*`, minus any
name that contains `TOKEN`, `SECRET`, `PASSWORD`, `CREDENTIAL`, `PRIVATE_KEY` or `API_KEY`, plus the `CIDR_RELEASE_*`
variables and `CIDR_BIN`. The steps that run repository code refuse to start while ANY non-empty variable has a name containing `TOKEN`, `SECRET`,
`PASSWORD`, `CREDENTIAL`, `PRIVATE_KEY` or `API_KEY` (any case): the forge and runner tokens (`CIDR_FORGE_TOKEN`,
`FORGEJO_TOKEN`, `GITHUB_TOKEN`, `ACTIONS_RUNTIME_TOKEN`, ...), the file of the reading credential
(`CIDR_FORGE_READ_TOKEN_FILE`), `CREDENTIALS_DIRECTORY`, registry tokens. An empty value is no secret: a runner that sets
`GITHUB_TOKEN` for every step blanks it for these. `NIX_CONFIG` is not passed on (it can carry `access-tokens`). A command
runs in its own process group on Unix (the two-hour deadline, `CIDR_RELEASE_DEADLINE` seconds, and the end of the
command stop everything it started); on Windows the deadline stops the tree under the command. The files cidr leaves in the
work directories (`build.json`, `staged.json`, `ran.ok`, `sealed.ok`, ...) are consistency checks between steps, not a
security boundary against hostile repository code, which could equally build hostile files. `HOME` is passed on: what
the runner's account keeps there (`~/.netrc`, `~/.git-credentials`) is readable by a token-less step, and the reading
credential's file must reach only the token steps (the runner's duty).

`GIT_CONFIG_SYSTEM` is the one `GIT_` variable passed on: a runner that serves the forge's repositories from a copy of its
own says so in that file (`url.<copy>.insteadOf`), and without it the build of a release with a private git dependency
asks the forge itself, without a login, unless the Cargo home holds the revision already. Cargo obeys it only when it
fetches with the git program (`net.git-fetch-with-cli`, which the runner's Cargo home or `CARGO_NET_GIT_FETCH_WITH_CLI`
sets). It changes where the bytes are fetched from, not what is built: `Cargo.lock` and the paths Cargo compiles from
keep the address as the manifest writes it. The file must hold no credential.

**The checkout of the job must not keep the job's credential**: the workflow's checkout step sets
`persist-credentials: false`; otherwise the token sits in `.git/config` of the directory the build command runs in.

### The release record

`promote` writes `release-record.json` into the release before `SHA256SUMS`, so the sums cover it. It names the program (and
product), version, class, commit, tag, the release's address, every asset (name, the platform it serves, size, sha256, download
address) and the packages built for registries (none yet). It holds no time and no host name of its own: the same release gives the
same bytes. Every channel step reads it from the public release, checks it against the release's `SHA256SUMS`, and builds
nothing. `release-record.json` is a name cidr keeps: a build may not leave it and a manifest may not be named so; `stage` does not
download it for the seal, and `upload` keeps one a failed promotion left.

### Package managers: Homebrew and Scoop

The formula and the manifest are generated, never edited: pure functions of the release record and the few fields the program
declares (`src/release/channels/`, golden files in `tests/golden/`). The assets must be bare executables, one own file per platform: a platform a channel publishes with several own entries is refused by that channel (the deb channel likewise), and upstream entries are never what such a channel installs. Neither installs on FreeBSD: its files are left out, and no release is skipped for lacking them.

| | Homebrew | Scoop |
| --- | --- | --- |
| Declared in | `[program.homebrew]` | `[program.scoop]` |
| Platforms | `macos-arm64`, `macos-x86_64`, `linux-aarch64`, `linux-x86_64`: `on_macos` / `on_linux` blocks with `on_arm` / `on_intel`, one `url` and `sha256` each, `bin.install` of the downloaded file under the program's name, a test that the output holds the version | `windows-x86_64` (`64bit`) and `windows-arm64`: one `url` (`...#/<name>.exe`) and `hash` each, `bin` |
| File | `Formula/<formula>.rb` | `bucket/<name>.json` |

`cidr release tap homebrew|scoop --tap OWNER/NAME [--branch B] [--path P] [--adopt]` is the step after promotion (token). It reads the record
of the program's public release and checks it against the release's `SHA256SUMS` (the record's own line, every asset's digest and size),
requires every address in it to be on this forge and repository, generates the file, and writes it into the package-manager repository on
the same forge with one commit named `Update <program> to <version>`, or none when the file is exactly this. It runs no repository code.

* The credential is `CIDR_TAP_TOKEN`, else the job token. The commit's author and committer are `CIDR_TAP_AUTHOR_NAME` and
  `CIDR_TAP_AUTHOR_EMAIL` when both are set (else the credential's own identity); one without the other is refused.
* **A release that lacks an asset for a platform the program declares for that manager is skipped** (exit 0, the line says so): a patch
  release holds Linux alone, and a file generated from it would lose the macOS or Windows blocks. The tap is updated by releases that
  hold every declared platform of that manager.
* **A generated file names its source.** A formula's first line is `# Generated by cidr from <owner>/<repo>; ...`, a manifest carries
  `"##": "Generated by cidr from <owner>/<repo>"`. `tap` never replaces an existing file that does not carry that for this
  repository (a hand-written formula, another repository's file); the owner of the package-manager repository takes such a file over
  once with `--adopt`, and the file is cidr's from then on.
* Declared text is strict: `description`, `homepage` and `license` hold no quote, backslash, `#`, control or hidden format character
  (bidi, zero-width); `homepage` is `https://`; each `test_args` argument is made of letters, digits and `._=:/+-` only (the test runs
  through a shell); a Scoop `binary` is lowercase letters, digits, `-`, `_` and `.`. Every address in the record must be exactly the forge's
  base, the repository, the tag and the asset's name.

### The release text

The body of a release (binary and library programs) is, in this order:

1. the `notes` file when the program names one, else one line (program, version, class, commit);
2. the subjects of the commits that touch the program's directory (the directory of its version file) since its own
   previous release tag, the highest lower version of the same tag form, oldest first, merge commits left aside; a
   program with no such tag says `first release`;
3. the security and dependency section, unless `[security] notes = false`;
4. on the public release only (added at promotion), the lines of `SHA256SUMS` in a fenced block under `## Checksums`, so that
   a reader of the release list alone has a version and its checksums together.

The commits and tags are read from the forge. The list stands in a fenced block, so a subject cannot be markup, a
mention or a link; control and direction characters become spaces and a subject is cut at 200 characters. The notes
file and the list together hold at most 64 KiB; what does not fit is counted in a last line.

### The flow

| Step | What it does |
| --- | --- |
| `preflight` | refuse a release that must not start: the commit is not what `main` holds (see "A moved `main`" below), the tag `v<version>` exists as a release or a tag, the commit's `ccid/verdict` status is red or `skipped` |
| `build --out DIR` | run the build command; leave `DIR/files` (the release's files), `DIR/files.sums` and `DIR/build.json` (program, version, commit) |
| `upload --from DIR` | check that `DIR` is what `build` left (the commit, the program, the version, exactly the recorded files and sums), preflight, then make the draft `build-<commit>` (target: the commit) and upload every file, each checked by size on the release (a part the forge kept of a broken upload is removed and the file uploaded again, four attempts); a rerun resumes: held files must have exactly this run's bytes, receipts, leg markers and the `SHA256SUMS` of a promotion that failed are kept; a draft that holds one name twice is refused. When the runner provides `$GITHUB_OUTPUT`, it writes `released`, `legs`, `version`, `tag` (the public tag the release will carry, so a later job takes it as it is and never derives it again) and `class` |
| `leg fetch <os> --work DIR` | the draft's files into `DIR/in`, an empty `DIR/out` (nothing to do when this version holds no platform of that OS) |
| `leg run <os> --work DIR` | the leg command, with `$CIDR_RELEASE_IN` (the draft's files) and `$CIDR_RELEASE_DIR` (`DIR/out`, where it leaves what it makes) |
| `leg put <os> --work DIR` | put `DIR/out` into the draft and then the marker `leg-<os>.done` that names the commit. A leg adds files and replaces its own receipts and the manifests; it never replaces a built file |
| `stage --work DIR` | refuse unless every leg the version declares has left its marker (naming this commit); download the draft into `DIR/draft`, without the markers and the scratch files |
| `seal --work DIR` | run the seal command on `DIR/draft`; it may change the declared manifests and nothing else |
| `promote --work DIR` | write the changed manifests, then `SHA256SUMS` last; check the draft holds exactly the sealed files; remove the markers and the scratch files from the draft; rename it to `v<version>` (the forge makes the tag); check the public release; then write the commit status `release-sums/<tag>` (see below). A repeat (the public release exists) verifies its `SHA256SUMS`, writes the status when it is missing and needs no `--work` |
| `put FILE...`, `fetch [NAME...] --into DIR`, `discard` | token commands for the draft of the commit: add, replace or leave identical files (a same-size file whose bytes cannot be read back is an error, never a guess); download; delete the draft (never a public release) |
| `sums DIR`, `version`, `platforms` | print the `SHA256SUMS` text of a directory; the version and class; the platforms |

#### A moved `main`

Every step that talks to the forge (`preflight`, `upload`, `leg fetch`, `stage`, `promote`) wants the released commit to
be the tip of `main`. When `main` moved on, the step goes on only if nothing that goes into the release changed, and the
release still names the commit it was built from. For that the program declares `inputs`. Counted besides them, always:
`.ci`, `.cargo`, `Cargo.lock`, `rust-toolchain`, `rust-toolchain.toml`, the version file, the notes file, the pin files
the `artifacts` entries name, and every `Cargo.toml`, `Cargo.lock`, `rust-toolchain*` and `.cargo` in the directory of
the version file and in the directories above it (an inherited version, `[profile]`, `[patch]` and workspace
dependencies stand there). So `inputs` must name everything else the build reads (sources, patches, scripts).

A `Cargo.lock` holds the dependencies of a whole workspace. When lock files are all that changed of those paths, each is
compared by the released packages alone: the package of the version file and of every file `inputs` covers, with
everything they reach (name, version, source, checksum; build, development and platform dependencies included). Equal
trees let the step go on. A version file that names no package, a lock file added or removed, or a lock that cannot be
read as format 3 or 4 counts as changed.

The step refuses, naming what changed, when one of those paths changed; when the program declares no `inputs` (then every
file counts); when `main` no longer contains the commit; when an entry of `inputs` is no file of the commit (a misspelling
would hide every change; the checkout is looked at on the first run too); and when the repository holds submodules, whose changes the forge's file listing does not show.

`--repo DIR` (default `.`) names the repository, `--program` (or `CIDR_RELEASE_PROGRAM`) the program when several are
declared, `--commit` (default `CI_COMMIT_SHA`, else the checkout's `HEAD`) the commit of `preflight`, `put`, `fetch` and
`discard`; the other steps read `CI_COMMIT_SHA` (else `HEAD`).

The forge is the runner's: `GITHUB_SERVER_URL` and `GITHUB_REPOSITORY`, the job token in `CIDR_FORGE_TOKEN` (else
`CCID_FORGE_TOKEN`, `FORGEJO_TOKEN`, `GITHUB_TOKEN`) and the reading credential in the file named by
`CIDR_FORGE_READ_TOKEN_FILE` (else `$CREDENTIALS_DIRECTORY/forgejo-ci-read`). `CIDR_RELEASE_RETRY_DELAY` (seconds) sets the
pause between repeated attempts. The catalog of `supported` comes from `CIDR_RELEASE_PLATFORMS_FILE` (TOML), else the
`release_platforms` member of the release channel file (`CIDR_CHANNEL_FILE`, `CCID_CHANNEL_FILE`, the shim's last copy).

A command of the release sees `CIDR_RELEASE_DIR`, `CIDR_RELEASE_VERSION`, `CIDR_RELEASE_CLASS`, `CIDR_RELEASE_COMMIT`,
`CIDR_RELEASE_PLATFORMS`, `CIDR_RELEASE_LEGS`, `CIDR_RELEASE_MANIFESTS`, `CIDR_RELEASE_PROGRAM` and `CIDR_BIN` (this cidr);
a leg's command also `CIDR_RELEASE_IN`. For one transition the former names `CCID_RELEASE_DIR`, `_VERSION`, `_CLASS`,
`_COMMIT`, `_PLATFORMS`, `_LEGS` and `_MANIFESTS` carry the same values, and `CCID_RELEASE_KIND` is `binary`.

Every command of the release also gets the same compile settings, whatever the job exports: `CARGO_INCREMENTAL=0`, and
`RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, `CARGO_BUILD_RUSTC_WRAPPER` and `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER` set to the empty string
(empty is not unset: the two give different bytes). A runner slot exports incremental compilation and a compiler cache, a
workstation does not, and the two build different bytes of the same commit; with these settings a release's bytes do not depend on where
it was built.

### Where the release flow comes from

The flow above (`src/release`: the version rule, the tiers, the draft and its assets, `build`, `leg`, `promote`, `put`, `fetch`) was cut on
2026-12-18 (cidr's `41897be`) from `src/release` of ccid at commit `8fffed3c9c1fc748c535c41fcdba6fdb5b65fb97` (2026-12-17 23:48; its
`flow.rs` last changed at `105bc2bffaddd8e8018cc35173982859cda7694a`, 2026-12-09), and adapted: the `CIDR_*` variables, the program
declaration `.ci/release.toml`, the tokenless build and the allowlisted environment are cidr's own. Fixes that ccid made to the same code
afterwards are ported by name, one commit each; every port names its source commit here:

| ccid commit | what it did | ported |
|---|---|---|
| `ed60561a780db0670e97a901a44abd19cdda69f7` (2026-12-19) | every command of a release gets `CARGO_INCREMENTAL=0` and the four compiler-wrapper variables set empty, so the bytes do not depend on the runner slot | 2026-12-19 (`REPRODUCIBLE_BUILD` in `src/release/flow.rs`, the test `a_build_gets_the_same_compile_settings_whatever_the_job_exports`) |

## Publishing: `cidr release publish`

The pipeline builds, tests, packages and makes the release (its assets and `release-record.json`) with the job token only. No
publication credential is an Actions secret. The last step of the pipeline starts a host unit, and the unit runs
`cidr release publish`: it holds the credentials as files of its credentials directory and runs no repository code. The release
table is read as data from the forge at the tagged commit; every file that goes to a registry is uploaded byte for byte
through the registry's own HTTP interface (never a tool that repackages). Where the bytes come from depends on the channel,
because a release asset is a file any workflow run of the repository can replace:

| Channels | Bytes from | Who can replace them | What binds them |
| --- | --- | --- | --- |
| `crates`, `npm`, `pypi`, `jsr`, `aur` (the package channels) | the build unit's spool, `--from DIR`: `packages.json` and the files it names, written by the credential-less build unit (`cidr release spool`) | only the build unit's account and root: the unit refuses a node owned by anybody else, writable by group or others, a symlink anywhere on the path, a file with more than one link | the manifest's digests, and the manifest's repository, program, version, tag and commit against the gated release |
| `homebrew`, `scoop`, `deb`, `generic`, `image` (the binary channels) | the release's assets (a formula and a manifest name their digests; the Debian and the generic registry take the files) | any job token of the repository, so the next column is required | the commit status `release-sums/<tag>` must carry the digest of the `SHA256SUMS` fetched (every status of that context, at least one `success`) |

`generic` is for a program that is fetched without a login while its repository stays private: only the release's own files
become readable. A registry file is never replaced: the same bytes are done, other bytes stop that file. What the registry
holds is read without a credential, so an owner whose packages an anonymous reader cannot see never completes: a refusal to
read stops the file before anything is uploaded, and a registry that answers `not found` leaves it deferred. Before a
release is published there, its files are looked through for strings that must not become public; `cidr` does not do that.

A package channel in the plan with no `--from` refuses the run before any credential is read; a binary channel with no or a
conflicting `release-sums/<tag>` status does the same.

The release page itself is written by `cidr release promote` with the job token, and the status `release-sums/<tag>` is written
once beside it: it is tamper-evident, not tamper-proof (the same token writes both, and a forge cannot delete a status, so a later
replacement can only add a conflicting one, which every reader refuses). Only the destination of the `aur` channel is pinned in
addition: the push goes to the host whose key the unit's `--aur-known-hosts` file holds.

```sh
cidr release publish --forge https://forge.example --repo owner/name --tag v1.2.0 --commit <40 hex> \
  --signer <user> --permit /etc/release/permit.toml --state /var/lib/release-publish \
  --from /var/lib/release-build/spool/<commit> --build-owner release-build
```

**The build unit: `cidr release spool`.** The first unit of the pair holds no credential of any kind and refuses to start while a
secret is in its environment, because it runs the repository's own code. It re-checks the gates itself (the same ones, with the forge
read anonymously), fetches exactly the tagged commit with `git` (`--source-url`, default the forge's address of the repository; a
clean checkout, nothing of the host's git configuration), runs the program's own `build` command on it in a scratch directory, and
writes the packages the table declares into `--out`, which must not exist or be empty (a build starts from nothing).

A repository whose `.ci/ccid.toml` declares `[runtime]` would have its build wrapped in `ccid runtime-run` (as on a
runner); the build unit has no nix daemon, so it does that only by the unit's explicit setting `CIDR_SPOOL_RUNTIME`, which
the spool prints:

| `CIDR_SPOOL_RUNTIME` | the build of a `[runtime]` repository |
|---|---|
| unset or empty | refused, naming the variable (never a silent fallback) |
| `bare` | runs without the runtime, as cidr 0.1.3 built |
| `provisioned` | runs in `ccid runtime-run` with `CCID_RUNTIME_PROVISIONED` (the directory a prep unit provisioned the runtime into; refused when unset or not a directory) and `CI_REPOSITORY_URL` (the repository's forge URL); the `ccid` on `PATH` must print `runtime-provisioned` for `ccid capabilities`, so a ccid without the offline mode (or none) is refused before anything is built |
| anything else | refused, naming the value |

A repository without `[runtime]` builds as it always did, whatever the setting. The toolchain probe of a library follows the
same choice, so with `bare` a library that declares `[runtime]` is probed with the host's toolchain, not the runtime's the
record was probed with: when they differ, the spool refuses it at the toolchain check, before it builds. Such a library needs
`provisioned`.


```toml
channels = ["crates", "aur"]
packages = [
  { registry = "crates", name = "thing", file = "thing-{version}.crate" },
  { registry = "aur", name = "thing", file = "thing.PKGBUILD", srcinfo = "thing.SRCINFO" },
]
```

`file` is a file the build leaves in `$CIDR_RELEASE_DIR` (`{version}` is the released version); a program that asks for a package
channel and declares no package for it is refused. The spool gets the package files (the AUR's as `aur/<name>/PKGBUILD` and
`.SRCINFO`), then `packages.json` last, in modes only the build account can change. A program whose table asks for no package channel gets the same directory with an empty `packages` list and nothing else: the fact is written, not inferred from a missing file, so a unit that seals the spool can tell "nothing to build" from "the build did not finish". The same `build` command makes the release's
own assets in the pipeline; this unit makes the registries' bytes itself and does not read the release's.

1. **Gates, before any publication credential is read** (only `forge-write`, the forge's own, is): the tag is annotated and the
   forge verifies its signature as a key of `--signer` (`--signature commit` judges the commit instead); the tagged commit is an
   ancestor of `--branch` (the tip is not judged: it is usually an unsigned queue merge); the CI of the commit is green (every
   status but this flow's own: `release-publish`, `release-sums/<tag>`, and the jobs of the release workflow, `release / <job>` and
   `release-<program> / <job>`; a CI job that merely starts with "release" counts; a list of statuses the forge says is longer than
   what was read, or that stopped at the page limit, is refused, for a red status could be missing from it; a commit with none is
   judged by its newest run of `--ci-workflow`; a pending one is waited for, `--ci-wait` seconds); the release is public, its
   `release-record.json` is the file `SHA256SUMS` covers, every asset's and package's digest in the record is the sums' digest,
   every size is the forge's, every address is on this forge. For a channel whose bytes are the release's own assets (`homebrew`,
   `scoop`, `deb`: the formula or manifest is generated from the record's digests and addresses, the Debian registry takes the
   file) the status `release-sums/<tag>` of the commit must also agree with the `SHA256SUMS` just fetched: every status of that
   context carries its digest and at least one is `success` (a release asset can be replaced by any job of the repository, the
   binding can only be added to: tamper-evident, not tamper-proof), and the files are downloaded and checked against the record.
   No status, another digest, a conflicting one or a list that may be cut short refuses the run before any credential of a channel
   is read. For a package channel (`crates`, `npm`, `pypi`, `jsr`, `aur`) the spool is opened (ownership, modes, links, digests, the
   release it was built for) and every file read once.
2. **The plan.** What the program asks for (`channels = ["crates", "npm", "pypi", "jsr", "aur", "homebrew", "scoop", "typst",
   "deb"]` in `.ci/release.toml`) and what the permit allows are two things. A channel asked for and not allowed refuses the run
   by name; one allowed and not asked for is left alone. The permit is a TOML file of the owner's:

   ```toml
   schema = 1
   [[repository]]
   name = "owner/name"
   channels = ["crates", "npm", "homebrew"]
   [repository.homebrew]            # also scoop; deb takes distribution and component; aur takes author and sources
   tap = "owner/homebrew-tap"
   ```

3. **Every destination, concurrently**, each under the same rules: the destination is read, and its identity compared with the
   digest of the record. The same bytes are complete; other bytes, a name the registry has never seen (a first publish is the
   owner's) or an identity it cannot show are a **stop**; an upload whose outcome is unknown (a timeout, a reset after the request
   left) is read again and **never repeated**; a rejection delay (429, `Retry-After`) is kept for every release and every later
   start. Nothing is rebuilt or repackaged. After an upload the registry is read until it serves the bytes.
4. **Idempotent.** A second start for the same release completes what is missing and changes nothing else.

| Channel | How | Identity read |
| --- | --- | --- |
| `crates` | `PUT /api/v1/crates/new` with the description made from the `.crate`'s own `Cargo.toml` and the release's `.crate` | the index's `cksum` of the version |
| `npm` | `PUT /<name>` with the package document and the tarball as an attachment | the version's `dist.integrity` (sha512) |
| `pypi` | the legacy form post with the core metadata of each file; one destination per file | the file's `digests.sha256` |
| `aur` | `git` over ssh (the key is a credential file, copied to the unit's scratch with the newline ssh wants and removed) | the recipe at the head of the AUR repository |
| `homebrew`, `scoop` | the generators and `write_file`, with the rules of `cidr release tap` | the file in the tap |
| `deb` | the forge's Debian registry (`PUT .../pool/<distribution>/<component>/upload`) | the served file |
| `generic` | the forge's generic package registry, package = program, version = release version: every asset of the release, then `SHA256SUMS` (which also lists `release-record.json`; that file is not published) (`PUT .../api/packages/<owner>/generic/<program>/<version>/<file>`, with `forge-write`) | the file as a reader without a login gets it |
| `jsr` | `POST /scopes/<scope>/packages/<package>/versions/<version>?config=/<config>` on the API host with the tarball (`Authorization: Bearer`, `Content-Encoding: gzip`), then the publishing task polled to success | the version's per-file `sha256-<hex>` checksums in its version metadata (`/@<scope>/<package>/<version>_meta.json` on the registry host) |
| `typst` | no publisher yet: the outcome is `unsupported` (a repair item), nothing is published to it | |

Credentials are the files of `$CREDENTIALS_DIRECTORY` and nothing else: `forge-write` (always: the gates, the journal, the commit
status), `crates-io`, `npm`, `pypi`, `jsr`, `aur-push`, `tap-write`, `deb-write`. A channel reads its own file only when it is admitted
to upload; a missing file fails that channel by name and the others go on. Pacing is per registry and credential, on the host: one
lock and one state file per key under `<state>/ledger/`, so two releases take turns on one registry and two registries never wait for
each other. The journal is one immutable file per attempt in the forge's generic package `cidr-publication` (version
`<repository name>-<tag>`, `<destination>.<run>.json`), one fixed file per complete destination (`<destination>.complete.json`), a
local `<state>/journal.jsonl`, and optionally one line per upload in the owner's journal repository (`--journal-repo`). The commit
gets the status `release-publish`. Exit codes: `0` everything is complete, skipped, planned or unsupported; `1` a refusal, a stop or
a failure (a person looks); `75` a destination asked to be tried later (start the unit again after its `not_before`; nothing is
uploaded a second time). `--dry-run` reads and plans only: no publication credential is read and nothing is written anywhere (no
upload, no status, no journal file of any channel, also not for a channel that is planned away). The registry addresses default to
the public ones and can be set with `--endpoint NAME=URL`; `--forge` and every `--endpoint` must be https (plain http only to this
machine, which is what the tests use; the AUR's push address may be `ssh://`), and a different address is refused before any
credential is read. The AUR push over ssh needs `--aur-known-hosts FILE`, the AUR's host keys as data of the unit: the host is
checked strictly against that file (no `accept-new`, no other known_hosts file, no ssh configuration), and a push without the file
is refused before the key leaves its file.

### A repository or tag the forge does not find

The forge answers 404 for a repository that does not exist and, to anybody who cannot read it, for a private one. Every unit
treats "not found" for the named repository or tag as a failure with its reason (exit 1, the message names the repository or the
tag and says it may be a private repository the credential cannot read), never a quiet skip. The publication unit reads every
forge endpoint with its `forge-write` credential, so a private repository releases like any other.

### Three units: what each holds and never does

| Unit | Command | Holds | Never |
| --- | --- | --- | --- |
| fetch | `cidr release source` | a read-only forge credential, the file `forge-read` of its credentials directory (none for a public repository) | runs the repository's code |
| build | `cidr release spool` | nothing: it refuses to start while a secret is in its environment | holds a credential; it is the one that runs the repository's code |
| publish | `cidr release publish` | the registries' keys and `forge-write` | runs the repository's code |

For a public repository the build unit fetches anonymously itself (the second and third units are enough). For a private one the
fetch unit makes the gates that need the forge (the repository and the tag exist, the tag's signature, the commit on the branch,
CI green on a complete list of statuses, the public release and its record), fetches exactly the gated commit with `git` (the
credential goes to that one process as an HTTP header scoped to the fetch address with redirects off, never into an argument or a file; the header path is covered by a unit test of the environment only, the end-to-end test fetches from a file path and sends none) and writes `source.bundle` (a git bundle of
that commit) and then `source.json` (repository, program, version, tag, commit, tree, the bundle's digest) into an empty directory
that only its account can write. The build unit reads it with `--source DIR --fetch-owner ACCOUNT`, with the same ownership,
mode, symlink and link checks as the package spool, compares the bundle's digest, lets git unpack it (every object is checked
against its id), requires the commit on `refs/heads/source` and its tree to be the manifest's, and builds; it asks the forge
nothing, and `--forge`, `--signer` and `--source-url` are refused beside `--source`.

The build unit's credential-lessness is judged by the names of its environment variables only (`require_tokenless`), so the unit's
sandbox must keep credential files away from it (no `LoadCredential=`, no readable key in its home). `--source-url` is for tests and
mirrors: a production unit leaves it unset so that the source is the forge's own address of the repository, and the commit it
fetches is the one the gates checked (git verifies the objects against that id). The program name of the record also decides which
workflow contexts count as the flow's own.

### What is not proven yet

Every destination was exercised against fakes only (and, for the AUR's host-key check, a real `sshd` on the loopback); the unit is
not deployed. Each of these must be seen once against the real service by a person before it is: crates.io (the upload body
made from the `.crate`'s `Cargo.toml`, features with `dep:`, the index's `cksum` and how soon it serves a version), npm (the
version document with the tarball, scoped names, an account that wants a one-time password, `dist.integrity`), PyPI (the legacy
form post for wheels and sdists, `digests.sha256`, the 429 delay), the AUR (the ssh push on `master`, the RPC `info` answer), the
tap (the generated formula under `brew audit`, the branch rules for the unit's token), the forge's Debian registry (the upload
path and token scheme), and the forge itself (`X-Total-Count` on the statuses listing, the `verification` objects of tags and
commits, `head_sha` on the runs listing, immutable generic package files).

### JSR

JSR is a package channel like the others: a library that lists `jsr` in `channels` declares a jsr package
(`{ registry = "jsr", name = "@<scope>/<name>", file = "<scope>-<name>-{version}.jsr.tar.gz" }`), and a `jsr` channel
without a package is refused like the others. The file is the gzip-compressed tarball `deno publish` uploads for that
package directory at that version, built by the credential-less build and taken from the spool byte for byte.

The destination reads the package on the management API (`GET /scopes/<scope>/packages/<package>` on `api.jsr.io`):
unknown there, the run stops (a first publish is the owner's). Identity is the version metadata the registry host
serves (`GET /@<scope>/<package>/<version>_meta.json` on `jsr.io`): its `manifest` lists every file with its
`sha256-<hex>` checksum, compared with the per-file sha256 of the tarball's entries; the same set and checksums are
complete, other bytes stop. Only then, admitted to upload, is the credential file `jsr` read and the tarball posted
to `POST /scopes/<scope>/packages/<package>/versions/<version>?config=/<config>` (`Authorization: Bearer <token>`,
`Content-Encoding: gzip`, the config file found in the tarball — `jsr.json(c)` before `deno.json(c)` — and checked
against the package name and version where it says them). The answer is a publishing task; it is polled
(`GET /publishing_tasks/<id>`) until `success` (a `failure` refuses with the task's message; a task still pending after
the looks, or an upload whose answer was lost, is read again and never repeated). After the task succeeds the version
is read until the registry serves it. The two hosts can be set with `--endpoint jsr=URL` and
`--endpoint jsr-registry=URL`, https-only like every other endpoint. The token is read from the file `jsr` of the
credentials directory, never into an argument or a child's environment, and never with the `deno` or `jsr` CLI or OIDC.

## Library programs: `cidr release` with `kind = "library"`

A `library` program is one release per program, built once, under the tag `v<version>` (or `<name>-v<version>` for a
product, the same rule as a binary's). There are no platforms and no legs: `cidr release platforms` prints nothing for
a library, and `cidr release version` prints its version and class as for a binary.

```toml
schema = 1

[[program]]
name = "lib"
kind = "library"
version = "Cargo.toml"             # Cargo.toml, package.json or pyproject.toml; workspace inheritance is followed
build = ["ccid", "check", "--repo", ".", "--check", "pack"]   # argv, no shell; leaves the package files in $CIDR_RELEASE_DIR
channels = ["crates", "npm", "pypi", "jsr", "aur"]
packages = [
  { registry = "crates", name = "lib", file = "lib-{version}.crate" },
  { registry = "npm", name = "@team/lib", file = "team-lib-{version}.tgz" },
  { registry = "pypi", name = "lib", file = "lib-{version}.tar.gz" },
  { registry = "jsr", name = "@team/lib", file = "team-lib-{version}.jsr.tar.gz" },
  { registry = "aur", name = "lib", file = "PKGBUILD", srcinfo = ".SRCINFO" },
  { registry = "forge", file = "lib-{version}-py3-none-any.whl" },
]
notes = "CHANGELOG.md"             # optional: stands first in the body of the release (default: one generated line); the commit list follows
# product = true                   # optional: release as <name>-v<version> even alone
```

| Key | Required | Meaning |
| --- | --- | --- |
| `name`, `kind` | yes | The program; `kind = "library"`. Several library programs (counted with the binaries, since both share the tag space) are products. |
| `version` | yes | The file the version is read from, as for a binary. |
| `build` | yes | The build command (argv); it leaves the declared package files in `$CIDR_RELEASE_DIR`, which cidr also exports as `$CCID_RELEASE_DIR`. |
| `channels` | yes | The registries (`crates`, `npm`, `pypi`, `jsr`, `aur`, `typst` and any other channel the rules allow). |
| `packages` | yes | The package files, in publish order: registry, name, file with `{version}`, and `srcinfo` for `aur`. A `forge` package names no `name` (it has no registry name): the file is attached to the forge release only. |

#### A file for the forge release only: `registry = "forge"`

A library can build a file that belongs on the forge release but must not go to a registry yet — a native Python wheel that was never published to PyPI, whose first publish is the owner's, for instance. Declaring it with
`registry = "forge"` attaches it to the release and nowhere else:

```toml
packages = [
  { registry = "crates", name = "lib", file = "lib-{version}.crate" },
  { registry = "forge", file = "lib-{version}-py3-none-any.whl" },   # a wheel attached to the release, not published
]
```

The file is built and verified like every package: the build must leave it (a missing forge file is refused by
name), and it is listed in `SHA256SUMS` and `release-record.json` like any package, with an empty `name`. It
needs no `forge` entry in `channels` (the forge release always exists); listing `forge` there stays as it was. A
`forge` package that names a `name` is refused: there is no registry name to name, and one written anyway would only
mislead. So are `forge` packages on a binary program, which has to release to a registry or not at all.

`cidr release publish` never publishes it and reads no credential for it: its plan lists the file as
"forge only, not published", and so does the journal. Its bytes ride the spool like every package's, and the
spool's byte check covers them — a rebuilt forge file with other bytes is refused before anything is published, even
when no registry channel is in the plan at all.

Refused, with the key named: `platforms`, `supported`, `artifacts`, `legs`, `seal`, `manifests`, `homebrew`, `scoop`, an
empty `packages`, a channel with no package (except what
already goes without one, `forge` and `typst`), and a package for a channel not listed. The build must leave exactly the declared package
files — a missing or an extra file is refused — and the release's assets are those files plus `SHA256SUMS` and
`release-record.json`. Upload, stage, seal (the marker is still written; a library declares no seal command), promote and
the `release-sums/<tag>` status work as for a binary.

### The toolchain in the record, and the spool check

A `.crate`'s normalized `Cargo.toml` depends on the cargo version, and the tarballs on npm and the Python build backend,
so a library's `release-record.json` carries a `toolchain` object: `cargo`, `rustc`, `npm` and `python`, each only when present
on the machine that built it (`cargo --version`, `rustc --version`, `npm --version`, `python3 --version`, probed in the build step; when the
build is wrapped in `ccid runtime-run`, they are probed through one `runtime-run` as well, so the record names the
runtime's tools that built the packages), and `ccid` when the build command starts with `ccid` (`ccid source-revision`, else `ccid --version`). A binary record has
no `toolchain` key and its bytes are unchanged.

The object also carries `provision`: where each recorded tool can be provided from again, one entry per tool
that can, named by the same tool names (`cargo`, `rustc`, `npm`, `python`). The key is skipped when empty, so a
binary record and a record written before it keep their bytes. Two sources are recorded:

- `rustup:<toolchain>` for `cargo` and `rustc` when the build's tools are rustup proxies (the resolved program
  is rustup, or `rustup which` works in the build's environment). `<toolchain>` is an exact installable name:
  the release version `X.Y.Z` (from `rustc -vV`, line `release: X.Y.Z`) for a stable compiler, and
  `nightly-YYYY-MM-DD` (or `beta-YYYY-MM-DD`) for a dated nightly or beta, taken from the active toolchain's
  name (`rustup show active-toolchain`). When that name is a bare `nightly`/`beta`, no source is recorded,
  since the date cannot be derived reliably.
- `nix:<store path>` for a tool whose resolved program (PATH lookup, symlinks followed) is inside the nix
  store: the store path is the first component below the store directory (`/nix/store/<hash>-<name>`; the
  store directory is `NIX_STORE_DIR` when the environment names one, else `/nix/store`).

A tool with no entry is a host program: it cannot be provided again. The host probe resolves symlinks in Rust;
the probe inside `ccid runtime-run` uses sh builtins only (`command -v`, a `case` on the path, `rustup which` /
`rustup show active-toolchain` only when rustup is on PATH), and the same derivation runs on its report here,
so the record names the same sources either way. The version lines are unchanged.

`cidr release spool` for a library compares the same versions (probed the same way) on its own machine with the
record's and refuses a difference before building, naming the tool and both versions and, when the record gives
the tool a provision source, which source it names. It also refuses a record whose packages or assets are not
exactly the table's, and rebuilt bytes that differ from the record's digests. In `provisioned` mode
(`CIDR_SPOOL_RUNTIME=provisioned`) with a record that names a non-empty `provision`, the spool additionally
refuses before building when the `ccid` on PATH does not print `runtime-toolchain` for `ccid capabilities`
("this ccid cannot provide the record's toolchain"); with an empty provision it asks nothing. The prep step
that provides the record's toolchain is the host's, not cidr's:

```sh
ccid runtime-provision --repo DIR --into DIR --toolchain <release-record.json>
```

The build unit that reads the fetch unit's bundle (`--source`) has no record to compare with; for every library
`cidr release publish` refuses a spool file whose SHA-256 is not that of the release asset of the same name, so a
rebuild with other bytes never reaches a registry, whichever way the build unit got the source.

### Publish order

`cidr release publish` publishes a library's packages in the order `packages` lists them (dependency order comes from
the table, e.g. a workspace's crates). A failed package stops the later ones of that program: they are not attempted at
all, and the journal records each attempt that was made. Already-published packages reuse the checks the channels have
(the crates index `cksum`, npm's `dist.integrity`): the same bytes are "already there, same bytes". Publication uses only
the credential files the publish unit reads today (`crates-io`, `npm`, `pypi`, `jsr`, `aur-push`); no new credential is
introduced.

## Image programs: `cidr release` with `kind = "image"`

An `image` program puts files that are already released on top of a named base and releases the result as a container
image in the OCI format, pushed to the forge's own registry. There is no Dockerfile, no container engine, no build
command and no shell: `cidr release build` writes the image itself, so the same table gives the same digest.

```toml
schema = 1

[[program]]
name = "server"                    # the image: <forge>/<owner>/server:<version>
kind = "image"
version = "Cargo.toml"             # as a binary's; the version is the tag
base = "registry.example.org/distroless/cc@sha256:<64 hex>"   # by digest only
platform = "linux-x86_64"          # optional; or linux-arm64
command = ["/usr/bin/server"]      # the start command (argv)
user = "65532:65532"               # who the container runs as
# visibility = "owner"             # only a private repository has to say it, see below
files = [
  { url = "https://forge.example.org/o/r/releases/download/v{version}/server-v{version}-linux-x86_64",
    version = "1.2.0", sha256 = "<64 hex>", path = "/usr/bin/server", executable = true },
  { url = "https://forge.example.org/o/web/releases/download/v{version}/web-v{version}.tar.gz",
    version = "3.0.1", sha256 = "<64 hex>", path = "/srv/web", unpack = true },
]
# notes, inputs and product as for a binary program
```

| Key | Required | Meaning |
| --- | --- | --- |
| `name`, `kind` | yes | The image's name on the registry (lower-case letters and digits, joined by `.`, `_`, `-`); `kind = "image"`. |
| `version` | yes | The version file, as for a binary. |
| `base` | yes | `<host>/<repository>@sha256:<hex>`: an image, or an index of which the `platform`'s image is taken. |
| `platform` | no | `linux-x86_64` (default) or `linux-arm64`. |
| `command`, `user` | yes | The image's entry point (the base's default arguments are removed) and user. Its environment and working directory stay. |
| `files` | yes | Each file: `url` (`{version}` is the file's own `version`), `version`, `sha256`, `path` in the image, `executable` (mode 0755, else 0644), or `unpack` for a `.tar.gz`: its files go below `path`, each executable when the archive says so. Links and other special entries in an archive are refused. |
| `visibility` | for a private repository | `"owner"`: the image is as visible as its owner, not as its repository. |

* The base is read **without a login**, from a registry that hands anybody a pull token. The files are read without a
  login too; when one of them is not there for `cidr release build` (which never holds a login), `cidr release upload`
  puts the image together instead, with the runner's read credential. That credential goes to the release's own forge
  and to no other address. A file whose bytes do not have the named `sha256` is refused.
* **Who can pull the image:** a forge gives a package the visibility of its OWNER. Below a public organisation anybody
  can pull it without a login, also when the repository is private. The release of a private repository is therefore
  refused until the table says `visibility = "owner"`.
* The release's assets are `image-manifest.json` and `image-config.json`, beside `release-record.json` and `SHA256SUMS`.
  **The image digest is the line of `image-manifest.json` in `SHA256SUMS`**, and the manifest names every layer by its
  digest. The layers themselves are not in the release: they lie in the registry, and can be made again from the table.
* **Each entry of `files` is a layer of its own.** An entry that did not change since the last version gives the same
  layer, which the registry holds already: publishing a version in which one program changed carries that program and
  nothing else, and so does a host that pulls it. Put what changes seldom and what changes often into different entries.
* A layer holds the files only, sorted by path, with time 0, owner 0 and no directory entries (missing
  directories are made when the layer is unpacked, so the base's own directory modes stay). A path twice, a path that is
  also a directory of another, and a `.wh.` name (a deletion in a layer) are refused.
* `cidr release publish` pushes it (the channel `image`, implied by the kind): the permit must list `image` for the
  repository, the credential is `forge-write`, and the commit status `release-sums/<tag>` must cover the release's
  files, as for the other binary channels. The base's layers are copied from the base's registry by digest. A layer of
  the table that the registry lacks is made again from its file, and refused when it is not the one the manifest names
  (another version of `cidr` may compress differently: release the image again under a new version). The tag is
  the version and is never moved: the same manifest under it is done, another one stops the destination. A blob the
  registry holds is not sent again, so a push that stopped half way is completed by the next start. The
  credential is given to the address in `--forge` alone, not to one the registry names for a token.

## The release chain on a host: `cidr release chain`

`cidr release chain <mode> <commit>` is the host-side driver the release chain's units run for one commit. It reads the
request `$RC_REQUESTS/<commit>` (the `REPO=` and `TAG=` lines a job wrote), checks their shape and the owner's permit
before any credential is read, seals or reuses a finished result, and otherwise runs exactly one `cidr` command with the
arguments of the unit's role. It decides nothing about the release: every gate is `cidr`'s own, made again by each unit.

The nine modes are `source` (fetch), `spool` (build), `publish`, `dry` (publish with `--dry-run`), `prepare-source`,
`prepare-spool`, `seal-source`, `seal-spool` (the root steps that prepare and seal a fetched source or a built spool),
and `failed` (the failure handler, which posts a `release-publish` failure status naming the unit that failed). The
commit is 40 lowercase hex characters.

The units declare the environment; no variable carries a secret. Always `RC_REQUESTS`, `RC_PERMIT`, `RC_FORGE`,
`RC_SIGNER` and `RC_SIGNATURE` (`commit` or `tag`); `RC_SOURCE` and `RC_SOURCE_OWNER` for the fetch and build units;
`RC_SPOOL` and `RC_SPOOL_OWNER` for the build and publish units; `RC_GROUP` and `RC_SEAL_UID` (default 0) for the root
steps; `RC_STATE` for the publish unit; when `RC_JOURNAL_REPO` is set, also `RC_JOURNAL_PATH`, `RC_IDENTITY_NAME` and
`RC_IDENTITY_EMAIL`; `RC_AUR_KNOWN_HOSTS` when set; and `CREDENTIALS_DIRECTORY`, `MONITOR_UNIT`,
`MONITOR_SERVICE_RESULT` and `RC_LOGS` for the failure handler. With `RC_CIDR` set, that program is spawned with the
unit's arguments and its exit code is propagated; without it the same commands run in-process.

Exit codes: `0` success (including reusing a sealed result), `2` a refusal — printed as
`release-chain: REFUSED: <message>` before anything is started — and `75` deferred, when a publish destination asks to
be tried again later. A stopped or failed publish is propagated as its own non-zero code.

## `caur/`: an Arch package repository builder

`caur/` holds two shell tools, shipped in every `cidr` release as `caur-v<version>.tar.gz` beside the binary (the
single `cidr` program keeps the `v<version>` tag). `caur-build.sh` builds a declared set of AUR packages in a clean
`systemd-nspawn` Arch chroot, signs them on the host (the signing key never enters the chroot), and publishes them into
an Arch package repository, database last. `pkgbuild-srcinfo.sh` prints the `.SRCINFO` subset of a trusted `PKGBUILD`
for hosts without `makepkg`. See `caur/README.md` for the full contract and environment. CI runs
`caur/caur-build.test.sh` and `caur/pkgbuild-srcinfo.test.sh` as the `caur` check.

## Tests and checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo xwin check --target x86_64-pc-windows-msvc   # cidr builds on a Windows runner (cargo-xwin)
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

## The first release (0.1.0)

`cidr` releases other repositories, so it could not release its own first binary: the chain that runs `cidr release ...` needs a released
`cidr` to exist. Version 0.1.0 was therefore cut once by the release flow of ccid (`[release]` in `.ci/ccid.toml`, one static x86_64 Linux
binary built by `.ci/release-build.sh`), the flow every other binary tool of the organisation used first. Its commit, its date and the
checksum of the binary are the release's own `SHA256SUMS` and the pin in the infra repository (`lib/cidr-pin.json`); a rebuild of the same
commit with `.ci/release-build.sh` must give the same checksum (same Rust toolchain and the same musl C compiler as the release run). From
the next version on `cidr` releases itself through the chain, with `.ci/release.toml` in place of `[release]`.
