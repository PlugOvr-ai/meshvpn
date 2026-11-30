#!/bin/sh
# Builds the Rust core (libmeshvpn_mobile.a) for iPhones and the Simulator; run on a Mac
# before building in Xcode. Needs: rustup target add aarch64-apple-ios aarch64-apple-ios-sim
set -e
cd "$(dirname "$0")/../mobile"
export IPHONEOS_DEPLOYMENT_TARGET=16.0
for t in aarch64-apple-ios aarch64-apple-ios-sim; do
    cargo build --release --lib --target "$t"
done
