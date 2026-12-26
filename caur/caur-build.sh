#!/usr/bin/env bash
# caur-build — build declared AUR packages in a clean Arch chroot, sign them on the host, and publish them into an Arch package repository.
#
# The contract, in order:
#   1. ask the AUR RPC for the current version of every declared package (one request, no clones);
#   2. read the published repository database and select only the packages whose AUR version differs (or whose file is gone) —
#      except VCS packages (-git here): their RPC version records the last recipe republish, not the last upstream commit, so
#      it never matches a built pkgver() again; for them the check compares the upstream source revision (plus the recipe)
#      against the revision the last successful build recorded, and selects them only when that moved;
#   3. for each selected package, build it in a CLEAN Arch chroot made from the pinned official bootstrap tarball (fresh root per run,
#      base-devel plus the already-published repository over a read-only file:// bind, build dependencies installed
#      from the PKGBUILD), as an unprivileged user inside that chroot. The published repository is how declared packages that
#      depend on other declared packages build at all. Each package's own downloads live in a per-package source directory, never a shared
#      one: makepkg reuses any file already under SRCDEST by local name whatever URL it came from, so two packages fetching a
#      file with the same local name from different URLs poison each other;
#   4. sign the package files here, on the host, with the repository key — the key never enters the build root;
#   5. add them to a COPY of the repository database, sign that database, and move packages first and database last into the
#      published tree, so a client never sees a database naming a file that is not there yet.
#
# Anything that fails is named and skipped; the run exits non-zero at the end so the caller shows up red and the next run retries the
# same packages. Idle priority is the caller's job, not this script's. The host's clones and fetches are bounded by
# FETCH_TIMEOUT, and the chroot's creation and the repository's rebuild by their own. A package's fetch, dependency install and build have no time limit: a build may take as long as it takes.
#
# Configuration is by environment (see README.md). The signing key is taken from CAUR_KEY_FILE if set, otherwise decrypted from the sops file named by CAUR_SOPS_FILE, into a tmpfs GNUPGHOME for the duration of the run; it is shredded on exit and never enters the chroot.
set -euo pipefail

REPO_NAME=${CAUR_REPO_NAME:-caur}
if ! [[ "$REPO_NAME" =~ ^[a-z0-9][a-z0-9._-]*$ ]]; then
  printf 'caur: invalid CAUR_REPO_NAME %q (want ^[a-z0-9][a-z0-9._-]*$)\n' "$REPO_NAME" >&2
  exit 1
