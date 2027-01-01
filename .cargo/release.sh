#!/bin/sh
# Releases the version in Cargo.toml. Needs gh, signed in.
#
#   .cargo/release.sh           pushes the tag, such as v0.1.1. GitHub then tests, builds
#                               and publishes it (.github/workflows/release.yml).
#   .cargo/release.sh upload    publishes the programs in target/dist, without GitHub's
#                               tests and builds.
set -e
cd "$(dirname "$0")/.."
stop() { echo "Not released: $*" >&2; exit 1; }
ask() {
    printf '%s [y/N] ' "$1"
    read -r answer || answer=
    case $answer in y | Y | yes) ;; *) stop "nothing was changed." ;; esac
}

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tag=v$version
commit=$(git rev-parse HEAD)
[ -z "$(git status --porcelain)" ] || stop "there are changes that are not committed."
git fetch -q origin main
[ "$commit" = "$(git rev-parse FETCH_HEAD)" ] || stop "this is not the same as main on GitHub. Push or pull first."
there=$(git ls-remote origin "refs/tags/$tag")
[ -z "$there" ] || stop "$tag is already on GitHub. Write a new version in Cargo.toml."

case ${1:-} in
'')
    # The newest tests must be of this code. Documentation alone is not tested again.
    run=$(gh run list --workflow release.yml --branch main --event push --limit 1 --json headSha,status,conclusion -q '.[] | .headSha + " " + .status + " " + .conclusion')
    tested=${run%% *} result=${run#* }
    git diff --quiet "${tested:-none}" "$commit" -- . ':!*.md' ':!LICENSE' 2> /dev/null || stop "GitHub has not tested this code yet."
    [ "$result" = "completed success" ] || stop "the tests on GitHub are not green ($result)."
    ask "Release $tag for everyone?"
    git tag -f -m "$tag" "$tag"
    git push origin "$tag"
    echo "GitHub now builds $tag and publishes it if all tests pass. To watch: gh run watch"
    ;;
upload)
    for name in linux-arm64 linux-x64 macos-arm64 macos-x64 windows-x64.exe; do
        file=target/dist/gdmon-$name
        [ -f "$file" ] || stop "$file is missing."
        # The program holds its version, so an old file is noticed.
        grep -qaF "$version" "$file" || stop "$file is not version $version. Build it again."
    done
    ask "Release $tag from target/dist for everyone?"
    (cd target/dist && shasum -a 256 gdmon-* > SHA256SUMS)
    gh release create "$tag" target/dist/* --target main --title "GDMon $version" --generate-notes
    ;;
*) stop "unknown: $1. Use it alone or with upload." ;;
esac
