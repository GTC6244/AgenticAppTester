#!/usr/bin/env bash
# Runs the Android E2E suite against a booted emulator (CI: inside
# ReactiveCircus/android-emulator-runner). Expects ci/fetch-pinned.sh android
# to have filled $AAT_E2E_DEPS (default: target/e2e-deps) with ApiDemos. The
# UiA2 helper is not passed in: start_session downloads (into the cache) and
# installs the pinned release. To test offline mode instead, set
# AAT_E2E_UIA2_SERVER_APK / AAT_E2E_UIA2_TEST_APK (ci/fetch-pinned.sh uia2).
set -euo pipefail

deps=${AAT_E2E_DEPS:-target/e2e-deps}
serial=${AAT_E2E_ANDROID_SERIAL:-emulator-5554}

boot_timeout=${AAT_E2E_BOOT_TIMEOUT_SECS:-300}
deadline=$((SECONDS + boot_timeout))
adb -s "$serial" wait-for-device
until [[ "$(adb -s "$serial" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" == 1 ]]; do
	if ((SECONDS >= deadline)); then
		echo "$serial did not finish booting within ${boot_timeout}s" >&2
		exit 1
	fi
	sleep 2
done

export AAT_E2E=1 AAT_E2E_PLATFORM=android AAT_E2E_ANDROID_SERIAL="$serial"
export AAT_E2E_AUT_APK="$PWD/$deps/ApiDemos-debug.apk"
# Emulators have no lock-screen PIN: set one, round-trip it, clear it. On a
# real device that is opt-in (it changes lock settings), so default it off.
if [[ "$serial" == emulator-* ]]; then
	export AAT_E2E_PIN_ROUNDTRIP=${AAT_E2E_PIN_ROUNDTRIP:-1}
else
	export AAT_E2E_PIN_ROUNDTRIP=${AAT_E2E_PIN_ROUNDTRIP:-0}
fi

cargo test --locked --features e2e --test e2e android -- --nocapture
