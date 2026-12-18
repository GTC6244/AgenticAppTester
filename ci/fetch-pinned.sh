#!/usr/bin/env bash
# Downloads pinned dependencies into a directory and verifies their SHA-256.
# Usage:
#   ci/fetch-pinned.sh android <dest-dir>   # ApiDemos (the Android E2E app under test)
#   ci/fetch-pinned.sh uia2 <dest-dir>      # the pinned UiA2 helper APKs, for offline
#                                           # mode (android.server_apk / test_apk)
#   ci/fetch-pinned.sh ios <dest-dir>       # prebuilt WebDriverAgent simulator build
#   ci/fetch-pinned.sh uia2-hashes          # print the hashes of the UiA2 helper release
#                                           # named in src/transport/uia2_pin.env (bumping)
#
# The UiA2 helper version and hashes live in src/transport/uia2_pin.env, which
# the server compiles in; the server downloads and installs the helper itself,
# so the E2E run does not need this script for it.
#
# To bump ApiDemos or WDA: change the version here, run the script, and
# replace the hash with the one it reports.
set -euo pipefail

usage="usage: fetch-pinned.sh <android|uia2|ios> <dest-dir> | fetch-pinned.sh uia2-hashes"
platform=${1:?$usage}

# shellcheck source=../src/transport/uia2_pin.env
source "$(dirname "$0")/../src/transport/uia2_pin.env"
UIA2_URL="https://github.com/appium/appium-uiautomator2-server/releases/download/v$UIA2_VERSION"
APIDEMOS=v6.0.18
WDA=v16.15.3

if command -v sha256sum >/dev/null; then
	sha() { sha256sum "$1" | cut -d' ' -f1; }
else
	sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
fi

if [[ "$platform" == uia2-hashes ]]; then
	tmp=$(mktemp -d)
	trap 'rm -rf "$tmp"' EXIT
	curl -fsSL --retry 3 -o "$tmp/server.apk" "$UIA2_URL/appium-uiautomator2-server-v$UIA2_VERSION.apk"
	curl -fsSL --retry 3 -o "$tmp/test.apk" "$UIA2_URL/appium-uiautomator2-server-debug-androidTest.apk"
	echo "UIA2_VERSION=$UIA2_VERSION"
	echo "UIA2_SERVER_SHA256=$(sha "$tmp/server.apk")"
	echo "UIA2_TEST_SHA256=$(sha "$tmp/test.apk")"
	exit 0
fi

dest=${2:?$usage}

case "$platform" in
android)
	files=(
		"https://github.com/appium/android-apidemos/releases/download/$APIDEMOS/ApiDemos-debug.apk a9eecf37b26cd084855c530db81c2bb1b91f4c1b095a04f47aa7c20e2791f686 ApiDemos-debug.apk"
	)
	;;
uia2)
	files=(
		"$UIA2_URL/appium-uiautomator2-server-v$UIA2_VERSION.apk $UIA2_SERVER_SHA256 uia2-server.apk"
		"$UIA2_URL/appium-uiautomator2-server-debug-androidTest.apk $UIA2_TEST_SHA256 uia2-test.apk"
	)
	;;
ios)
	files=(
		"https://github.com/appium/WebDriverAgent/releases/download/$WDA/WebDriverAgentRunner-Build-Sim-arm64.zip 02f22b68338bd9c63b30626bb0c639f9e7d6fb260d3b9e30e72c3eb2dd710e1e WebDriverAgentRunner-Build-Sim-arm64.zip"
	)
	;;
*)
	echo "unknown platform: $platform" >&2
	exit 2
	;;
esac

mkdir -p "$dest"
for entry in "${files[@]}"; do
	read -r url want name <<<"$entry"
	out="$dest/$name"
	if [[ ! -f "$out" || "$(sha "$out")" != "$want" ]]; then
		curl -fsSL --retry 3 -o "$out" "$url"
	fi
	got=$(sha "$out")
	if [[ "$got" != "$want" ]]; then
		echo "SHA-256 mismatch for $url: got $got, want $want" >&2
		rm -f "$out"
		exit 1
	fi
	echo "ok $name ($got)"
done
