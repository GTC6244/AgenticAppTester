# Agentic serving App tester

`agentic-app-tester` is an MCP server (stdio, Rust, [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk))
that lets an agent drive native mobile apps through each platform's own UI-automation framework, instead of
guessing from screenshots. It reads the real UI hierarchy, finds elements, taps, types and swipes, and it can
unlock the device's secure lock screen with a PIN, on both Android and iOS, through one `unlock_device` tool.

There is no test language and no code generation. The server only exposes the framework primitives as tools.

## Architecture

```text
agent ──MCP/stdio──▶ agentic-app-tester
                       │
                       ├─ transport   per-device host port ─▶ adb forward / iproxy ─▶ on-device helper
                       │                Android: 127.0.0.1:82xx ─▶ device:6790  UiA2 helper
                       │                iOS:     127.0.0.1:81xx ─▶ device:8100  WebDriverAgent
                       ├─ helper      W3C/JSONWP HTTP client + typed error model (transport vs app)
                       ├─ driver      DeviceDriver trait: AndroidUiA2Driver, IosWdaDriver
                       ├─ uitree      XML page source ─▶ compact annotated outline
                       ├─ unlock      PinUnlocker trait: AdbPinUnlocker, Esp32PinUnlocker (bt-kbd)
                       ├─ flutter     optional: Dart VM service (debug builds) ─▶ widget tree, keys, frame idle
                       │                Android: 127.0.0.1:83xx ─adb forward─▶ device:<VM service port>
                       └─ mcp         tool definitions
                                         │
                       helper ─▶ UiAutomator / XCUITest ─▶ app under test (AUT)
```

