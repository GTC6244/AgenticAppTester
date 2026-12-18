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
| `engine` | `src/engine.rs` | One session per device: device lease, port, helper client, driver, unlocker. |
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
2. That's it: `start_session` installs the helper itself. When `/status` does not answer, it checks the
   installed helper (`dumpsys package io.appium.uiautomator2.server` → `versionName`, plus the test package)
   and, if either package is missing or the version is not the pinned one, uninstalls **both** and installs the
   pinned pair with `adb install -r -t`. The two APKs are signed together, so they are always replaced as a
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
match is refused (`helper_checksum_mismatch`) and never installed.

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
  sometimes a SIM) and **USB debugging (Security settings)**. MIUI shows an on-device confirmation for each
  `adb install`. The per-app "always allow" does not survive an uninstall, so replacing the helper (which
  uninstalls both packages first) prompts again, once per APK. If nobody taps Install within about 14 s, the
  install fails with `INSTALL_FAILED_USER_RESTRICTED: Install canceled by user` (seen on MIUI, API 31), and
  the device is left without the helper. Unlock the phone, keep it in reach, and call `start_session` again.
- **OPPO/realme/OnePlus (ColorOS):** disable **Permission monitoring** and enable **Install via USB**.
  **vivo:** enable **Install via USB**.
- **Play Protect / package verification** (`INSTALL_FAILED_VERIFICATION_*`): approve the prompt, or turn off
  **Verify apps over USB** (`adb shell settings put global verifier_verify_adb_installs 0`).
- **`INSTALL_FAILED_UPDATE_INCOMPATIBLE`:** a copy signed with a different key (e.g. a local build) is
  installed and could not be removed. Uninstall both packages by hand, then retry.

### iOS: WebDriverAgent

Building and signing WDA is manual and out of scope for this tool.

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
bt-kbd [--port P] key space                # wake (or WDA /wda/unlock if ios.wake = "wda_unlock")
bt-kbd [--port P] --timeout T type -       # PIN on stdin (+ "\n" when alphanumeric = true)
```

The PIN goes over stdin, never in argv. Lock state is read from WDA `/wda/locked` before and after unlocking.
So on iOS `unlock_device` needs a session (`start_session` works on a locked phone). Without one it refuses with
`no_session`, rather than typing the passcode blind into whatever app might have focus.

On Android, `unlock_device` uses adb with a short delay between steps, because typing too fast drops digits:
`dumpsys window` (to check lock state) → `input keyevent KEYCODE_WAKEUP` → `wm dismiss-keyguard` →
`input text <pin>` → `input keyevent KEYCODE_ENTER` → `dumpsys window` (to verify).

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
unlock_step_delay_ms = 500
wake = "key_space"               # or "wda_unlock"

[lease]
# state_dir = "/path"            # default: see "Concurrent agents" below
timeout_secs = 0                 # how long start_session waits for a busy device

[devices."emulator-5554"]
pin = "1234"                     # optional; never logged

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
| `list_devices` | Lists Android devices from adb (with the installed vs pinned UiA2 helper version) and iOS UDIDs, each with its `lease` (`available`, `leased_by_me`, or `leased_by_other` with pid, session, client and age), plus this server's sessions. Cleans up stale leases first. |
| `start_session` | `device?`, `platform?`, `model?`, `app_id?`, `port?`, `launch_helper?`. Leases the device, allocates a port, forwards, ensures the helper is up, creates a session, and optionally launches the app. Without `device`, takes the first connected device matching `platform`/`model` that no other agent holds. |
| `end_session` | `stop_helper?` (default false). Deletes the session, removes its forward and releases the device lease. |
| `release_device` | `udid`, `force?`. Frees a lease: your own (ends your session), a crashed server's (cleans it up), or, with `force=true`, a live but stuck server's (terminates that server process). |
| `get_ui_tree` | Compact annotated outline. `raw=true` returns the XML; `filter_by`/`filter_value` return only matching nodes. |
| `find_elements` | `by` (`id`, `accessibility_id`, `text`, `class`, `xpath`, `predicate`/`class_chain` on iOS, `uiselector` on Android) and `value`. Returns element IDs with text and rect. |
| `get_element` | `element_id`, `attributes?`. Returns text, rect and the requested attributes. |
| `tap` | `element_id`, or `x` and `y`. |
| `type_text` | `text`, `element_id?` (without it, types into the focused element). |
| `clear` | `element_id`. |
| `swipe` | `from_x`, `from_y`, `to_x`, `to_y`, `duration_ms?`. |
| `long_press` | `element_id`, or `x` and `y`; `duration_ms?`. |
| `press_key` | `back` (Android only), `home`, `enter`, `delete`, `tab`, `space`, `volume_up`/`volume_down`, `menu`, `app_switch`, or `keycode:<n>` (Android). |
| `launch_app` / `terminate_app` | `app_id`: an Android package (or `package/activity`; letters, digits, `_` and `.` only, because it goes through `adb shell`) or an iOS bundle id. |
| `get_active_app` | Returns the foreground app. |
| `is_locked` / `lock_device` | Lock state, and locking the screen. |
| `unlock_device` | `pin?`, which falls back to the configured PIN. Uses adb on Android and the ESP32 keyboard on iOS. |
| `screenshot` | PNG. A fallback only. |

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
    `helper_checksum_mismatch`, `session_lost`, `command_failed`, `keyboard_not_connected`, …). Recover with `end_session` then `start_session`. Do not blame the app.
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

Flutter draws its own pixels, so the native tree contains only Flutter's **semantics nodes**. Reads still go
through the UiA2 helper/WDA, and the app is never modified.

- **Android:** nodes are mostly `android.view.View`, with the label in `content-desc` (sometimes several lines
  joined with `\n`) and an empty `text`. **iOS:** nodes are `XCUIElementTypeOther`, `Button`, `StaticText` and
  so on, each with a `label`.
- **Turning semantics on:** Flutter only builds the semantics tree when an accessibility service is active. The
  UiA2 helper registers as an accessibility (UiAutomation) service, which makes Flutter turn its
  semantics on. On iOS, XCUITest does the same. The first read right after launch can still be empty, so
  `get_ui_tree` re-fetches once when the tree is (nearly) empty, and adds a note if it is still empty.
- **Stable ids:** add `Semantics(identifier: 'login_button', child: …)` (Flutter 3.19+). It shows up as
  `resource-id` on Android and `accessibilityIdentifier` (WDA `name`) on iOS. Find it with
  `find_elements { by: "id", value: "login_button" }` on both platforms. A bare id matches the exact
  resource-id, or `<pkg>:id/<id>` for native views.
- **Labels and text:** `by: "accessibility_id"` matches content-desc on Android, and name or label on iOS.
  `by: "text"` matches `text` or `content-desc` on Android, and label, value or name on iOS. Use `text` when
  you are not sure which one a widget uses.
- `ValueKey`/`Key` values are **not** exposed to native accessibility. They only show up in Flutter Driver /
  `integration_test`. To make a keyed widget findable, wrap it in `Semantics(identifier: …)` or give it a
  `semanticsLabel`/`Tooltip`.
- **Limits:** widgets without semantics are invisible to this tool, for example `CustomPaint`, canvases, games,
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
command sequence, the `bt-kbd` invocation, transport setup and teardown, UiA2 helper provisioning (install
policy, install-failure classification, download, hash check and cache against a mock HTTP server), and
parsing of Flutter-style trees.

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
