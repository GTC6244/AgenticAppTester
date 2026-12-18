//! Finding the Dart VM service URI of the app under test in the device log.
//!
//! A debug or profile Flutter app prints
//! `The Dart VM service is listening on http://127.0.0.1:<port>/<token>/`
//! (older engines: `Observatory listening on …`) when its engine starts. The
//! service binds to the device's loopback and is token-protected, so the URI
//! has to come from the log: `adb logcat` on Android, the simulator's unified
//! log or the device syslog on iOS.

/// A VM service endpoint as printed by the engine.
#[derive(Clone, PartialEq, Eq)]
pub struct VmUri {
    /// Port on the device (or the host, for an iOS simulator).
    pub port: u16,
    /// Auth path segment, e.g. `G0yycAhJba0=` (may be empty on old engines).
    /// A secret: anyone with it can run code in the app, so it is never
    /// logged or reported (see the `Debug` impl).
    pub token: String,
}

impl std::fmt::Debug for VmUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmUri")
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl VmUri {
    /// WebSocket URL for the service when it is reachable on `host_port`.
    pub fn ws_url(&self, host_port: u16) -> String {
        if self.token.is_empty() {
            format!("ws://127.0.0.1:{host_port}/ws")
        } else {
            format!("ws://127.0.0.1:{host_port}/{}/ws", self.token)
        }
    }
}

const MARKERS: [&str; 2] = [
    "Dart VM service is listening on ",
    "Observatory listening on ",
];

/// Parses one log line. Accepts `http://127.0.0.1:1234/abc=/` and
/// `http://[::1]:1234/abc=/`.
pub fn parse_line(line: &str) -> Option<VmUri> {
    let rest = MARKERS
        .iter()
        .find_map(|m| line.find(m).map(|i| &line[i + m.len()..]))?;
    let url = rest.split_whitespace().next()?;
    let after_scheme = url.strip_prefix("http://")?;
    let (authority, path) = after_scheme.split_once('/').unwrap_or((after_scheme, ""));
    let port = authority.rsplit_once(':')?.1.parse().ok()?;
    Some(VmUri {
        port,
        token: path.trim_end_matches('/').to_string(),
    })
}

/// The last VM service URI in `log`. With `pid`, only lines naming that
/// process are considered (logcat `  <pid>  <tid> ` or iOS `Name[<pid>:<tid>]`).
pub fn find_last(log: &str, pid: Option<u32>) -> Option<VmUri> {
    log.lines()
        .rev()
        .filter(|l| pid.is_none_or(|p| line_has_pid(l, p)))
        .find_map(parse_line)
}

fn line_has_pid(line: &str, pid: u32) -> bool {
    let p = pid.to_string();
    // iOS unified log / syslog: `Runner[23113:8bcde1]` or `Runner(Flutter)[23113]`.
    if line.contains(&format!("[{p}:")) || line.contains(&format!("[{p}]")) {
        return true;
    }
    // logcat threadtime: `12-17 21:59:33.108  9969  9998 I flutter : ...`
    line.split_whitespace().nth(2) == Some(p.as_str())
}

/// Whether an Android log (already filtered to the app's pid) shows a Flutter
/// engine at all, so a missing URI means "release build", not "not Flutter".
pub fn shows_flutter_engine(log: &str) -> bool {
    log.lines().any(|l| {
        l.contains("libflutter.so")
            || l.contains(" flutter :")
            || l.contains(" flutter: ")
            || l.contains("io.flutter")
            || l.contains("FlutterJNI")
            || l.contains("FlutterLoader")
    })
}

/// The pid of `bundle_id` in `launchctl list` output from inside a
/// simulator (`<pid>\t<status>\tUIKitApplication:<bundle_id>[…]`).
pub fn parse_launchctl_pid(out: &str, bundle_id: &str) -> Option<u32> {
    let label = format!("UIKitApplication:{bundle_id}[");
    out.lines().find_map(|l| {
        let mut cols = l.split_whitespace();
        let pid = cols.next()?.parse().ok()?;
        cols.any(|c| c.starts_with(&label)).then_some(pid)
    })
}

/// Parses `adb shell pidof` output (first pid).
pub fn parse_pid(out: &str) -> Option<u32> {
    out.split_whitespace().next()?.parse().ok()
}

