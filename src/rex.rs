use std::{collections::BTreeSet, env, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;

use crate::jira::{DEFAULT_TOKEN_ENVS, valid_token_env};

pub struct Rex {
    client: Option<String>,
    secret_envs: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Window {
    pub window_id: String,
    pub label: String,
}

pub struct Launch {
    pub session_id: String,
    pub window_id: Option<String>,
    pub block_id: String,
}

#[derive(Clone, Debug, Default)]
pub struct Exit {
    pub code: Option<i32>,
}

#[derive(Deserialize)]
struct SessionList {
    sessions: Option<Vec<Session>>,
}

#[derive(Deserialize)]
struct SessionView {
    active_window_id: Option<String>,
    windows: Option<Vec<Window>>,
}

#[derive(Deserialize)]
struct BlockList {
    blocks: serde_json::Value,
}

#[derive(Deserialize)]
pub struct SessionBlock {
    pub block_id: String,
    pub window_id: Option<String>,
}

#[derive(Deserialize)]
struct Identity {
    host_id: String,
    session_id: Option<String>,
    window_id: Option<String>,
    block_id: Option<String>,
}

#[derive(Deserialize)]
struct CreatedSession {
    session_id: String,
    initial_windows: Vec<CreatedWindow>,
}

#[derive(Deserialize)]
struct CreatedWindow {
    window_id: Option<String>,
    block_ids: Vec<String>,
}

/// One OSC 7501 program-status record, as Rex stores it for a block.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct StatusRecord {
    pub state: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub msg: Option<String>,
}

#[derive(Deserialize)]
struct StatusList {
    #[serde(default)]
    records: Vec<StatusRecord>,
}

#[derive(Deserialize)]
struct Process {
    last_exit: Option<ProcessExit>,
}

#[derive(Deserialize)]
struct ProcessExit {
    exit_code: i32,
}

#[derive(Deserialize)]
struct ClientList {
    clients: Option<Vec<Client>>,
}

#[derive(Deserialize)]
struct Client {
    client_id: String,
    connection_state: String,
    info: Option<ClientInfo>,
}

#[derive(Deserialize)]
struct ClientInfo {
    kind: String,
}

struct Location {
    session: String,
    window: String,
    block: String,
}

impl Rex {
    pub fn new(client: Option<String>) -> Self {
        Self {
            client,
            secret_envs: DEFAULT_TOKEN_ENVS.into_iter().map(str::to_owned).collect(),
        }
    }

    pub fn protect_token_env(&mut self, name: Option<&str>) {
        if let Some(name) = name.filter(|name| valid_token_env(name)) {
            self.secret_envs.insert(name.to_owned());
        }
    }

    pub fn token_envs(&self) -> &BTreeSet<String> {
        &self.secret_envs
    }

    fn command(&self) -> Command {
        let mut command = Command::new("rex");
        command
            .args(["--autostart=false", "--timeout=10s"])
            .env_remove("REX_SERVER");
        for name in self.token_envs() {
            command.env_remove(name);
        }
        command
    }

    fn whoami(&self) -> Result<Identity> {
        read_json(self.command().args(["whoami", "--json"]), "whoami")
    }

    pub fn locate_block(&self, block: &str) -> Result<Option<(String, String)>> {
        require_id(block, "block")?;
        let who: Identity = read_json(
            self.command()
                .env("REX_BLOCK", block)
                .args(["whoami", "--json"]),
            "whoami",
        )?;
        if who.block_id.is_none() && who.session_id.is_none() && who.window_id.is_none() {
            return Ok(None);
        }
        let location = who.location(block)?;
        Ok(Some((location.session, location.window)))
    }

    pub fn host_id(&self) -> Result<String> {
        let host_id = self.whoami()?.host_id;
        ensure!(!host_id.trim().is_empty(), "Rex did not report a host ID");
        Ok(host_id)
    }

    pub fn sessions(&self) -> Result<Vec<Session>> {
        let list: SessionList = read_json(self.command().args(["ls", "--json"]), "ls")?;
        Ok(list.sessions.unwrap_or_default())
    }

    pub fn windows(&self, session: &str) -> Result<Vec<Window>> {
        require_id(session, "session")?;
        let view: SessionView = read_json(
            self.command()
                .args(["session", "inspect", session, "--json"]),
            "session inspect",
        )?;
        ensure!(
            view.active_window_id.is_none() || view.windows.as_ref().is_some_and(|w| !w.is_empty()),
            "Rex returned an incomplete window list"
        );
        Ok(view.windows.unwrap_or_default())
    }

    pub fn session_blocks(&self, session: &str) -> Result<Vec<SessionBlock>> {
        require_id(session, "session")?;
        let args = json!({ "session_id": session }).to_string();
        let list: BlockList = read_json(
            self.command()
                .args(["api", "call", "-s", session, "session.list_blocks", &args]),
            "session.list_blocks",
        )?;
        if list.blocks.is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value(list.blocks).context("invalid Rex block list")
    }

    pub fn launch(
        &self,
        session: Option<&str>,
        project: &str,
        ticket: &str,
        cwd: &Path,
        argv: &[String],
    ) -> Result<Launch> {
        require_name(ticket, "ticket")?;
        ensure!(
            argv.first().is_some_and(|arg| !arg.trim().is_empty()),
            "missing launch command"
        );
        let mut command = self.command();
        let operation = if let Some(session) = session {
            require_id(session, "session")?;
            command.args(["window", "new", "-s", session, ticket]);
            "window new"
        } else {
            require_name(project, "project")?;
            command.args(["new", project, "--window", ticket]);
            "new"
        };
        command
            .arg("-c")
            .arg(cwd)
            .args(["--shell=none", "--keep-open", "--json", "--"])
            .args(argv);
        let (session_id, created) = match session {
            Some(session) => (session.to_owned(), read_json(&mut command, operation)?),
            None => {
                let created: CreatedSession = read_json(&mut command, operation)?;
                let window = created
                    .initial_windows
                    .into_iter()
                    .next()
                    .context("Rex new did not return an initial window")?;
                (created.session_id, window)
            }
        };
        resolve_launch(session_id, created, |block| self.locate_block(block)).with_context(|| {
            format!("Rex {operation} succeeded, but its launch IDs could not be resolved")
        })
    }

    pub fn last_exit(&self, session: &str, block: &str) -> Result<Option<Exit>> {
        require_id(session, "session")?;
        require_id(block, "block")?;
        let process: Process = read_json(
            self.command()
                .args(["block", "call", "-s", session, "-b", block, "process"]),
            "block call process",
        )?;
        Ok(process.exit())
    }

    /// What the program in a block last reported about itself (working, blocked, …).
    pub fn program_status(&self, session: &str, block: &str) -> Result<Vec<StatusRecord>> {
        require_id(session, "session")?;
        require_id(block, "block")?;
        let list: StatusList = read_json(
            self.command().args([
                "block",
                "call",
                "-s",
                session,
                "-b",
                block,
                "program_status",
            ]),
            "block call program_status",
        )?;
        Ok(list.records)
    }

    pub fn focus_window(&self, session: &str, window: &str) -> Result<()> {
        if let Some(client) = &self.client {
            return self.select_session(client, session, window);
        }
        // Switching the app you are looking at needs a client. `rex focus` alone only
        // changes the session's active tab on the server, which is invisible while the app
        // shows another session (such as the one Workgents runs in), so prefer the one
        // connected app and fall back to `rex focus` when there is none or several.
        if let Ok(client) = self.default_client() {
            return self.select_session(&client, session, window);
        }
        require_id(session, "session")?;
        require_id(window, "window")?;
        run(
            self.command()
                .env_remove("REX_CLIENT")
                .args(["focus", "-s", session, window]),
            "focus",
        )
        .map(|_| ())
    }

    pub fn focus_session_at(&self, session: &str, window: &str) -> Result<()> {
        let client = match &self.client {
            Some(client) => client.clone(),
            None => self.default_client()?,
        };
        self.select_session(&client, session, window)
    }

    fn select_session(&self, client: &str, session: &str, window: &str) -> Result<()> {
        require_name(client, "client")?;
        require_id(session, "session")?;
        require_id(window, "window")?;
        run(
            self.command()
                .args(["-C", client, "do", "session.select"])
                .arg(format!("session_id={session}"))
                .arg(format!("window_id={window}")),
            "do session.select",
        )
        .map(|_| ())
    }

    fn default_client(&self) -> Result<String> {
        if let Some(client) = env::var_os("REX_CLIENT").filter(|value| !value.is_empty()) {
            return client
                .into_string()
                .ok()
                .context("REX_CLIENT is not valid UTF-8");
        }
        let list: ClientList =
            read_json(self.command().args(["client", "ls", "--json"]), "client ls")?;
        let mut apps = list
            .clients
            .unwrap_or_default()
            .into_iter()
            .filter(|client| {
                client.connection_state == "connected"
                    && client.info.as_ref().is_some_and(|info| info.kind == "app")
            });
        let client = apps.next().context("no Rex app is connected")?;
        ensure!(
            apps.next().is_none(),
            "multiple Rex apps are connected; configure rex.client"
        );
        Ok(client.client_id)
    }

    pub fn interrupt(&self, session: &str, block: &str) -> Result<()> {
        require_id(session, "session")?;
        require_id(block, "block")?;
        if let Some(own) = self.current_location()? {
            ensure!(
                own.block != block,
                "refusing to interrupt the Workgents terminal"
            );
        }
        run(
            self.command()
                .args(["send-key", "-s", session, "-b", block, "ctrl+c"]),
            "send-key",
        )
        .map(|_| ())
    }

    pub fn close_window(&self, session: &str, window: &str) -> Result<()> {
        require_id(session, "session")?;
        require_id(window, "window")?;
        if let Some(own) = self.current_location()? {
            ensure!(
                own.window != window,
                "refusing to close the window containing Workgents"
            );
        }
        // The API takes exact IDs, so a stale ID cannot fall back to a label or the active window.
        let args = json!({ "session_id": session, "window_id": window }).to_string();
        run(
            self.command()
                .args(["api", "call", "-s", session, "session.close_window", &args]),
            "session.close_window",
        )
        .map(|_| ())
    }

    pub fn close_session(&self, session: &str) -> Result<()> {
        require_id(session, "session")?;
        if let Some(own) = self.current_location()? {
            ensure!(
                own.session != session,
                "refusing to close the session containing Workgents"
            );
        }
        let args = json!({ "session_id": session }).to_string();
        run(
            self.command()
                .args(["api", "call", "-s", session, "session.destroy", &args]),
            "session.destroy",
        )
        .map(|_| ())
    }

    fn current_location(&self) -> Result<Option<Location>> {
        let Some(block) = env::var_os("REX_BLOCK") else {
            return Ok(None);
        };
        let lookup = || -> Result<Location> {
            let block = block.to_str().context("invalid REX_BLOCK")?;
            require_id(block, "block")?;
            self.whoami()?.location(block)
        };
        lookup()
            .map(Some)
            .context("refusing Rex operation: cannot verify the Workgents terminal")
    }
}

impl Identity {
    fn location(self, expected_block: &str) -> Result<Location> {
        ensure!(
            self.block_id.as_deref() == Some(expected_block),
            "Rex whoami did not identify REX_BLOCK"
        );
        let session = self
            .session_id
            .context("Rex whoami did not report a session ID")?;
        let window = self
            .window_id
            .context("Rex whoami did not report a window ID")?;
        require_id(&session, "session")?;
        require_id(&window, "window")?;
        Ok(Location {
            session,
            window,
            block: expected_block.to_owned(),
        })
    }
}

impl Process {
    fn exit(self) -> Option<Exit> {
        self.last_exit.map(|status| Exit {
            // Rex uses -1 when the process ended without an exit code (e.g. a signal).
            code: (status.exit_code != -1).then_some(status.exit_code),
        })
    }
}

fn resolve_launch(
    session_id: String,
    created: CreatedWindow,
    locate: impl FnOnce(&str) -> Result<Option<(String, String)>>,
) -> Result<Launch> {
    require_id(&session_id, "session")?;
    let block_id = created
        .block_ids
        .into_iter()
        .next()
        .context("Rex did not return a block ID")?;
    require_id(&block_id, "block")?;
    let (session_id, window_id) = match created.window_id {
        Some(id) => {
            require_id(&id, "window")?;
            (session_id, Some(id))
        }
        None => match locate(&block_id) {
            Ok(Some((session, window))) => (session, Some(window)),
            // Keep the confirmed pane ID even if the window cannot be resolved yet.
            _ => (session_id, None),
        },
    };
    Ok(Launch {
        session_id,
        window_id,
        block_id,
    })
}

fn require_name(name: &str, kind: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && !name.starts_with('-') && !name.chars().any(char::is_control),
        "invalid Rex {kind} name"
    );
    Ok(())
}

