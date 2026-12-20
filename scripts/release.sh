#!/usr/bin/env bash
# Set the version, date the changelog, run the checks, commit, tag and push.
# The tag starts .github/workflows/release.yml, which prepares a draft release.
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

[ $# -eq 1 ] || die "usage: $0 <X.Y.Z>"
version=${1#v}
tag=v$version
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "expected a version like 0.2.0"
[ -t 0 ] || die "run this from a terminal: it asks before it pushes"

cd "$(git rev-parse --show-toplevel)"
[ "$(git branch --show-current)" = main ] || die "not on main"
[ -z "$(git status --porcelain)" ] || die "there are uncommitted changes"
git fetch --quiet --tags origin main
git merge-base --is-ancestor origin/main HEAD || die "origin/main has commits that are not here"

current=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
latest=$(git tag --list 'v*' | sed 's/^v//' | sort -V | tail -1)
newest=$(printf '%s\n' "$version" "$current" "$latest" | sort -V | tail -1)
[ "$version" = "$newest" ] || die "$version is older than $newest"
[ "$version" != "$latest" ] || die "$tag already exists"
awk '/^## /{inside = /^## Unreleased$/; next} inside && NF {found = 1} END {exit !found}' CHANGELOG.md ||
    die "CHANGELOG.md has nothing under '## Unreleased'"

# Until the commit is made, any failure or a "no" puts the files back.
trap 'git checkout --quiet HEAD -- Cargo.toml Cargo.lock CHANGELOG.md' EXIT
sed -i "0,/^version = \".*\"/s//version = \"$version\"/" Cargo.toml
sed -i "s/^## Unreleased$/## Unreleased\n\n## $version - $(date +%F)/" CHANGELOG.md
cargo fmt --all --check
cargo clippy --workspace --all-targets --quiet -- -D warnings
cargo test --workspace --quiet

git --no-pager diff
read -rp "Commit, tag and push $tag? [y/N] " answer
[[ $answer == [yY] ]] || die "cancelled"
git commit --quiet -m "chore: release $tag" Cargo.toml Cargo.lock CHANGELOG.md
trap - EXIT
git tag -s "$tag" -m "music-cat $tag"
git push --atomic origin main "$tag"
echo "The packages are being built. Then check and publish the draft:"
echo "https://github.com/AttilioGreco/music-cat/releases"