fi
REPO=${CAUR_REPO_DIR:?the published repository directory is required}
X86="$REPO/x86_64"
STATE=${CAUR_STATE_DIR:-/var/lib/caur}
AUR_ROOT="$STATE/aur"
SRCDEST="$STATE/srcdest"
WORK=${CAUR_WORK_DIR:-/var/tmp/caur}
ROOT="$WORK/root"
STAGE="$WORK/stage"
LOCK=${CAUR_LOCK_FILE:-/run/lock/caur.lock}
PACKAGES_FILE=${CAUR_PACKAGES:-/etc/caur/packages}
CAUR_KEY_FILE=${CAUR_KEY_FILE:-}
CAUR_SOPS_FILE=${CAUR_SOPS_FILE:-}
# The caller sets SOPS_AGE_KEY_FILE in its environment if the sops path is used; no default age key path is assumed here.
BOOTSTRAP=${CAUR_BOOTSTRAP:?the pinned Arch bootstrap tarball store path is required}
EXPECTED_FPR=${CAUR_FPR:?the repository key fingerprint is required}
# The committed public half of the repository key: it is imported
# and locally signed inside the chroot, so pacman there verifies the repository the same way clients do.
PUBKEY=${CAUR_PUBKEY:?the committed repository public key store path is required}
AUR_RPC=https://aur.archlinux.org/rpc/v5/info
CHROOT_MIRROR=${CAUR_MIRROR:-https://geo.mirror.pkgbuild.com/\$repo/os/\$arch}
# nspawn starts the chroot's /bin/bash without the image's profile; the Arch tools live in the usual absolute paths
CHROOT_PATH=/usr/local/sbin:/usr/local/bin:/usr/bin:/usr/sbin:/sbin
# Bounds of what waits for the network, short enough that a dead source is reported by the same run.
FETCH_TIMEOUT=${CAUR_FETCH_TIMEOUT:-600}       # one AUR clone/fetch, seconds
SETUP_TIMEOUT=${CAUR_SETUP_TIMEOUT:-1800}     # chroot creation and base install, seconds
REPO_TIMEOUT=${CAUR_REPO_TIMEOUT:-600}        # repo-add over the published tree, seconds
# A recipe may name a former location of a repository, or assume a warm user cache the clean chroot does not have (offline build). Each line here is a literal replacement applied to one package's
# PKGBUILD before the build: <pkg> TAB <from> TAB <to>. A line whose <from> is a URL also repoints the matching makepkg source
# mirror. The file is supplied by the caller, never edited by this script.
RECIPE_OVERRIDES_FILE=${CAUR_RECIPE_OVERRIDES:-/etc/caur/recipe-overrides}
# Private recipes: <unit> TAB <repo> TAB <tag> TAB <recipe path> TAB <comma-separated produced names>. They are built
# from the forge's git copy on this host at the tag, never fetched from the AUR, and their names never go into the RPC query. CAUR_FORGE_GIT and CAUR_FORGE_LFS are required only when this file declares a unit.
PRIVATE_FILE=${CAUR_PRIVATE_RECIPES:-/etc/caur/private-recipes}
FORGE_GIT=${CAUR_FORGE_GIT:-}
# The forge's Git LFS store on this host (<oid 0-2>/<oid 2-4>/<rest>): a private tag's LFS files are taken from here.
FORGE_LFS=${CAUR_FORGE_LFS:-}
# Never let a git fetch wait for input: an authentication prompt would stall the run. The low-speed pair
# aborts a transfer that has moved less than 1 kB/s for a minute, which is what a silent HTTPS connection looks like.
export GIT_TERMINAL_PROMPT=0
GIT_NET=(-c http.lowSpeedLimit=1000 -c http.lowSpeedTime=60)

log() { printf '%s: %s\n' "$REPO_NAME" "$*" >&2; }
die() { log "ERROR: $*"; exit 1; }

# Apply the declared literal replacements to a package's PKGBUILD (see RECIPE_OVERRIDES_FILE). An override that no longer
# matches is a warning, not a failure: the package then builds from whatever the AUR recipe says, under the same timeouts.
apply_recipe_overrides() { # pkg dir
  local pkg=$1 dir=$2 name from to
  [ -r "$RECIPE_OVERRIDES_FILE" ] || return 0
  while IFS=$'\t' read -r name from to; do
    case "$name" in ''|\#*) continue ;; esac
    [ "$name" = "$pkg" ] || continue
    [ -f "$dir/PKGBUILD" ] || continue
    if grep -qF -- "$from" "$dir/PKGBUILD"; then
      sed -i "s|$from|$to|g" "$dir/PKGBUILD"
      log "recipe override: $pkg $from -> ${to:-<empty>}"
      case "$from" in
        http://*|https://*) repoint_cached_source "$from" "$to" ;;
      esac
    else
      log "WARNING: recipe override for $pkg does not match $from in its PKGBUILD"
    fi
  done < <(grep -v '^[[:space:]]*#' "$RECIPE_OVERRIDES_FILE" || true)
}

# makepkg keeps a bare mirror per source under SRCDEST and fetches from the URL recorded in its config, not from the PKGBUILD.
# A mirror created by an earlier (failed) clone therefore keeps the dead URL; update it in place so the next fetch uses the
# repointed URL. The same interrupted clone may also lack the mirror refspec (`git clone --mirror` writes it after the remote
# config), so restore it: without `+refs/*:refs/*` a fetch gets HEAD only and the tag the recipe asks for never arrives. The
# directory is kept: it is a cache, and a plain fetch repairs an interrupted clone.
#
# Both layouts are covered: the shared top-level mirrors from before per-package source directories, and the per-package ones.
restore_mirror_config() { # config file of a makepkg bare mirror
  local cfg=$1
  git config --file "$cfg" remote.origin.fetch '+refs/*:refs/*'
  git config --file "$cfg" remote.origin.mirror true
  git config --file "$cfg" --unset-all remote.origin.tagOpt 2>/dev/null || true
  chown 1000:1000 "$cfg" # the chroot's builder owns its source cache, numeric because this host has no uid-1000 account
}
repoint_cached_source() { # from to
  local from=$1 to=$2 cfg
  shopt -s nullglob
  for cfg in "$SRCDEST"/*/config "$SRCDEST"/*/*/config; do
    [ -f "$cfg" ] || continue
    if grep -qF -- "$from" "$cfg"; then
      sed -i "s|$from|$to|g" "$cfg"
      restore_mirror_config "$cfg"
      log "source cache repointed: ${cfg%/config} $from -> $to"
    fi
  done
  shopt -u nullglob
}

# REPOSITORY-MOVES-BEGIN (caur-build.test.sh runs the code between this line and REPOSITORY-MOVES-END)
# Repositories move (to another organisation, or under another name) and two places keep the old location:
#   * a recipe that cannot be republished (an orphaned one) still names the former place of the repository;
#   * makepkg keeps a bare mirror per git source and REFUSES it when its origin is not the URL the recipe names ("<dir> is not a clone
#     of <url>"): a recipe republished after a move failed there until the mirror was repointed by hand.
# Both follow the move here, before makepkg runs. Where a repository lives now is read from the DECLARED list, FORGE_REPOS_FILE
# (supplied by the caller via CAUR_FORGE_REPOSITORIES: `host <name>` lines, the first being the canonical forge host, and
# `repo <owner>/<name>` lines; when unset or unreadable no move is followed); no location is written into this script or into a recipe override.
FORGE_REPOS_FILE=${CAUR_FORGE_REPOSITORIES:-}

# canonical_source_url URL: for a source of ours that names a place its repository has left, the canonical URL (https://host/owner/name).
# Prints nothing when the source is not ours (a forge host of the list, or github.com under an owner the list declares), when the
# repository still exists under that owner and name, or when the name matches no declared repository; prints AMBIGUOUS when the name now
# exists under several owners (nothing is guessed). A github.com source is placed on the canonical forge host: the forge is primary.
canonical_source_url() { # url
  local url=$1 rest host owner name
  [ -r "$FORGE_REPOS_FILE" ] || return 0
  case "$url" in https://*/*/*) ;; *) return 0 ;; esac
  rest=${url#https://}; host=${rest%%/*}; rest=${rest#*/}
  owner=${rest%%/*}; name=${rest#*/}; name=${name%.git}
  case "$name" in ''|*/*) return 0 ;; esac
  awk -F'\t' -v host="$host" -v owner="$owner" -v name="$name" '
    $1 == "host" { hosts[$2] = 1; if (first == "") first = $2 }
    $1 == "repo" {
      split($2, a, "/"); owners[a[1]] = 1
      if ($2 == owner "/" name) exact = 1
      if (a[2] == name) { hits++; hit = $2 }
    }
    END {
      if (!(host in hosts) && !(host == "github.com" && (owner in owners))) exit
      if (exact) exit
      if (hits == 1) print "https://" ((host in hosts) ? host : first) "/" hit
      else if (hits > 1) print "AMBIGUOUS"
    }' "$FORGE_REPOS_FILE"
}

sed_escape() { printf '%s' "$1" | sed -e 's,[][\.*^$+?(){}|#],\\&,g'; }          # a literal in an extended regular expression (the s### delimiter included)
sed_escape_replacement() { printf '%s' "$1" | sed -e 's,[\\&#],\\&,g'; }          # a literal in the replacement of the same s### command

# follow_repository_moves PKG BUILD_DIR SRCINFO: SRCINFO is `makepkg --printsrcinfo` of the build copy in BUILD_DIR (variables resolved; the host never
# runs a PKGBUILD). For each git source of the recipe: (1) a source that names a place one of our repositories has left is rewritten in the
# build copy's PKGBUILD to the canonical location; (2) makepkg's cached mirror of it (SRCDEST/PKG/<name>) is repointed when its origin is
# not the URL the recipe names now. (2) holds for every git source, third-party ones too: makepkg would refuse the mirror anyway.
follow_repository_moves() {
  local pkg=$1 dir=$2 info=$3 src name rest url final canon old new pat cfg cur
  [ -f "$dir/PKGBUILD" ] || return 0
  while IFS= read -r src; do
    case "$src" in *git+http://*|*git+https://*) ;; *) continue ;; esac
    name=; rest=$src
    case "$src" in *::*) name=${src%%::*}; rest=${src#*::} ;; esac
    url=${rest#git+}; url=${url%%#*}; url=${url%%\?*}
    [ -n "$name" ] || { name=${url##*/}; name=${name%%.git*}; } # makepkg's own name for the mirror directory
    final=$url
    canon=$(canonical_source_url "$url")
    case "$canon" in
      '') ;;
      AMBIGUOUS) log "WARNING: $pkg: the repository $url no longer exists and its name is declared under several owners: left as it is" ;;
      *)
        old=${url#https://}; old=${old%.git}; new=${canon#https://}
        pat="$(sed_escape "$old")([^A-Za-z0-9_-]|\$)" # the old place as a whole word: never a prefix of another repository's name
        if grep -qE -- "$pat" "$dir/PKGBUILD"; then
          sed -i -E "s#$pat#$(sed_escape_replacement "$new")\\1#g" "$dir/PKGBUILD"
          chown 1000:1000 "$dir/PKGBUILD" # numeric, as the build copy itself
          final=$canon; case "$url" in *.git) final=$canon.git ;; esac
          log "followed a repository move: $pkg: $old -> $new"
        else
          log "WARNING: $pkg: $url is not where the repository lives now ($new), but the recipe builds that URL from variables: declare a recipe override"
        fi ;;
    esac
    cfg="$SRCDEST/$pkg/$name/config"
    [ -f "$cfg" ] || continue
    cur=$(git config --file "$cfg" --get remote.origin.url 2>/dev/null || true)
    { [ -n "$cur" ] && [ "${cur%.git}" != "${final%.git}" ]; } || continue
    git config --file "$cfg" remote.origin.url "$final"
    restore_mirror_config "$cfg"
    log "source cache repointed: ${cfg%/config} $cur -> $final"
  done < <(printf '%s\n' "$info" | awk -F' = ' '$1 ~ /^[[:space:]]*source(_[A-Za-z0-9_]+)?$/ { sub(/^[^=]*= /, ""); print }')
}
# REPOSITORY-MOVES-END

