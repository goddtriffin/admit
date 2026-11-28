#!/usr/bin/env bash
# Publishes stokehold if its version isn't on crates.io yet, then tags and releases it on GitHub.
# Idempotent: a version already published is skipped, so re-running (or CI on an unrelated push) changes nothing.
#
#   scripts/publish.sh          publish (CI does this on main, with trusted publishing: no tokens)
#   scripts/publish.sh check    for PRs: fail if files changed but the version is already published
set -euo pipefail
cd "$(dirname "$0")/.."
MODE="${1:-publish}"
NAME=stokehold
TAG_PREFIX=stokehold-v
UA="stokehold-publish (github.com/goddtriffin/stokehold)"

version=$(sed -nE 's/^version = "([^"]+)"/\1/p' Cargo.toml | head -1)
published() { curl -fsS -A "$UA" "https://crates.io/api/v1/crates/$NAME/$1" >/dev/null 2>&1; }

if [[ $MODE == check ]]; then
  base=$(git merge-base HEAD origin/main)
  if ! git diff --quiet "$base" HEAD -- . ':!.github' ':!scripts' ':!Makefile' ':!.gitignore' && published "$version"; then
    echo "::error::files changed but $NAME $version is already on crates.io: bump the version in Cargo.toml"
    exit 1
  fi
  exit 0
fi

if published "$version"; then
  echo "crate $NAME $version: already published"
else
  echo "crate $NAME $version: publishing"
  cargo publish --locked
fi
if ! git ls-remote --exit-code --tags origin "refs/tags/$TAG_PREFIX$version" >/dev/null; then
  gh release create "$TAG_PREFIX$version" --target "$(git rev-parse HEAD)" --latest=false \
    --title "$NAME $version" --generate-notes
fi
