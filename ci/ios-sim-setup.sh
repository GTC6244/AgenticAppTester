#!/usr/bin/env bash
# Creates and boots a fresh iPhone simulator on the newest installed iOS
# runtime, installs the prebuilt WebDriverAgent from $AAT_E2E_DEPS (see
# ci/fetch-pinned.sh ios) and prints the simulator UDID on stdout.
set -euo pipefail

deps=${AAT_E2E_DEPS:-target/e2e-deps}
name=${AAT_E2E_SIM_NAME:-aat-e2e}

runtime=$(xcrun simctl list runtimes -j | python3 -c '
import json, sys
rs = [r for r in json.load(sys.stdin)["runtimes"]
      if r.get("isAvailable") and r.get("platform", "iOS") == "iOS" and "iOS" in r["identifier"]]
rs.sort(key=lambda r: [int(x) for x in r["version"].split(".")])
print(rs[-1]["identifier"])')
devtype=$(xcrun simctl list runtimes -j | python3 -c '
import json, sys
rt = sys.argv[1]
r = next(r for r in json.load(sys.stdin)["runtimes"] if r["identifier"] == rt)
phones = [d["identifier"] for d in r.get("supportedDeviceTypes", []) if d.get("productFamily") == "iPhone"]
print(phones[-1])' "$runtime")
echo "runtime=$runtime devicetype=$devtype" >&2

udid=$(xcrun simctl create "$name" "$devtype" "$runtime")
xcrun simctl boot "$udid"
xcrun simctl bootstatus "$udid" -b >/dev/null

app_dir=$(mktemp -d)
unzip -q "$deps/WebDriverAgentRunner-Build-Sim-arm64.zip" -d "$app_dir"
xcrun simctl install "$udid" "$app_dir/WebDriverAgentRunner-Runner.app"
echo "$udid"