# Fetch the AUR repo of one package for the version check below (VCS packages only). Same bounds as the build loop's own
# fetch; quiet, because a failure here is not yet a verdict — the caller falls back to the version comparison, and the
# build loop reports the failure if the package is selected after all.
refresh_aur_for_check() { # pkg
  local p=$1
  local gitdir=$AUR_ROOT/$p
  if [ -d "$gitdir/.git" ]; then
    timeout "$FETCH_TIMEOUT" git -C "$gitdir" "${GIT_NET[@]}" fetch --quiet --depth=1 origin master 2>/dev/null \
      && git -C "$gitdir" reset --quiet --hard FETCH_HEAD 2>/dev/null
  else
    timeout "$FETCH_TIMEOUT" git "${GIT_NET[@]}" clone --quiet --depth=1 "https://aur.archlinux.org/$p.git" "$gitdir" 2>/dev/null
  fi
}

# What a VCS (-git) package's pkgver() is a pure function of: the AUR recipe state plus every upstream source it builds
# from. The AUR RPC version of such a package is stale by construction — it records the last recipe republish, while
# pkgver() derives from the last upstream commit — so comparing it against the published database selects these packages
# on EVERY run (for example a -git package whose RPC version is behind the version a previous build produced).
# The fingerprint below is compared against the one the last successful build stored under $STATE/vcs-rev, so these
# packages rebuild only when upstream (or the recipe) actually moved. Prints the hex fingerprint, or NOTHING when any
# part cannot be determined — the caller then falls back to the version comparison, i.e. exactly today's behaviour.
# Basis is the pristine AUR clone, not the build copy recipe overrides are applied to: none of the -git packages carries
# an override, so the two are identical; a future -git override would rebuild every run until this also hashes the copy.
vcs_fingerprint() { # pkg
  local p=$1
  local gitdir=$AUR_ROOT/$p head sha srcinfo url canonical moved refs blob
  [ -d "$gitdir/.git" ] || return 1
  head=$(git -C "$gitdir" rev-parse HEAD 2>/dev/null) || return 1
  [ -f "$gitdir/PKGBUILD" ] || return 1
  sha=$(sha256sum "$gitdir/PKGBUILD" 2>/dev/null | cut -d' ' -f1) || return 1
  [ -n "$head" ] || return 1
  [ -n "$sha" ] || return 1
  srcinfo="$gitdir/.SRCINFO"
  [ -f "$srcinfo" ] || return 1
  blob="aur=$head"$'\n'"pkgbuild=$sha"
  while IFS= read -r url || [ -n "$url" ]; do
    [ -n "$url" ] || continue
    canonical=$url
    case "$canonical" in git+*) canonical=${canonical#git+} ;; esac
    canonical=${canonical%%#*}
    moved=$(canonical_source_url "$canonical") # a repository of ours that moved is listed where it lives now
    case "$moved" in ''|AMBIGUOUS) ;; *) canonical=$moved ;; esac
    case "$canonical" in
      http://*|https://*|ssh://*|git://*)
        # the FULL ref listing, not one ref: a new upstream tag changes a describe-based pkgver() without moving any
        # branch. Unreachable URL, or a URL git cannot list, marks the fingerprint unknown rather than guessing.
        if refs=$(timeout 60 git "${GIT_NET[@]}" ls-remote "$canonical" 2>/dev/null); then
          blob+=$'\n'"src=$canonical"$'\n'"$refs"
        else
          return 1
        fi ;;
      *) blob+=$'\n'"src=$url literal" ;;
    esac
  done < <(awk -F' = ' '$1 ~ /^[[:space:]]*source$/ {print $2}' "$srcinfo")
  [ -n "$blob" ] || return 1
  printf '%s\n' "$blob" | sha256sum | cut -d' ' -f1
}