| Module | Path | Role |
|---|---|---|
| `runner` | `src/runner.rs` | `CommandRunner` trait (real: `tokio::process`; fake in tests). Commands carrying a PIN are marked sensitive and redacted. |
| `transport` | `src/transport/` | adb wrapper, UiA2 helper provisioning (`provision.rs`: pinned download, cache, install), `PortAllocator` (Android 8200–8299, iOS 8100–8199; every port is leased across processes), forward setup/teardown, launching the helper when `/status` does not answer. |
| `lease` | `src/lease.rs` | Cross-process device and host-port leases (advisory file locks), holder records, stale-lease cleanup. |
| `helper` | `src/helper.rs` | HTTP client against a base URL; returns `value` and classifies errors. |
| `driver` | `src/driver/` | `DeviceDriver` trait and the route mapping for UiA2 and WDA. |
| `uitree` | `src/uitree.rs` | Parses UiA2/WDA XML into a compact outline; local filtering. |
| `unlock` | `src/unlock/` | `PinUnlocker` trait; adb key-event sequence and ESP32 keyboard. |
| `flutter` | `src/flutter/` | Optional Flutter layer: VM service URI discovery (logcat / syslog), WebSocket JSON-RPC client, inspector widget tree, `flutter_*` finders, frame-based idle waits. See [Flutter apps](#flutter-apps). |
| `engine` | `src/engine.rs` | One session per device: device lease, port, helper client, driver, unlocker, Flutter context. |
| `mcp` | `src/mcp.rs` | rmcp tool router; shapes results and errors. |

## Setup

Build:

```sh
cargo build --release
# binary: target/release/agentic-app-tester
```

Register it with your MCP client, e.g. Claude Code:

```sh
claude mcp add app-tester -- /path/to/agentic-app-tester --config ~/.config/agentic-app-tester/config.toml
```

### Android: the UiA2 helper

On Android the on-device helper is the **UiA2 helper**: two APKs, `io.appium.uiautomator2.server` and its
instrumentation package `io.appium.uiautomator2.server.test` (built by the upstream UiAutomator2 server project,
see [Credits](#credits)).

1. Install `adb` (Android platform-tools) and enable USB debugging on the device (or use an emulator).
2. That's it: `start_session` installs the helper itself. Before using the helper (even one that is already
   running, so an old copy left by another tool is not reused), it checks the installed helper (`dumpsys package io.appium.uiautomator2.server` → `versionName`, plus the test package)
   and, if either package is missing or the version is not the pinned one, uninstalls **both** and installs the
   pinned pair with `adb install -r -t` (with `launch_helper=false` the helper is left alone). The two APKs are signed together, so they are always replaced as a
   pair. When the pinned version is already installed, nothing is installed. `list_devices` reports
   `helper: {installed, test_installed, pinned, up_to_date}` for every connected Android device.
3. It then forwards a host port (8200+) to device port 6790 and launches:

   ```sh
   adb shell am instrument -w -e disableAnalytics true \
     io.appium.uiautomator2.server.test/androidx.test.runner.AndroidJUnitRunner
   ```

   Only one UiAutomation client can run at a time. Stop any other test framework that is using the device.

**Pinned version: 10.6.6.** The version and the SHA-256 of both APKs live in one file,
[`src/transport/uia2_pin.env`](src/transport/uia2_pin.env). The server compiles it in, and
`ci/fetch-pinned.sh` sources it, so they cannot drift. The APKs are downloaded once from the upstream release
(`v<version>`) into `~/.cache/agentic-app-tester/uia2/<version>/` (`$XDG_CACHE_HOME` is honoured;
`android.helper_cache_dir` overrides it), verified, and reused offline afterwards. A file whose hash does not
match is refused (`helper_checksum_mismatch`) and never installed. The version directory is created
owner-only, and one that other users can write to is refused; without `XDG_CACHE_HOME` or `HOME` there is no
shared temp-dir fallback (set `helper_cache_dir`). Downloads go to a uniquely named temporary file that is
renamed into place, so concurrent servers and sessions share the cache safely, and are capped at 64 MiB.

**Bumping the pinned version:** set `UIA2_VERSION` in `src/transport/uia2_pin.env`, run
`ci/fetch-pinned.sh uia2-hashes`, paste the two hashes it prints into the same file, then run the Android E2E
suite. Upstream publishes no checksums, so the hashes are ours. Check that the driver's routes still work
with the new release. To use another release without rebuilding, set `android.helper_version` together with
`helper_server_sha256` and `helper_test_sha256` in the config.

**Offline mode:** set both `android.server_apk` and `android.test_apk` to local APKs (for example from
`ci/fetch-pinned.sh uia2 <dir>`), and nothing is downloaded. If their hashes match the pin, the version policy
above applies. Otherwise they are treated as a custom build and installed only when the helper is missing.
`android.helper_auto_install = false` turns installing off completely; a missing helper is then an error.

**OEM install settings.** Install failures are `transport` errors (`helper_install_failed`) whose hint names
the fix:

- **Xiaomi (MIUI/HyperOS):** in Developer options, enable **Install via USB** (needs a Mi account sign-in,
  sometimes a SIM) and **USB debugging (Security settings)**. This one-time setup is still needed. MIUI then
  shows an on-device confirmation for each `adb install`, and the per-app "always allow" does not survive an
  uninstall. So replacing the helper (which uninstalls both packages first) prompts again, once per APK. An
  untapped prompt fails the install after about 14 s with `INSTALL_FAILED_USER_RESTRICTED: Install canceled by
  user` (seen on MIUI, API 31). The tool taps these prompts for you; see below.
- **OPPO/realme/OnePlus (ColorOS):** disable **Permission monitoring** and enable **Install via USB**.
  **vivo:** enable **Install via USB**.
- **Play Protect / package verification** (`INSTALL_FAILED_VERIFICATION_*`): approve the prompt, or turn off
  **Verify apps over USB** (`adb shell settings put global verifier_verify_adb_installs 0`).
- **`INSTALL_FAILED_UPDATE_INCOMPATIBLE`:** a copy signed with a different key (e.g. a local build) is
  installed and could not be removed. Uninstall both packages by hand, then retry.

**Install prompts are accepted automatically** (`android.auto_accept_install_prompts`, on by default), so
replacing the helper needs nobody at the phone. The scope is narrow:

- It runs only while the tool's own `adb install` of a hash-verified UiA2 helper APK is in progress, and stops
  when that command returns.
- It reads the screen with Android's built-in `uiautomator dump`. It acts only when everything on screen
  belongs to one known installer package (`com.miui.securitycenter`, `com.android.packageinstaller`,
  `com.google.android.packageinstaller`, and the ColorOS/OPPO/vivo security centers), so no other app's
  window (an overlay, split screen) is showing. That dialog must also show the helper package being installed
  (`io.appium.uiautomator2.server` or `…server.test`) as a text of its own; a label or sentence that merely
  contains the name does not count. A dialog for any other app is never touched. Installers that show only an
  app label, not the package name, are therefore not accepted automatically.
- It taps only an *enabled* button inside the dialog window whose text is in `android.install_prompt_buttons`
  (default: Install, Continue installation, Install anyway, Continue, Allow, and their Chinese equivalents;
  case-insensitive; a countdown suffix such as `(5)` is ignored). Two consecutive screen reads must agree on
  the button before it is tapped, fresh reads are needed after each tap, and at most 4 taps are made per APK,
  so a dialog that is going away is not tapped again. It keeps polling through countdowns and multi-step
  dialogs. Every tap is logged with the button text and coordinates. It never ticks "Remember my choice".
- On a phone in another language, the dialog's buttons may match none of the texts. The tool then logs the
  texts it saw, and the install error's hint lists them: add the positive one to `install_prompt_buttons`.
- If an install is needed while the phone is locked, the tool first unlocks it with the device's configured
  `pin` (`[devices."<serial>"]`), using the same steps as `unlock_device`. Otherwise it just wakes the screen.
  If the phone is locked and has no PIN, the install fails as before, and the hint says to configure one.

To turn it off, set `auto_accept_install_prompts = false`. The tool then never reads or touches the screen
during installs, and the prompts must be tapped by hand.

### iOS: WebDriverAgent

On macOS, `start_session` builds, signs, installs and launches WDA for you: see
[WebDriverAgent provisioning](#webdriveragent-provisioning). To manage WDA yourself, set
`ios.wda.provisioner = "none"` (or set `ios.wda_launch_command`):

1. Clone [WebDriverAgent](https://github.com/appium/WebDriverAgent) (v16.x), open `WebDriverAgent.xcodeproj`, set
   your team and a unique bundle id for `WebDriverAgentRunner`, then build for testing:

   ```sh
   xcodebuild -project WebDriverAgent.xcodeproj -scheme WebDriverAgentRunner \
     -destination 'id=<UDID>' -derivedDataPath /tmp/wda build-for-testing
   ```

   On the phone, trust the developer certificate (Settings > General > VPN & Device Management).
2. Launch WDA in any of these ways, or set `ios.wda_launch_command` so `start_session` launches it for you:
   - `xcodebuild … -scheme WebDriverAgentRunner -destination 'id=<UDID>' test-without-building`
   - go-ios: `ios runwda --udid=<UDID>`
   - pymobiledevice3: `pymobiledevice3 developer dvt launch <WDA bundle id>`
3. Port forwarding defaults to `iproxy <host_port>:8100 -u <UDID>` (from libimobiledevice). Other options:

   ```toml
   forward_command = ["ios", "forward", "{host_port}", "{device_port}", "--udid={udid}"]           # go-ios
   forward_command = ["pymobiledevice3", "usbmux", "forward", "--serial", "{udid}", "{host_port}", "{device_port}"]
   forward_command = []   # simulator: WDA already listens on the host (host port defaults to wda_device_port)
   ```

### iOS PIN entry: ESP32 Bluetooth keyboard

XCUITest cannot type on the iOS passcode screen. A paired Bluetooth HID keyboard can. Use the
[ESP32-BT-Keyboard](https://github.com/GTC6244/ESP32-BT-Keyboard) firmware and its `bt-kbd` host driver. Both
already work, and this project does not modify them.

1. Flash the firmware, plug the ESP32 into the host over USB, and install `bt-kbd`
   (`cargo install --path cli` in that repository).
2. Pair the iPhone with the keyboard in Settings > Bluetooth. `bt-kbd --port <serial> status` should print
   `connected`.
3. Set `ios.bt_kbd` (the binary path) and the serial port, either `ios.bt_kbd_port` or a per-device
   `bt_kbd_port` when you have one board per phone.

`unlock_device` on iOS runs:

```text
bt-kbd [--port P] status                   # must be "connected"
bt-kbd [--port P] key esc                  # wake (ios.unlock_wake_key; or WDA /wda/unlock if ios.wake = "wda_unlock")
                                           #   wait ios.unlock_settle_ms (1500)
bt-kbd [--port P] key a                    # bring up the passcode entry (ios.unlock_prompt_key)
                                           #   wait ios.unlock_settle_ms
bt-kbd [--port P] key backspace            # alphanumeric passcodes only: drop the prompt key
bt-kbd [--port P] --timeout T type -       # once per character, that character on stdin,
                                           #   ios.unlock_key_delay_ms (200) apart
bt-kbd [--port P] key enter                # only if the passcode does not submit itself
bt-kbd [--port P] shortcut home            # only if the phone is still locked afterwards (Cmd+H)
```

On a real iPhone, typing the PIN straight after the wake key lost the first digit (5 of 6 dots), and pressing
space on the awake lock screen followed by backspaces opened the lock-screen Camera. So before the passcode entry
is up the server only sends Escape or a lowercase letter (other wake / prompt keys are refused, digits too: one
would become part of the passcode if the entry were already up), and a numeric passcode field simply ignores the
letter. For alphanumeric passcodes one backspace per letter key sent clears it again. If the phone is still locked afterwards, Cmd+H returns to the
lock screen from Camera or any other lock-screen app.

A 4- or 6-digit numeric passcode submits itself on the last digit, so no Return is pressed (after the unlock it
would go to the foreground app). Alphanumeric passcodes (`alphanumeric = true`) and numeric codes of other lengths
get Return; set `alphanumeric = true` for a custom numeric code of 4 or 6 digits too. After typing, the server
waits `ios.unlock_step_delay_ms`, then checks the lock state for up to `ios.unlock_verify_timeout_secs` (5).

The PIN goes over stdin, never in argv. Lock state is read from WDA `/wda/locked` before and after unlocking.
So on iOS `unlock_device` needs a session (`start_session` works on a locked phone). Without one it refuses with
`no_session`, rather than typing the passcode blind into whatever app might have focus. `unlock_device` and the
automatic unlock share the failed-attempt guard described under "Locked phones are unlocked" in
[iOS: WebDriverAgent](#ios-webdriveragent):
one passcode entry at a time per device, and none after a recent failure.

On Android, `unlock_device` uses adb with a short delay between steps, because typing too fast drops digits:
`dumpsys window` (to check lock state) → `input keyevent KEYCODE_WAKEUP` → `wm dismiss-keyguard` →
`input text <pin>` → `input keyevent KEYCODE_ENTER` → `dumpsys window` (to verify).

## WebDriverAgent provisioning

When the forwarded `/status` does not answer, `start_session` builds, signs, installs and launches WebDriverAgent
(WDA). It then waits up to `launch_timeout_secs` for WDA to come up. WDA runs as a child of the server and is recorded
in the device lease, so if the server crashes, the next server stops it. The child's last 200 output lines are kept,
and an error includes the tail.

The goal is **one-time setup, then unattended**: after the [checklist](#one-time-setup-then-unattended) below, no
session needs a human.

- `provisioner = "auto"` (the default) uses `xcodebuild` on macOS, unless you set `ios.wda_launch_command`.
- `"none"` keeps the manual behaviour: `ios.wda_launch_command`, or a WDA you started yourself.
- `"go_ios"` is opt-in.

WDA itself comes from the [appium/WebDriverAgent](https://github.com/appium/WebDriverAgent) releases (pinned:
v16.15.3). The source is downloaded once into the cache and checked against a pinned SHA-256, unless you point
`project_dir` at a checkout of your own.

| Backend | How | Needs |
|---|---|---|
| `xcodebuild` (macOS) | `xcodebuild build-for-testing` once, then `xcodebuild test-without-building -xctestrun … -destination id=<UDID>` | Xcode signed in to your Apple account (Xcode > Settings > Accounts), `team_id`, `bundle_id` |
| `go_ios` (macOS, Linux, Windows) | `ios ui install wda` (signs with your P12 and profile), then `ios runwda` | [go-ios](https://github.com/danielpaulus/go-ios) ≥ 1.3, `bundle_id`, `p12_path`, `mobileprovision_path`, and the tunnel agent on iOS 17+ |

```toml
[ios.wda]
provisioner = "auto"                  # default: "xcodebuild" on macOS unless wda_launch_command is set; or "none" / "go_ios"
team_id = "A1B2C3D4E5"                # the team ID: the certificate's OU, not the ID in its name (see "Team ID" below)
bundle_id = "com.yourname.WebDriverAgentRunner"   # unique to you; the runner app is <bundle_id>.xctrunner
allow_provisioning_updates = false    # true: xcodebuild may create profiles and register the device
# code_sign_identity = "Apple Development"
# version = "v16.15.3"                # WDA release to download
# source_sha256 = "…"                 # default: pinned hash for the pinned version; "" skips the check
# project_dir = "/path/WebDriverAgent"  # use your own checkout instead of downloading
# cache_dir = "/path"                 # default: ~/Library/Caches/agentic-app-tester/wda ($XDG_CACHE_HOME, ~/.cache)
# build_timeout_secs = 1800
# renew_profile_days = 2              # re-sign a cached build whose profile expires within this many days
# launch_timeout_secs = 180
# keychain_path = "/path/ci.keychain-db"   # unlocked before each build (CI)
# keychain_password_env = "AAT_KEYCHAIN_PASSWORD"
# go_ios = "ios"
# p12_path = "/path/dev.p12"          # go_ios only
# p12_password_env = "AAT_WDA_P12_PASSWORD"
# mobileprovision_path = "/path/wda.mobileprovision"
# wda_path = "/path/WebDriverAgentRunner-Runner.zip"   # go_ios: WDA build to sign (default: go-ios downloads one)
# sim_prebuilt_zip = "/path/WebDriverAgentRunner-Build-Sim-arm64.zip"
```

**Builds are cached.** The `xcodebuild` backend builds once per (WDA version, team ID, bundle ID, Xcode version)
and device, under `<cache_dir>/derived/`. Later sessions only run `test-without-building`, so they don't rebuild.
After upgrading Xcode or changing the team or bundle ID, it builds again. The `go_ios` backend installs WDA only
when `ios apps` does not list `<bundle_id>.xctrunner`. To force a rebuild, delete the cache directory.

**Nothing expires on you.**

- Before reusing a build, the server reads the `ExpirationDate` of its embedded profile. If the profile expires
  within `renew_profile_days`, it rebuilds, which re-signs WDA. With `allow_provisioning_updates`, Xcode fetches a
  fresh profile, which is what free 7-day accounts need.
- If a launch still fails with `profile_expired`, the build is dropped and the server rebuilds and relaunches
  once, by itself.

**Locked phones are unlocked, and only locked ones.** XCTest can't launch WDA on a locked phone. When xcodebuild
reports "Unlock … to Continue", the server asks `xcrun devicectl device info lockState` whether the phone really is
locked. Xcode also prints that line on an unlocked phone while iOS shows the one-time "Enable UI Automation" sheet.

- If devicectl reports the phone unlocked, the server keeps waiting. A launch that still fails then ends in
  `ui_automation_disabled`, not `device_locked`.
- If devicectl confirms the phone is locked, `devices."<udid>".pin` is set and the
  [ESP32 keyboard](#ios-pin-entry-esp32-bluetooth-keyboard) is paired, the server types the passcode, checks
  with devicectl that the phone is now unlocked, and launches WDA again.
- No passcode is typed when the lock state is unknown (no devicectl, for example with `go_ios` on Linux), so the
  digits never end up in an app.
- After one failed attempt on a device (automatic or `unlock_device`), no server process types the passcode on
  that device again until the phone is seen unlocked (a launch succeeds, devicectl or WDA reports it unlocked, or
  `unlock_device` works) or `ios.unlock_failure_cooldown_mins` (60; 0 = no expiry) pass. After 3 failures without
  an unlock the cooldown no longer applies. Repeated wrong passcodes would disable the phone (or erase it). The
  attempt is recorded in `<lease.state_dir>/unlock/<udid>.json` (count, time and reason, never the PIN) *before*
  the first digit is typed, so a restarted or killed server remembers it, and an unreadable record, or a failure
  dated in the future (the clock moved back), blocks too. Delete that file to allow another attempt right away.
  Only one passcode entry runs per device at a time, across server processes; a second one is refused rather
  than interleaving keystrokes. Every failure and its reason is logged to the server log.
- Without a PIN you get `device_locked`.

**Simulators** are detected through `xcrun simctl list devices` and need no signing settings. With
`sim_prebuilt_zip` (the `WebDriverAgentRunner-Build-Sim-<arch>.zip` release asset), WDA is installed with
`simctl install` and launched with `simctl launch --console`. Otherwise it is built with `CODE_SIGNING_ALLOWED=NO`.
WDA listens directly on the session's host port (no forwarder), so several simulators can run side by side.
`end_session { stop_helper: true }` terminates it.

**Secrets come from environment variables only**: the P12 password (`$AAT_WDA_P12_PASSWORD`, passed to go-ios
as `P12_PASSWORD` in its environment) and the keychain password (`$AAT_KEYCHAIN_PASSWORD`, passed to
`security unlock-keychain` on stdin). Neither is ever in a command line, a log or an error. The config only names
the variables.

### Provisioning errors

Every failure is a `transport` error with a hint. Known causes get their own `code`:

| `code` | Cause | Fix |
|---|---|---|
| `signing_identity_missing` | No Apple account for the team in Xcode, or no valid Apple Development certificate with its private key | Sign in under Xcode > Settings > Accounts; check `team_id`; `security find-identity -v -p codesigning` |
| `keychain_locked` | codesign hit `errSecInternalComponent` | Unlock the keychain (see CI below) |
| `profile_missing` | No profile covers `<bundle_id>.xctrunner` and this device | `allow_provisioning_updates = true`, or install a profile by hand |
| `profile_expired` | The profile expired (7 days on a free account) | Rebuild with `allow_provisioning_updates = true`, or download a new profile, then delete the cache |
| `developer_cert_not_trusted` | The iPhone does not trust your developer certificate yet | On the device: Settings > General > VPN & Device Management > your certificate > Trust |
| `tunnel_missing` | iOS 17+ with `go_ios`, and the go-ios tunnel agent has no tunnel for the device | Install the tunnel agent as a service (checklist step 7 below). The server never runs `sudo`. |
| `xcode_too_old` | The phone runs a newer iOS major version than the selected Xcode's iOS SDK (for example iOS 27.2.1 with Xcode 26.3, iOS 26.2 SDK), so XCTest cannot run on it. Checked before building or launching (devicectl vs `xcodebuild -showsdks`); also recognised from xcodebuild's `Error locating DeviceSupport directory`, which is followed by "Timed out while enabling automation mode" and used to be misreported as `ui_automation_disabled` | Install an Xcode that supports the phone's iOS (a beta if no release does yet) and select it (`sudo xcode-select -s /Applications/<Xcode>.app`, `DEVELOPER_DIR`, or `ios.wda.xcodebuild`). No phone setting fixes it. `list_devices` shows each iPhone's `os_version` and `xcode_supported` |
| `ui_automation_disabled` | iOS 17+ has not allowed UI automation: XCTest "Timed out while enabling automation mode", or iOS is still showing "Enable UI Automation" | On the phone: Settings > Developer > check that **Enable UI Automation** is on (it asks for Touch ID, Face ID or the passcode), or confirm the sheet when it appears. The Developer menu only shows once Developer Mode is on (Settings > Privacy & Security > Developer Mode). iOS can ask again later (for example after an update or restart), so check the switch even if it was set before. Never treated as a lock, so no passcode is typed. If the switch is on, check `xcode_supported` in `list_devices`: an Xcode too old for the phone fails the same way (`xcode_too_old`) |
| `device_locked` | The phone was locked when XCTest launched WDA (confirmed with devicectl where available), and it could not be unlocked automatically | Configure the PIN and the ESP32 keyboard (it then unlocks the phone itself), or unlock it and call `start_session` again |
| `wda_not_configured` | A required setting or environment variable is missing | See the message |
| `wda_build_failed` / `wda_install_failed` / `helper_start_failed` | Something else | The message includes the `error:` lines and the last output lines |

### One-time setup, then unattended

Do these once per Mac and phone. After that, `start_session` needs nobody.

1. **Xcode**: install it and sign in to your Apple account (Xcode > Settings > Accounts). Set `team_id` and a
   unique `bundle_id`, and set `allow_provisioning_updates = true` so Xcode can create and renew profiles and
   register new devices. Xcode's iOS SDK (`xcodebuild -showsdks`) must have the same major version as the phone's
   iOS or a newer one: Xcode 26.x runs tests on iOS 26.x but not on iOS 27. `list_devices` shows `os_version` and
   `xcode_supported` for each iPhone; when it is `false`, `start_session` fails at once with `xcode_too_old`.
   Install a matching Xcode (a beta for a beta iOS), or keep the phone on an iOS your Xcode supports, and update
   Xcode again whenever the phone moves to a new major iOS.
2. **Phone**: pair it with the Mac and tap "Trust This Computer". Turn on Developer Mode (Settings > Privacy &
   Security > Developer Mode).
3. **UI Automation** (iOS 17+): on the phone, open Settings > Developer and turn on **Enable UI Automation**. iOS
   asks for Touch ID, Face ID or the passcode once. If it is off, the first launch shows an "Enable UI Automation"
   sheet that needs the same confirmation. Until it is confirmed, xcodebuild says "Unlock … to Continue" even on an
   unlocked phone, and the launch fails with `ui_automation_disabled`. The server never types the passcode for it.
   The Developer menu appears once Developer Mode is on (step 2). iOS may ask for the confirmation again later (for
   example after an update or restart), so on `ui_automation_disabled` check the switch again.
4. **First `start_session`**: it builds, signs and installs WDA. If it fails with `developer_cert_not_trusted`,
   trust your certificate on the phone (Settings > General > VPN & Device Management > your developer app
   certificate > Trust) and call `start_session` again. The certificate stays trusted for later builds by the same
   team.
5. **Locked phones**: pair the [ESP32 keyboard](#ios-pin-entry-esp32-bluetooth-keyboard) and set
   `devices."<udid>".pin`, so a locked phone is unlocked without you.
6. **CI or headless Macs**: set up the signing keychain (see "CI keychains" below).
7. **go-ios only** (`provisioner = "go_ios"`, iOS 17+): the tunnel agent must always be running, so install it as
   a service. On macOS, save this as `/Library/LaunchDaemons/com.github.danielpaulus.go-ios-tunnel.plist`, then run
   `sudo launchctl bootstrap system /Library/LaunchDaemons/com.github.danielpaulus.go-ios-tunnel.plist`:

   ```xml
   <?xml version="1.0" encoding="UTF-8"?>
   <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
   <plist version="1.0">
   <dict>
     <key>Label</key><string>com.github.danielpaulus.go-ios-tunnel</string>
     <key>ProgramArguments</key>
     <array><string>/usr/local/bin/ios</string><string>tunnel</string><string>start</string></array>
     <key>RunAtLoad</key><true/>
     <key>KeepAlive</key><true/>
     <key>StandardErrorPath</key><string>/var/log/go-ios-tunnel.log</string>
   </dict>
   </plist>
   ```

   On Linux, use a systemd unit with `ExecStart=/usr/local/bin/ios tunnel start` and `Restart=always`. The server
   checks for the agent with `ios tunnel ls` and returns `tunnel_missing` if it is not running. It never starts
   the agent or runs `sudo` itself. The `xcodebuild` backend needs none of this.

### Setting up signing

- **Paid vs free accounts.** A paid Apple Developer Program membership gets one-year profiles, and Xcode
  renews them for you. A free ("Personal Team") account works, but its profiles expire after **7 days**,
  and a free team can only create a few App IDs per week. With `allow_provisioning_updates = true`, the server
  re-signs WDA before its profile runs out (`renew_profile_days`), so the weekly expiry needs no action. Without
  it, install a fresh profile by hand each week.
- **Team ID.** `team_id` is the 10-character ID of the team that signs WDA. It is the `OU` (organizational
  unit) of your Apple Development certificate, which you can see with
  `security find-certificate -c "Apple Development" -p | openssl x509 -noout -subject`. It also appears in
  Xcode > Settings > Accounts (select the team), and on the Membership page of the Apple Developer portal.
  **Don't use the ID in parentheses in the certificate's name.** That ID is your personal identifier, and it is
  never the team ID, Personal Teams included. For example, the identity `Apple Development: Jane Doe (YP466PFWAG)`
  signs for team `J8FC28CDT9`, so you set `team_id = "J8FC28CDT9"`. With the wrong ID, the build fails with
  `signing_identity_missing` ("No Account for Team").
- **Bundle ID.** It must be unique to you (`com.facebook.WebDriverAgentRunner` belongs to someone else), for
  example `com.<yourname>.WebDriverAgentRunner`. The installed runner app is `<bundle_id>.xctrunner`. A
  wildcard profile covers it, or Xcode creates an explicit App ID with `allow_provisioning_updates`.
- **Trusting the developer certificate.** The first time an app signed by you runs on a phone, iOS refuses
  to launch it (`developer_cert_not_trusted`). Open Settings > General > VPN & Device Management, tap your
  developer app certificate and choose **Trust**. Developer Mode must be on as well (Settings > Privacy &
  Security > Developer Mode).
- **Installing a `.mobileprovision` by hand** (when you can't use `allow_provisioning_updates`): download it
  from the Apple Developer portal, then either double-click it, or copy it into
  `~/Library/Developer/Xcode/UserData/Provisioning Profiles/` (Xcode 16 and later) or
  `~/Library/MobileDevice/Provisioning Profiles/` (older Xcode). For `go_ios`, set `mobileprovision_path` to the
  file and `p12_path` to the matching certificate exported as `.p12` (Keychain Access > Export).
- **CI keychains.** On a CI machine codesign can hang on a keychain password prompt or fail with
  `errSecInternalComponent`. Import the certificate into a dedicated keychain, set `keychain_path` to it, and
  export its password in `$AAT_KEYCHAIN_PASSWORD`. Before each build the server runs
  `security unlock-keychain <keychain_path>` with the password on stdin. Once, when you create the keychain,
  also run `security set-key-partition-list -S apple-tool:,apple: -s -k "$AAT_KEYCHAIN_PASSWORD" <keychain>` and
  `security list-keychains -d user -s <keychain> login.keychain-db`, so codesign can use the key without a
  prompt.
- **iOS 17+.** `xcodebuild` reaches the device through CoreDevice and needs no extra tunnel. go-ios needs its
  tunnel agent running (`sudo ios tunnel start`), and the server only checks for it with `ios tunnel ls`.
  Port forwarding to WDA works through usbmux either way (`iproxy` or `ios forward`).

## Configuration

The config file is TOML. It is read from `--config <path>`, then `$AAT_CONFIG`, then
`~/.config/agentic-app-tester/config.toml`. Every key is optional. The defaults are:

```toml
[android]
adb = "adb"
helper_device_port = 6790
port_range = [8200, 8299]
helper_auto_install = true       # install the pinned UiA2 helper when missing/outdated
# helper_version = "10.6.6"      # override the pin (needs both hashes below)
# helper_server_sha256 = "…"
# helper_test_sha256 = "…"
# helper_cache_dir = "/path"     # default: $XDG_CACHE_HOME or ~/.cache, /agentic-app-tester/uia2
helper_release_url = "https://github.com/appium/appium-uiautomator2-server/releases/download"
# server_apk = "/path/uia2-server.apk"   # offline mode: local UiA2 helper APKs (both, or neither)
# test_apk   = "/path/uia2-test.apk"
startup_timeout_secs = 30
unlock_step_delay_ms = 300
unlock_verify_timeout_ms = 3000  # after the PIN, re-read the lock state this long (keyguard dismiss animation)
auto_accept_install_prompts = true   # tap our own helper's OEM install prompts (see "OEM install settings")
# install_prompt_buttons = ["Install", "Continue installation", "Allow"]   # override the button texts

[ios]
wda_device_port = 8100
port_range = [8100, 8199]
forward_command = ["iproxy", "{host_port}:{device_port}", "-u", "{udid}"]
wda_launch_command = []          # e.g. ["ios", "runwda", "--udid={udid}"]
list_command = ["idevice_id", "-l"]
startup_timeout_secs = 60
bt_kbd = "bt-kbd"
# bt_kbd_port = "/dev/cu.usbserial-0001"
bt_kbd_timeout_secs = 10
unlock_step_delay_ms = 500        # after typing, before checking the lock state
unlock_settle_ms = 1500           # after the wake key and after bringing up the passcode entry
unlock_key_delay_ms = 200         # between passcode keystrokes
unlock_verify_timeout_secs = 5    # how long to wait for the phone to report unlocked
unlock_failure_cooldown_mins = 60 # a failed unlock blocks retries this long (0 = until unlocked; at most 3 tries)
unlock_wake_key = "esc"           # wakes the screen: "esc" or a lowercase letter
unlock_prompt_key = "a"           # brings up the passcode entry (same rules; "" = none)
wake = "key_space"               # or "wda_unlock"

[ios.wda]
provisioner = "none"             # or "xcodebuild" / "go_ios", see WebDriverAgent provisioning

[lease]
# state_dir = "/path"            # default: see "Concurrent agents" below
timeout_secs = 0                 # how long start_session waits for a busy device

[flutter]                        # see "Flutter apps" below
enabled = true                   # look for a Dart VM service at session start / launch_app
port_range = [8300, 8399]        # host ports for VM service forwards (leased like the others)
discovery_timeout_ms = 4000      # how long to watch the log for the VM service URI after a launch
rpc_timeout_ms = 10000
auto_wait_for_idle = false       # true: wait_for_idle before get_ui_tree / find_elements / get_element / screenshot
idle_quiet_ms = 500              # no Flutter.Frame for this long = idle
idle_timeout_ms = 10000
native_idle_samples = 3          # no VM service: identical page sources needed in a row...
native_idle_min_quiet_ms = 1000  # ...spanning at least this long (or quiet_ms); empty/splash trees 3x as long
driver_extension = false         # Tier 2: use ext.flutter.driver (needs enableFlutterDriverExtension())
max_rect_nodes = 300             # widgets per tree read that get a global rect
ios_device_log_command = ["idevicesyslog", "-u", "{udid}", "-m", "Dart VM service is listening on"]
ios_simulator_log_command = ["xcrun", "simctl", "spawn", "{udid}", "log", "show", "--last", "15m",
  "--style", "compact", "--predicate", "eventMessage CONTAINS \"Dart VM service is listening on\""]

[devices."emulator-5554"]
pin = "1234"                     # optional; never logged
auto_unlock_on_start = false     # true: start_session / launch_app unlock a locked device with pin

[devices."00008110-001A2B3C4D5E"]
pin = "123456"
alphanumeric = false             # true: press Enter after typing
bt_kbd_port = "/dev/cu.usbserial-0002"
host_port = 8105                 # optional fixed host port
```

Environment overrides: `AAT_ADB`, `AAT_BT_KBD`, `AAT_BT_KBD_PORT`, `AAT_STATE_DIR`. Log level: `AAT_LOG` (default `info`). Logs go
to stderr, because stdout carries MCP.

## Tools

Every tool takes an optional `device` (adb serial or iOS UDID). You can leave it out when only one session (or
one connected device) exists.

| Tool | Purpose |
|---|---|
| `list_devices` | Lists Android devices from adb (with the installed vs pinned UiA2 helper version) and iOS UDIDs (with `os_version` and `xcode_supported`: whether the selected Xcode can run WDA on that iOS; `null` when unknown or when the provisioner is not `xcodebuild`), each with its `lease` (`available`, `leased_by_me`, or `leased_by_other` with pid, session, client and age), plus this server's sessions. Cleans up stale leases first. |
| `start_session` | `device?`, `platform?`, `model?`, `app_id?`, `port?`, `launch_helper?`. Leases the device, allocates a port, forwards, ensures the helper is up, creates a session, and optionally launches the app. Without `device`, takes the first connected device matching `platform`/`model` that no other agent holds. Reports `locked: true\|false` (plus `lock_hint` when locked; with `auto_unlock_on_start` and a `pin` configured it unlocks first and reports `auto_unlocked: true`) and `flutter: {available, mode, capabilities}`. Without `app_id`, the `flutter` block only describes the foreground app at session start (`scope`, `foreground_app`, `note`). |
| `end_session` | `stop_helper?` (default false). Deletes the session, removes its forward and releases the device lease. |
| `release_device` | `udid`, `force?`. Frees a lease: your own (ends your session), a crashed server's (cleans it up), or, with `force=true`, a live but stuck server's (terminates that server process). |
| `get_ui_tree` | Compact annotated outline. `raw=true` returns the XML; `filter_by`/`filter_value` return only matching nodes: by `id`, `accessibility_id`, `text` or `class` (with `match` / `ignore_case` for text and labels), or by a state flag (`selected`, `checked`, `enabled`, `disabled`, `focused`, `clickable`, `checkable`, `scrollable`, `editable`; `filter_value` `"true"` by default, or `"false"`). `source: "flutter"` returns the Flutter widget tree instead (debug builds; falls back to native with a note). |
| `find_elements` | `by` (`id`, `accessibility_id`, `text`, `class`, `xpath`, `predicate`/`class_chain` on iOS, `uiselector` on Android; `flutter_key`, `flutter_type`, `flutter_text` against the Flutter widget tree) and `value`. For `text` / `accessibility_id`: `match` (`exact` default, `prefix`, `contains`) and `ignore_case`. Returns element IDs, each with `text`, `rect`, `label` (content-desc / accessibility label), `identifier` (resource-id / accessibility identifier), `class` and `flags` (`clickable`, `selected`, `checked`, `focused`, `disabled`, …). When an exact search finds nothing but a relaxed one would, the result carries a `hint` and a `suggestion` (`match`, `ignore_case`, `count`, `examples`). |
| `get_element` | `element_id`, `attributes?`. Returns text, rect, label, identifier, class and flags, plus the requested attributes. |
| `tap` | `element_id`, or `x` and `y`. |
| `type_text` | `text`, `element_id?` (without it, types into the focused element). |
| `clear` | `element_id`. |
| `swipe` | `from_x`, `from_y`, `to_x`, `to_y`, `duration_ms?`. |
| `long_press` | `element_id`, or `x` and `y`; `duration_ms?`. |
| `press_key` | `back` (Android only), `home`, `enter`, `delete`, `tab`, `space`, `volume_up`/`volume_down`, `menu`, `app_switch`, or `keycode:<n>` (Android). |
| `launch_app` / `terminate_app` | `launch_app` reports `locked`; on a locked device the app starts behind the lock screen and the result has a `warning` (unless `auto_unlock_on_start` unlocked it first). `app_id`: an Android package (or `package/activity`; letters, digits, `_` and `.` only, because it goes through `adb shell`) or an iOS bundle id. |
| `get_active_app` | Returns the foreground app, plus `flutter: {available, mode, capabilities}` (re-detects the VM service when the foreground app changed or the connection dropped). |
| `wait_for_idle` | `quiet_ms?`, `timeout_ms?`. Flutter VM service: no `Flutter.Frame` for `quiet_ms`. Otherwise: the native page source identical in `flutter.native_idle_samples` (3) samples in a row spanning `quiet_ms` if given, else at least `flutter.native_idle_min_quiet_ms` (1 s; an explicit `quiet_ms` is used as given, so an agent can trade robustness for latency); a (nearly) empty tree, as on a launch or splash screen, must hold still three times as long. Reports `samples` (and `polls`, the re-reads), `stable_samples`, `stable_ms`, `waited_ms` and `reason`. Returns `idle: false` on timeout (not an error). |
| `is_locked` / `lock_device` | Lock state, and locking the screen. |
| `unlock_device` | `pin?`, which falls back to the configured PIN. Uses adb on Android and the ESP32 keyboard on iOS. |
| `screenshot` | PNG. A fallback only. |

**Locked devices.** `start_session` and `launch_app` check the lock screen first. A locked device is reported as
`locked: true` with a hint to call `unlock_device`; nothing is typed unless you opt in per device with
`auto_unlock_on_start = true` (and a `pin`), in which case the device is unlocked before the app is launched.
Nothing is typed into a device that is already unlocked. If an automatic unlock fails, the result carries
`auto_unlock_error`, and the PIN is not typed again automatically on that device until it has been seen unlocked or
`unlock_device` succeeds (iOS also keeps its persisted failed-attempt guard). When the state after typing cannot be
read, `locked` is `null`.

Example `get_ui_tree` output (Flutter app on Android):

```text
View label="Welcome back" [40,200 1000x100]
EditText id=email_field [40,400 1000x120] {clickable,editable}
Button label="Log in" id=login_button [40,600 1000x120] {clickable}
```

## Operational rules

- **The helper and the AUT have separate lifecycles.** The helper (the UiA2 helper or WDA) is infrastructure, and
  it outlives sessions. `end_session` keeps it running unless you pass `stop_helper=true`. Restarting or
  crashing the app under test does not require restarting the helper; use `launch_app`.
- **Element IDs are ephemeral.** IDs from `find_elements` are only valid for the UI state they were read from.
  After navigation, re-rendering or any UI change, query again. A `stale_element` error means: re-read, don't
  retry with the same ID.
- **Each device is isolated.** Every device gets its own host port: Android from 8200 up, forwarded to 6790;
  iOS from 8100 up, forwarded to 8100. Each also gets its own session, helper processes and unlocker. Two
  devices never share a port, even across server processes (see [Concurrent agents](#concurrent-agents)).
  Always pass `device` when you are driving more than one.
- **Transport failures and app failures are reported differently.** Every error result is
  `{"error": {"kind", "code", "message", "hint"}}`:
  - `kind: "transport"` means the plumbing broke: the forward dropped, the helper crashed or is not installed,
    WDA is unsigned or unreachable, adb/iproxy/bt-kbd is missing, or the keyboard is not connected
    (`helper_unreachable`, `helper_start_failed`, `helper_install_failed`, `helper_download_failed`,
    `helper_checksum_mismatch`, `session_lost`, `command_failed`, `command_timed_out`, `keyboard_not_connected`,
    and the [provisioning codes](#provisioning-errors) such as `developer_cert_not_trusted`, `tunnel_missing`,
    `ui_automation_disabled` or `device_locked`, …). Recover with `end_session` then `start_session`. Do not blame
    the app. `helper_config_invalid` means the `android.helper_*` / `server_apk` / `test_apk` settings are wrong:
    fix the config first.
  - `kind: "app"` means the device answered, but the request failed against the app: `no_such_element`,
    `stale_element`, `app_crashed`, `unlock_failed` (wrong PIN?), `invalid_argument`, `no_session`. Re-read
    the UI, relaunch the app, or fix the arguments.
- **PINs are never logged, and never in a host command line.** On iOS the PIN goes through stdin to `bt-kbd`.
  On Android it goes through stdin to `adb -s <serial> shell` (the host argv is just that), and the command is
  redacted in logs and errors. On the device, a numeric PIN is typed as one `input keyevent KEYCODE_<d>` per
  digit, so no device-side command line holds the whole PIN. A PIN with letters falls back to
  `input text <pin>`, so for those the PIN is in the argv of the device-side `input` process while it runs
  (visible to `adb shell ps`, not to other users on the host). rmcp's own logging is capped at `warn`, so
  request payloads are not logged.
  Repeated wrong PINs can lock out or wipe a device, so check `unlock_failed` before you retry.

## Concurrent agents

Every agent session (each Claude Code window, each sub-agent) starts its own server process. They coordinate
through **leases**: OS advisory locks (`flock`) on files in a shared state directory, `lease.state_dir` /
`$AAT_STATE_DIR`, defaulting to `$XDG_STATE_HOME/agentic-app-tester`, else
`~/Library/Application Support/agentic-app-tester` on macOS and `~/.local/state/agentic-app-tester`
elsewhere. Every server that should coordinate must see the same directory. It is created private (`0700`);
a directory owned by another user or writable by others is refused, and records owned by another user are
ignored, because records name processes to stop.

- **Device leases** (`devices/<id>.lock` plus a `.json` record: pid, session id, host port, start time, MCP
  client, helper pid). `start_session` takes the lease; while another server holds it, it fails with
  `code: "device_busy"` (an `app` error) naming the holder's pid, session and client. Set
  `lease.timeout_secs` to wait instead. `end_session` releases it. The UiA2 helper and WDA allow one session per
  device, so this keeps one agent from killing another's session.
- **Port leases** (`ports/<port>.lock` plus a record). A host port is used only after its lease is held and,
  for automatic picks, after it was checked to be bindable, so no two servers ever forward the same port.
- **Crashes.** The kernel drops a dead process's locks, even after SIGKILL. A record whose lock is free is
  stale: on startup, on `list_devices` and when the lease is next taken, the server removes that one forward
  (`adb -s <serial> forward --remove tcp:<port>`, never `--remove-all`), and stops the recorded `iproxy` and
  helper launcher, but only if `ps` shows the same pid with the same start time and command (so a reused pid
  is never killed).
- **Stuck holders.** `release_device { udid, force: true }` sends SIGTERM (then SIGKILL) to the holding server
  process, verified the same way, then cleans up its leases. That server's other sessions end too.
- `end_session` only removes its own forward. Leases cover sessions; `unlock_device`/`is_locked` without a
  session do not take one.

## Flutter apps

Flutter draws its own pixels, so the native tree contains only Flutter's **semantics nodes**. That path works
for every build mode and is always available. For **debug builds** there is an optional Flutter-aware layer on
top of it, over the Dart VM service. Neither one modifies the app.

### Build-mode matrix

| Approach | App code change | Build mode | What you get |
|---|---|---|---|
| Native semantics (UiA2 helper / WebDriverAgent) | none (`Semantics(identifier:)` helps) | any, including release | semantics nodes only |
| **VM service + inspector (Tier 1, default)** | **none** | **debug** (profile: frame events only) | full widget tree: types, keys, text, global rects; `flutter_*` finders; frame-based `wait_for_idle` |
| `ext.flutter.driver` (Tier 2, opt-in) | `enableFlutterDriverExtension()` in a test entry point | debug / profile | adds driver waits (`waitUntilNoTransientCallbacks`) and taps by finder |
| In-app server ([appium-flutter-integration-driver](https://github.com/AppiumTestDistribution/appium-flutter-integration-driver)) | dev dependency + test entry point | debug / profile / release | not supported here |

Only Tier 1 keeps "the app under test is never modified" fully: any debug build exposes a VM service, and
Flutter registers the widget-inspector extensions on it (in debug mode only). Release builds have no VM service
at all, and anything Flutter-aware there needs code compiled into the app, which this tool does not do. Tier 2
needs a test entry point, which is a different build of the app, so it is off unless you set
`flutter.driver_extension = true`.

### How Tier 1 works

1. **Detection.** When `start_session` (with `app_id`) or `launch_app` starts an app, the server looks for
   `The Dart VM service is listening on http://127.0.0.1:<port>/<token>/` for that app:
   - Android: `adb logcat -d --pid <pid of the package>`, polled for up to `discovery_timeout_ms`.
   - iOS simulator (`ios.forward_command = []`): `flutter.ios_simulator_log_command` (`log show`). Apps without a
     `Flutter.framework` in their bundle are skipped at once.
   - iOS device: `flutter.ios_device_log_command` (`idevicesyslog`) is read *while* the app launches, because the
     line is printed only once. For an app that was already running, call `launch_app` to detect it.
   `get_active_app` re-detects when the foreground app changed or the connection dropped.
2. **Forwarding.** The VM service binds to the device's loopback. Android: `adb forward tcp:<host> tcp:<port>`;
   iOS device: `ios.forward_command` with `{device_port}` = the VM service port. The host port comes from
   `flutter.port_range` and is leased across server processes like every other port (crash cleanup included).
   Simulators need no forward.
3. **Connection.** WebSocket to `ws://127.0.0.1:<host>/<token>/ws`. The server picks the isolate with the
   `ext.flutter.inspector.*` extensions (the `main` one) and subscribes to the `Extension` stream for
   `Flutter.Frame` events.
4. **Tree.** `get_ui_tree { source: "flutter" }` reads `ext.flutter.inspector.getRootWidgetTree` (older
   engines: `getRootWidgetSummaryTree[WithPreviews]`) and compacts it: widgets with a user key, visible text, or an
   interactive / landmark type (buttons, fields, list tiles, `Scaffold`, `AppBar`, lists, dialogs…). A button's
   internals are folded into the button. Global rects come from each widget's render object
   (`findRenderObject().getTransformTo(null)` plus its size, through VM service `invoke`), in the same units as
   native taps: device pixels on Android (logical × `wm density`/160), points on iOS.

   ```text
   Scaffold [0,0 402x874]
     ListView [0,118 402x756]
       Text key=counter "Count: 0" [24,142 354x20]
       ElevatedButton key=increment [142,186 117x48]
         Text "Increment" [166,200 69x20]
       ListTile key=0 [0,234 402x56]
         Text "Row 0" [16,250 362x24]
     AppBar [0,0 402x118]
       Text "AAT sample" [146,76 110x28]
   ```
5. **Finders.** `find_elements` with `flutter_key` (`ValueKey('login')` → `login`, `ValueKey(3)` → `3`; the raw
   `[<'login'>]` works too), `flutter_type` (`ElevatedButton`) or `flutter_text` (exact text) searches the whole
   tree and returns `flutter:<n>:<i>` element IDs with type, key, text and rect. They are ephemeral, like native
   IDs: any later tree read makes them stale.
6. **Actions go through the native driver.** `tap` / `long_press` on a `flutter:` ID is a coordinate tap at the
   center of the widget's rect, via the UiA2 helper / WebDriverAgent. `type_text` taps the widget, then types into the focused
   field. Tier 1 never injects input through Dart. (With Tier 2 on, a tap on an unambiguous hit uses the driver's
   `tap` by finder.)
7. **Idle.** `wait_for_idle` returns once no `Flutter.Frame` event arrived for `quiet_ms` (Tier 2 first runs
   `waitUntilNoTransientCallbacks`). With `flutter.auto_wait_for_idle = true` it runs before every read.

### Fallback and errors

Release builds, profile builds (no inspector extensions), non-Flutter apps and unreachable VM services all fall
back **silently** to the native path. `start_session`, `launch_app` and `get_active_app` report why, e.g.:

```json
"flutter": {"available": false, "mode": "release", "app": "com.example.app",
  "capabilities": {"widget_tree": false, "finders": [], "frame_events": false, "wait_for_idle": "native_tree_settle",
    "fallback": "native_semantics", "actions": "native", "driver_extension": false,
    "reason": "com.example.app runs a Flutter engine but printed no Dart VM service URI: a release build ..."}}
```

The full block (with `reason`) is reported once per session for each fallback state. Later `launch_app` /
`get_active_app` responses carry a compact block of the same shape,
`"flutter": {"available": false, "mode": "release", "app": "…", "summary": "unavailable (release)"}`, and the
`reason` of `wait_for_idle`, finder fallbacks and tree notes uses the short form, until the state changes (another app, a reconnect). An available widget
tree is always reported in full.

`mode` is `debug`, `profile`, `release`, `not_flutter`, `unknown` or `disabled`. In fallback,
`get_ui_tree { source: "flutter" }` returns the native tree with a note, `flutter_key` / `flutter_text` run as
`id` / `text`, and `flutter_type` fails with `unsupported`. A profile build keeps frame events, so
`wait_for_idle` still uses them.

A dropped VM service connection (hot restart, app killed, forward gone) or a timed-out VM service request is a
`transport` error (`vm_service_lost`, `vm_service_unreachable`); the next `get_active_app` / `launch_app`
reconnects. A widget that is not found is an `app` error (`stale_element`, `no_such_element`, `flutter_error`).

Limits: rects assume the Flutter view fills the screen from (0,0) (the default `FlutterActivity` /
`FlutterViewController`; add-to-app views at an offset are not corrected for). Widgets in the cache extent of a
list are in the tree with rects outside the screen; scroll before tapping them.
Rects rely on a few private Flutter fields (`WidgetInspectorService._instance` / `_idToReferenceData`,
`RenderBox._size`, `Matrix4._m4storage`). If a Flutter release renames them, the tree and finders keep working
without rects: `capabilities.rects` turns `false`, `capabilities.rects_note` says why, and the tree output ends
with a `(no rects: …)` note. Tap those widgets through native locators instead.

### Release builds: native semantics

The native tree comes from Flutter's semantics tree and works on every build:

- **Android:** nodes are mostly `android.view.View`, with the label in `content-desc` (sometimes several lines
  joined with `\n`) and an empty `text`. **iOS:** nodes are `XCUIElementTypeOther`, `Button`, `StaticText` and
  so on, each with a `label`.
- **Turning semantics on:** Flutter only builds the semantics tree when an accessibility service is active. The
  UiA2 helper registers as an accessibility (UiAutomation) service, which makes Flutter turn its
  semantics on. On iOS, XCUITest does the same. The first read right after launch can still be empty, so
  `get_ui_tree` re-fetches once when the tree is (nearly) empty, and adds a note if it is still empty.
- **Stable ids for release builds:** add `Semantics(identifier: 'login_button', child: …)` (Flutter 3.19+). It
  shows up as `resource-id` on Android and `accessibilityIdentifier` (WebDriverAgent `name`) on iOS. Find it with
  `find_elements { by: "id", value: "login_button" }` on both platforms. A bare id matches the exact
  resource-id, or `<pkg>:id/<id>` for native views. Using the same string as the widget's `ValueKey` lets one
  `flutter_key` locator work in debug builds and fall back to the same `id` in release builds.
- **Labels and text:** `by: "accessibility_id"` matches content-desc on Android, and name or label on iOS.
  `by: "text"` matches `text` or `content-desc` on Android, and label, value or name on iOS. Use `text` when
  you are not sure which one a widget uses.
- **Multi-line labels:** Flutter joins a widget's semantics into one label, e.g. a tab is
  `"Messages\nTab 2 of 4"`. An exact search for `Messages` finds nothing (the result's `hint` says so); use
  `find_elements { by: "text", value: "Messages", match: "prefix" }`. `match: "contains"` and
  `ignore_case: true` work the same way on both platforms, with full Unicode case folding (XPath `starts-with` /
  `contains` on Android, where `ignore_case` is matched on the page source and the matching nodes are then selected
  by their exact labels; `BEGINSWITH` / `CONTAINS` / `[c]` predicates on iOS).
- `ValueKey`/`Key` values are **not** exposed to native accessibility. To make a keyed widget findable in a
  release build, wrap it in `Semantics(identifier: …)` or give it a `semanticsLabel`/`Tooltip`.
- **Limits:** widgets without semantics are invisible to this path, for example `CustomPaint`, canvases, games,
  or anything wrapped in `ExcludeSemantics`. `MergeSemantics` collapses children into one node. Use
  coordinates from a parent node's rect, or `screenshot` as a fallback. Platform views (WebView, maps) show
  their own native nodes.

## Development

```sh
cargo build
cargo test                               # no device needed: mocked helper HTTP server + fake command runner
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The tests cover the route mapping for both drivers, port allocation, error classification, the adb unlock
command sequence, the `bt-kbd` invocation, transport setup and teardown, UiA2 helper provisioning (install policy,
install-failure classification, download, hash check and cache against a mock HTTP server), and parsing of
Flutter-style trees.
The Flutter layer is tested against an in-process mock VM service WebSocket: URI discovery from logcat and
syslog fixtures, inspector tree compaction, key/type/text finders, global rects, idle detection from
`Flutter.Frame` events, Tier 2 opt-in, release/profile fallback and lost connections.

### End-to-end tests

`tests/e2e/` drives the real `agentic-app-tester` binary over MCP stdio (a small JSON-RPC client, like an
agent's) against a real emulator, simulator or device. It is built only with `--features e2e` and skipped
unless `AAT_E2E=1`, so plain `cargo test` runs none of it. Each run writes `config.toml`,
`mcp-transcript.jsonl` (PINs and image data elided), `server.log` and `final-screenshot.png` to
`target/e2e-artifacts/<platform>/` (`$AAT_E2E_ARTIFACTS`), plus `logcat.txt` / `simulator.log` and
`failure-screenshot.png` when it fails. Leases go to a temporary `AAT_STATE_DIR`.

Pinned dependencies are fetched and SHA-256-checked by `ci/fetch-pinned.sh`: the
[ApiDemos](https://github.com/appium/android-apidemos) v6.0.18 debug APK as the Android app under test, and the prebuilt
WebDriverAgent v16.15.3 simulator build. The iOS app under test is
the simulator's built-in Settings app. The UiA2 helper is not fetched by the script: `start_session`
downloads and installs the pinned release, so the E2E run exercises auto-install on a clean emulator (and
`list_devices` must then report it `up_to_date`). Set `AAT_E2E_UIA2_SERVER_APK`/`AAT_E2E_UIA2_TEST_APK` to
test offline mode instead.

Android (emulator or a device you are happy to install the UiA2 helper and ApiDemos on, unlocked):

```sh
ci/fetch-pinned.sh android target/e2e-deps
AAT_E2E_ANDROID_SERIAL=emulator-5554 ci/android-e2e.sh
```

`ci/android-e2e.sh` waits up to `AAT_E2E_BOOT_TIMEOUT_SECS` (300) for boot, sets `AAT_E2E=1` and the
ApiDemos path, and for `emulator-*` serials defaults to `AAT_E2E_PIN_ROUNDTRIP=1`: it sets PIN `1234` with
`locksettings set-pin`, locks, checks that a wrong PIN gives `unlock_failed`, unlocks, clears the PIN and
restores `lock_screen_lock_after_timeout`. Other serials default to `0`. **Only opt in on a device without a
lock-screen PIN.** On a phone that has one, pass `AAT_E2E_DEVICE_PIN=<its PIN>` to lock and unlock with it
instead.
Some OEM builds (e.g. MIUI) refuse `adb install` until "Install via USB" is enabled (see
[OEM install settings](#android-the-uia2-helper)).

iOS (macOS with Xcode; creates and boots a simulator named `aat-e2e`):

```sh
ci/fetch-pinned.sh ios target/e2e-deps
export AAT_E2E_IOS_UDID=$(ci/ios-sim-setup.sh)
AAT_E2E=1 AAT_E2E_PLATFORM=ios cargo test --features e2e --test e2e ios -- --nocapture
xcrun simctl delete "$AAT_E2E_IOS_UDID"
```

The scenarios: `list_devices`, `start_session` (forward and lease checked), `get_ui_tree` (compact, raw and
filtered), `find_elements`/`get_element`, `tap` (element and coordinates, plus a stale ID giving an `app`
error), `type_text` (element and focused) and `clear`, `swipe`, `long_press`, `press_key`,
`launch_app`/`terminate_app`/`get_active_app`, lock/unlock (Android only), `screenshot`, and `end_session`
(forward removed, lease released). iOS unlock stays unit-tested only: simulators have no passcode screen.

CI (`.github/workflows/`): `ci.yml` runs fmt, clippy and `cargo test`, plus the Android suite on a
KVM-accelerated API 34 `google_apis` x86_64 emulator (cached AVD), on every PR and push to `main`.
`ios-e2e.yml` runs the iOS suite nightly, on `workflow_dispatch`, and on PRs labelled `e2e-ios`. Failed runs
upload `target/e2e-artifacts` as a workflow artifact.

Out of scope: building or signing WDA, CI with real devices, WebView/hybrid contexts, and test
recording/codegen.

## Credits

This project drives, but does not include or modify, these upstream helpers:

- **The UiA2 helper** is [appium-uiautomator2-server](https://github.com/appium/appium-uiautomator2-server)
  by the Appium contributors, licensed under the
  [Apache License 2.0](https://github.com/appium/appium-uiautomator2-server/blob/master/LICENSE). Its release
  APKs are downloaded unmodified from that project's GitHub releases at runtime.
- **WebDriverAgent** is [appium/WebDriverAgent](https://github.com/appium/WebDriverAgent), originally by
  Facebook, licensed under the
  [BSD 3-Clause License](https://github.com/appium/WebDriverAgent/blob/master/LICENSE).
- The Android E2E suite uses the [ApiDemos](https://github.com/appium/android-apidemos) app as its app under
  test (CI only).

## License

MIT — see [LICENSE](LICENSE).