fn require_id(id: &str, kind: &str) -> Result<()> {
    // The CLI accepts labels and ID suffixes too. Only pass full server-issued IDs.
    let valid = id.split_once(':').is_some_and(|(prefix, uuid)| {
        prefix == kind
            && uuid.len() == 36
            && uuid.bytes().enumerate().all(|(i, byte)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
                }
            })
    });
    ensure!(valid, "expected a full Rex {kind} ID");
    Ok(())
}

fn read_json<T: DeserializeOwned>(command: &mut Command, operation: &str) -> Result<T> {
    let stdout = run(command, operation)?;
    serde_json::from_slice(&stdout).with_context(|| format!("invalid JSON from rex {operation}"))
}

fn run(command: &mut Command, operation: &str) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("running rex {operation}"))?;
    ensure!(
        output.status.success(),
        "rex {operation} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "session:00000000-0000-0000-0000-000000000001";
    const WINDOW: &str = "window:00000000-0000-0000-0000-000000000002";
    const BLOCK: &str = "block:00000000-0000-0000-0000-000000000003";

    #[test]
    fn parses_program_status_records() {
        let list: StatusList = serde_json::from_value(json!({"records": [
            {"state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Allow?", "updated_at": "2026-12-08T23:32:02+05:30"},
            {"state": "working"}
        ]}))
        .unwrap();
        assert_eq!(list.records.len(), 2);
        assert_eq!(list.records[0].kind.as_deref(), Some("permission"));
        assert_eq!(list.records[1].msg, None);
        let empty: StatusList = serde_json::from_value(json!({})).unwrap();
        assert!(empty.records.is_empty());
    }

    #[test]
    fn parses_session_list_and_window_layout() {
        let list: SessionList = serde_json::from_value(json!({
            "sessions": [{"session_id": SESSION, "label": "DEMO"}]
        }))
        .unwrap();
        let sessions = list.sessions.unwrap();
        assert_eq!(sessions[0].session_id, SESSION);
        assert_eq!(sessions[0].label, "DEMO");
        let view: SessionView = serde_json::from_value(json!({
            "windows": [{"window_id": WINDOW, "label": "DEMO-1", "focused_block_id": BLOCK}]
        }))
        .unwrap();
        assert_eq!(view.windows.unwrap()[0].window_id, WINDOW);
        let empty: SessionList = serde_json::from_str(r#"{"sessions":null}"#).unwrap();
        assert!(empty.sessions.unwrap_or_default().is_empty());
    }

    #[test]
    fn parses_new_session_with_initial_window() {
        let created: CreatedSession = serde_json::from_value(json!({
            "session_id": SESSION,
            "initial_windows": [{"window_id": WINDOW, "block_ids": [BLOCK], "revision": 1}]
        }))
        .unwrap();
        let launch = resolve_launch(
            created.session_id,
            created.initial_windows.into_iter().next().unwrap(),
            |_| panic!("should not inspect when Rex returned a window ID"),
        )
        .unwrap();
        assert_eq!(launch.session_id, SESSION);
        assert_eq!(launch.window_id.as_deref(), Some(WINDOW));
        assert_eq!(launch.block_id, BLOCK);
    }

    #[test]
    fn looks_up_window_by_pane_and_retains_pane_on_lookup_failure() {
        let created =
            || serde_json::from_value::<CreatedWindow>(json!({"block_ids": [BLOCK]})).unwrap();
        let launch = resolve_launch(SESSION.into(), created(), |block| {
            assert_eq!(block, BLOCK);
            Ok(Some((SESSION.into(), WINDOW.into())))
        })
        .unwrap();
        assert_eq!(launch.window_id.as_deref(), Some(WINDOW));
        assert_eq!(launch.block_id, BLOCK);
        let launch = resolve_launch(SESSION.into(), created(), |_| Ok(None)).unwrap();
        assert!(launch.window_id.is_none());
        assert_eq!(launch.block_id, BLOCK);
    }

    #[test]
    fn distinguishes_running_from_completed_processes() {
        for payload in [r#"{"last_exit":null}"#, "{}"] {
            assert!(
                serde_json::from_str::<Process>(payload)
                    .unwrap()
                    .exit()
                    .is_none()
            );
        }
        for (exit_code, expected) in [(0, Some(0)), (17, Some(17)), (-1, None)] {
            let process: Process =
                serde_json::from_value(json!({"last_exit": {"exit_code": exit_code}})).unwrap();
            assert_eq!(process.exit().unwrap().code, expected);
        }
    }

    #[test]
    fn whoami_must_confirm_the_inherited_block_and_its_location() {
        let identity = || {
            serde_json::from_value::<Identity>(json!({
            "host_id": "example-host", "session_id": SESSION, "window_id": WINDOW, "block_id": BLOCK
        })).unwrap()
        };
        assert_eq!(identity().host_id, "example-host");
        assert_eq!(identity().location(BLOCK).unwrap().window, WINDOW);
        assert!(
            identity()
                .location("block:00000000-0000-0000-0000-000000000004")
                .is_err()
        );
        assert!(
            Identity {
                window_id: None,
                ..identity()
            }
            .location(BLOCK)
            .is_err()
        );
    }

    #[test]
    fn rejects_implicit_targets_and_option_like_names() {
        for id in ["", "--help", "DEMO", "000001", WINDOW, "session:not-an-id"] {
            assert!(require_id(id, "session").is_err());
        }
        for name in ["", "--help", "two\nlines"] {
            assert!(require_name(name, "project").is_err());
        }
    }
}