# The source tarball of a private unit's tag: `git archive` of the forge copy with every Git LFS pointer replaced by its object from
# the forge's LFS store (a plain archive carries only the pointers, and makepkg cannot fetch them). The object is checked against
# its oid; a missing or mismatching object fails the unit.
private_tarball() { # unit out.tar.gz
  [ -n "$FORGE_GIT" ] || { log "ERROR: CAUR_FORGE_GIT is required when private recipes are declared"; return 1; }
  [ -n "$FORGE_LFS" ] || { log "ERROR: CAUR_FORGE_LFS is required when private recipes are declared"; return 1; }
  local u=$1 out=$2 git="$FORGE_GIT/${private_repo[$1]}.git" top=${private_repo[$1]##*/} work f oid obj
  work=$(mktemp -d)
  if ! git -c "safe.directory=$git" --git-dir="$git" archive --prefix="$top/" "${private_tag[$u]}" | tar -x -C "$work"; then
    rm -rf "$work"; return 1
  fi
  while IFS= read -r -d '' f; do
    [ "$(head -c 40 "$f")" = "version https://git-lfs.github.com/spec/" ] || continue
    oid=$(sed -n 's/^oid sha256:\([0-9a-f]\{64\}\)$/\1/p' "$f")
    obj="$FORGE_LFS/${oid:0:2}/${oid:2:2}/${oid:4}"
    if [ -z "$oid" ] || [ ! -f "$obj" ] || [ "$(sha256sum <"$obj" | cut -d' ' -f1)" != "$oid" ]; then
      log "private $u: no valid LFS object for ${f#"$work"/} (oid ${oid:-unreadable})"; rm -rf "$work"; return 1
    fi
    cp "$obj" "$f"
  done < <(find "$work" -type f -size -1024c -print0)
  local rc=0
  tar -C "$work" -czf "$out" "$top" || rc=1
  rm -rf "$work"; return $rc
}

# Read a pkgver-pkgrel (with epoch) out of a PKGBUILD without sourcing it: private recipes must carry them as plain literals.
pkgbuild_version() { # file
  local f=$1 e v r
  v=$(sed -n 's/^pkgver=\(.*\)$/\1/p' "$f" | head -1 | tr -d "\"'")
  r=$(sed -n 's/^pkgrel=\(.*\)$/\1/p' "$f" | head -1 | tr -d "\"'")
  e=$(sed -n 's/^epoch=\(.*\)$/\1/p' "$f" | head -1 | tr -d "\"'")
  [ -n "$v" ] && [ -n "$r" ] || return 1
  case "$v$r" in *'$'*|*'('*) return 1 ;; esac
  printf '%s%s-%s' "${e:+$e:}" "$v" "$r"
}

# Prepare one private unit from the forge copy at its tag: the recipe directory into $STATE/private/<unit>, the version into
# private_version[<unit>] (the source tarball is made in the build loop). Returns non-zero, after saying why, when the tag or the copy is not there (the unit is then skipped).
prepare_private() { # unit
  [ -n "$FORGE_GIT" ] || { log "ERROR: CAUR_FORGE_GIT is required when private recipes are declared"; return 1; }
  local u=$1 git="$FORGE_GIT/${private_repo[$1]}.git" tag=${private_tag[$1]} rpath=${private_path[$1]} rdir n ver dir
  [ -d "$git" ] || { log "WARNING: private $u: no forge copy at $git — skipped"; return 1; }
  # the copy belongs to another account than the one this unit runs as
  local G=(git -c "safe.directory=$git" --git-dir="$git")
  "${G[@]}" rev-parse --verify --quiet "refs/tags/$tag^{commit}" >/dev/null \
    || { log "WARNING: private $u: tag $tag is not in the forge copy yet — skipped"; return 1; }
  rdir=$(dirname "$rpath")
  dir="$STATE/private/$u"
  rm -rf "$dir"; mkdir -p "$dir"
  if [ "$rdir" = . ]; then
    "${G[@]}" archive "$tag" | tar -x -C "$dir"
  else
    n=$(awk -F/ '{print NF}' <<<"$rdir")
    "${G[@]}" archive "$tag" -- "$rdir" | tar -x -C "$dir" --strip-components="$n"
  fi
  [ -f "$dir/PKGBUILD" ] || { log "WARNING: private $u: no PKGBUILD at $tag:$rpath — skipped"; return 1; }
  ver=$(pkgbuild_version "$dir/PKGBUILD") || { log "WARNING: private $u: pkgver/pkgrel of $tag:$rpath are not plain literals — skipped"; return 1; }
  # the local file name as written in the recipe: `$pkgbase-$pkgver.tar.gz::` (the unit is the pkgbase) or the unit spelled out
  grep -qF -e "\$pkgbase-\$pkgver.tar.gz::" -e "$u-\$pkgver.tar.gz::" "$dir/PKGBUILD" \
    || { log "WARNING: private $u: the PKGBUILD source line is not \$pkgbase-\$pkgver.tar.gz::<url> — skipped"; return 1; }
  private_version[$u]=$ver
  private_dir[$u]=$dir
  return 0
}

# ── 0. lock, inputs, directories ────────────────────────────────────────────────────────────────────────────────────────────────────
exec 9>"$LOCK"
flock -n 9 || { log "another run holds $LOCK — exiting"; exit 0; }

[ -r "$PACKAGES_FILE" ] || die "no package list at $PACKAGES_FILE"
mapfile -t packages < <(grep -v '^[[:space:]]*\(#\|$\)' "$PACKAGES_FILE")
# an explicit argument list (a package name, or several) restricts the run to those names — the ops path for one package
restrict=("$@")
if [ "$#" -gt 0 ]; then
  packages=("$@")
fi
declare -A private_repo=() private_tag=() private_path=() private_names=() private_version=() private_dir=()
if [ -r "$PRIVATE_FILE" ]; then
  while IFS=$'\t' read -r u repo tag rpath names; do
    case "$u" in ''|\#*) continue ;; esac
    # with an explicit argument list, only the named private units run; without one, all of them
    if [ "${#restrict[@]}" -gt 0 ]; then
      [[ " ${restrict[*]} " == *" $u "* ]] || continue
    fi
    private_repo[$u]=$repo; private_tag[$u]=$tag; private_path[$u]=$rpath; private_names[$u]=$names
  done < "$PRIVATE_FILE"
fi
if [ "${#private_repo[@]}" -gt 0 ]; then
  [ -n "$FORGE_GIT" ] || die "CAUR_FORGE_GIT is required when private recipes are declared"
  [ -n "$FORGE_LFS" ] || die "CAUR_FORGE_LFS is required when private recipes are declared"
