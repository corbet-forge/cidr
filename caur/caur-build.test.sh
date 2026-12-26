#!/usr/bin/env bash
# shellcheck disable=SC2016 # the fixtures are literal PKGBUILD text: $pkgname and $pkgver must not expand
# Test of the "repository moves" part of caur-build.sh (the code between its two markers) against fixtures: the declared repository list
# the module generates, a recipe and its `makepkg --printsrcinfo`, and makepkg's bare mirrors with the origin they remember.
#
# The cases are the two failures that made the builder not follow a move: a recipe that names the place a repository has left
# (a repository that left an organisation), and a mirror whose origin is not the URL the recipe names after the move (makepkg
# stops with "is not a clone of").
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
script=$here/caur-build.sh
t=$(mktemp -d)
trap 'rm -rf -- "$t"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

# the declared list, using neutral fixtures
printf '%s\n' '# generated' > "$t/forge-repositories"
printf 'host\t%s\n' git.example forge.example >> "$t/forge-repositories"
printf 'repo\t%s\n' org-b/pkg-a org-b/pkg-a-extra org-a/dup-pkg org-b/dup-pkg org-a/pkg-c org-x/other-tool org-a/pkg-d org-a/pkg-e >> "$t/forge-repositories"

# the code under test: the lines between the markers, with the three things the host provides stubbed (log, chown to the builder's uid)
SRCDEST=$t/srcdest
mkdir -p "$SRCDEST"
export CAUR_FORGE_REPOSITORIES=$t/forge-repositories
log() { printf '%s\n' "$*" >> "$t/log"; }
chown() { :; }
body=$(sed -n '/^# REPOSITORY-MOVES-BEGIN/,/^# REPOSITORY-MOVES-END$/p' "$script")
[ "$(printf '%s\n' "$body" | wc -l)" -gt 30 ] || fail "the markers of the repository-move code were not found in $script"
# the mirror helper and the override helpers sit outside the markers: take their definitions too
helper=$(sed -n '/^restore_mirror_config() {/,/^}/p' "$script")
[ -n "$helper" ] || fail "restore_mirror_config not found in $script"
eval "$helper"
eval "$body"
# functions defined outside the markers under test below
eval "$(sed -n '/^pkgbuild_version() {/,/^}/p' "$script")"
eval "$(sed -n '/^repoint_cached_source() {/,/^}/p' "$script")"
eval "$(sed -n '/^apply_recipe_overrides() {/,/^}/p' "$script")"

# ── canonical_source_url ─────────────────────────────────────────────────────────────────────────────────────────────────────────────
check() { # url expected
  local got; got=$(canonical_source_url "$1")
  [ "$got" = "$2" ] || fail "canonical_source_url $1: expected '$2', got '$got'"
}
check https://git.example/org-a/pkg-a.git        https://git.example/org-b/pkg-a
check https://git.example/org-b/pkg-a.git        ''
check https://git.example/org-b/pkg-a            ''
check https://forge.example/org-a/pkg-a          https://forge.example/org-b/pkg-a
check https://github.com/org-a/pkg-a.git         https://git.example/org-b/pkg-a
check https://github.com/org-a/pkg-c.git         ''
check https://github.com/org-a/pkg-d             ''
check https://github.com/imvaskel/some-tool      ''
check https://github.com/some-org/pkg-a          ''
check https://git.example/org-old/dup-pkg        AMBIGUOUS
check https://git.example/org-a/dup-pkg          ''
check https://git.example/org-a/never-existed    ''
check https://git.example/org-a                  ''
check git://git.example/org-a/pkg-a              ''
check https://git.example/org-a/pkg-d.git        ''
check https://git.example/org-a/pkg-e            ''
check https://github.com/org-b/pkg-a.git         ''
check https://git.example/org-b/pkg-a-extra.git  ''
check https://git.example/org-a/pkg-a-extra      https://git.example/org-b/pkg-a-extra
check https://forge.example/org-a/pkg-a-extra.git https://forge.example/org-b/pkg-a-extra
check https://github.com/org-a/pkg-e             ''
saved=$FORGE_REPOS_FILE; FORGE_REPOS_FILE=$t/absent; check https://git.example/org-a/pkg-a.git ''; FORGE_REPOS_FILE=$saved

