//! Starting a GUI application the server does not wait for: the schematic
//! viewer and KiCad itself.
//!
//! A successful `spawn()` only means `exec` worked. An application that cannot
//! open a window, such as one started without a display on Linux, exits a
//! moment later, so the caller watches it before reporting a launch (#702,
//! #764).

use std::process::Stdio;
use std::time::Duration;

/// How long an application must stay up before it counts as launched. One
/// that cannot open a window exits well inside this (#702, #764).
pub(crate) const STARTUP_WINDOW: Duration = Duration::from_secs(1);

/// Stderr lines quoted when the application exits during startup, and the
/// length each is cut to, so a huge panic message cannot flood the tool result.
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_CHARS: usize = 500;

/// How long to wait for the rest of a dead application's stderr. A process it
/// started, such as a `kicad-cli` render, can still be writing after it exits.
const STDERR_DRAIN: Duration = Duration::from_millis(500);

/// A spawned application, watched until the caller decides it is up.
pub(crate) struct Launch {
    name: &'static str,
    child: tokio::process::Child,
    /// An unnamed temporary file, read only once the application is gone.
    stderr: std::fs::File,
}

/// Spawns `cmd` as `name`, as an application that survives this server.
///
/// stdin and stdout carry the stdio transport's JSON-RPC stream, so the
/// application must not hold them. Its stderr goes to a file, because a pipe
/// whose reader has exited can end whoever writes to it next, and KiCad may
/// hold unsaved work. On Unix it gets its own process group, so that a signal
/// sent to the server's group does not reach it.
pub(crate) fn spawn(mut cmd: std::process::Command, name: &'static str) -> std::io::Result<Launch> {
    let stderr = tempfile::tempfile()?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let child = tokio::process::Command::from(cmd).spawn()?;
    Ok(Launch {
        name,
        child,
        stderr,
    })
}

/// The last lines of a finished application's stderr file.
fn file_tail(file: &mut std::fs::File) -> String {
    use std::io::{Read, Seek, SeekFrom};
    // Every quoted line at its longest in four-byte characters fits in this.
    const WINDOW: u64 = (STDERR_TAIL_LINES * STDERR_LINE_CHARS * 4) as u64;
    let mut bytes = Vec::new();
    let read = file
        .seek(SeekFrom::End(0))
        .and_then(|length| file.seek(SeekFrom::Start(length.saturating_sub(WINDOW))))
        .and_then(|_| file.read_to_end(&mut bytes));
    if read.is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .take(STDERR_TAIL_LINES)
        .map(|line| line.chars().take(STDERR_LINE_CHARS).collect())
        .collect();
    lines.reverse();
    lines.join("\n")
}

impl Launch {
    /// The operating system's process id, while the application is running.
    pub(crate) fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Waits up to `window` for the application to exit. `Ok` means it is
    /// still running; an exit is reported with its status and stderr tail.
    pub(crate) async fn watch(&mut self, window: Duration) -> Result<(), String> {
        match tokio::time::timeout(window, self.child.wait()).await {
            Err(_still_running) => Ok(()),
            Ok(status) => Err(self.describe_exit(status).await),
        }
    }

    /// Waits for the application to exit and describes the exit.
    pub(crate) async fn exited(&mut self) -> String {
        let status = self.child.wait().await;
        self.describe_exit(status).await
    }

    async fn describe_exit(&mut self, status: std::io::Result<std::process::ExitStatus>) -> String {
        let status = match status {
            Ok(status) => status,
            Err(e) => return format!("Failed to check the {} process: {e}", self.name),
        };
        tokio::time::sleep(STDERR_DRAIN).await;
        let tail = file_tail(&mut self.stderr);
        let name = self.name;
        if tail.is_empty() {
            format!("{name} exited during startup ({status}) with no stderr output.")
        } else {
            format!("{name} exited during startup ({status}). Its stderr ended with:\n{tail}")
        }
    }
}

