//! Opening one board in KiCad's PCB editor and reaching that editor afterwards.
//!
//! A PCB editor started on its own is a separate KiCad process. The first
//! KiCad to start owns the default IPC socket, so an editor launched beside a
//! running project manager listens on `api-<pid>.sock` instead, and the
//! endpoint this server was configured with keeps answering for the manager.
//! [`BoardEditors`] remembers which endpoint holds which board. The binding is
//! per board on purpose: moving the whole session to the new endpoint would
//! make a board still open in the manager look closed, and a closed board is
//! one Konnect may edit on disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use konnect_ipc::{redact_endpoint, BoardProbe, KiCadIpcClient};
use serde_json::json;
use tokio::sync::watch;

use super::board_session::board_key;
use super::live_board::{editor_lock, EditorLock};
use super::{launch, ToolContext};
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;

/// Pause between two rounds of asking for the board.
const POLL: Duration = Duration::from_millis(500);

/// How long one endpoint may take to answer one question.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the first look for an already open board may take in total, when
/// the caller's own timeout is shorter or it does not want to wait.
const FIRST_LOOK: Duration = Duration::from_secs(5);

/// What this module asks the machine, replaceable so that a test neither finds
/// nor contacts a KiCad the developer has open.
pub(crate) struct Host {
    /// Every KiCad endpoint of this user.
    endpoints: Box<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Where one KiCad process may be listening.
    process_endpoints: Box<dyn Fn(u32) -> Vec<String> + Send + Sync>,
    /// Whether any KiCad with a window is running.
    kicad_running: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Default for Host {
    #[cfg(not(test))]
    fn default() -> Self {
        Host {
            endpoints: Box::new(konnect_ipc::detect_ipc_addresses),
            process_endpoints: Box::new(konnect_ipc::ipc_addresses_of_process),
            kicad_running: Box::new(super::verification::is_kicad_running),
        }
    }

    #[cfg(test)]
    fn default() -> Self {
        Host {
            endpoints: Box::new(Vec::new),
            process_endpoints: Box::new(|_| Vec::new()),
            kicad_running: Box::new(|| false),
        }
    }
}

/// An editor this process started whose board has not answered yet.
#[derive(Clone)]
struct Started {
    pid: u32,
    /// Describes the exit once the editor is gone.
    exit: watch::Receiver<Option<String>>,
}

#[derive(Default)]
pub(crate) struct BoardEditors {
    host: Arc<Host>,
    /// Board -> the endpoint its editor answered at, when that is not the
    /// configured one.
    endpoints: Mutex<HashMap<PathBuf, String>>,
    /// The endpoint of the KiCad that `launch_kicad_ui` started, for a server
    /// that has none configured. It never replaces a configured one.
    launched: Mutex<Option<String>>,
    /// Held for a whole [`open_board`] call, so two calls cannot both decide
    /// that a board needs an editor.
    started: tokio::sync::Mutex<HashMap<PathBuf, Started>>,
}

impl BoardEditors {
    /// Where the editor holding `board` was found, while it can still be there.
    pub(crate) fn endpoint_of(&self, board: &Path) -> Option<String> {
        let mut endpoints = self.endpoints.lock().expect("board endpoints poisoned");
        let key = board_key(board);
        let endpoint = endpoints.get(&key)?.clone();
        if konnect_ipc::ipc_address_owner_exited(&endpoint) {
            endpoints.remove(&key);
            return None;
        }
        Some(endpoint)
    }

    /// Where the KiCad started for a server without an endpoint answers, while
    /// it can still be there.
    pub(crate) fn launched_endpoint(&self) -> Option<String> {
        let mut launched = self.launched.lock().expect("launched endpoint poisoned");
        if launched
            .as_deref()
            .is_some_and(konnect_ipc::ipc_address_owner_exited)
        {
            *launched = None;
        }
        launched.clone()
    }

    pub(crate) fn use_launched(&self, endpoint: &str) {
        *self.launched.lock().expect("launched endpoint poisoned") = Some(endpoint.to_string());
    }