/// Display density from `adb shell wm density` (override wins), as Flutter's
/// device pixel ratio (`density / 160`).
pub fn parse_wm_density(out: &str) -> Option<f64> {
    let get = |prefix: &str| {
        out.lines()
            .find_map(|l| l.trim().strip_prefix(prefix))
            .and_then(|v| v.trim().parse::<f64>().ok())
    };
    get("Override density:")
        .or_else(|| get("Physical density:"))
        .map(|d| d / 160.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real lines captured from a debug app on an Android device and an iOS
    /// simulator, plus a release app (BetterID) that prints no URI.
    const LOGCAT_DEBUG: &str = "\
12-17 21:59:32.942  9969  9996 D nativeloader: Load /data/app/x/base.apk!/lib/arm64-v8a/libflutter.so using class loader ns clns-4: ok
12-17 21:59:33.108  9969  9998 I flutter : [IMPORTANT:flutter/shell/platform/android/android_context_vk_impeller.cc(62)] Using the Impeller rendering backend (Vulkan).
12-17 21:59:33.200  4242  4250 I flutter : The Dart VM service is listening on http://127.0.0.1:40001/other=/
12-17 21:59:33.300  9969  9998 I flutter : The Dart VM service is listening on http://127.0.0.1:38415/Xy_9-AbC=/
";

    const LOGCAT_RELEASE: &str = "\
12-17 21:59:32.942  9969  9996 D nativeloader: Load /data/app/x/base.apk!/lib/arm64-v8a/libflutter.so using class loader ns clns-4: ok
12-17 21:59:33.887  9969  9969 I flutter : ble state powered
12-17 21:59:34.042  9969  9969 I FLTFireBGExecutor: Creating background FlutterEngine instance, with args: []
";

    const SIM_LOG: &str = "\
Timestamp               Ty Process[PID:TID]
2026-12-17 21:56:25.953 Df Runner[23113:8bcde1] (Flutter) flutter: The Dart VM service is listening on http://127.0.0.1:62961/G0yycAhJba0=/
2026-12-17 21:56:31.912 Df log[23137:0] [com.apple.log:] log run noninteractively, args: 'log' 'show' '--predicate' 'eventMessage CONTAINS \"Dart VM service is listening on\"'
";

    const IDEVICESYSLOG: &str = "\
Dec 17 21:56:25.953 Runner(Flutter)[812] <Notice>: flutter: The Dart VM service is listening on http://127.0.0.1:50123/tok3n=/
";

    #[test]
    fn finds_the_uri_for_the_apps_pid_in_logcat() {
        let u = find_last(LOGCAT_DEBUG, Some(9969)).unwrap();
        assert_eq!(u.port, 38415);
        assert_eq!(u.token, "Xy_9-AbC=");
        assert_eq!(u.ws_url(8300), "ws://127.0.0.1:8300/Xy_9-AbC=/ws");
        // Without a pid the last URI in the log wins.
        assert_eq!(find_last(LOGCAT_DEBUG, None).unwrap().port, 38415);
        assert_eq!(find_last(LOGCAT_DEBUG, Some(4242)).unwrap().port, 40001);
        assert!(find_last(LOGCAT_DEBUG, Some(1)).is_none());
    }

    #[test]
    fn release_builds_show_the_engine_but_no_uri() {
        assert!(find_last(LOGCAT_RELEASE, Some(9969)).is_none());
        assert!(shows_flutter_engine(LOGCAT_RELEASE));
        assert!(!shows_flutter_engine(
            "12-17 21:59:32.942  9969  9996 I ActivityThread: native app\n"
        ));
    }

    #[test]
    fn finds_the_uri_in_ios_logs() {
        let u = find_last(SIM_LOG, Some(23113)).unwrap();
        assert_eq!((u.port, u.token.as_str()), (62961, "G0yycAhJba0="));
        // The `log show` process echoing its own predicate is not a match.
        assert_eq!(find_last(SIM_LOG, None).unwrap().port, 62961);
        let u = find_last(IDEVICESYSLOG, Some(812)).unwrap();
        assert_eq!((u.port, u.token.as_str()), (50123, "tok3n="));
    }

    #[test]
    fn parses_old_and_ipv6_forms() {
        let u = parse_line("I/flutter: Observatory listening on http://127.0.0.1:8181/").unwrap();
        assert_eq!((u.port, u.token.as_str()), (8181, ""));
        assert_eq!(u.ws_url(9000), "ws://127.0.0.1:9000/ws");
        let u = parse_line("The Dart VM service is listening on http://[::1]:4444/a=/").unwrap();
        assert_eq!(u.port, 4444);
        assert!(parse_line("The Dart VM service is listening on nonsense").is_none());
    }

    #[test]
    fn finds_a_simulator_apps_pid_in_launchctl_list() {
        let out = "PID\tStatus\tLabel\n\
                   -\t0\tUIKitApplication:dev.aat.sample[1a2b][rb-legacy]\n\
                   23113\t0\tUIKitApplication:dev.aat.sample.extra[9f][rb-legacy]\n\
                   23200\t0\tUIKitApplication:dev.aat.sample[3c4d][rb-legacy]\n";
        assert_eq!(parse_launchctl_pid(out, "dev.aat.sample"), Some(23200));
        assert_eq!(
            parse_launchctl_pid(out, "dev.aat.sample.extra"),
            Some(23113)
        );
        assert_eq!(parse_launchctl_pid(out, "com.other"), None);
    }

    #[test]
    fn debug_output_redacts_the_token() {
        let u =
            parse_line("The Dart VM service is listening on http://127.0.0.1:1/s3cr3t=/").unwrap();
        let d = format!("{u:?}");
        assert!(!d.contains("s3cr3t"), "{d}");
        assert!(d.contains("redacted"), "{d}");
    }

    #[test]
    fn parses_pid_and_density() {
        assert_eq!(parse_pid("9969\n"), Some(9969));
        assert_eq!(parse_pid(""), None);
        assert_eq!(parse_wm_density("Physical density: 440\n"), Some(2.75));
        assert_eq!(
            parse_wm_density("Physical density: 440\nOverride density: 320\n"),
            Some(2.0)
        );
        assert_eq!(parse_wm_density("garbage"), None);
    }
}