/// `sh` stands in for the application, so these run on Unix only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    /// Spawns `script` and watches it for long enough that any exit counts.
    async fn launch(script: &str) -> Result<(), String> {
        spawn(sh(script), "Test app")
            .expect("sh spawns")
            .watch(Duration::from_secs(10))
            .await
    }

    /// The panic tao prints when GTK cannot open a display, then the exit
    /// code a Rust panic gives, as #702's reproduction recorded them.
    #[tokio::test]
    async fn an_app_that_crashes_on_startup_is_a_failed_launch() {
        let err =
            launch("echo 'starting' >&2; echo 'Failed to initialize gtk backend!' >&2; exit 101")
                .await
                .expect_err("an exit inside the window must not count as launched");
        assert!(err.starts_with("Test app exited during startup"), "{err}");
        assert!(err.contains("101"), "exit status missing: {err}");
        assert!(
            err.contains("Failed to initialize gtk backend!"),
            "stderr missing: {err}"
        );
    }

    #[tokio::test]
    async fn a_clean_exit_during_startup_is_still_a_failed_launch() {
        let err = launch("exit 0")
            .await
            .expect_err("an app that exits shows no window");
        assert!(err.contains("no stderr output"), "{err}");
    }

    #[tokio::test]
    async fn only_the_tail_of_a_long_stderr_is_quoted() {
        let err = launch("i=1; while [ $i -le 30 ]; do echo line$i >&2; i=$((i+1)); done; exit 1")
            .await
            .unwrap_err();
        assert!(err.contains("line11\n") && err.ends_with("line30"), "{err}");
        assert!(!err.contains("line10\n"), "{err}");
    }

    #[tokio::test]
    async fn a_very_long_stderr_line_is_cut() {
        let err = launch("printf '%2000s\\n' '' | tr ' ' a >&2; exit 1")
            .await
            .unwrap_err();
        assert!(err.ends_with(&"a".repeat(500)), "{err}");
        assert!(!err.contains(&"a".repeat(501)), "{err}");
    }

    /// A `kicad-cli` render the viewer started can still be writing after
    /// the viewer itself has exited.
    #[tokio::test]
    async fn stderr_from_a_child_the_app_started_is_still_quoted() {
        let err = launch("(sleep 0.2; echo 'render failed' >&2) & exit 1")
            .await
            .unwrap_err();
        assert!(err.ends_with("render failed"), "{err}");
    }

    /// stdin and stdout are the stdio transport's JSON-RPC stream.
    #[tokio::test]
    async fn the_app_does_not_hold_the_servers_stdin_or_stdout() {
        let err = launch(
            "[ /dev/fd/0 -ef /dev/null ] && [ /dev/fd/1 -ef /dev/null ] \\
             && echo detached >&2; exit 1",
        )
        .await
        .unwrap_err();
        assert!(err.ends_with("detached"), "{err}");
    }

    #[tokio::test]
    async fn an_app_still_running_after_the_window_is_launched() {
        spawn(sh("sleep 3"), "Test app")
            .expect("sh spawns")
            .watch(Duration::from_millis(200))
            .await
            .expect("an app that outlives the window is up");
    }

    /// Collecting the last of stderr takes time of its own, which must not
    /// make an exit near the end of the window look like a running app.
    #[tokio::test]
    async fn an_exit_late_in_the_window_is_still_a_failed_launch() {
        let err = spawn(sh("sleep 0.3; echo gone >&2; exit 3"), "Test app")
            .expect("sh spawns")
            .watch(Duration::from_millis(600))
            .await
            .unwrap_err();
        assert!(err.ends_with("gone"), "{err}");
    }

    /// The IPC wait watches in short windows; an exit between two of them
    /// must still be seen.
    #[tokio::test]
    async fn an_exit_after_an_earlier_window_is_still_reported() {
        let mut app = spawn(sh("sleep 0.3; echo gone >&2; exit 3"), "Test app").expect("sh spawns");
        app.watch(Duration::from_millis(50))
            .await
            .expect("still starting");
        let err = app.watch(Duration::from_secs(10)).await.unwrap_err();
        assert!(err.contains('3') && err.ends_with("gone"), "{err}");
    }

    /// The MCP client can restart the server at any time, and a KiCad it
    /// launched may hold unsaved work. Writing to a pipe nobody reads any more
    /// would kill it.
    #[test]
    fn an_app_survives_the_server_and_can_still_write_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let alive = dir.path().join("alive");
        let mut cmd = sh("sleep 0.5; echo warning >&2; echo more >&2; : > \"$ALIVE\"");
        cmd.env("ALIVE", &alive);
        let server = tokio::runtime::Runtime::new().unwrap();
        server.block_on(async {
            spawn(cmd, "Test app").expect("sh spawns");
        });
        drop(server);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !alive.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the app died with the server"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
