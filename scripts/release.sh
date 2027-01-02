#!/bin/sh
# Releases the version in Cargo.toml. Needs gh, signed in.
set -e
cd "$(dirname "$0")/.."

usage() {
    cat <<'EOF'
Usage: scripts/release.sh [action]

  --tag       Push the tag of this version, such as v0.1.1. GitHub then tests, builds and
              publishes it, and updates Homebrew (.github/workflows/release.yml).
  --release   Publish the programs in target/dist from this computer.

Both wait until the tests on GitHub are green for this code, and refuse if they failed.
EOF
}
stop() { echo "Not released: $*" >&2; exit 1; }

# What is released must be what people see on GitHub.
check() {
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
    tag=v$version
    commit=$(git rev-parse HEAD)
    [ -z "$(git status --porcelain)" ] || stop "there are changes that are not committed."
    git fetch -q origin main
    [ "$commit" = "$(git rev-parse FETCH_HEAD)" ] || stop "this is not the same as main on GitHub. Push or pull first."
    there=$(git ls-remote origin "refs/tags/$tag")
    [ -z "$there" ] || stop "$tag is already on GitHub. Write a new version in Cargo.toml."
}

ask() {
    printf '%s [y/N] ' "$1"
    read -r answer || answer=
    case $answer in y | Y | yes) ;; *) stop "nothing was changed." ;; esac
}

# Wait for the tests of this code. Documentation alone is not tested again.
wait_for_tests() {
    missing=0 lost=0 told=
    while :; do
        run=$(gh run list --workflow release.yml --branch main --event push --limit 1 --json headSha,status,conclusion -q '.[] | .headSha + " " + .status + " " + .conclusion' 2> /dev/null) || {
            # The connection may be lost for a moment.
            lost=$((lost + 1))
            [ $lost -le 30 ] || stop "GitHub cannot be reached. Check the connection and 'gh auth status'."
            sleep 10
            continue
        }
        lost=0
        tested=${run%% *}
        if git diff --quiet "${tested:-none}" "$commit" -- . ':!*.md' ':!LICENSE' 2> /dev/null; then
            case ${run#* } in
                "completed success") return ;;
                completed*) stop "the tests on GitHub failed for this code." ;;
            esac
            [ -n "$told" ] || echo "Waiting for the tests on GitHub. To stop, press Ctrl+C: nothing is released then."
            told=yes
        else
            # Right after a push, it takes a moment until they start.
            missing=$((missing + 1))
            [ $missing -le 6 ] || stop "GitHub has not tested this code."
        fi
        sleep 10
    done
}

case ${1:-} in
--tag)
    check
    secrets=$(gh secret list --json name -q '.[].name') || stop "GitHub cannot be reached. Check the connection and 'gh auth status'."
    for name in GOOGLE_CREDENTIALS CERTIFICATE CERTIFICATE_PASSWORD; do
        echo "$secrets" | grep -qx "$name" || stop "the repository secret $name is missing on GitHub."
    done
    ask "Release $tag for everyone?"
    wait_for_tests
    git tag -f -m "$tag" "$tag" "$commit"
    git push -q origin "refs/tags/$tag"
    echo "$tag is on GitHub, which now builds it and publishes it if all tests pass:"
    echo "https://github.com/aslamanver/gdmon/actions"
    ;;
--release)
    check
    unpacked=$(mktemp -d)
    trap 'rm -rf "$unpacked"' EXIT
    for name in linux-arm64 linux-x64 macos-arm64.tar.gz macos-x64.tar.gz windows-x64.exe; do
        file=target/dist/gdmon-$name
        [ -f "$file" ] || stop "$file is missing."
        case $name in
            macos-*)
                mkdir "$unpacked/$name"
                tar -xzf "$file" -C "$unpacked/$name"
                scripts/sign-mac.sh --check "$unpacked/$name/GDMon.app" || stop "scripts/build-mac.sh has to sign the Mac app first."
                file=$unpacked/$name/GDMon.app/Contents/MacOS/gdmon ;;
        esac
        # The program holds its version, so an old file is noticed.
        grep -qaF "$version" "$file" || stop "$file is not version $version. Build it again."
    done
    ask "Release $tag from target/dist for everyone?"
    wait_for_tests
    (cd target/dist && shasum -a 256 gdmon-* > SHA256SUMS)
    gh release create "$tag" target/dist/gdmon-* target/dist/SHA256SUMS --target "$commit" --title "GDMon $version" --generate-notes
    ;;
*) usage >&2; exit 2 ;;
esac
