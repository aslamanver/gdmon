#!/bin/sh
# Builds GDMon for Linux with Docker, for Intel/AMD (x64) and ARM. Each is one file that
# needs nothing else. They are put in target/linux.
set -e
cd "$(dirname "$0")/.."
mkdir -p target/linux
docker run --rm -i -v "$PWD":/app:ro -v "$PWD/target/linux":/out -v gdmon-linux-build:/build -w /app \
    -e CARGO_TARGET_DIR=/build/target -e CARGO_HOME=/build/cargo rust:1-alpine sh -s <<'END'
set -e
apk add -q musl-dev zig
# zig is the C compiler for the kind of processor that this computer does not have.
mkdir -p /tools
printf '#!/bin/sh\nexec zig ar "$@"\n' > /tools/ar
for cpu in x86_64 aarch64; do
    target=$cpu-unknown-linux-musl
    rustup -q target add $target 2> /dev/null
    if [ $cpu != "$(uname -m)" ]; then
        printf '#!/bin/sh\nfor x do shift; case "$x" in --target=*|-m64) ;; *) set -- "$@" "$x";; esac; done\nexec zig cc -target %s-linux-musl -fno-sanitize=undefined "$@"\n' $cpu > /tools/cc
        chmod +x /tools/*
        name=$(echo $target | tr - _)
        export CC_$name=/tools/cc AR_$name=/tools/ar
        export CARGO_TARGET_$(echo $name | tr a-z A-Z)_LINKER=rust-lld
    fi
    cargo build --release --locked --bin gdmon --target $target
done
cp /build/target/x86_64-unknown-linux-musl/release/gdmon /out/gdmon-linux-x64
cp /build/target/aarch64-unknown-linux-musl/release/gdmon /out/gdmon-linux-arm64
END
ls -l target/linux
