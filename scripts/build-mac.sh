#!/bin/sh
# Builds GDMon for Macs with an Apple chip (arm64) and with an Intel processor (x64). They
# are put in target/mac. Needs Apple's command line tools: xcode-select --install
set -e
cd "$(dirname "$0")/.."
targets="aarch64-apple-darwin x86_64-apple-darwin"
if ! command -v rustup > /dev/null; then
    # Rust without rustup, such as from Homebrew, only builds for this kind of Mac. So this
    # uses a Rust of its own, which is gone when the target folder is deleted.
    export RUSTUP_HOME="$PWD/target/rust/rustup" CARGO_HOME="$PWD/target/rust/cargo"
    export PATH="$CARGO_HOME/bin:$PATH"
    [ -x "$CARGO_HOME/bin/rustup" ] ||
        curl --proto '=https' --tlsv1.2 -fsS https://sh.rustup.rs | sh -s -- -y -q --no-modify-path --profile minimal
fi
rustup -q target add $targets
export MACOSX_DEPLOYMENT_TARGET=11.0
mkdir -p target/mac
for target in $targets; do
    cargo build --release --locked --bin gdmon --target $target
done
# macOS may refuse to start a program that was copied over an older one.
rm -f target/mac/gdmon-macos-*
cp target/aarch64-apple-darwin/release/gdmon target/mac/gdmon-macos-arm64
cp target/x86_64-apple-darwin/release/gdmon target/mac/gdmon-macos-x64
scripts/sign-mac.sh target/mac/gdmon-macos-* || echo "They work on this Mac, but cannot be released without the signature."
ls -l target/mac