fi
# a private name is never a public one: it must not reach the AUR RPC or an aur.archlinux.org clone
for u in "${!private_repo[@]}"; do
  for n in "$u" ${private_names[$u]//,/ }; do
    for p in "${packages[@]}"; do
      [ "$p" != "$n" ] || die "$n is declared both as a private recipe and as a public AUR package"
    done
  done
done
# public run list: an argument naming a private unit is not a public package
if [ "${#restrict[@]}" -gt 0 ]; then
  pub=()
  for p in "${packages[@]}"; do [ -n "${private_repo[$p]:-}" ] || pub+=("$p"); done
  packages=("${pub[@]}")
fi
[ "${#packages[@]}" -gt 0 ] || [ "${#private_repo[@]}" -gt 0 ] || die "the package list is empty"

mkdir -p "$X86" "$AUR_ROOT" "$SRCDEST" "$WORK"
chmod 0755 "$REPO" "$X86"

log "run start: ${#packages[@]} package(s) declared"

# ── 1. the key (tmpfs only, never on disk, never in the build root) ────────────────────────────────────────────────────────────────
# the caller may set RUNTIME_DIRECTORY (tmpfs, mode 0700); a hand-started run uses the same place and creates it
RUNTIME_DIRECTORY=${RUNTIME_DIRECTORY:-/run/caur}
install -d -m 0700 "$RUNTIME_DIRECTORY"
GNUPGHOME="$RUNTIME_DIRECTORY/gnupg"
install -d -m 700 "$GNUPGHOME"
export GNUPGHOME
cleanup() {
  gpgconf --kill all 2>/dev/null || true
  shred -u "$RUNTIME_DIRECTORY/key.asc" 2>/dev/null || true
}
trap cleanup EXIT

if [ -n "${CAUR_KEY_FILE:-}" ]; then
  [ -r "$CAUR_KEY_FILE" ] || die "cannot read the signing key file $CAUR_KEY_FILE"
  cp "$CAUR_KEY_FILE" "$RUNTIME_DIRECTORY/key.asc" || die "could not copy the signing key from $CAUR_KEY_FILE"
elif [ -n "${CAUR_SOPS_FILE:-}" ]; then
  [ -r "$CAUR_SOPS_FILE" ] || die "cannot read the signing key store $CAUR_SOPS_FILE"
  sops --decrypt --extract '["private_key"]' "$CAUR_SOPS_FILE" >"$RUNTIME_DIRECTORY/key.asc" \
    || die "sops could not decrypt the repository key from $CAUR_SOPS_FILE"
else
  : "${CAUR_SOPS_FILE:?set CAUR_KEY_FILE or CAUR_SOPS_FILE}"
  die "set CAUR_KEY_FILE or CAUR_SOPS_FILE"
fi
chmod 600 "$RUNTIME_DIRECTORY/key.asc"
gpg --batch --quiet --import "$RUNTIME_DIRECTORY/key.asc" 2>/dev/null || die "gpg could not import the repository key"
FPR=$(gpg --batch --with-colons --list-secret-keys | awk -F: '/^fpr:/{print $10; exit}')
[ "$FPR" = "$EXPECTED_FPR" ] || die "the decrypted key is $FPR, expected $EXPECTED_FPR"

# ── 2. versions: AUR (one request) and the published database ──────────────────────────────────────────────────────────────────────
query=""
for p in "${packages[@]}"; do query+="arg[]=${p}&"; done
declare -A aur_version=()
if [ "${#packages[@]}" -gt 0 ]; then
  rpc=$(curl -fsS --max-time 60 --retry 3 --retry-delay 5 "${AUR_RPC}?${query}") || die "the AUR RPC request failed"
  while IFS=$'\t' read -r name version; do
    [ -n "$name" ] && aur_version["$name"]=$version
  done < <(jq -r '.results[] | [.Name, .Version] | @tsv' <<<"$rpc")
fi

declare -A repo_version=() repo_file=()
if [ -f "$X86/$REPO_NAME.db.tar.zst" ]; then
  dbtmp=$(mktemp -d "$WORK/db.XXXXXX")
  bsdtar -xf "$X86/$REPO_NAME.db.tar.zst" -C "$dbtmp"
  for desc in "$dbtmp"/*/desc; do
    [ -f "$desc" ] || continue
    name=$(awk '/^%NAME%$/{getline; print; exit}' "$desc")
    version=$(awk '/^%VERSION%$/{getline; print; exit}' "$desc")
    file=$(awk '/^%FILENAME%$/{getline; print; exit}' "$desc")
    if [ -n "$name" ]; then
      repo_version["$name"]=$version
      repo_file["$name"]=$file
    fi
  done
  rm -rf "$dbtmp"
fi

need=()
for p in "${packages[@]}"; do
  a=${aur_version[$p]:-}
  if [ -z "$a" ]; then
    log "WARNING: $p is not in the AUR (removed or renamed?) — skipped"
    continue
  fi
  # VCS packages (-git here) never match the RPC version again once they have built past it: compare the upstream source
  # revision (plus the recipe) against what the last successful build recorded, and rebuild only when that moved. When the
  # fingerprint cannot be determined at all, fall through to the version comparison — today's behaviour, never a skip.
  if [[ "$p" == *-git ]]; then
    if refresh_aur_for_check "$p"; then
      fp=$(vcs_fingerprint "$p" || true)
      if [ -n "$fp" ]; then
        if [ -f "$STATE/vcs-rev/$p" ] && [ "$(<"$STATE/vcs-rev/$p")" = "$fp" ] \
          && [ -n "${repo_file[$p]:-}" ] && [ -f "$X86/${repo_file[$p]}" ]; then
          continue
        fi
        log "needs build: $p (VCS sources changed; AUR $a, repository ${repo_version[$p]:-absent})"
        need+=("$p")
        continue
      fi
    fi
  fi
  if [ "${repo_version[$p]:-}" = "$a" ] && [ -n "${repo_file[$p]:-}" ] && [ -f "$X86/${repo_file[$p]}" ]; then
    continue
  fi
  log "needs build: $p (AUR $a, repository ${repo_version[$p]:-absent})"
  need+=("$p")
done

# private units: the version at the declared tag against the published database (a split package is judged by its first name)
declare -A is_private=()
for u in "${!private_repo[@]}"; do
  prepare_private "$u" || continue
  first=${private_names[$u]%%,*}
  if [ "${repo_version[$first]:-}" = "${private_version[$u]}" ] && [ -n "${repo_file[$first]:-}" ] && [ -f "$X86/${repo_file[$first]}" ]; then
    continue
  fi
  log "needs build: private $u (${private_tag[$u]} = ${private_version[$u]}, repository ${repo_version[$first]:-absent})"
  is_private[$u]=1
  need+=("$u")
done

if [ "${#need[@]}" -eq 0 ]; then
  log "up to date — nothing to build"
  exit 0
fi

# ── 3. the clean Arch chroot ────────────────────────────────────────────────────────────────────────────────────────────────────────
# One fresh root per run from the official bootstrap tarball (base-devel and git, nothing else), and every package's own build
# dependencies are removed again after its build: each build sees the base plus what its PKGBUILD declares, never what an earlier
# package in the same run happened to install. Nothing from a previous run survives, because the root is deleted and re-extracted.
log "creating a clean Arch chroot from $(basename "$BOOTSTRAP")"
rm -rf "$ROOT" "$STAGE"
mkdir -p "$ROOT" "$STAGE"
tar --zstd -xf "$BOOTSTRAP" -C "$ROOT" --strip-components=1
printf 'Server = %s\n' "$CHROOT_MIRROR" >"$ROOT/etc/pacman.d/mirrorlist"
cp /etc/resolv.conf "$ROOT/etc/resolv.conf"
# our own published repository, for the chroot to resolve declared-against-declared dependencies (see the contract above).
# LAST: when a package enters an official repository, that repository must win the name, not our build of it.
# A run with no published database yet (the very first one) builds without the section instead of failing on a missing db.
install -D -m 0644 "$PUBKEY" "$ROOT/root/$REPO_NAME.asc"
if [ -f "$X86/$REPO_NAME.db.tar.zst" ]; then
  printf '\n[%s]\nSigLevel = Required\nServer = file:///repo\n' "$REPO_NAME" >>"$ROOT/etc/pacman.conf"
  has_repo=1
else
  log "no published repository database yet — building without [$REPO_NAME]"
  has_repo=0
fi
# the chroot's bootstrap keyring can lag behind the packages it is about to install
# shellcheck disable=SC2016 # the body runs INSIDE the chroot; nothing in it may expand here
timeout "$SETUP_TIMEOUT" systemd-nspawn -q -D "$ROOT" --setenv=PATH="$CHROOT_PATH" --setenv=GIT_TERMINAL_PROMPT=0 --setenv=CAUR_FPR="$EXPECTED_FPR" --setenv=REPO_NAME="$REPO_NAME" --setenv=HAS_REPO="$has_repo" --bind-ro="$X86:/repo" /bin/bash -euc '
  pacman-key --init >/dev/null 2>&1 || true
  pacman-key --populate archlinux >/dev/null 2>&1 || true
  if [ "${HAS_REPO:-0}" = 1 ]; then
    pacman-key --add "/root/$REPO_NAME.asc" >/dev/null
    pacman-key --lsign-key "$CAUR_FPR" >/dev/null
  fi
  pacman -Syu --noconfirm --needed base-devel git gnupg >/dev/null
  # no -debug packages: clients install the binary, not a debug tree. Arch enables
  # `debug` in makepkg.conf by default, which would double the repository with debug splits nobody consumes.
  sed -i "/^OPTIONS=/s/ debug/ !debug/" /etc/makepkg.conf
  # A source download has no limit on its whole time; what ends it is that it moves no byte for 15 minutes (below one byte
  # per second for 900s). makepkg reads these download agents from makepkg.conf; its git follows the gitconfig below.
  # STALL-BEGIN
  conf=${CAUR_MAKEPKG_CONF:-/etc/makepkg.conf}
  sed -i -e "/::\/usr\/bin\/curl /s| %u| --speed-limit 1 --speed-time 900 %u|" -e "s|::/usr/bin/rsync |::/usr/bin/rsync --timeout=900 |" "$conf"
  for agent in http https ftp; do
    grep -q "$agent::.*--speed-time 900" "$conf" || { echo "makepkg.conf: the $agent download agent did not take the stall limit" >&2; exit 1; }
  done
  # STALL-END
  # every git in the chroot, including makepkg sources: no credential prompt, and the same end for a transfer that stands still.
  # makepkg runs git with GIT_CONFIG_SYSTEM=/etc/makepkg.d/gitconfig, so the settings must be there too (plain /etc/gitconfig
  # would only cover a hand-run git).
  printf "[http]\n\tlowSpeedLimit = 1\n\tlowSpeedTime = 900\n[credential]\n\thelper =\n" >/etc/gitconfig
  install -d -m 0755 /etc/makepkg.d
  cp /etc/gitconfig /etc/makepkg.d/gitconfig
  id builder >/dev/null 2>&1 || useradd -m -u 1000 -s /bin/bash builder
  install -d -o builder -g builder /build /out /srcdest
' || die "the clean chroot could not be created within ${SETUP_TIMEOUT}s"
mkdir -p "$SRCDEST"
chown 1000:1000 "$SRCDEST" # the chroot's builder writes its source downloads here
chmod 0755 "$SRCDEST"

# The package set of the pristine root. Each build's declared dependencies are installed on top of it and removed again afterwards,
# so `makepkg` never sees a dependency that only an earlier package needed. --asdeps keeps the marks honest; -Rns drops orphans.
timeout "$SETUP_TIMEOUT" systemd-nspawn -q -D "$ROOT" --setenv=PATH="$CHROOT_PATH" /bin/bash -c 'pacman -Qqt | LC_ALL=C sort' >"$WORK/base-packages.txt"
reset_deps() {
  [ -s "$WORK/base-packages.txt" ] || return 0
  # shellcheck disable=SC2016 # the body runs INSIDE the chroot; its process substitution must not expand here
  timeout "$REPO_TIMEOUT" systemd-nspawn -q -D "$ROOT" --setenv=PATH="$CHROOT_PATH" --bind-ro="$WORK/base-packages.txt:/base-packages.txt" /bin/bash -c '
    mapfile -t extra < <(comm -13 /base-packages.txt <(pacman -Qqt | LC_ALL=C sort))
    [ "${#extra[@]}" -eq 0 ] || pacman -Rns --noconfirm --nosave "${extra[@]}" >/dev/null 2>&1 || true
  ' || true
}

# makepkg --printsrcinfo of the build copy of one package, run as the unprivileged builder in the chroot
chroot_srcinfo() { # pkg
  # shellcheck disable=SC2016 # the body runs INSIDE the chroot; its $1 must not expand here
  timeout 120 systemd-nspawn -q -D "$ROOT" --setenv=PATH="$CHROOT_PATH" /bin/bash -euc \
    'cd "/build/$1" && runuser -u builder -- makepkg --printsrcinfo' _ "$1"
}

# ── 4. build, sign, and stage every package whose version changed ─────────────────────────────────────────────────────────────────
declare -a built_failures=() staged=()
for p in "${need[@]}"; do
  log "building $p"
  reset_deps # never trust leftovers, even from a run that was interrupted
  gitdir="$AUR_ROOT/$p"
  if [ -n "${is_private[$p]:-}" ]; then
    gitdir=${private_dir[$p]} # the recipe taken from the forge copy at the tag; nothing is cloned
  elif [ -d "$gitdir/.git" ]; then
    if timeout "$FETCH_TIMEOUT" git -C "$gitdir" "${GIT_NET[@]}" fetch --quiet --depth=1 origin master; then
      git -C "$gitdir" reset --quiet --hard FETCH_HEAD
    else
      log "WARNING: could not refresh the AUR clone of $p within ${FETCH_TIMEOUT}s — building what is there"
    fi
  else
    timeout "$FETCH_TIMEOUT" git "${GIT_NET[@]}" clone --quiet --depth=1 "https://aur.archlinux.org/$p.git" "$gitdir" \
      || { log "FAILED: $p — AUR clone failed or exceeded ${FETCH_TIMEOUT}s"; built_failures+=("$p"); continue; }
  fi
  apply_recipe_overrides "$p" "$gitdir"

  rm -rf "$ROOT/build" "$ROOT/out"
  install -d -m 0755 "$ROOT/build" "$ROOT/out"
  # the package is built in this copy: its bytes are copied, not shared (ZFS can fail when a copy that shares its blocks is written again)
  cp -a --reflink=never "$gitdir" "$ROOT/build/$p"
  # numeric: the chroot's `builder` is uid/gid 1000, but this host has no such account to resolve a name against
  chown -R 1000:1000 "$ROOT/build" "$ROOT/out"
  # every package downloads into its OWN source directory, which persists across runs (a retried package reuses its own
  # downloads) but can never collide with another package's same-named source (see the contract above). Nothing here is
  # ever deleted: the older shared top-level entries stay untouched, only unused from now on.
  pkg_srcdest="$SRCDEST/$p"
  mkdir -p "$pkg_srcdest"
  chown 1000:1000 "$pkg_srcdest" # the chroot's builder writes its source downloads here, numeric for the same reason
  if [ -n "${is_private[$p]:-}" ]; then
    # the source tarball of the tag, under the PKGBUILD's own local file name: makepkg finds it in SRCDEST and never fetches the URL
    pv=${private_version[$p]#*:}; pv=${pv%-*}
    tgz="$pkg_srcdest/$p-$pv.tar.gz"
    if ! private_tarball "$p" "$tgz"; then
      log "FAILED: $p — the source tarball of ${private_tag[$p]} could not be made"; built_failures+=("$p"); continue
    fi
    chown 1000:1000 "$tgz"
  fi

  if [ -z "${is_private[$p]:-}" ]; then
    # the sources as makepkg expands them (the unprivileged builder in the chroot runs the recipe, never this host): where a repository of ours
    # moved, the recipe and makepkg's mirror follow it (see "repository moves"); a failed read leaves everything as it is
    srcinfo=$(chroot_srcinfo "$p" 2>/dev/null || true)
    follow_repository_moves "$p" "$ROOT/build/$p" "$srcinfo"
  fi

  rc=0
  # shellcheck disable=SC2016 # the body runs INSIDE the chroot; its $1, ${deps[@]} must not expand here
  systemd-nspawn -q -D "$ROOT" --setenv=PATH="$CHROOT_PATH" --setenv=GIT_TERMINAL_PROMPT=0 --bind="$pkg_srcdest:/srcdest" --bind-ro="$X86:/repo" \
      --setenv=PKGDEST=/out --setenv=SRCDEST=/srcdest /bin/bash -euc '
        cd "/build/$1"
        # build dependencies declared by the PKGBUILD, installed as root before makepkg runs unprivileged. .SRCINFO indents
        # every field with a tab and may carry an architecture suffix (depends_x86_64, makedepends_x86_64); both are matched,
        # because a missing makedepend is a build failure, not a warning.
        mapfile -t deps < <(runuser -u builder -- makepkg --printsrcinfo \
          | awk -F" = " "/^[[:space:]]*(make|check)?depends(_[A-Za-z0-9_]+)?[[:space:]]*=[[:space:]]*/{print \$2}" | sort -u)
        if [ "${#deps[@]}" -gt 0 ]; then
          pacman -S --needed --noconfirm --asdeps "${deps[@]}" >/dev/null
        fi
        runuser -u builder -- env HOME="$(getent passwd builder | cut -d: -f6)" PKGDEST=/out SRCDEST=/srcdest \
          makepkg --noconfirm --cleanbuild --clean
      ' _ "$p" || rc=$?
  if [ "$rc" -ne 0 ]; then
    log "FAILED: $p — makepkg refused or the build broke (exit $rc; see the journal above)"
    built_failures+=("$p")
    reset_deps
    continue
  fi

  shopt -s nullglob
  produced=("$ROOT/out"/*.pkg.tar.*)
  shopt -u nullglob
  files=()
  for f in "${produced[@]}"; do
    case "$f" in *.sig) continue ;; esac
    files+=("$f")
  done
  if [ "${#files[@]}" -eq 0 ]; then
    log "FAILED: $p — the build produced no package file"
    built_failures+=("$p")
    continue
  fi
  for f in "${files[@]}"; do
    gpg --batch --yes --quiet --pinentry-mode loopback --passphrase '' \
      --local-user "$FPR" --detach-sign "$f"
    install -m 0644 "$f" "$STAGE/${f##*/}"
    install -m 0644 "$f.sig" "$STAGE/${f##*/}.sig"
    staged+=("${f##*/}")
  done
  # Record what this build was built from, so the next run's version check can tell "upstream moved" from "the RPC is
  # stale". Only on success: a failed build stores nothing and the next run retries it. Only the fingerprint file is
  # written; the AUR clone and the per-package source directory are the same caches the build already keeps.
  if [[ "$p" == *-git ]]; then
    if fp=$(vcs_fingerprint "$p" || true); [ -n "$fp" ]; then
      mkdir -p "$STATE/vcs-rev"
      printf '%s\n' "$fp" >"$STATE/vcs-rev/$p"
    else
      log "WARNING: could not fingerprint the VCS sources of $p — the next run will rebuild it"
    fi
  fi
  log "built and signed $p: $(basename -a "${files[@]}" | tr '\n' ' ')"
  reset_deps
done

if [ "${#staged[@]}" -eq 0 ]; then
  log "no package was built successfully"
  [ "${#built_failures[@]}" -eq 0 ] || { log "failed: ${built_failures[*]}"; exit 1; }
  exit 0
fi

# ── 5. publish: packages first, database (signed) last ────────────────────────────────────────────────────────────────────────────
log "publishing ${#staged[@]} package file(s)"
for f in "${staged[@]}"; do
  mv -f "$STAGE/$f" "$X86/$f"
  mv -f "$STAGE/$f.sig" "$X86/$f.sig"
done
chmod 0644 "$X86"/*.pkg.tar.*

# The database is built FRESH in the stage (the published .db changes only in the final rename), from exactly one file per
# package name: the file built in this run when there is one, otherwise the highest version in the directory (vercmp, run in the
# chroot where pacman lives). Two defects of the earlier "copy the old db, repo-add every file" form are gone with it:
#   - repo-add refuses an older version when a newer one is already in the database ("A newer version ... already present"), so
#     old files left in the tree were re-added and warned about on every run; and a stale entry with a HIGHER
#     version than the one just built (a former build, a changed epoch) kept the database at that version, so the version
#     check never saw the published AUR version again and rebuilt the package on every run;
#   - a database that is not rebuilt from the files can name a file that is gone.
# Every package in the directory is considered, not only the ones built now, so a package built before a builder change gains the
# new fields too. --include-sigs embeds each package's detached signature in the database entry (%PGPSIG%). pacman 7 does this
# only when asked; without it `pacman -Si` may not report the signature validation for a repository whose packages are in fact signed.
rm -f "$STAGE/$REPO_NAME.db.tar.zst" "$STAGE/$REPO_NAME.files.tar.zst"
# shellcheck disable=SC2016 # the script is for the chroot's shell
select_and_add='
declare -A pick=() forced=()
for b in $BUILT_FILES; do
  s=${b%.pkg.tar.zst}; s=${s%-*}; s=${s%-*}; s=${s%-*}
  forced[$s]=/repo/$b; pick[$s]=/repo/$b
done
for f in /repo/*.pkg.tar.zst; do
  b=${f##*/}; s=${b%.pkg.tar.zst}; ver=${s%-*}; ver=${ver%-*}; ver=${ver##*-}; rel=${s%-*}; rel=${rel##*-}
  s=${s%-*}; s=${s%-*}; name=${s%-*}
  [ -z "${forced[$name]:-}" ] || continue
  if [ -z "${pick[$name]:-}" ]; then pick[$name]=$f; continue; fi
  o=${pick[$name]##*/}; o=${o%.pkg.tar.zst}; o=${o%-*}; orel=${o##*-}; o=${o%-*}; over=${o##*-}
  if [ "$(vercmp "$ver-$rel" "$over-$orel")" -gt 0 ]; then pick[$name]=$f; fi
done
repo-add --include-sigs "/stage/$REPO_NAME.db.tar.zst" "${pick[@]}"
'
built_files="${staged[*]}"
timeout "$REPO_TIMEOUT" systemd-nspawn -q -D "$ROOT" --setenv=PATH="$CHROOT_PATH" --setenv=BUILT_FILES="$built_files" --setenv=REPO_NAME="$REPO_NAME" \
  --bind="$X86:/repo" --bind="$STAGE:/stage" /bin/bash -euc "$select_and_add" \
  || die "repo-add failed or exceeded ${REPO_TIMEOUT}s"

# every package built now must be in the new database at the version it was built as; a mismatch is the symptom of a package
# that the next run would select again, so it is said loudly instead of surfacing as a silent rebuild
dbnames=$(bsdtar -tf "$STAGE/$REPO_NAME.db.tar.zst" | sed -n 's|/$||p')
for f in "${staged[@]}"; do
  e=${f%.pkg.tar.zst}; e=${e%-*}
  grep -qxF -- "$e" <<<"$dbnames" || log "WARNING: $f is not in the new database as built ($e)"
done

# the databases themselves are signed here, on the host, with the same key as the packages. The files database is served for
# `pacman -Fy`; it carries the same trust as the package database, so it is signed the same way.
#
# ONLY THE TWO CANONICAL ARCHIVES ARE SIGNED AND LINKED, BY NAME. repo-add leaves the previous database beside the new one as
# $REPO_NAME.db.tar.zst.old (and the .files twin) whenever a database already exists, so a glob over the database archives
# matches the backup too. A glob loop would link $REPO_NAME.db.sig to every match in turn and the LAST one won — and ".old" sorts after
# ".zst" — so from the second published database on, the served $REPO_NAME.db.sig would name the signature of the PREVIOUS database.
# pacman verifies a repository database against exactly that file, so a wrong link makes every `pacman -Sy` fail with
# "$REPO_NAME: signature ... is invalid" and no database could be refreshed. The first publish had no
# database to back up, which is why this defect only appears from the second publish on.
for db in "$STAGE/$REPO_NAME.db.tar.zst" "$STAGE/$REPO_NAME.files.tar.zst"; do
  [ -f "$db" ] || die "repo-add did not produce ${db##*/}"
  gpg --batch --yes --quiet --pinentry-mode loopback --passphrase '' \
    --local-user "$FPR" --detach-sign "$db"
done
ln -sf "$REPO_NAME.db.tar.zst.sig" "$STAGE/$REPO_NAME.db.sig"
ln -sf "$REPO_NAME.files.tar.zst.sig" "$STAGE/$REPO_NAME.files.sig"

# database last: a client either sees the old db (whose files are still there) or the new one, never a db that names a missing file.
# Everything left in the stage is a database artifact (the package files were moved above), so a plain move is complete.
for f in "$STAGE"/*; do
  [ -e "$f" ] || continue
  mv -f "$f" "$X86/"
done
chmod 0644 "$X86/$REPO_NAME".* 2>/dev/null || true

log "published: ${staged[*]}"
pkgcount=0
shopt -s nullglob
for f in "$X86"/*.pkg.tar.*; do
  case "$f" in *.sig) continue ;; esac
  pkgcount=$((pkgcount + 1))
done
shopt -u nullglob
log "repository database: $(du -h "$X86/$REPO_NAME.db.tar.zst" | cut -f1), ${pkgcount} package file(s)"

if [ "${#built_failures[@]}" -gt 0 ]; then
  log "WARNING: ${#built_failures[@]} package(s) did not build: ${built_failures[*]}"
  exit 1
fi
log "run complete"

