#!/bin/sh
# Signs GDMon.app with the Apple certificate of the team below, or checks that it is signed.
# It also works for a program alone:
#
#   scripts/sign-mac.sh FILE...
#   scripts/sign-mac.sh --check FILE...
#
# Without this, macOS takes every new version for another program, and asks again whether it
# may open folders such as Documents. It is not notarized, which needs a Developer ID.
set -e
team=4SA4FK552W
name=com.gdmon.cli
# By team and not by certificate, so that a renewed certificate is still the same program.
# Changing this, the team or the name makes macOS ask everyone again.
same="identifier \"$name\" and anchor apple generic and certificate leaf[subject.OU] = \"$team\""

check() {
    for file; do
        codesign --verify --strict -R="$same" "$file" 2> /dev/null &&
            codesign -d -r- "$file" 2> /dev/null | grep -qF "designated => $same" ||
            { echo "$file is not signed by team $team." >&2; exit 1; }
    done
}

# The valid certificate of the team, by its hash: its name holds an email address.
certificate() {
    for hash in $(security find-identity -v -p codesigning | awk '$2 ~ /^[0-9A-F]+$/ && length($2) == 40 { print $2 }'); do
        security find-certificate -a -Z -p | awk -v hash="$hash" '/^SHA-1 hash:/ { found = $3 == hash } found && /^-----BEGIN/, /^-----END/' |
            openssl x509 -noout -subject 2> /dev/null | grep -Eq "OU ?= ?$team" && { echo "$hash"; return; }
    done
    echo "There is no valid certificate of team $team in the Keychain." >&2
    return 1
}

[ "${1:-}" != --check ] || { shift; check "$@"; exit; }
[ $# -gt 0 ] || { echo "Usage: scripts/sign-mac.sh [--check] FILE..." >&2; exit 2; }
hash=$(certificate)
codesign --force --sign "$hash" --identifier "$name" --requirements "=designated => $same" "$@"
check "$@"
echo "Signed: $*"
