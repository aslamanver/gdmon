#!/bin/sh
# Builds GDMon.app for Macs with an Apple chip (arm64) and with an Intel processor (x64), and
# packs each for a release. They are put in target/mac. Needs Apple's command line tools: xcode-select --install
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
rm -rf target/mac/*
scripts/app-mac.sh target/aarch64-apple-darwin/release/gdmon target/mac/arm64
scripts/app-mac.sh target/x86_64-apple-darwin/release/gdmon target/mac/x64
scripts/sign-mac.sh target/mac/*/GDMon.app || echo "They work on this Mac, but cannot be released without the signature."
for cpu in arm64 x64; do
    # Without the Mac's extra files, which would break the signature.
    COPYFILE_DISABLE=1 tar -czf target/mac/gdmon-macos-$cpu.tar.gz -C target/mac/$cpu GDMon.app
done
ls -l target/mac
