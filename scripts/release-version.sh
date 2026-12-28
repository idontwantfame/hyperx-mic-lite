#!/usr/bin/env bash
# Version steps of the release workflow, kept here so they can be tested without a release.
#
# Usage: scripts/release-version.sh plan <patch|minor|major>
#          Print the commit, the version it is released as and the snapshot that follows.
#        scripts/release-version.sh commit <version> <next-snapshot>
#          Commit and tag the release, then commit the start of the next snapshot.
set -euo pipefail

usage() {
    echo "Usage: $0 plan <patch|minor|major> | commit <version> <next-snapshot>" >&2
    exit 2
}

current_version() {
    sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1
}

plan() {
    local snapshot major minor patch next
    snapshot="$(current_version)"
    if [[ ! "$snapshot" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)-SNAPSHOT$ ]]; then
        echo "Cargo.toml version '$snapshot' is not a snapshot such as 1.1.2-SNAPSHOT." >&2
        exit 1
    fi
    major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}" patch="${BASH_REMATCH[3]}"
    case "$1" in
        patch) next="$major.$minor.$((patch + 1))" ;;
        minor) next="$major.$((minor + 1)).0" ;;
        major) next="$((major + 1)).0.0" ;;
        *) usage ;;
    esac
    if git rev-parse --quiet --verify "refs/tags/v$major.$minor.$patch" > /dev/null; then
        echo "Tag v$major.$minor.$patch already exists." >&2
        exit 1
    fi
    echo "commit=$(git rev-parse HEAD)"
    echo "version=$major.$minor.$patch"
    echo "next_snapshot=$next-SNAPSHOT"
}

# Change the package version in Cargo.toml and Cargo.lock, and nothing else in either.
set_version() {
    local current="$1" next="$2"
    awk -v old="version = \"$current\"" -v new="version = \"$next\"" '
        !done && $0 == old { print new; done = 1; next } { print }
    ' Cargo.toml > Cargo.toml.new
    awk -v old="version = \"$current\"" -v new="version = \"$next\"" '
        $0 == "name = \"hyperx-mic-lite\"" { own = 1 }
        own && $0 == old { print new; own = 0; next } { print }
    ' Cargo.lock > Cargo.lock.new
    mv Cargo.toml.new Cargo.toml
    mv Cargo.lock.new Cargo.lock
    git add Cargo.toml Cargo.lock
    if [[ "$(git diff --cached --numstat)" != $'1\t1\tCargo.lock\n1\t1\tCargo.toml' ]]; then
        echo "Expected one changed line in Cargo.toml and one in Cargo.lock." >&2
        exit 1
    fi
}

commit() {
    local version="$1" next_snapshot="$2"
    set_version "$(current_version)" "$version"
    git commit --quiet -m "Release v$version"
    git tag -a "v$version" -m "Release v$version"
    set_version "$version" "$next_snapshot"
    git commit --quiet -m "Start v$next_snapshot"
}

case "${1:-}" in
    plan) [[ $# -eq 2 ]] || usage; plan "$2" ;;
    commit) [[ $# -eq 3 ]] || usage; commit "$2" "$3" ;;
    *) usage ;;
esac