    /// The endpoints at which some KiCad answers now. One that is about to be
    /// started will not be found at any of them.
    pub(crate) async fn occupied_endpoints(&self) -> Vec<String> {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || {
            // Any absolute path nobody has open: only whether it answers counts.
            let any = std::env::temp_dir().join("konnect-no-such-board.kicad_pcb");
            let mut endpoints = (host.endpoints)();
            endpoints.retain(|endpoint| {
                let probe = KiCadIpcClient::new(endpoint).probe_board(&any, PROBE_TIMEOUT);
                !matches!(probe, BoardProbe::Unreachable(_))
            });
            endpoints
        })
        .await
        .unwrap_or_default()
    }

    /// Where the process `pid` may be listening now, except at `occupied`.
    pub(crate) fn endpoints_of_process(
        &self,
        pid: u32,
        occupied: &[String],
    ) -> impl FnOnce() -> Vec<String> + Send + 'static {
        let host = Arc::clone(&self.host);
        let occupied = occupied.to_vec();
        move || {
            let mut endpoints = (host.process_endpoints)(pid);
            endpoints.retain(|endpoint| !occupied.contains(endpoint));
            endpoints
        }
    }

    fn bind(&self, board: &Path, endpoint: &str, configured: &str) {
        let mut endpoints = self.endpoints.lock().expect("board endpoints poisoned");
        if endpoint == configured {
            endpoints.remove(&board_key(board));
        } else {
            endpoints.insert(board_key(board), endpoint.to_string());
        }
    }
}

/// One round of asking endpoints about a board.
#[derive(Default)]
struct Round {
    open_at: Option<String>,
    /// What every endpoint that was reached said instead.
    others: Vec<(String, BoardProbe)>,
}

impl Round {
    /// Some KiCad was reached and might still turn out to hold the board.
    fn undecided(&self) -> bool {
        self.others
            .iter()
            .any(|(_, probe)| matches!(probe, BoardProbe::Unanswered(_)))
    }

