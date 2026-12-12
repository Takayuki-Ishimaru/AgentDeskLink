#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
source ./build-helper.sh
mkdir -p build/ADLFixture.app/Contents/MacOS

# Contract tests (platform-independent logic plus the macOS-only unit tests that
# need no permission). Tests that need a real Mac session are #[ignore]d; run
# them explicitly with:  cargo test --locked --manifest-path rust/Cargo.toml -- --ignored
host_arch="$(uname -m)"
cargo test --locked --manifest-path rust/Cargo.toml --target-dir build/rust

adl_build_helper arm64 build/adl-macos-ax-helper build/rust
if [[ "$host_arch" != arm64 ]]; then adl_build_rust "$host_arch" build/rust; fi
codesign --force --sign - build/adl-macos-ax-helper

# Test application (stays Swift) and the synthetic business fixture.
swiftc -swift-version 5 -target arm64-apple-macos14.0 -O fixture/main.swift -o build/ADLFixture.app/Contents/MacOS/ADLFixture
cat > build/ADLFixture.app/Contents/Info.plist <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>local.agentdesklink.fixture</string><key>CFBundleExecutable</key><string>ADLFixture</string><key>CFBundleName</key><string>ADL Fixture</string><key>CFBundlePackageType</key><string>APPL</string><key>LSUIElement</key><true/></dict></plist>
PLIST
codesign --force --sign - build/ADLFixture.app

rm -rf build/ADLHuman.app
cp -R build/ADLFixture.app build/ADLHuman.app
/usr/libexec/PlistBuddy -c 'Set :CFBundleIdentifier local.agentdesklink.human' build/ADLHuman.app/Contents/Info.plist
codesign --force --sign - build/ADLHuman.app
swiftc -swift-version 5 -target arm64-apple-macos14.0 -O tools/monitor.swift -o build/adl-macos-monitor

# Runtime-only probe used by tools/interactive-smoke.mjs (never run by the contract tests).
adl_build_rust "$host_arch" build/rust adl-macos-recovery-probe
cp "build/rust/$(adl_rust_target "$host_arch")/release/adl-macos-recovery-probe" build/adl-macos-recovery-probe
codesign --force --sign - build/adl-macos-recovery-probe
