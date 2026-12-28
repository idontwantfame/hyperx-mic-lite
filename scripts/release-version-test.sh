#!/usr/bin/env bash
# Tests scripts/release-version.sh and the push that follows it, against a throwaway remote.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
# Nothing from the user's own git setup, such as commit signing, may take part.
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid

fail() {
    echo "FAILED: $1" >&2
    exit 1
}

# A remote and a clone of it whose version is 1.4.2-SNAPSHOT.
new_repository() {
    git init --quiet --bare --initial-branch=master "$work/$1.git"
    git clone --quiet "$work/$1.git" "$work/$1" 2> /dev/null
    cd "$work/$1"
    git checkout --quiet -B master
    printf '[package]\nname = "hyperx-mic-lite"\nversion = "1.4.2-SNAPSHOT"\n' > Cargo.toml
    printf 'version = 4\n\n[[package]]\nname = "other"\nversion = "1.4.2-SNAPSHOT"\n\n[[package]]\nname = "hyperx-mic-lite"\nversion = "1.4.2-SNAPSHOT"\n' > Cargo.lock
    git add . && git commit --quiet -m "Start"
    git push --quiet origin master
}

release() { "$root/scripts/release-version.sh" "$@"; }

new_repository plan
head="$(git rev-parse HEAD)"
for expected in patch:1.4.3 minor:1.5.0 major:2.0.0; do
    planned="$(release plan "${expected%%:*}")"
    [[ "$planned" == "commit=$head"$'\n'"version=1.4.2"$'\n'"next_snapshot=${expected##*:}-SNAPSHOT" ]] \
        || fail "plan for ${expected%%:*}: $planned"
done
git tag v1.4.2
! release plan patch 2> /dev/null || fail "an existing tag must stop the release"

new_repository complete
release commit 1.4.2 1.4.3-SNAPSHOT
git push --quiet --atomic origin HEAD:master v1.4.2
git show v1.4.2:Cargo.toml | grep -qx 'version = "1.4.2"' || fail "tagged Cargo.toml"
[[ "$(git show v1.4.2:Cargo.lock | grep -c '1.4.2-SNAPSHOT')" == 1 ]] \
    || fail "only the app's own version may change in Cargo.lock"
git show origin/master:Cargo.toml | grep -qx 'version = "1.4.3-SNAPSHOT"' || fail "next snapshot"

new_repository mismatch
sed -i.bak 's/1\.4\.2-SNAPSHOT/1.4.1-SNAPSHOT/' Cargo.lock && rm Cargo.lock.bak
git commit --quiet -a -m "A lock file with another version"
! release commit 1.4.2 1.4.3-SNAPSHOT 2> /dev/null \
    || fail "a lock file that keeps its old version must stop the release"
[[ -z "$(git tag)" ]] || fail "a stopped release must not leave a tag"

new_repository moved
git clone --quiet "$work/moved.git" "$work/other"
git -C "$work/other" commit --quiet --allow-empty -m "Someone else's change"
git -C "$work/other" push --quiet origin HEAD:master
release commit 1.4.2 1.4.3-SNAPSHOT
! git push --quiet --atomic origin HEAD:master v1.4.2 2> /dev/null \
    || fail "a moved master must stop the push"
[[ -z "$(git ls-remote --tags origin)" ]] || fail "the tag must not be pushed on its own"

echo "Release script tests passed."