    fn describe(&self) -> String {
        if self.others.is_empty() {
            return "no KiCad IPC endpoint answered. If the editor's window is open, enable \
                    Preferences > Plugins > 'Enable KiCad API' in KiCad and restart it"
                .to_string();
        }
        self.others
            .iter()
            .map(|(endpoint, probe)| {
                let said = match probe {
                    BoardProbe::OtherBoards(open) if open.is_empty() => {
                        "has no board open yet".to_string()
                    }
                    BoardProbe::OtherBoards(open) => format!("holds only {}", open.join(", ")),
                    BoardProbe::NoPcbEditor => {
                        "has no PCB editor (this is how the project manager answers)".to_string()
                    }
                    BoardProbe::Unanswered(reason) => format!(
                        "gave no usable answer ({reason}); it may still be starting, or be \
                         waiting for someone to answer a dialog"
                    ),
                    BoardProbe::Open | BoardProbe::Unreachable(_) => return String::new(),
                };
                format!("{} {said}", redact_endpoint(endpoint))
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

async fn ask(board: &Path, mut endpoints: Vec<String>, budget: Duration) -> Round {
    let mut seen = std::collections::HashSet::new();
    endpoints.retain(|endpoint| !endpoint.trim().is_empty() && seen.insert(endpoint.clone()));
    let asked = endpoints.clone();
    let board = board.to_path_buf();
    let round = tokio::task::spawn_blocking(move || {
        let mut round = Round::default();
        for endpoint in endpoints {
            match KiCadIpcClient::new(&endpoint).probe_board(&board, PROBE_TIMEOUT) {
                BoardProbe::Open => {
                    round.open_at = Some(endpoint);
                    break;
                }
                BoardProbe::Unreachable(_) => {}
                other => round.others.push((endpoint, other)),
            }
        }
        round
    });
    match tokio::time::timeout(budget, round).await {
        Ok(Ok(round)) => round,
        _ => Round {
            open_at: None,
            others: asked
                .into_iter()
                .map(|endpoint| {
                    let probe = BoardProbe::Unanswered("no reply in time".to_string());
                    (endpoint, probe)
                })
                .collect(),
        },
    }
}

/// Make sure `board` is open in a PCB editor this server can talk to.
///
/// Nothing is launched when an endpoint already holds the board, when an
/// editor started by an earlier call is still coming up, or when KiCad's lock
/// file says another running KiCad has it.
pub(crate) async fn open_board(
    ctx: &ToolContext,
    board: &Path,
    wait_ready: bool,
    timeout: Duration,
) -> CallToolResult {
    let board = match checked_board_path(board) {
        Ok(board) => board,
        Err(refusal) => return refusal,
    };
    let editors = &ctx.board_editors;
    let configured = ctx.ipc_address();
    let deadline = Instant::now() + timeout;
    let mut started = editors.started.lock().await;
    let key = board_key(&board);
    let mut launched = false;

    let mut round = ask(
        &board,
        known_endpoints(editors, &board, &configured).await,
        timeout.max(FIRST_LOOK),
    )
    .await;
    loop {
        if let Some(endpoint) = round.open_at {
            started.remove(&key);
            editors.bind(&board, &endpoint, &configured);
            ctx.board_session.observe_live(&board);
            return opened(&board, &endpoint, &configured, launched);
        }

        let editor = match started.get(&key) {
            // An editor from an earlier call that has since gone away.
            Some(editor) if !launched && editor.exit.borrow().is_some() => {
                started.remove(&key);
                None
            }
            editor => editor.cloned(),
        };
        let mut editor = match editor {
            Some(editor) => editor,
            None => match lock_holder(editors, &board).await {
                Some(lock) if wait_ready && round.undecided() && Instant::now() < deadline => {
                    tracing::debug!(lock, "waiting for the KiCad that holds the board to answer");
                    tokio::time::sleep(POLL).await;
                    let endpoints = known_endpoints(editors, &board, &configured).await;
                    round = ask(&board, endpoints, remaining(deadline)).await;
                    continue;
                }
                Some(lock) => return held_elsewhere(&board, &lock, &round),
                None => match start_editor(ctx, &board) {
                    Ok(editor) => {
                        launched = true;
                        started.insert(key.clone(), editor.clone());
                        editor
                    }
                    Err(failure) => return failure,
                },
            },
        };

        let pause = if wait_ready {
            POLL
        } else {
            launch::STARTUP_WINDOW
        };
        tokio::select! {
            message = exited(&mut editor) => {
                started.remove(&key);
                return editor_exited(&board, &message);
            }
            () = tokio::time::sleep(pause) => {}
        }
        if !wait_ready {
            return CallToolResult::json(&json!({
                "launched": launched,
                "already_open": false,
                "ipc_ready": null,
                "board_ready": null,
                "board": board.display().to_string(),
                "note": "The PCB editor is starting. Call launch_kicad_ui again with the same \
                         board to wait for it; that does not launch a second editor. Until then \
                         live board tools may not reach it."
            }));
        }

        let host = Arc::clone(&editors.host);
        let pid = editor.pid;
        let mut endpoints = tokio::task::spawn_blocking(move || (host.process_endpoints)(pid))
            .await
            .unwrap_or_default();
        endpoints.push(configured.clone());
        let next = ask(&board, endpoints, remaining(deadline));
        round = tokio::select! {
            round = next => round,
            message = exited(&mut editor) => {
                started.remove(&key);
                return editor_exited(&board, &message);
            }
        };
        if round.open_at.is_none() && Instant::now() >= deadline {
            return timed_out(&board, pid, launched, timeout, &round);
        }
    }
}

/// Never so short that an endpoint able to answer is cut off.
fn remaining(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(500))
}

fn checked_board_path(board: &Path) -> Result<PathBuf, CallToolResult> {
    if !board
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("kicad_pcb"))
    {
        return Err(super::invalid_arg("board", "must be a .kicad_pcb file"));
    }
    if !board.is_file() {
        return Err(CallToolResult::error_kind(
            ToolErrorKind::FileNotFound {
                path: board.display().to_string(),
            },
            format!("Board file not found: {}", board.display()),
        ));
    }
    // The editor does not share this process's idea of a relative path.
    std::path::absolute(board).map_err(|error| super::invalid_arg("board", &error.to_string()))
}

async fn known_endpoints(editors: &BoardEditors, board: &Path, configured: &str) -> Vec<String> {
    let mut endpoints = vec![configured.to_string()];
    endpoints.extend(editors.endpoint_of(board));
    let host = Arc::clone(&editors.host);
    endpoints.extend(
        tokio::task::spawn_blocking(move || (host.endpoints)())
            .await
            .unwrap_or_default(),
    );
    endpoints
}

/// The evidence that a running KiCad already has this board, if there is any.
///
/// KiCad leaves the lock behind when it crashes and then offers to override it
/// by itself, so a lock with no KiCad running does not stand in the way.
async fn lock_holder(editors: &BoardEditors, board: &Path) -> Option<String> {
    let lock = match editor_lock(board) {
        EditorLock::Absent => return None,
        EditorLock::Present(path) => format!("its lock file '{}' exists", path.display()),
        EditorLock::Unreadable(path, error) => {
            format!(
                "its lock file '{}' cannot be checked ({error})",
                path.display()
            )
        }
    };
    let host = Arc::clone(&editors.host);
    tokio::task::spawn_blocking(move || (host.kicad_running)())
        .await
        .unwrap_or(true)
        .then_some(lock)
}

fn start_editor(ctx: &ToolContext, board: &Path) -> Result<Started, CallToolResult> {
    let config = &ctx.config;
    let binary = crate::kicad_install::find_pcb_editor(&config.kicad_binary, &config.kicad_cli)
        .ok_or_else(|| {
            unavailable(
                "no PCB editor executable was found",
                "No PCB editor (pcbnew) was found beside the configured KiCad, so nothing was \
                 launched. Set kicad_binary to the full path of KiCad's executable, or open the \
                 board in KiCad by hand."
                    .to_string(),
            )
        })?;
    let mut command = std::process::Command::new(&binary);
    // These name the KiCad that started this server, not the one starting now.
    command
        .arg(board)
        .env_remove("KICAD_API_SOCKET")
        .env_remove("KICAD_API_TOKEN");
    let failed = |reason: String| {
        CallToolResult::error(format!(
            "Failed to launch the KiCad PCB editor ({}): {reason}",
            binary.display()
        ))
    };
    let mut editor = launch::spawn(command, "The KiCad PCB editor")
        .map_err(|error| failed(error.to_string()))?;
    let pid = editor
        .id()
        .ok_or_else(|| failed("it has no process id".to_string()))?;
    let (sender, exit) = watch::channel(None);
    // Also reaps the process, so that its id reads as gone once it is.
    tokio::spawn(async move {
        let message = editor.exited().await;
        let _ = sender.send(Some(message));
    });
    Ok(Started { pid, exit })
}

async fn exited(editor: &mut Started) -> String {
    match editor.exit.wait_for(Option::is_some).await {
        Ok(message) => message.clone().unwrap_or_default(),
        Err(_) => "The KiCad PCB editor can no longer be watched.".to_string(),
    }
}

fn unavailable(reason: &str, message: String) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::EditorUnavailable {
            editor: "pcb".to_string(),
            reason: reason.to_string(),
        },
        message,
    )
}

