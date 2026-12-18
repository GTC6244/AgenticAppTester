//! Thin adb wrapper over a [`CommandRunner`].

use std::sync::Arc;

use crate::error::Result;
use crate::runner::{Background, Cmd, CommandRunner, Output, run_ok};

pub const UIA2_SERVER_PKG: &str = "io.appium.uiautomator2.server";
pub const UIA2_TEST_PKG: &str = "io.appium.uiautomator2.server.test";
pub const UIA2_INSTRUMENTATION: &str =
    "io.appium.uiautomator2.server.test/androidx.test.runner.AndroidJUnitRunner";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: Option<String>,
}

#[derive(Clone)]
pub struct Adb {
    runner: Arc<dyn CommandRunner>,
    path: String,
}

impl Adb {
    pub fn new(runner: Arc<dyn CommandRunner>, path: impl Into<String>) -> Self {
        Self {
            runner,
            path: path.into(),
        }
    }

    pub fn runner(&self) -> &Arc<dyn CommandRunner> {
        &self.runner
    }

    fn cmd<I, S>(&self, serial: Option<&str>, args: I) -> Cmd
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut all: Vec<String> = Vec::new();
        if let Some(s) = serial {
            all.push("-s".into());
            all.push(s.into());
        }
        all.extend(args.into_iter().map(Into::into));
        Cmd::new(self.path.clone(), all)
    }

    pub async fn devices(&self) -> Result<Vec<AdbDevice>> {
        let out = run_ok(self.runner.as_ref(), &self.cmd(None, ["devices", "-l"])).await?;
        Ok(parse_devices(&out.stdout))
    }

    /// `adb -s <serial> shell <args...>`; non-zero exit is a transport error.
    pub async fn shell<I, S>(&self, serial: &str, args: I) -> Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let cmd = self.cmd(
            Some(serial),
            std::iter::once("shell".to_string()).chain(args.into_iter().map(Into::into)),
        );
        run_ok(self.runner.as_ref(), &cmd).await
    }

    /// Runs `script` in the device shell by piping it to `adb -s <serial> shell`
    /// over stdin. The script text is therefore in no host command line and
    /// not in the argv of the device-side `sh`. Arguments of the commands the
    /// script runs (e.g. `input text <secret>`) still show up in those
    /// processes' device-side argv while they run. The command is marked
    /// sensitive (redacted in logs/errors). The script should end with `exit`
    /// so the shell's exit status (that of the last command) becomes adb's.
    pub async fn shell_stdin_sensitive(&self, serial: &str, script: String) -> Result<Output> {
        let cmd = self.cmd(Some(serial), ["shell"]).stdin(script).sensitive();
        run_ok(self.runner.as_ref(), &cmd).await
    }

    pub async fn forward(&self, serial: &str, host_port: u16, device_port: u16) -> Result<()> {
        let cmd = self.cmd(
            Some(serial),
            [
                "forward".to_string(),
                format!("tcp:{host_port}"),
                format!("tcp:{device_port}"),
            ],
        );
        run_ok(self.runner.as_ref(), &cmd).await.map(|_| ())
    }

    pub async fn remove_forward(&self, serial: &str, host_port: u16) -> Result<()> {
        let cmd = self.cmd(
            Some(serial),
            [
                "forward".to_string(),
                "--remove".into(),
                format!("tcp:{host_port}"),
            ],
        );
        run_ok(self.runner.as_ref(), &cmd).await.map(|_| ())
    }

    /// `adb -s <serial> <args...>`; the exit status is returned as `Output`
    /// (callers that parse failure output, e.g. `install`).
    pub async fn run<I, S>(&self, serial: &str, args: I) -> Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.runner.run(&self.cmd(Some(serial), args)).await
    }

    pub async fn is_package_installed(&self, serial: &str, pkg: &str) -> Result<bool> {
        let out = self.shell(serial, ["pm", "list", "packages", pkg]).await?;
        let want = format!("package:{pkg}");
        Ok(out.stdout.lines().any(|l| l.trim() == want))
    }

    /// Starts the UiA2 helper instrumentation in the background.
    pub async fn start_uia2_instrumentation(&self, serial: &str) -> Result<Box<dyn Background>> {
        let cmd = self.cmd(
            Some(serial),
            [
                "shell",
                "am",
                "instrument",
                "-w",
                "-e",
                "disableAnalytics",
                "true",
                UIA2_INSTRUMENTATION,
            ],
        );
        self.runner.spawn(&cmd).await
    }
}

/// Parses `adb devices -l` output.
pub fn parse_devices(out: &str) -> Vec<AdbDevice> {
    out.lines()
        .filter(|l| !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let serial = parts.next()?.to_string();
            let state = parts.next()?.to_string();
            let model = parts
                .find_map(|p| p.strip_prefix("model:"))
                .map(str::to_string);
            Some(AdbDevice {
                serial,
                state,
                model,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_device_list() {
        let out = "List of devices attached\n\
                   * daemon started successfully\n\
                   emulator-5554          device product:sdk model:sdk_gphone64 device:emu64 transport_id:1\n\
                   R58M123ABC             unauthorized usb:1-1 transport_id:2\n\n";
        let d = parse_devices(out);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].serial, "emulator-5554");
        assert_eq!(d[0].state, "device");
        assert_eq!(d[0].model.as_deref(), Some("sdk_gphone64"));
        assert_eq!(d[1].state, "unauthorized");
    }

    #[tokio::test]
    async fn shell_stdin_sensitive_pipes_the_script_and_redacts() {
        use crate::runner::fake::FakeRunner;

        let r = FakeRunner::new(|_| Ok(Output::ok("")));
        let adb = Adb::new(Arc::new(r.clone()), "adb");
        adb.shell_stdin_sensitive("emu-1", "echo s3cret\nexit\n".into())
            .await
            .unwrap();
        let runs = r.runs.lock().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].program, "adb");
        assert_eq!(runs[0].args, ["-s", "emu-1", "shell"]);
        assert_eq!(runs[0].stdin.as_deref(), Some("echo s3cret\nexit\n"));
        assert!(runs[0].sensitive);
        assert!(!format!("{:?}", runs[0]).contains("s3cret"));
    }

    #[tokio::test]
    async fn shell_stdin_sensitive_failure_hides_command_and_stderr() {
        use crate::runner::fake::FakeRunner;

        let r = FakeRunner::new(|_| Ok(Output::fail(1, "input: bad s3cret")));
        let adb = Adb::new(Arc::new(r), "adb");
        let e = adb
            .shell_stdin_sensitive("emu-1", "input text s3cret\nexit\n".into())
            .await
            .unwrap_err();
        assert!(!e.message.contains("s3cret"), "{}", e.message);
        assert!(e.message.contains("exited with 1"), "{}", e.message);
    }
}
