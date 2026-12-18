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

# A freshly booted CI emulator is slow, and the launcher often hits an ANR
# ("Pixel Launcher isn't responding") that covers the app under test. Hide
# error dialogs, then wait until the launcher has had focus for a while,
# force-stopping whatever app an ANR dialog names (the launcher restarts).
# The test harness also taps "Wait" on any ANR dialog that shows up later.
sh_adb() { adb -s "$serial" shell "$@" 2>/dev/null | tr -d '\r' || true; }
sh_adb settings put global hide_error_dialogs 1 >/dev/null
sh_adb input keyevent KEYCODE_WAKEUP >/dev/null
sh_adb wm dismiss-keyguard >/dev/null
settle_deadline=$((SECONDS + ${AAT_E2E_SETTLE_SECS:-120}))
quiet=0
while ((SECONDS < settle_deadline && quiet < 3)); do
	focus=$(sh_adb dumpsys window | grep -m1 'mCurrentFocus' || true)
	if grep -qE 'Not Responding|Application Error' <<<"$focus"; then
		quiet=0
		pkg=$(sed -nE 's/.*(Not Responding|Application Error): ([A-Za-z0-9._]+).*/\2/p' <<<"$focus")
		echo "system dialog over the screen: $focus"
		if [[ -n "$pkg" && "$pkg" != com.android.systemui ]]; then
			sh_adb am force-stop "$pkg" >/dev/null
		fi
		sh_adb am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS >/dev/null
	elif grep -qi 'launcher' <<<"$focus"; then
		quiet=$((quiet + 1))
	else
		quiet=0
		sh_adb input keyevent KEYCODE_HOME >/dev/null
	fi
	sleep 5
done
sh_adb am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS >/dev/null
echo "emulator settled: $(sh_adb dumpsys window | grep -m1 mCurrentFocus)"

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