fn opened(board: &Path, endpoint: &str, configured: &str, launched: bool) -> CallToolResult {
    let mut result = json!({
        "launched": launched,
        "already_open": !launched,
        "ipc_ready": true,
        "board_ready": true,
        "board": board.display().to_string(),
        "ipc_endpoint": redact_endpoint(endpoint),
    });
    if endpoint != configured {
        result["note"] = json!(
            "This board's PCB editor answers at its own IPC endpoint, not the configured one. \
             Tools that take this board's path now use it. Tools that do not take one, such as \
             the editor selection tools and save_project without board, still ask the configured \
             endpoint."
        );
    }
    CallToolResult::json(&result)
}

fn editor_exited(board: &Path, message: &str) -> CallToolResult {
    unavailable(
        "the PCB editor exited before it held the board",
        format!(
            "'{}' is not open in a PCB editor Konnect can reach. {message}",
            board.display()
        ),
    )
}

fn held_elsewhere(board: &Path, lock: &str, round: &Round) -> CallToolResult {
    unavailable(
        "another KiCad appears to hold the board and does not answer for it",
        format!(
            "Nothing was launched: KiCad is running and '{}' looks open already, because {lock}. \
             Asked for the board: {}. If a KiCad window shows this board, answer any dialog in it \
             and check that its IPC API is enabled, then call this again. If none does, the lock \
             is left over from a crash: open the board once in KiCad by hand, which offers to \
             override it.",
            board.display(),
            round.describe()
        ),
    )
}