# ── follow_repository_moves ──────────────────────────────────────────────────────────────────────────────────────────────────────────
mirror() { # pkg name origin: a bare mirror as `git clone --mirror` leaves it (refspec and mirror flag are written after the remote)
  mkdir -p "$SRCDEST/$1"; git init -q --bare "$SRCDEST/$1/$2"; git config --file "$SRCDEST/$1/$2/config" remote.origin.url "$3"
}
origin() { git config --file "$SRCDEST/$1/$2/config" --get remote.origin.url; }
newbuild() { # name: a build copy directory with the PKGBUILD on stdin
  mkdir -p "$t/build/$1"; cat > "$t/build/$1/PKGBUILD"
}
srcinfo() { printf '\tsource = %s\n' "$@"; }

# 1. the recipe names the place the repository left, and so does the mirror
newbuild pkg-a <<'EOF'
url="https://git.example/org-a/pkg-a"
source=("$pkgname::git+https://git.example/org-a/pkg-a.git#tag=v$pkgver")
# a longer name that merely starts the same must stay: https://git.example/org-a/pkg-a-extra
EOF
mirror pkg-a pkg-a https://git.example/org-a/pkg-a.git
: > "$t/log"
follow_repository_moves pkg-a "$t/build/pkg-a" "$(srcinfo 'pkg-a::git+https://git.example/org-a/pkg-a.git#tag=v0.4.1')"
grep -q '^url="https://git.example/org-b/pkg-a"$' "$t/build/pkg-a/PKGBUILD" || fail "1: the url= line did not follow the move"
grep -q 'git+https://git.example/org-b/pkg-a.git#tag=v\$pkgver' "$t/build/pkg-a/PKGBUILD" || fail "1: the source line did not follow the move"
grep -q 'org-a/pkg-a-extra' "$t/build/pkg-a/PKGBUILD" || fail "1: a longer repository name was rewritten"
[ "$(origin pkg-a pkg-a)" = https://git.example/org-b/pkg-a.git ] || fail "1: the mirror origin is $(origin pkg-a pkg-a)"
[ "$(git config --file "$SRCDEST/pkg-a/pkg-a/config" --get remote.origin.fetch)" = '+refs/*:refs/*' ] || fail "1: the mirror refspec was not restored"
[ "$(git config --file "$SRCDEST/pkg-a/pkg-a/config" --get remote.origin.mirror)" = true ] || fail "1: the mirror flag was not restored"
grep -q 'followed a repository move: pkg-a' "$t/log" || fail "1: the move was not logged"

# 2. the recipe was republished at the new place; only the mirror remembers the old one
newbuild pkg-b <<'EOF'
source=("$pkgname::git+https://git.example/org-b/pkg-a.git#tag=v$pkgver")
EOF
mirror pkg-b pkg-a https://git.example/org-a/pkg-a.git
before=$(cat "$t/build/pkg-b/PKGBUILD")
follow_repository_moves pkg-b "$t/build/pkg-b" "$(srcinfo 'pkg-a::git+https://git.example/org-b/pkg-a.git#tag=v0.4.1')"
[ "$(cat "$t/build/pkg-b/PKGBUILD")" = "$before" ] || fail "2: a recipe that is right was changed"
[ "$(origin pkg-b pkg-a)" = https://git.example/org-b/pkg-a.git ] || fail "2: the mirror origin is $(origin pkg-b pkg-a)"

# 3. the former GitHub place of an orphaned recipe, no mirror yet
newbuild orphan <<'EOF'
url="https://github.com/org-a/pkg-a"
source=("$pkgname::git+https://github.com/org-a/pkg-a.git#tag=v$pkgver")
EOF
follow_repository_moves orphan "$t/build/orphan" "$(srcinfo 'pkg-a::git+https://github.com/org-a/pkg-a.git#tag=v0.1.9')"
grep -q '^url="https://git.example/org-b/pkg-a"$' "$t/build/orphan/PKGBUILD" || fail "3: the url= line did not follow"
grep -q 'git+https://git.example/org-b/pkg-a.git#tag=v\$pkgver' "$t/build/orphan/PKGBUILD" || fail "3: the source line did not follow"
[ ! -e "$SRCDEST/orphan" ] || fail "3: a mirror directory was made for a package that has none"

# 4. a recipe that builds the URL from variables: the PKGBUILD cannot be rewritten, the run goes on and says so
newbuild varpkg <<'EOF'
_org=org-a
source=("git+https://git.example/$_org/pkg-a.git")
EOF
before=$(cat "$t/build/varpkg/PKGBUILD")
: > "$t/log"
follow_repository_moves varpkg "$t/build/varpkg" "$(srcinfo 'git+https://git.example/org-a/pkg-a.git')"
[ "$(cat "$t/build/varpkg/PKGBUILD")" = "$before" ] || fail "4: a recipe with variables was rewritten"
grep -q 'WARNING: varpkg:.*declare a recipe override' "$t/log" || fail "4: no warning for a recipe built from variables"

# 5. a name that exists under two owners: nothing is guessed
newbuild duppkg <<'EOF'
source=("git+https://git.example/org-old/dup-pkg.git")
EOF
before=$(cat "$t/build/duppkg/PKGBUILD")
: > "$t/log"
follow_repository_moves duppkg "$t/build/duppkg" "$(srcinfo 'git+https://git.example/org-old/dup-pkg.git')"
[ "$(cat "$t/build/duppkg/PKGBUILD")" = "$before" ] || fail "5: an ambiguous source was rewritten"
grep -q 'WARNING: duppkg:.*several owners' "$t/log" || fail "5: no warning for an ambiguous name"

# 6. a third-party source whose upstream changed its URL: the mirror follows the recipe, the recipe is not touched
newbuild some-tool-git <<'EOF'
source=("git+$url#branch=main")
EOF
mkdir -p "$SRCDEST/some-tool-git"; git init -q --bare "$SRCDEST/some-tool-git/some-tool"; git config --file "$SRCDEST/some-tool-git/some-tool/config" remote.origin.url https://github.com/old-owner/some-tool
before=$(cat "$t/build/some-tool-git/PKGBUILD")
follow_repository_moves some-tool-git "$t/build/some-tool-git" "$(srcinfo 'git+https://github.com/imvaskel/some-tool#branch=main')"
[ "$(cat "$t/build/some-tool-git/PKGBUILD")" = "$before" ] || fail "6: a third-party recipe was rewritten"
[ "$(origin some-tool-git some-tool)" = https://github.com/imvaskel/some-tool ] || fail "6: the mirror origin is $(origin some-tool-git some-tool)"

# 7. nothing to do: a mirror that already matches, sources that are not git, an empty SRCINFO, no PKGBUILD
mirror pdf pdfium https://pdfium.googlesource.com/pdfium.git
newbuild pdf <<'EOF'
source=("git+https://pdfium.googlesource.com/pdfium" "https://example.org/a.tar.gz" "local.patch")
EOF
follow_repository_moves pdf "$t/build/pdf" "$(srcinfo 'git+https://pdfium.googlesource.com/pdfium' 'https://example.org/a.tar.gz' 'local.patch')"
[ "$(origin pdf pdfium)" = https://pdfium.googlesource.com/pdfium.git ] || fail "7: a matching mirror was rewritten"
follow_repository_moves pdf "$t/build/pdf" ""
follow_repository_moves nopkg "$t/build/nopkg" "$(srcinfo 'git+https://git.example/org-a/pkg-a.git')"

# 8. a source whose mirror directory is missing is not an error
newbuild fresh <<'EOF'
source=("fresh::git+https://git.example/org-a/pkg-a.git")
EOF
follow_repository_moves fresh "$t/build/fresh" "$(srcinfo 'fresh::git+https://git.example/org-a/pkg-a.git')"
grep -q 'org-b/pkg-a.git' "$t/build/fresh/PKGBUILD" || fail "8: the source was not followed"

# ── pkgbuild_version ───────────────────────────────────────────────────────────────────────────────────────────────────────────────
mkdir -p "$t/ver"
printf 'pkgver=1.2.3\npkgrel=2\n' > "$t/ver/plain"
[ "$(pkgbuild_version "$t/ver/plain")" = "1.2.3-2" ] || fail "pkgbuild_version plain"
printf 'epoch=1\npkgver="1.2.3"\npkgrel='\''2'\''\n' > "$t/ver/epoch"
[ "$(pkgbuild_version "$t/ver/epoch")" = "1:1.2.3-2" ] || fail "pkgbuild_version epoch"
printf 'pkgver=$pkgver\npkgrel=1\n' > "$t/ver/var"
if pkgbuild_version "$t/ver/var" >/dev/null 2>&1; then fail "pkgbuild_version should refuse \$var"; fi
printf 'pkgver=$(date)\npkgrel=1\n' > "$t/ver/subst"
if pkgbuild_version "$t/ver/subst" >/dev/null 2>&1; then fail "pkgbuild_version should refuse \$(...)"; fi
printf 'pkgver=1.0\n' > "$t/ver/norel"
if pkgbuild_version "$t/ver/norel" >/dev/null 2>&1; then fail "pkgbuild_version should refuse missing pkgrel"; fi

# ── apply_recipe_overrides ─────────────────────────────────────────────────────────────────────────────────────────────────────────
mkdir -p "$t/ovr/pkg-a"
cat > "$t/ovr/pkg-a/PKGBUILD" <<'EOF'
source=("https://old.example/pkg-a.tar.gz")
EOF
printf 'pkg-a\thttps://old.example/pkg-a.tar.gz\thttps://new.example/pkg-a.tar.gz\n' > "$t/ovr/overrides"
RECIPE_OVERRIDES_FILE=$t/ovr/overrides
: > "$t/log"
apply_recipe_overrides pkg-a "$t/ovr/pkg-a"
grep -q 'https://new.example/pkg-a.tar.gz' "$t/ovr/pkg-a/PKGBUILD" || fail "apply_recipe_overrides: literal URL replacement not applied"
grep -q 'recipe override: pkg-a' "$t/log" || fail "apply_recipe_overrides: replacement not logged"

mkdir -p "$t/ovr/pkg-b"
cat > "$t/ovr/pkg-b/PKGBUILD" <<'EOF'
source=("https://elsewhere.example/pkg-b.tar.gz")
EOF
printf 'pkg-b\thttps://old.example/pkg-b.tar.gz\thttps://new.example/pkg-b.tar.gz\n' > "$t/ovr/overrides2"
RECIPE_OVERRIDES_FILE=$t/ovr/overrides2
: > "$t/log"
apply_recipe_overrides pkg-b "$t/ovr/pkg-b"
grep -q 'WARNING: recipe override for pkg-b does not match' "$t/log" || fail "apply_recipe_overrides: non-matching override should warn"
grep -q 'https://elsewhere.example/pkg-b.tar.gz' "$t/ovr/pkg-b/PKGBUILD" || fail "apply_recipe_overrides: non-matching recipe changed"

mkdir -p "$t/ovr/ovr-git"
cat > "$t/ovr/ovr-git/PKGBUILD" <<'EOF'
source=("git+https://old.example/org-a/ovr-git.git")
EOF
mirror ovr-git ovr-git https://old.example/org-a/ovr-git.git
git init -q --bare "$SRCDEST/legacy-ovr"
git config --file "$SRCDEST/legacy-ovr/config" remote.origin.url https://old.example/org-a/ovr-git.git
printf 'ovr-git\thttps://old.example/org-a/ovr-git.git\thttps://new.example/org-b/ovr-git.git\n' > "$t/ovr/overrides3"
RECIPE_OVERRIDES_FILE=$t/ovr/overrides3
: > "$t/log"
apply_recipe_overrides ovr-git "$t/ovr/ovr-git"
grep -q 'git+https://new.example/org-b/ovr-git.git' "$t/ovr/ovr-git/PKGBUILD" || fail "apply_recipe_overrides: mirror PKGBUILD URL not replaced"
[ "$(origin ovr-git ovr-git)" = https://new.example/org-b/ovr-git.git ] || fail "apply_recipe_overrides: per-package mirror origin is $(origin ovr-git ovr-git)"
[ "$(git config --file "$SRCDEST/ovr-git/ovr-git/config" --get remote.origin.fetch)" = '+refs/*:refs/*' ] || fail "apply_recipe_overrides: mirror refspec was not restored"
[ "$(git config --file "$SRCDEST/ovr-git/ovr-git/config" --get remote.origin.mirror)" = true ] || fail "apply_recipe_overrides: mirror flag was not restored"
[ "$(git config --file "$SRCDEST/legacy-ovr/config" --get remote.origin.url)" = https://new.example/org-b/ovr-git.git ] || fail "apply_recipe_overrides: top-level mirror origin was not repointed"
grep -q 'source cache repointed:' "$t/log" || fail "apply_recipe_overrides: mirror repoint was not logged"

# ── private recipes require CAUR_FORGE_GIT and CAUR_FORGE_LFS ────────────────────────────────────────────────────────────────────────
eval "$(sed -n '/^private_tarball() {/,/^}/p' "$script")"
eval "$(sed -n '/^prepare_private() {/,/^}/p' "$script")"

declare -A private_repo=([priv-pkg]=org-a/priv-pkg) private_tag=([priv-pkg]=v1.0.0) private_path=([priv-pkg]=PKGBUILD)
FORGE_GIT='' FORGE_LFS="$t/lfs"
: > "$t/log"
if prepare_private priv-pkg >/dev/null 2>&1; then fail "prepare_private should refuse empty FORGE_GIT"; fi
grep -q 'CAUR_FORGE_GIT' "$t/log" || fail "prepare_private did not report missing CAUR_FORGE_GIT"
if grep -q '/org-a/priv-pkg.git' "$t/log"; then fail "prepare_private probed filesystem root when FORGE_GIT was empty"; fi

: > "$t/log"
if private_tarball priv-pkg "$t/priv-out.tar.gz" >/dev/null 2>&1; then fail "private_tarball should refuse empty FORGE_GIT"; fi
grep -q 'CAUR_FORGE_GIT' "$t/log" || fail "private_tarball did not report missing CAUR_FORGE_GIT"

FORGE_GIT="$t/git" FORGE_LFS=''
: > "$t/log"
if private_tarball priv-pkg "$t/priv-out.tar.gz" >/dev/null 2>&1; then fail "private_tarball should refuse empty FORGE_LFS"; fi
grep -q 'CAUR_FORGE_LFS' "$t/log" || fail "private_tarball did not report missing CAUR_FORGE_LFS"

mkdir -p "$t/priv-bin"
cat > "$t/priv-bin/gpg" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *--list-secret-keys*) printf 'fpr:::::::::0000000000000000000000000000000000000000:\n' ;;
esac
exit 0
EOF
cat > "$t/priv-bin/gpgconf" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod 0755 "$t/priv-bin/gpg" "$t/priv-bin/gpgconf"

: > "$t/priv-packages"
printf 'pkg-a\n' > "$t/pub-packages"
printf 'priv-pkg\torg-a/priv-pkg\tv1.0.0\tPKGBUILD\tpriv-pkg\n' > "$t/priv-recipes"
: > "$t/no-priv-recipes"
printf 'dummy-key\n' > "$t/priv-key.asc"
printf 'dummy-pub\n' > "$t/priv-pub.asc"

run_caur_priv() { # extra env assignments and optional -- args
  local -a env_args=() cmd_args=()
  local after=0
  for a in "$@"; do
    if [ "$a" = "--" ]; then after=1; continue; fi
    if [ "$after" -eq 0 ]; then env_args+=("$a"); else cmd_args+=("$a"); fi
  done
  env -i \
    PATH="$t/priv-bin:$PATH" \
    CAUR_REPO_DIR="$t/priv-repo" \
    CAUR_STATE_DIR="$t/priv-state" \
    CAUR_WORK_DIR="$t/priv-work" \
    CAUR_LOCK_FILE="$t/priv.lock" \
    RUNTIME_DIRECTORY="$t/priv-run" \
    CAUR_BOOTSTRAP="$t/bootstrap.tar.zst" \
    CAUR_FPR=0000000000000000000000000000000000000000 \
    CAUR_PUBKEY="$t/priv-pub.asc" \
    "${env_args[@]}" \
    bash "$script" "${cmd_args[@]}"
}

# 1. private recipe with unset CAUR_FORGE_GIT
rc=0
out=$(run_caur_priv \
  CAUR_PACKAGES="$t/priv-packages" \
  CAUR_PRIVATE_RECIPES="$t/priv-recipes" \
  CAUR_KEY_FILE="$t/priv-key.asc" \
  CAUR_FORGE_LFS="$t/lfs" 2>&1) || rc=$?
[ "$rc" -ne 0 ] || fail "private recipe with unset CAUR_FORGE_GIT exited 0: $out"
grep -q 'CAUR_FORGE_GIT' <<<"$out" || fail "unset CAUR_FORGE_GIT did not mention CAUR_FORGE_GIT: $out"
if grep -qE '/org-a/priv-pkg\.git|up to date' <<<"$out"; then fail "unset CAUR_FORGE_GIT probed root or skipped silently: $out"; fi

# 2. private recipe with unset CAUR_FORGE_LFS
rc=0
out=$(run_caur_priv \
  CAUR_PACKAGES="$t/priv-packages" \
  CAUR_PRIVATE_RECIPES="$t/priv-recipes" \
  CAUR_KEY_FILE="$t/priv-key.asc" \
  CAUR_FORGE_GIT="$t/git" 2>&1) || rc=$?
[ "$rc" -ne 0 ] || fail "private recipe with unset CAUR_FORGE_LFS exited 0: $out"
grep -q 'CAUR_FORGE_LFS' <<<"$out" || fail "unset CAUR_FORGE_LFS did not mention CAUR_FORGE_LFS: $out"
if grep -q 'up to date' <<<"$out"; then fail "unset CAUR_FORGE_LFS skipped silently: $out"; fi

# 3. private recipe selected via positional arg with both unset
rc=0
out=$(run_caur_priv \
  CAUR_PACKAGES="$t/priv-packages" \
  CAUR_PRIVATE_RECIPES="$t/priv-recipes" \
  CAUR_KEY_FILE="$t/priv-key.asc" \
  -- priv-pkg 2>&1) || rc=$?
[ "$rc" -ne 0 ] || fail "positional private recipe with unset forge roots exited 0: $out"
grep -q 'CAUR_FORGE_GIT' <<<"$out" || fail "positional private recipe did not mention CAUR_FORGE_GIT: $out"

# 4. no private recipes: CAUR_FORGE_GIT and CAUR_FORGE_LFS are not required (stops at key check)
rc=0
out=$(run_caur_priv \
  CAUR_PACKAGES="$t/pub-packages" \
  CAUR_PRIVATE_RECIPES="$t/no-priv-recipes" 2>&1) || rc=$?
[ "$rc" -ne 0 ] || fail "missing key should exit non-zero: $out"
if grep -qE 'CAUR_FORGE_GIT|CAUR_FORGE_LFS' <<<"$out"; then fail "public-only run demanded forge roots: $out"; fi
grep -q 'CAUR_SOPS_FILE' <<<"$out" || fail "public-only run did not reach key check: $out"

# ── static invariants on caur-build.sh ─────────────────────────────────────────────────────────────────────────────────────────────
grep -qF 'ln -sf "$REPO_NAME.db.tar.zst.sig" "$STAGE/$REPO_NAME.db.sig"' "$script" || fail "invariant: canonical db symlink line missing"
grep -qF 'ln -sf "$REPO_NAME.files.tar.zst.sig" "$STAGE/$REPO_NAME.files.sig"' "$script" || fail "invariant: canonical files symlink line missing"
if grep -qE '\$REPO_NAME\.db\.tar\.\*|\$REPO_NAME\.files\.tar\.\*' "$script"; then fail "invariant: DB archives must not be globbed"; fi
grep -qF 'Server = file:///repo' "$script" || fail "invariant: Server = file:///repo missing"
grep -q 'pacman-key --lsign-key' "$script" || fail "invariant: pacman-key --lsign-key missing"
grep -qF 'pkg_srcdest="$SRCDEST/$p"' "$script" || fail "invariant: pkg_srcdest per-package line missing"
grep -q 'vcs_fingerprint' "$script" || fail "invariant: vcs_fingerprint missing"
grep -q 'vcs-rev' "$script" || fail "invariant: vcs-rev missing"
grep -qF -- '--setenv=REPO_NAME="$REPO_NAME"' "$script" || fail "invariant: REPO_NAME not passed into nspawn"

# ── a source download that stands still is ended, one that moves is not limited ──────────────────────────────────────────────────────
printf '%s\n' "DLAGENTS=('file::/usr/bin/curl -qgC - -o %o %u'" \
  "          'ftp::/usr/bin/curl -qgfC - --ftp-pasv --retry 3 -o %o %u'" \
  "          'http::/usr/bin/curl -qgb \"\" -fLC - --retry 3 -o %o %u'" \
  "          'https::/usr/bin/curl -qgb \"\" -fLC - --retry 3 -o %o %u'" \
  "          'rsync::/usr/bin/rsync --no-motd -z %u %o'" \
  "          'scp::/usr/bin/scp -C %u %o')" > "$t/makepkg.conf"
stall=$(sed -n '/^ *# STALL-BEGIN/,/^ *# STALL-END/p' "$script")
[ -n "$stall" ] || fail "the markers of the stall limit were not found in $script"
CAUR_MAKEPKG_CONF=$t/makepkg.conf bash -euc "$stall"
# shellcheck disable=SC1091 # the fixture just written
mapfile -t agents < <(. "$t/makepkg.conf" && printf '%s\n' "${DLAGENTS[@]}")
[ "${#agents[@]}" -eq 6 ] || fail "stall limit: the download agents are no longer six: ${agents[*]}"
for agent in "${agents[@]}"; do
  case $agent in
    *bin/curl*) [[ $agent == *" --speed-limit 1 --speed-time 900 %u" && $agent == *"bin/curl -q"* ]] || fail "stall limit: $agent" ;;
    rsync::*) [[ $agent == *"bin/rsync --timeout=900 "* ]] || fail "stall limit: $agent" ;;
  esac
done
printf 'DLAGENTS=()\n' > "$t/makepkg.conf"
if CAUR_MAKEPKG_CONF=$t/makepkg.conf bash -euc "$stall" 2>/dev/null; then fail "stall limit: a makepkg.conf without the agents passed"; fi
grep -qF 'lowSpeedLimit = 1\n\tlowSpeedTime = 900' "$script" || fail "invariant: the chroot's git stall limit is missing"

echo "caur-build repository-move, version, override and invariant tests passed"
