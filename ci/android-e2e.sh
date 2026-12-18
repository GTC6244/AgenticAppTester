#!/usr/bin/env bash
# Runs the Android E2E suite against a booted emulator (CI: inside
# ReactiveCircus/android-emulator-runner). Expects ci/fetch-pinned.sh android
# to have filled $AAT_E2E_DEPS (default: target/e2e-deps).
set -euo pipefail

deps=${AAT_E2E_DEPS:-target/e2e-deps}
serial=${AAT_E2E_ANDROID_SERIAL:-emulator-5554}

adb -s "$serial" wait-for-device
until [[ "$(adb -s "$serial" shell getprop sys.boot_completed | tr -d '\r')" == 1 ]]; do sleep 2; done

export AAT_E2E=1 AAT_E2E_PLATFORM=android AAT_E2E_ANDROID_SERIAL="$serial"
export AAT_E2E_UIA2_SERVER_APK="$PWD/$deps/uia2-server.apk"
export AAT_E2E_UIA2_TEST_APK="$PWD/$deps/uia2-test.apk"
export AAT_E2E_AUT_APK="$PWD/$deps/ApiDemos-debug.apk"
# Emulators have no lock-screen PIN: set one, round-trip it, clear it.
export AAT_E2E_PIN_ROUNDTRIP=${AAT_E2E_PIN_ROUNDTRIP:-1}

cargo test --locked --features e2e --test e2e android -- --nocapture
