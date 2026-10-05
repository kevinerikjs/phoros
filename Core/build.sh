#!/bin/bash
# Builds the Rust core for every Apple target and packages PhorosCore.xcframework.
# Consumers of the Swift package never run this: the XCFramework is what ships.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$HERE/phoros-core"
OUT="$HERE/build"
rm -rf "$OUT"; mkdir -p "$OUT/macos" "$OUT/ios" "$OUT/sim" "$OUT/tvos" "$OUT/tvsim"
cd "$CRATE"
# Deployment targets match the Swift package (macOS 12, iOS 15, tvOS 15): the Swift objects some
# crates carry are otherwise stamped with the SDK version and warn at every link.
export MACOSX_DEPLOYMENT_TARGET=12.0 IPHONEOS_DEPLOYMENT_TARGET=15.0 TVOS_DEPLOYMENT_TARGET=15.0
for t in aarch64-apple-darwin x86_64-apple-darwin aarch64-apple-ios aarch64-apple-ios-sim; do
  cargo build --release --target "$t" 2>&1 | grep -E 'error|Finished' | tail -1
done
# tvOS is a tier 3 Rust target: no prebuilt std, so it needs a nightly toolchain with rust-src
# and builds std itself. PHOROS_TVOS_TOOLCHAIN overrides the toolchain name (default nightly),
# PHOROS_TVOS_RUSTUP_HOME points at a rustup install that holds it when it is not the default.
TV="${PHOROS_TVOS_TOOLCHAIN:-nightly}"
for t in aarch64-apple-tvos aarch64-apple-tvos-sim; do
  RUSTUP_HOME="${PHOROS_TVOS_RUSTUP_HOME:-${RUSTUP_HOME:-$HOME/.rustup}}" cargo "+$TV" build -Zbuild-std=std,panic_unwind --release --target "$t" 2>&1 | grep -E 'error|Finished' | tail -1
done
lipo -create "target/aarch64-apple-darwin/release/libphoros_core.a" "target/x86_64-apple-darwin/release/libphoros_core.a" -output "$OUT/macos/libphoros_core.a"
cp "target/aarch64-apple-ios/release/libphoros_core.a" "$OUT/ios/libphoros_core.a"
cp "target/aarch64-apple-ios-sim/release/libphoros_core.a" "$OUT/sim/libphoros_core.a"
cp "target/aarch64-apple-tvos/release/libphoros_core.a" "$OUT/tvos/libphoros_core.a"
cp "target/aarch64-apple-tvos-sim/release/libphoros_core.a" "$OUT/tvsim/libphoros_core.a"
xcodebuild -create-xcframework \
  -library "$OUT/macos/libphoros_core.a" -headers "$HERE/include" \
  -library "$OUT/ios/libphoros_core.a" -headers "$HERE/include" \
  -library "$OUT/sim/libphoros_core.a" -headers "$HERE/include" \
  -library "$OUT/tvos/libphoros_core.a" -headers "$HERE/include" \
  -library "$OUT/tvsim/libphoros_core.a" -headers "$HERE/include" \
  -output "$OUT/PhorosCore.xcframework" | tail -1
du -sh "$OUT/PhorosCore.xcframework"
# The release artifact: a zip of the framework and its SwiftPM checksum, for Package.swift.
(cd "$OUT" && rm -f PhorosCore.xcframework.zip && ditto -c -k --keepParent PhorosCore.xcframework PhorosCore.xcframework.zip)
(cd "$HERE/.." && swift package compute-checksum "$OUT/PhorosCore.xcframework.zip")