fn timed_out(
    board: &Path,
    pid: u32,
    launched: bool,
    timeout: Duration,
    round: &Round,
) -> CallToolResult {
    let when = if launched {
        "was launched"
    } else {
        "launched by an earlier call is still running"
    };
    unavailable(
        "timed out waiting for the PCB editor to hold the board",
        format!(
            "The KiCad PCB editor {when} (process {pid}), but '{}' did not answer within {} \
             seconds: {}. The editor was left running. Call launch_kicad_ui again with the same \
             board to keep waiting; that does not launch a second one.",
            board.display(),
            timeout.as_secs(),
            round.describe()
        ),
    )
}

/// A link to `/bin/sh` stands in for the PCB editor and runs the board file as
/// its script, so these run on Unix only. The fake installation is always
/// named explicitly: nothing here may find a real KiCad.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support::MockIpcServer;
    use crate::tools::pcb_board::board_mock::{
        ctx_talking_to, spawn_kicad_holding_board, spawn_project_manager,
    };
    use konnect_ipc::gen::kiapi;
    use std::sync::atomic::{AtomicBool, Ordering};

    const LONG: Duration = Duration::from_secs(20);

    struct Desk {
        dir: tempfile::TempDir,
        board: PathBuf,
    }

    impl Desk {
        /// A board whose fake editor notes each start and then does `then`.
        fn new(then: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let contents = dir.path().join("KiCad.app/Contents");
            let bundle = contents.join("Applications/pcbnew.app/Contents/MacOS");
            std::fs::create_dir_all(contents.join("MacOS")).unwrap();
            std::fs::create_dir_all(&bundle).unwrap();
            std::fs::write(contents.join("MacOS/kicad"), "").unwrap();
            std::os::unix::fs::symlink("/bin/sh", bundle.join("pcbnew")).unwrap();
            let board = dir.path().join("board.kicad_pcb");
            std::fs::write(&board, format!("echo started >> \"$0.starts\"\n{then}\n")).unwrap();
            Desk { dir, board }
        }

        fn context(&self, configured: &str, host: Host) -> ToolContext {
            let mut ctx = ctx_talking_to(configured.to_string());
            ctx.config.kicad_binary = self
                .dir
                .path()
                .join("KiCad.app/Contents/MacOS/kicad")
                .display()
                .to_string();
            ctx.board_editors.host = Arc::new(host);
            ctx
        }

        fn starts(&self) -> usize {
            std::fs::read_to_string(self.dir.path().join("board.kicad_pcb.starts"))
                .map(|starts| starts.lines().count())
                .unwrap_or(0)
        }

        fn lock(&self) -> PathBuf {
            konnect_sexp::writer::kicad_editor_lock_path(&self.board).unwrap()
        }
    }

    /// A launched editor is reachable only at `address`, its own endpoint.
    fn editor_at(address: &str) -> Host {
        let address = address.to_string();
        Host {
            process_endpoints: Box::new(move |_| vec![address.clone()]),
            ..Host::default()
        }
    }

    fn body(result: &CallToolResult) -> serde_json::Value {
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("text result")
        };
        serde_json::from_str(text).unwrap_or_else(|_| json!({ "message": text }))
    }

    fn message(result: &CallToolResult) -> String {
        body(result)["message"].as_str().unwrap().to_string()
    }

    /// The case the issue is about: the project manager owns the configured
    /// endpoint, the new editor gets another, and a later board tool must
    /// reach the editor while the manager keeps its own endpoint.
    #[tokio::test]
    async fn an_editor_beside_a_project_manager_is_opened_and_stays_reachable() {
        let desk = Desk::new("sleep 3");
        let manager = spawn_project_manager();
        let editor = spawn_kicad_holding_board(&desk.board, |_| None);
        let ctx = desk.context(manager.address(), editor_at(editor.address()));

        let result = open_board(&ctx, &desk.board, true, LONG).await;

        let opened = body(&result);
        assert_eq!(opened["board_ready"], true, "{opened}");
        assert_eq!(opened["launched"], true);
        assert_eq!(opened["ipc_endpoint"], editor.address());
        assert!(opened["note"].is_string(), "the second endpoint is stated");
        assert_eq!(desk.starts(), 1);

        assert!(matches!(
            crate::tools::live_board::observe(&ctx, &desk.board, |_, _| Ok(()))
                .await
                .unwrap(),
            crate::tools::live_board::LiveBoard::Answered(())
        ));
        // Another board is still asked about where it was before.
        assert_eq!(
            ctx.ipc_address_for(&desk.dir.path().join("other.kicad_pcb")),
            manager.address()
        );

        let again = body(&open_board(&ctx, &desk.board, true, LONG).await);
        assert_eq!(again["already_open"], true, "{again}");
        assert_eq!(again["launched"], false);
        assert_eq!(desk.starts(), 1, "nothing is launched twice");
    }

    /// Calls a verification tool, with `/bin/sh` as KiCad.
    async fn call(ctx: &Arc<ToolContext>, tool: &str, args: serde_json::Value) -> CallToolResult {
        let tool = crate::tools::verification::tools()
            .into_iter()
            .find(|definition| definition.name == tool)
            .unwrap();
        (tool.handler)(&args, Arc::clone(ctx)).await.unwrap()
    }

    /// A server that found no KiCad when it started, and a project script that
    /// keeps the fake KiCad running.
    fn unresolved(desk: &Desk, host: Host) -> (Arc<ToolContext>, serde_json::Value) {
        let mut ctx = desk.context("", host);
        ctx.config.kicad_binary = "/bin/sh".to_string();
        let project = desk.board.display().to_string();
        (
            Arc::new(ctx),
            json!({ "project": project, "timeout_seconds": 5 }),
        )
    }

    /// An MCP client usually starts the server before anyone opens KiCad. The
    /// wait used to ping the empty address until it timed out.
    #[tokio::test]
    async fn a_kicad_launched_by_a_server_that_had_no_endpoint_is_found_and_used() {
        let desk = Desk::new("sleep 7");
        let manager = spawn_project_manager();
        let (ctx, args) = unresolved(&desk, editor_at(manager.address()));

        let launched = body(&call(&ctx, "launch_kicad_ui", args).await);

        assert_eq!(launched["ipc_ready"], true, "{launched}");
        assert_eq!(launched["board_ready"], false, "{launched}");
        // Ready means that the tools that name no board can reach it too.
        let health = body(&call(&ctx, "check_kicad_ui", json!({})).await);
        assert_eq!(health["ipc_responsive"], true, "{health}");
    }

    /// The default socket may belong to a KiCad that was there before. Its
    /// answer says nothing about the one that was just started.
    #[tokio::test]
    async fn another_kicads_answer_does_not_make_the_launched_one_ready() {
        let desk = Desk::new("sleep 7");
        let other = spawn_project_manager();
        let address = other.address().to_string();
        let host = Host {
            endpoints: Box::new(move || vec![address.clone()]),
            ..editor_at(other.address())
        };
        let (ctx, mut args) = unresolved(&desk, host);
        args["timeout_seconds"] = json!(1);

        let launched = body(&call(&ctx, "launch_kicad_ui", args).await);

        assert_eq!(launched["launched"], true, "{launched}");
        assert_eq!(launched["ipc_ready"], false, "{launched}");
        let health = body(&call(&ctx, "check_kicad_ui", json!({})).await);
        assert_eq!(health["ipc_responsive"], false, "{health}");
    }

    #[tokio::test]
    async fn a_board_open_at_the_configured_endpoint_launches_nothing() {
        let desk = Desk::new("sleep 3");
        let editor = spawn_kicad_holding_board(&desk.board, |_| None);
        let ctx = desk.context(editor.address(), Host::default());

        let result = body(&open_board(&ctx, &desk.board, true, LONG).await);

        assert_eq!(result["already_open"], true, "{result}");
        assert!(result["note"].is_null(), "{result}");
        assert_eq!(desk.starts(), 0);
    }

    /// An editor the user opened by hand next to the project manager.
    #[tokio::test]
    async fn a_board_open_at_another_endpoint_is_adopted_without_launching() {
        let desk = Desk::new("sleep 3");
        let manager = spawn_project_manager();
        let editor = spawn_kicad_holding_board(&desk.board, |_| None);
        let address = editor.address().to_string();
        let host = Host {
            endpoints: Box::new(move || vec![address.clone()]),
            ..Host::default()
        };
        let ctx = desk.context(manager.address(), host);

        let result = body(&open_board(&ctx, &desk.board, true, LONG).await);

        assert_eq!(result["already_open"], true, "{result}");
        assert_eq!(desk.starts(), 0);
        assert_eq!(ctx.ipc_address_for(&desk.board), editor.address());
    }

    /// Answering is not enough: the endpoint must hold this very board.
    #[tokio::test]
    async fn an_editor_holding_another_board_is_a_timeout_and_a_retry_resumes() {
        let desk = Desk::new("sleep 8");
        let other = desk.dir.path().join("other.kicad_pcb");
        let ready = Arc::new(AtomicBool::new(false));
        let editor = {
            let ready = Arc::clone(&ready);
            let (board, other) = (desk.board.clone(), other.clone());
            MockIpcServer::spawn("late-board", move |_| {
                let open = if ready.load(Ordering::SeqCst) {
                    &board
                } else {
                    &other
                };
                kiapi::common::ApiResponse {
                    status: Some(kiapi::common::ApiResponseStatus {
                        status: kiapi::common::ApiStatusCode::AsOk as i32,
                        error_message: String::new(),
                    }),
                    header: None,
                    message: Some(konnect_ipc::builders::pack_any(
                        &kiapi::common::commands::GetOpenDocumentsResponse {
                            documents: vec![crate::tools::pcb_board::board_mock::board_document(
                                &open.to_string_lossy(),
                            )],
                        },
                        "kiapi.common.commands.GetOpenDocumentsResponse",
                    )),
                }
            })
        };
        let ctx = desk.context("", editor_at(editor.address()));

        let result = open_board(&ctx, &desk.board, true, Duration::from_secs(1)).await;
        assert!(result.is_error);
        assert_eq!(body(&result)["error"]["kind"], "editor_unavailable");
        let text = message(&result);
        assert!(text.contains("did not answer within 1 seconds"), "{text}");
        assert!(text.contains("other.kicad_pcb"), "{text}");
        assert_eq!(ctx.ipc_address_for(&desk.board), "", "nothing is adopted");

        ready.store(true, Ordering::SeqCst);
        let result = body(&open_board(&ctx, &desk.board, true, LONG).await);
        assert_eq!(result["board_ready"], true, "{result}");
        assert_eq!(result["launched"], false, "{result}");
        assert_eq!(desk.starts(), 1);
    }

    #[tokio::test]
    async fn an_editor_without_an_api_is_a_timeout_that_says_so() {
        let desk = Desk::new("sleep 3");
        let ctx = desk.context("", Host::default());
        let result = open_board(&ctx, &desk.board, true, Duration::from_secs(1)).await;
        let text = message(&result);
        assert!(result.is_error);
        assert!(text.contains("Enable KiCad API"), "{text}");
    }

    #[tokio::test]
    async fn an_editor_that_exits_ends_the_wait_with_its_stderr() {
        let desk = Desk::new("echo 'cannot open display' >&2; exit 4");
        let ctx = desk.context("", Host::default());
        let begun = Instant::now();
        let result = open_board(&ctx, &desk.board, true, LONG).await;
        let text = message(&result);
        assert!(result.is_error);
        assert!(text.ends_with("cannot open display"), "{text}");
        assert!(begun.elapsed() < Duration::from_secs(10));
        // The next call starts over rather than waiting for a dead editor.
        open_board(&ctx, &desk.board, true, LONG).await;
        assert_eq!(desk.starts(), 2);
    }

    #[tokio::test]
    async fn a_board_locked_by_a_running_kicad_is_not_opened_twice() {
        let desk = Desk::new("sleep 3");
        std::fs::write(desk.lock(), "{}").unwrap();
        let running = Host {
            kicad_running: Box::new(|| true),
            ..Host::default()
        };
        let result = open_board(&desk.context("", running), &desk.board, true, LONG).await;
        let text = message(&result);
        assert!(result.is_error);
        assert!(text.contains("Nothing was launched"), "{text}");
        assert_eq!(desk.starts(), 0);

        // KiCad overrides a lock left by a crash itself.
        let ctx = desk.context("", Host::default());
        open_board(&ctx, &desk.board, false, LONG).await;
        assert_eq!(desk.starts(), 1);
    }

    #[tokio::test]
    async fn not_waiting_claims_nothing_and_a_second_call_attaches() {
        let desk = Desk::new("sleep 5");
        let editor = spawn_kicad_holding_board(&desk.board, |_| None);
        let ctx = desk.context("", editor_at(editor.address()));
        let result = body(&open_board(&ctx, &desk.board, false, LONG).await);
        assert_eq!(result["launched"], true, "{result}");
        assert!(result["board_ready"].is_null(), "{result}");

        let result = body(&open_board(&ctx, &desk.board, true, LONG).await);
        assert_eq!(result["board_ready"], true, "{result}");
        assert_eq!(desk.starts(), 1);
    }

    #[tokio::test]
    async fn a_missing_editor_or_board_launches_nothing() {
        let desk = Desk::new("sleep 3");
        let ctx = desk.context("", Host::default());
        let bundle = desk.dir.path().join("KiCad.app/Contents/Applications");
        std::fs::remove_dir_all(bundle).unwrap();
        let result = open_board(&ctx, &desk.board, true, LONG).await;
        assert!(message(&result).contains("nothing was launched"));

        let missing = open_board(&ctx, &desk.dir.path().join("no.kicad_pcb"), true, LONG).await;
        assert_eq!(body(&missing)["error"]["kind"], "file_not_found");
        let project = open_board(&ctx, &desk.dir.path().join("a.kicad_pro"), true, LONG).await;
        assert_eq!(body(&project)["error"]["kind"], "invalid_argument");
    }

    /// The editor's socket name carries its process id. Once that process is
    /// gone the board is asked about at the configured endpoint again.
    #[test]
    fn an_exited_editors_endpoint_is_forgotten() {
        let editors = BoardEditors::default();
        let board = Path::new("/boards/a.kicad_pcb");
        let mut process = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let endpoint = format!("ipc:///tmp/kicad/api-{}.sock", process.id());
        editors.bind(board, &endpoint, "ipc:///tmp/kicad/api.sock");
        assert_eq!(editors.endpoint_of(board), Some(endpoint));
        process.kill().unwrap();
        process.wait().unwrap();
        assert_eq!(editors.endpoint_of(board), None);
    }

    #[tokio::test]
    async fn save_project_reaches_a_board_at_its_own_endpoint() {
        let desk = Desk::new("");
        let manager = spawn_project_manager();
        let saves = Arc::new(AtomicBool::new(false));
        let editor = {
            let saves = Arc::clone(&saves);
            spawn_kicad_holding_board(&desk.board, move |command| {
                if command.type_url.ends_with("SaveDocument") {
                    saves.store(true, Ordering::SeqCst);
                }
                None
            })
        };
        let ctx = Arc::new(desk.context(manager.address(), Host::default()));
        ctx.board_editors
            .bind(&desk.board, editor.address(), manager.address());
        let save = crate::tools::project::tools()
            .into_iter()
            .find(|tool| tool.name == "save_project")
            .unwrap();
        let call = |args: &serde_json::Value| (save.handler)(args, Arc::clone(&ctx));

        let result = call(&json!({ "board": desk.board })).await.unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(saves.load(Ordering::SeqCst));
        assert!(
            call(&json!({})).await.is_err(),
            "the manager holds no board"
        );
    }
}
