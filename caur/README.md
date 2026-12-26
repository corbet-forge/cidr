# caur — Arch package repository builder

`caur-build.sh` builds a declared set of AUR packages, signs them, and publishes them into an Arch Linux package repository. `pkgbuild-srcinfo.sh` generates the `.SRCINFO` subset of a package from a trusted `PKGBUILD` on hosts without `makepkg`.

## Why a clean `systemd-nspawn` chroot (not an Arch-host tool)

Existing Arch-host repository builders such as `aurutils` require an Arch Linux host OS (`devtools`/`makechrootpkg`) and do not run on a NixOS host. They also do not provide tmpfs host-side `sops`/key-file GPG signing outside the build chroot, private Git-LFS tag extraction, declared repository-move following, or upstream VCS ref fingerprinting. Keeping and generalizing this proven `systemd-nspawn` bootstrap-chroot script is therefore justified: it builds in a fresh root per run from a pinned official bootstrap tarball, with `base-devel` plus the already-published repository over a read-only `file://` bind, each package's build dependencies installed from its `PKGBUILD` and removed again afterwards, and per-package source directories that can never collide with another package's same-named download.

## `caur-build.sh` contract

1. Ask the AUR RPC for the current version of every declared package (one request, no clones).
2. Read the published repository database and select only packages whose AUR version differs (or whose file is gone). VCS (`-git`) packages are instead compared by an upstream source-revision fingerprint (plus the recipe) stored by the last successful build, because their RPC version records the last recipe republish rather than the last upstream commit.
3. Build each selected package in a clean Arch chroot as an unprivileged user.
4. Sign the package files on the host; the signing key never enters the build root.
5. Rebuild the repository database fresh in a stage directory (`repo-add --include-sigs`), sign the two canonical archives by exact name (`$REPO_NAME.db.tar.zst`, `$REPO_NAME.files.tar.zst` — never a glob, because `repo-add` leaves `.old` backups), and move packages first and the database last, so a client never sees a database naming a file that is not there yet.

Anything that fails is named and skipped; the run exits non-zero at the end so the caller shows up red and the next run retries the same packages. Clones and fetches, the chroot's creation and the repository's rebuild are bounded (`CAUR_FETCH_TIMEOUT`, `CAUR_SETUP_TIMEOUT`, `CAUR_REPO_TIMEOUT`); a package's fetch, dependency install and build are not: a source download (curl, ftp, rsync, git) ends only when it moves no byte for 15 minutes.

### Signing and failure model

The signing key is read only on the host. If `CAUR_KEY_FILE` is set and non-empty it is copied into `$RUNTIME_DIRECTORY/key.asc` (which supports systemd `LoadCredential=`); otherwise `CAUR_SOPS_FILE` is required and `["private_key"]` is decrypted via `sops` (the caller sets `SOPS_AGE_KEY_FILE` in its environment if needed). The file is mode `600`, imported into a tmpfs `GNUPGHOME`, verified against `CAUR_FPR`, and shredded on exit. It never enters the chroot.

A recipe override or repository-move warning is not a failure: the package then builds from whatever the recipe says, under the same timeouts. A failed package is skipped and retried next run; a failed run still publishes the packages that did build.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `CAUR_REPO_NAME` | `caur` | Repository name; validated against `^[a-z0-9][a-z0-9._-]*$`. Used for the pacman section, database and signature file names, and the log prefix. |
| `CAUR_REPO_DIR` | required | The published repository directory (`$CAUR_REPO_DIR/x86_64` holds the packages and databases). |
| `CAUR_STATE_DIR` | `/var/lib/caur` | AUR clones, per-package source caches, VCS fingerprints. |
| `CAUR_WORK_DIR` | `/var/tmp/caur` | Build root and stage directories. |
| `CAUR_LOCK_FILE` | `/run/lock/caur.lock` | Lock file; a second run exits quietly. |
| `RUNTIME_DIRECTORY` | `/run/caur` | Tmpfs runtime directory for the signing key and `GNUPGHOME`. |
| `CAUR_PACKAGES` | `/etc/caur/packages` | Declared AUR package names, one per line. Positional arguments restrict the run. |
| `CAUR_RECIPE_OVERRIDES` | `/etc/caur/recipe-overrides` | Optional literal `pkg<TAB>from<TAB>to` replacements applied to a `PKGBUILD` before building. |
| `CAUR_PRIVATE_RECIPES` | `/etc/caur/private-recipes` | Optional private units: `unit<TAB>repo<TAB>tag<TAB>recipe path<TAB>produced names`. Built from the forge copy at the tag, never fetched from the AUR. |
| `CAUR_KEY_FILE` | empty | Signing key file to copy into the tmpfs runtime directory. |
| `CAUR_SOPS_FILE` | empty | Sops file holding `private_key`; required when `CAUR_KEY_FILE` is unset. |
| `CAUR_BOOTSTRAP` | required | Pinned Arch bootstrap tarball store path. |
| `CAUR_FPR` | required | Repository key fingerprint; the imported key must match it. |
| `CAUR_PUBKEY` | required | Committed public half of the repository key, imported and locally signed inside the chroot. |
| `CAUR_MIRROR` | `https://geo.mirror.pkgbuild.com/$repo/os/$arch` | Mirror used for the chroot's `pacman`. |
| `CAUR_FETCH_TIMEOUT` | `600` | Seconds for one AUR clone/fetch. |
| `CAUR_SETUP_TIMEOUT` | `1800` | Seconds for chroot creation and base install. |
| `CAUR_REPO_TIMEOUT` | `600` | Seconds for `repo-add` over the published tree. |
| `CAUR_FORGE_REPOSITORIES` | empty | Declared repository list used to follow repository moves; when unset or unreadable, move-following is a no-op. |
| `CAUR_FORGE_GIT` | empty | Forge git copies root; required only when a private recipe is declared. |
| `CAUR_FORGE_LFS` | empty | Forge Git LFS object store root; required only when a private recipe is declared. |

`CAUR_FORGE_REPOSITORIES` lists `host <name>` lines (the first is the canonical forge host) and `repo <owner>/<name>` lines. `caur-build.sh` uses it to rewrite a recipe (and makepkg's cached bare mirror) that still names a place a repository has left, and to place a former GitHub URL on the canonical forge host. When a name now exists under several owners, nothing is guessed.

## `pkgbuild-srcinfo.sh`

```
pkgbuild-srcinfo.sh PKGBUILD
```

Prints the `.SRCINFO` subset (`pkgbase`, scalar fields, array fields, then `pkgname`) for a trusted `PKGBUILD`. It sources the file only to read metadata; `package`/`build`/`check` are never invoked. Use it on hosts without `makepkg` instead of hand-maintaining duplicate metadata.

## Tests

- `caur-build.test.sh` covers repository-move following (`canonical_source_url`, `follow_repository_moves`), `pkgbuild_version`, `apply_recipe_overrides`, and static invariants on `caur-build.sh` (exact database symlink lines, `Server = file:///repo`, `pacman-key --lsign-key`, per-package `pkg_srcdest`).
- `pkgbuild-srcinfo.test.sh` covers scalar and array fields, split `pkgbase` versus default `pkgname`, and the no-argument refusal.
