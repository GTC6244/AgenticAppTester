#!/usr/bin/env bash
# Downloads the pinned E2E dependencies into a directory and verifies their
# SHA-256. Usage: ci/fetch-pinned.sh <android|ios> <dest-dir>
#
# Android: appium-uiautomator2-server (issue #3, auto-install, has not landed,
# so the APKs are pinned here) and the Appium ApiDemos app (the AUT).
# iOS: the prebuilt, unsigned WebDriverAgent simulator build.
#
# To bump a version: change the URL, run the script, and replace the hash
# with the one it reports.
set -euo pipefail

platform=${1:?usage: fetch-pinned.sh <android|ios> <dest-dir>}
dest=${2:?usage: fetch-pinned.sh <android|ios> <dest-dir>}

UIA2=v10.6.6
APIDEMOS=v6.0.18
WDA=v16.15.3

case "$platform" in
android)
	files=(
		"https://github.com/appium/appium-uiautomator2-server/releases/download/$UIA2/appium-uiautomator2-server-$UIA2.apk 8ff760a2a86b487f53090fbdcd5b0360e67d02bb811887d527a9557b0d59c80d uia2-server.apk"
		"https://github.com/appium/appium-uiautomator2-server/releases/download/$UIA2/appium-uiautomator2-server-debug-androidTest.apk e6f729287d72351388fd66597c35b69988b9091a7011954bf92a55d416cb1e1c uia2-test.apk"
		"https://github.com/appium/android-apidemos/releases/download/$APIDEMOS/ApiDemos-debug.apk a9eecf37b26cd084855c530db81c2bb1b91f4c1b095a04f47aa7c20e2791f686 ApiDemos-debug.apk"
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

if command -v sha256sum >/dev/null; then
	sha() { sha256sum "$1" | cut -d' ' -f1; }
else
	sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
fi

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
