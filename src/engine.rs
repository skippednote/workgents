use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    config::{
        Config, ProjectConfig, Source, save_jira, save_project, save_project_shortlist,
        save_source, ticket_branch, ticket_description, ticket_label, ticket_slug,
        valid_project_key, valid_ticket_key,
    },
    github::{self, GitHub},
    jira::{IssueListing, IssueQuery, Jira, JiraConfig, Project},
    mcp_oauth, oauth_store,
    rex::{Rex, Session, Window},
};

const POLL: Duration = Duration::from_secs(5);
/// Git progress needs a few commands per worktree; refresh it less often than Rex.
const GIT_POLL: Duration = Duration::from_secs(15);
const DISCOVERY_GRACE: i64 = 30;

pub enum Action {
    ConnectJira {
        config: JiraConfig,
        token: Option<Zeroizing<String>>,
    },
    BrowserSignIn {
        config: JiraConfig,
        result: Result<mcp_oauth::Authorization, String>,
        cancelled: Arc<AtomicBool>,
    },
    RestoreJira(Result<Option<(Jira, JiraConnection)>, String>),
    ForgetJira,
    Projects(Source),
    Issues {
        project: String,
        query: IssueQuery,
    },
    SetOnboarded {
        project: String,
        onboarded: bool,
    },
    SaveProject {
        project: String,
        mapping: ProjectConfig,
    },
    Launch {
        project: String,
        tickets: Vec<String>,
        agent: String,
    },
    Refresh,
    Windows(String),
    Focus {
        session: String,
        window: Option<String>,
    },
    Interrupt(u64),
    CloseWindow {
        session: String,
        window: String,
    },
    CloseSession(String),
    SaveTheme(crate::theme::ThemeName),
    /// Remember the Projects tab (`[ui] source`).
    SaveSource(Source),
    /// Remove a finished run's worktree (and its branch, if merged).
    Cleanup(u64),
    /// `Cleanup` for several runs, reported as one notice.
    CleanupMany(Vec<u64>),
    Retry {
        id: u64,
        agent: String,
    },
}

pub enum Reply {
    JiraConnection(Result<JiraConnection, String>),
    JiraRestored(Result<Option<JiraConnection>, String>),
    JiraForgotten(Result<(), String>),
    Projects {
        source: Source,
        result: Result<Vec<Project>, String>,
    },
    Issues {
        project: String,
        query: IssueQuery,
        result: Result<IssueListing, String>,
    },
    ProjectMapping {
        project: String,
        result: Result<ProjectConfig, String>,
        shortlist: BTreeSet<String>,
    },
    Onboarding {
        project: String,
        onboarded: bool,
        result: Result<BTreeSet<String>, String>,
    },
    Snapshot(Snapshot),
    Windows {
        session: String,
        result: Result<Vec<Window>, String>,
    },
    Notice {
        error: bool,
        text: String,
    },
    BackgroundError(String),
}

pub struct JiraConnection {
    pub config: JiraConfig,
    pub projects: Vec<Project>,
    pub notice: (bool, String),
}

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub runs: Vec<Run>,
    pub sessions: Vec<Session>,
    pub rex_error: Option<String>,
    /// What each live run's agent last reported to Rex, by run ID.
    pub agents: BTreeMap<u64, AgentStatus>,
    /// Branch progress of each run whose worktree still exists, by run ID.
    pub git: BTreeMap<u64, GitProgress>,
}

/// An agent's self-reported state (Rex program status, OSC 7501), most urgent last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentState {
    Working,
    Idle,
    Done,
    Error,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentStatus {
    pub state: AgentState,
    /// For `Blocked`: permission, question or auth.
    pub kind: Option<String>,
    pub msg: Option<String>,
}

impl AgentStatus {
    /// The most urgent of a block's records, or `None` if it reported nothing usable.
    pub fn from_records(records: &[crate::rex::StatusRecord]) -> Option<Self> {
        records
            .iter()
            .filter_map(|record| {
                let state = match record.state.as_str() {
                    "working" => AgentState::Working,
                    "idle" => AgentState::Idle,
                    "done" => AgentState::Done,
                    "error" => AgentState::Error,
                    "blocked" => AgentState::Blocked,
                    _ => return None,
                };
                let text = |value: &Option<String>| {
                    value
                        .as_deref()
                        .map(|v| v.chars().filter(|c| !c.is_control()).take(200).collect())
                        .filter(|v: &String| !v.trim().is_empty())
                };
                Some(Self {
                    state,
                    kind: (state == AgentState::Blocked)
                        .then(|| text(&record.kind))
                        .flatten(),
                    msg: text(&record.msg),
                })
            })
            .max_by_key(|status| status.state)
    }

    /// The agent is waiting on the user: asking, finished, failed or idle at its prompt.
    pub fn needs_you(&self) -> bool {
        self.state != AgentState::Working
    }
}

/// How far a run's branch has moved from the mapping's base ref.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GitProgress {
    pub ahead: u32,
    pub behind: u32,
    pub files: u32,
    pub insertions: u32,
    pub deletions: u32,
    /// Uncommitted or untracked paths in the worktree.
    pub dirty: u32,
}

impl GitProgress {
    /// Nothing would be lost by removing the worktree.
    pub fn disposable(&self) -> bool {
        self.ahead == 0 && self.dirty == 0
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Run {
    pub id: u64,
    pub project: String,
    pub ticket: String,
    pub agent: String,
    pub path: PathBuf,
    pub branch: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub state: RunState,
    pub exit_code: Option<i32>,
    pub session_id: Option<String>,
    pub window_id: Option<String>,
    pub note: Option<String>,
    /// When Workgents removed this run's worktree; older registries lack it.
    #[serde(default)]
    pub cleaned_at: Option<DateTime<Utc>>,
    block_id: Option<String>,
    host_id: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Starting,
    Running,
    Exited,
    Closed,
    Failed,
    Unknown,
}

impl RunState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "STARTING",
            Self::Running => "RUNNING",
            Self::Exited => "EXITED",
            Self::Closed => "CLOSED",
            Self::Failed => "FAILED",
            Self::Unknown => "UNKNOWN",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Unknown)
    }
}

impl Run {
    fn finish(&mut self, state: RunState, exit_code: Option<i32>, note: Option<String>) {
        self.state = state;
        self.ended_at = Some(Utc::now());
        self.exit_code = exit_code;
        self.note = note;
    }
}

pub struct Engine {
    pub agents: Vec<String>,
    pub mappings: BTreeMap<String, ProjectConfig>,
    pub onboarded_projects: BTreeSet<String>,
    pub jira_config: JiraConfig,
    pub ui: crate::theme::UiConfig,
    pub config_dir: PathBuf,
    config_path: PathBuf,
    tx: Sender<Action>,
    rx: Receiver<Reply>,
}

impl Engine {
    pub fn start(config: Config, config_path: PathBuf, state_dir: PathBuf) -> Result<Self> {
        let config_dir = config_path
            .parent()
            .context("config path has no parent")?
            .to_owned();
        let db = Registry::open(&state_dir)?;
        let mut rex = Rex::new(config.rex.client.clone());
        rex.protect_token_env(config.jira.token_env());
        rex.protect_token_env(config.github.token_env.as_deref());
        let approved_token_envs = rex.token_envs().clone();
        let (tx, actions) = mpsc::channel();
        let (replies, rx) = mpsc::channel();
        let jira_config = config.jira.clone();
        let ui = config.ui.clone();
        let agents = config.agents.keys().cloned().collect();
        let mappings = config.projects.clone();
        let onboarded_projects = config.project_shortlist();
        let worker_config_path = config_path.clone();
        std::thread::Builder::new()
            .name("workgents-io".into())
            .spawn(move || {
                let mut worker = Worker {
                    config,
                    rex,
                    db,
                    replies,
                    config_path: worker_config_path,
                    approved_token_envs,
                    agents: BTreeMap::new(),
                    agents_seeded: false,
                    git: BTreeMap::new(),
                    git_due: Instant::now(),
                    github: None,
                };
                worker.run(actions);
            })?;
        Ok(Self {
            agents,
            mappings,
            onboarded_projects,
            jira_config,
            ui,
            config_dir,
            config_path,
            tx,
            rx,
        })
    }

    /// An engine with default settings and throwaway config and state paths.
    #[cfg(test)]
    pub fn for_tests() -> (Self, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let engine = Self::start(
            Config::default(),
            dir.path().join("config.toml"),
            dir.path().join("state"),
        )
        .expect("test engine");
        (engine, dir)
    }

    pub fn send(&self, action: Action) -> Result<()> {
        self.tx
            .send(action)
            .map_err(|_| anyhow!("Workgents worker disconnected"))
    }

    pub fn begin_browser_sign_in(&self, cloud_id: String) -> Result<Arc<AtomicBool>> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let tx = self.tx.clone();
        let saved_token_env = self.jira_config.token_env().map(str::to_owned);
        std::thread::Builder::new()
            .name("workgents-oauth".into())
            .spawn(move || {
                let result = mcp_oauth::sign_in(
                    &signal,
                    saved_token_env.as_deref(),
                    oauth_store::available(),
                )
                .map_err(|error| format!("{error:#}"));
                let _ = tx.send(Action::BrowserSignIn {
                    config: JiraConfig::McpOAuth { cloud_id },
                    result,
                    cancelled: signal,
                });
            })?;
        Ok(cancelled)
    }

    pub fn begin_oauth_restore(&self) -> Result<()> {
        let config = self.jira_config.clone();
        let path = self.config_path.clone();
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("workgents-restore-oauth".into())
            .spawn(move || {
                let result = restore_jira(&path, config).map_err(|error| format!("{error:#}"));
                let _ = tx.send(Action::RestoreJira(result));
            })?;
        Ok(())
    }

    pub fn try_recv(&self) -> Option<Reply> {
        self.rx.try_recv().ok()
    }
}

struct Registry {
    runs: Vec<Run>,
    path: PathBuf,
    lock: File,
    dirty: bool,
}

impl Drop for Registry {
    fn drop(&mut self) {
        // Release even if a concurrent child spawn momentarily inherited the descriptor.
        let _ = fs2::FileExt::unlock(&self.lock);
    }
}

impl Registry {
    fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("workgents.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).with_context(|| {
            format!(
                "locking {}; is another Workgents instance using it?",
                dir.display()
            )
        })?;
        let path = dir.join("runs.json");
        let runs = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
                format!("invalid registry {} (not overwritten)", path.display())
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            runs,
            path,
            lock,
            dirty: false,
        })
    }

    fn save(&mut self) -> Result<()> {
        self.dirty = true;
        let mut tmp =
            tempfile::NamedTempFile::new_in(self.path.parent().context("invalid registry path")?)?;
        serde_json::to_writer_pretty(tmp.as_file_mut(), &self.runs)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        self.dirty = false;
        Ok(())
    }
}

struct Worker {
    config: Config,
    rex: Rex,
    db: Registry,
    replies: Sender<Reply>,
    config_path: PathBuf,
    approved_token_envs: BTreeSet<String>,
    agents: BTreeMap<u64, AgentStatus>,
    /// The first status poll seeds `agents` without notifying about old states.
    agents_seeded: bool,
    git: BTreeMap<u64, GitProgress>,
    git_due: Instant,
    /// Created on first use, so the token is read only when GitHub is on.
    github: Option<GitHub>,
}

impl Worker {
    fn run(&mut self, actions: Receiver<Action>) {
        self.refresh();
        let mut next_poll = Instant::now() + POLL;
        let mut jira = None;
        loop {
            match actions.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
                Ok(action) => self.handle(action, &mut jira),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= next_poll {
                self.refresh();
                next_poll = Instant::now() + POLL;
            }
        }
    }

    fn reply(&self, reply: Reply) {
        let _ = self.replies.send(reply);
    }

    fn notice(&self, result: Result<String>) {
        let (error, text) = match result {
            Ok(s) => (false, s),
            Err(e) => (true, format!("{e:#}")),
        };
        self.reply(Reply::Notice { error, text });
    }

    /// A Jira connection made in setup opens the Jira tab, now and on the next launch.
    fn remember_jira_tab<T>(&mut self, result: &Result<T, String>) {
        if result.is_ok()
            && self.config.ui.source != Source::Jira
            && save_source(&self.config_path, Source::Jira).is_ok()
        {
            self.config.ui.source = Source::Jira;
        }
    }

    fn github(&mut self) -> Result<&GitHub> {
        if self.github.is_none() {
            self.github = Some(GitHub::new(&self.config.github)?);
        }
        Ok(self.github.as_ref().unwrap())
    }

    /// GitHub repositories, including onboarded or mapped ones the listing missed.
    fn github_projects(&mut self) -> Result<Vec<Project>> {
        let known: Vec<String> = self
            .config
            .project_shortlist()
            .into_iter()
            .chain(self.config.projects.keys().cloned())
            .collect();
        let client = self.github()?;
        client
            .projects(known.iter().map(String::as_str))
            .with_context(|| format!("GitHub (token from {})", client.source))
    }

    fn switch_jira(
        &mut self,
        jira: &mut Option<Jira>,
        config: JiraConfig,
        token: Option<Zeroizing<String>>,
    ) -> Result<JiraConnection> {
        self.rex.protect_token_env(config.token_env());
        if let Some(name) = config.token_env() {
            ensure!(
                token.is_some() || self.approved_token_envs.contains(name),
                "For a new token variable, paste the token once to save the name, then restart Workgents before using it."
            );
        }
        let temporary_token = token.is_some();
        let mut client = Jira::with_token(config.clone(), token)?;
        let projects = client.connect_projects()?;
        save_jira(&self.config_path, &config).context("Could not save Jira settings")?;
        *jira = Some(client);
        self.config.jira = config.clone();
        Ok(JiraConnection {
            config,
            projects,
            notice: (
                false,
                if temporary_token {
                    "Connected. Settings saved; token stays in this run only.".into()
                } else {
                    "Jira settings saved. Projects refreshed.".into()
                },
            ),
        })
    }

    fn finish_browser_sign_in(
        &mut self,
        jira: &mut Option<Jira>,
        config: JiraConfig,
        authorization: mcp_oauth::Authorization,
        cancelled: &AtomicBool,
    ) -> Result<JiraConnection> {
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "Atlassian sign-in canceled"
        );
        let mut client = Jira::with_token(config, Some(authorization.access_token))?;
        let projects = client.connect_projects()?;
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "Atlassian sign-in canceled"
        );
        let config = JiraConfig::McpOAuth {
            cloud_id: client
                .oauth_cloud_id()
                .context("No Atlassian site selected")?
                .to_owned(),
        };
        // Disarm any previously remembered account before installing a new login.
        // If we cannot disarm it, keep the previous connection and settings.
        let mut profile = oauth_profile(&self.config_path, &config)
            .map(|profile| profile.open(true))
            .transpose()?
            .flatten();
        if let Some(profile) = &mut profile {
            profile.mark(false)?;
        }
        save_jira(&self.config_path, &config).context("Could not save Jira settings")?;
        let saved = match profile {
            Some(mut profile) => profile.remember(authorization.refresh.as_ref()),
            None => Ok(false),
        };
        let notice = match saved {
            Ok(true) => (
                false,
                "Signed in to Atlassian MCP. Sign-in saved in macOS Keychain.".into(),
            ),
            Ok(false) => (
                false,
                "Signed in to Atlassian MCP for this run only.".into(),
            ),
            Err(error) => (
                true,
                format!("Signed in, but could not remember the login: {error}"),
            ),
        };
        *jira = Some(client);
        self.config.jira = config.clone();
        Ok(JiraConnection {
            config,
            projects,
            notice,
        })
    }

    fn save_mapping(&mut self, project: &str, mut mapping: ProjectConfig) -> Result<ProjectConfig> {
        ensure!(valid_project_key(project), "invalid project key");
        mapping.resolve_paths(&self.config_path)?;
        validate_mapping(&mut mapping, self.rex.token_envs())?;
        save_project(&self.config_path, project, &mapping)
            .context("Could not save repository mapping")?;
        self.config
            .projects
            .insert(project.to_owned(), mapping.clone());
        Ok(mapping)
    }

    fn rex_scope(&self, session: &str) -> Result<RexScope<'_>> {
        let scope = RexScope {
            host: self.rex.host_id()?,
            runs: &self.db.runs,
        };
        ensure!(
            scope.tracks_session(session),
            "Rex session is not tracked by Workgents on this host"
        );
        Ok(scope)
    }

    fn tracked_windows(&self, session: &str) -> Result<Vec<Window>> {
        let scope = self.rex_scope(session)?;
        let mut tabs = self.rex.windows(session)?;
        tabs.retain(|tab| scope.tracks_window(session, &tab.window_id));
        Ok(tabs)
    }

    fn focus_rex(&self, session: &str, window: Option<&str>) -> Result<()> {
        if let Some(window) = window {
            self.rex_scope(session)?.require_window(session, window)?;
            self.rex.focus_window(session, window)
        } else {
            let tabs = self.tracked_windows(session)?;
            let tab = tabs
                .first()
                .context("No tracked tab is open in this Rex session")?;
            // Do not fall back to the currently active tab; it may be unrelated.
            self.rex.focus_session_at(session, &tab.window_id)
        }
    }

    fn close_rex_window(&self, session: &str, window: &str) -> Result<()> {
        let scope = self.rex_scope(session)?;
        scope.require_window(session, window)?;
        let blocks = self.rex.session_blocks(session)?;
        let mut in_tab = blocks
            .iter()
            .filter(|b| b.window_id.as_deref() == Some(window))
            .peekable();
        ensure!(
            in_tab.peek().is_some(),
            "Could not verify the panes in this Rex tab"
        );
        ensure!(
            in_tab.all(|b| scope.tracks_block(session, &b.block_id)),
            "Rex tab contains panes not tracked by Workgents; manage it in Rex"
        );
        self.rex.close_window(session, window)
    }

    fn close_rex_session(&self, session: &str) -> Result<()> {
        let scope = self.rex_scope(session)?;
        // Check the full live layout, not the filtered list shown in the dashboard.
        scope.require_all_windows(session, &self.rex.windows(session)?)?;
        let blocks = self.rex.session_blocks(session)?;
        ensure!(
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|b| scope.tracks_block(session, &b.block_id)),
            "Rex session contains untracked panes or could not be verified; manage it in Rex"
        );
        self.rex.close_session(session)
    }

    fn handle(&mut self, action: Action, jira: &mut Option<Jira>) {
        match action {
            Action::SetOnboarded { project, onboarded } => {
                let result = (|| -> Result<_> {
                    ensure!(valid_project_key(&project), "invalid project key");
                    let mut projects = self.config.project_shortlist();
                    if onboarded {
                        projects.insert(project.clone());
                    } else {
                        projects.remove(&project);
                    }
                    save_project_shortlist(&self.config_path, &projects)?;
                    self.config.onboarded_projects = Some(projects.clone());
                    Ok(projects)
                })()
                .map_err(|e| format!("{e:#}"));
                self.reply(Reply::Onboarding {
                    project,
                    onboarded,
                    result,
                });
            }
            Action::SaveProject { project, mapping } => {
                let result = self
                    .save_mapping(&project, mapping)
                    .map_err(|e| format!("{e:#}"));
                self.reply(Reply::ProjectMapping {
                    project,
                    result,
                    shortlist: self.config.project_shortlist(),
                });
            }
            Action::ConnectJira { config, token } => {
                let result = self
                    .switch_jira(jira, config, token)
                    .map_err(|e| format!("{e:#}"));
                self.remember_jira_tab(&result);
                self.reply(Reply::JiraConnection(result));
            }
            Action::BrowserSignIn {
                config,
                result,
                cancelled,
            } => {
                let result = result.and_then(|authorization| {
                    self.finish_browser_sign_in(jira, config, authorization, &cancelled)
                        .map_err(|error| format!("{error:#}"))
                });
                self.remember_jira_tab(&result);
                self.reply(Reply::JiraConnection(result));
            }
            Action::RestoreJira(result) => {
                self.reply(Reply::JiraRestored(result.map(|restored| {
                    restored.map(|(client, connection)| {
                        *jira = Some(client);
                        connection
                    })
                })))
            }
            Action::ForgetJira => {
                *jira = None;
                let result = (|| -> Result<()> {
                    let profile = oauth_profile(&self.config_path, &self.config.jira)
                        .context("No Keychain sign-in is configured for this site")?;
                    if let Some(mut profile) = profile.open(false)? {
                        profile.remember(None)?;
                    }
                    Ok(())
                })()
                .map_err(|error| format!("{error:#}"));
                self.reply(Reply::JiraForgotten(result));
            }
            Action::Projects(source) => {
                let result = match source {
                    Source::Jira => jira_call(jira, &self.config, Jira::projects),
                    Source::GitHub => self.github_projects(),
                }
                .map_err(|e| format!("{e:#}"));
                self.reply(Reply::Projects { source, result });
            }
            Action::SaveSource(source) => match save_source(&self.config_path, source) {
                Ok(()) => self.config.ui.source = source,
                Err(error) => {
                    self.notice(Err(error.context("Could not remember the Projects tab")))
                }
            },
            Action::Issues { project, query } => {
                let result = if github::valid_repo(&project) {
                    self.github().and_then(|g| g.issues(&project, query))
                } else {
                    jira_call(jira, &self.config, |j| j.issues(&project, query))
                }
                .map_err(|e| format!("{e:#}"));
                self.reply(Reply::Issues {
                    project,
                    query,
                    result,
                });
            }
            Action::Windows(session) => {
                let result = self.tracked_windows(&session).map_err(|e| format!("{e:#}"));
                self.reply(Reply::Windows { session, result });
            }
            Action::Refresh => {
                let error = self.refresh();
                self.notice(match error {
                    Some(error) => Err(anyhow!(error)),
                    None => Ok("Refreshed sessions and Rex tabs".into()),
                });
            }
            Action::Focus { session, window } => self.notice(
                self.focus_rex(&session, window.as_deref())
                    .map(|_| "Rex focus requested".into()),
            ),
            Action::Interrupt(id) => {
                let result = (|| {
                    let run = self
                        .db
                        .runs
                        .iter()
                        .find(|r| r.id == id)
                        .context("unknown run")?;
                    ensure!(run.state == RunState::Running, "run is not active");
                    ensure!(
                        self.rex.host_id()? == run.host_id,
                        "run belongs to another Rex host"
                    );
                    self.rex.interrupt(
                        run.session_id
                            .as_deref()
                            .context("missing Rex session ID")?,
                        run.block_id.as_deref().context("missing Rex pane ID")?,
                    )?;
                    Ok(format!(
                        "Sent Ctrl-C to {} (the agent may stay open)",
                        run.ticket
                    ))
                })();
                self.notice(result);
                self.refresh();
            }
            Action::CloseWindow { session, window } => {
                self.notice(
                    self.close_rex_window(&session, &window)
                        .map(|_| "Rex tab closed".into()),
                );
                self.refresh();
            }
            Action::CloseSession(session) => {
                self.notice(
                    self.close_rex_session(&session)
                        .map(|_| "Rex session closed".into()),
                );
                self.refresh();
            }
            Action::Launch {
                project,
                tickets,
                agent,
            } => {
                let mut failures = Vec::new();
                let mut launched = 0;
                for ticket in tickets.into_iter().collect::<BTreeSet<_>>() {
                    match self.launch(&project, &ticket, &agent, None) {
                        Ok(()) => launched += 1,
                        Err(e) => failures.push(format!("{ticket}: {e:#}")),
                    }
                }
                self.refresh();
                let unit = if launched == 1 { "session" } else { "sessions" };
                let text = format!("Launched {launched} agent {unit}");
                self.notice(if failures.is_empty() {
                    Ok(text)
                } else {
                    Err(anyhow!("{text} / {}", failures.join(" | ")))
                });
            }
            Action::SaveTheme(theme) => {
                let result = crate::config::save_theme(&self.config_path, theme)
                    .map(|()| format!("Theme {} saved to the config", theme.name()));
                self.notice(result);
            }
            Action::Cleanup(id) => {
                let result = self.cleanup(id);
                self.git_due = Instant::now();
                self.refresh();
                self.notice(result);
            }
            Action::CleanupMany(ids) => {
                let (mut removed, mut failed) = (Vec::new(), Vec::new());
                for id in ids {
                    let ticket = self
                        .db
                        .runs
                        .iter()
                        .find(|r| r.id == id)
                        .map_or_else(|| format!("#{id}"), |r| r.ticket.clone());
                    match self.cleanup(id) {
                        Ok(_) => removed.push(ticket),
                        Err(e) => failed.push(format!("{ticket}: {e:#}")),
                    }
                }
                self.git_due = Instant::now();
                self.refresh();
                let text = format!(
                    "Removed {} worktree{}{}",
                    removed.len(),
                    if removed.len() == 1 { "" } else { "s" },
                    if removed.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", removed.join(", "))
                    }
                );
                self.notice(if failed.is_empty() {
                    Ok(text)
                } else {
                    Err(anyhow!("{text} / {}", failed.join(" | ")))
                });
            }
            Action::Retry { id, agent } => {
                let result = self.retry(id, &agent);
                self.refresh();
                self.notice(result.map(|_| "New attempt started".into()));
            }
        }
    }

    /// Close a finished run's Rex tab if it is still open, then remove its worktree.
    /// Every attempt that shares the worktree must have ended.
    fn cleanup(&mut self, id: u64) -> Result<String> {
        let run = self
            .db
            .runs
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .context("unknown run")?;
        ensure!(run.cleaned_at.is_none(), "worktree was already removed");
        ensure!(
            run.branch == ticket_branch(&run.ticket),
            "recorded branch is not a Workgents branch; leaving it alone"
        );
        let attempts: Vec<Run> = self
            .db
            .runs
            .iter()
            .filter(|r| r.path == run.path)
            .cloned()
            .collect();
        ensure!(
            attempts.iter().all(|r| !r.state.is_active()),
            "an attempt in this worktree is still running; stop it first"
        );
        // Close any attempt's tab that Rex still lists; earlier cleanups or the user may
        // already have closed some.
        let live = self.rex.sessions()?;
        for attempt in attempts.iter().filter(|r| r.state != RunState::Closed) {
            let (Some(session), Some(window)) = (&attempt.session_id, &attempt.window_id) else {
                continue;
            };
            if !live.iter().any(|s| &s.session_id == session) {
                continue;
            }
            if self
                .rex
                .windows(session)?
                .iter()
                .any(|w| &w.window_id == window)
            {
                self.close_rex_window(session, window).with_context(|| {
                    format!("closing the Rex tab for run #{} first", attempt.id)
                })?;
            }
        }
        let mapping = self
            .config
            .projects
            .get(&run.project)
            .with_context(|| format!("no repository mapping for {}", run.project))?;
        let branch = remove_worktree(mapping, &run.path, &run.branch, self.rex.token_envs())?;
        let now = Utc::now();
        for attempt in self.db.runs.iter_mut().filter(|r| r.path == run.path) {
            attempt.cleaned_at = Some(now);
        }
        self.db.save()?;
        Ok(format!(
            "Removed {} worktree · {}",
            run.ticket,
            branch.label()
        ))
    }

    fn retry(&mut self, id: u64, agent: &str) -> Result<()> {
        let old = self
            .db
            .runs
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .context("unknown run")?;
        ensure!(
            !old.state.is_active(),
            "run is still active or unverified; inspect its tab in Rex"
        );
        self.launch(&old.project, &old.ticket, agent, Some(old.clone()))
    }

    fn launch(
        &mut self,
        project: &str,
        ticket: &str,
        agent: &str,
        previous: Option<Run>,
    ) -> Result<()> {
        ensure!(valid_ticket_key(project, ticket), "invalid ticket key");
        ensure!(
            !self
                .db
                .runs
                .iter()
                .any(|r| r.ticket == ticket && r.state.is_active()),
            "another attempt is active; use Sessions to inspect it"
        );
        ensure!(
            previous.is_some() || !self.db.runs.iter().any(|r| r.ticket == ticket),
            "ticket was launched before; use Retry on the Sessions screen"
        );
        let mapping = self
            .config
            .projects
            .get(project)
            .with_context(|| format!("configure [projects.{project}] first"))?;
        let mut argv = self
            .config
            .agents
            .get(agent)
            .context("unknown agent preset")?
            .clone();
        argv[0] = executable(&argv[0])?;
        for arg in &mut argv[1..] {
            *arg = arg
                .replace("{project}", project)
                .replace("{ticket}", ticket)
                .replace("{issue}", &ticket_description(ticket));
        }

        let host_id = self.rex.host_id()?;
        let sessions = self.rex.sessions()?;
        let session = unique_project_session(&sessions, project)?;
        if let Some(session) = session {
            let tab = ticket_label(ticket);
            ensure!(
                !self.rex.windows(session)?.iter().any(|w| w.label == tab),
                "a tab named {tab} already exists; close it in Rex before retrying"
            );
        }

        let work = Worktree::plan(mapping, ticket, previous.as_ref())?;
        let id = self
            .db
            .runs
            .last()
            .map_or(Some(1), |r| r.id.checked_add(1))
            .context("run ID overflow")?;
        self.db.runs.push(Run {
            id,
            project: project.into(),
            ticket: ticket.into(),
            agent: agent.into(),
            path: work.path.clone(),
            branch: work.branch.clone(),
            started_at: Utc::now(),
            ended_at: None,
            state: RunState::Starting,
            exit_code: None,
            session_id: session.map(str::to_owned),
            window_id: None,
            block_id: None,
            host_id,
            note: None,
            cleaned_at: None,
        });
        if let Err(e) = self.db.save() {
            self.db.runs.pop();
            return Err(e);
        }
        if let Err(e) = work.prepare(mapping, self.rex.token_envs()) {
            self.db
                .runs
                .last_mut()
                .unwrap()
                .finish(RunState::Failed, None, Some(format!("{e:#}")));
            self.db.save()?;
            return Err(e);
        }
        // Record the timestamp before requesting a tab, so an interrupted RPC can be reconciled.
        self.db.runs.last_mut().unwrap().started_at = Utc::now();
        self.db.save()?;
        let result = self
            .rex
            .launch(session, project, ticket_label(ticket), &work.path, &argv);
        let run = self.db.runs.last_mut().unwrap();
        match result {
            Ok(created) => {
                run.session_id = Some(created.session_id);
                run.window_id = created.window_id;
                run.block_id = Some(created.block_id);
                run.state = RunState::Running;
                self.db.save()?;
                Ok(())
            }
            Err(e) => {
                run.state = RunState::Unknown;
                run.note = Some(format!("Rex launch unverified: {e:#}"));
                self.db.save()?;
                Err(e).context("launch unverified; check Rex before retrying")
            }
        }
    }

    fn refresh(&mut self) -> Option<String> {
        // Without a recorded run, there is no Rex layout we are allowed to show.
        // In particular, do not make the first Jira load wait for Rex startup.
        if self.db.runs.is_empty() && !self.db.dirty {
            self.reply(Reply::Snapshot(Snapshot::default()));
            return None;
        }
        let online = self
            .rex
            .host_id()
            .and_then(|host| self.rex.sessions().map(|sessions| (host, sessions)));
        let (sessions, rex_error) = match online {
            Ok((host, sessions)) => {
                let mut windows = BTreeMap::new();
                for run in self.db.runs.iter_mut().filter(|r| r.host_id == host) {
                    if run.state.is_active() {
                        let before = run.clone();
                        refresh_run(&self.rex, run, &sessions, &mut windows);
                        self.db.dirty |= *run != before;
                    } else if run.state == RunState::Exited && run.window_id.is_none() {
                        self.db.dirty |= recover_window(&self.rex, run);
                    }
                }
                let scope = RexScope {
                    host,
                    runs: &self.db.runs,
                };
                let mut error = None;
                let tracked = sessions
                    .into_iter()
                    .filter(|s| {
                        let id = &s.session_id;
                        if !scope.tracks_session(id) {
                            return false;
                        }
                        match windows
                            .entry(id.clone())
                            .or_insert_with(|| self.rex.windows(id))
                        {
                            Ok(tabs) => tabs
                                .iter()
                                .any(|tab| scope.tracks_window(id, &tab.window_id)),
                            Err(e) => {
                                error.get_or_insert_with(|| {
                                    format!("Inspecting a tracked Rex session: {e:#}")
                                });
                                false
                            }
                        }
                    })
                    .collect();
                (tracked, error)
            }
            Err(e) => (Vec::new(), Some(format!("{e:#}"))),
        };
        if self.db.dirty
            && let Err(e) = self.db.save()
        {
            self.reply(Reply::BackgroundError(format!("Saving run history: {e:#}")));
        }
        if rex_error.is_none() {
            self.refresh_agents();
        }
        if Instant::now() >= self.git_due {
            self.refresh_git();
        }
        self.reply(Reply::Snapshot(Snapshot {
            runs: self.db.runs.clone(),
            sessions,
            rex_error: rex_error.clone(),
            agents: self.agents.clone(),
            git: self.git.clone(),
        }));
        rex_error
    }

    /// Read each open run's program status from Rex and notify when an agent starts
    /// waiting on the user.
    fn refresh_agents(&mut self) {
        let mut agents = BTreeMap::new();
        for run in &self.db.runs {
            let open =
                run.state.is_active() || (run.state == RunState::Exited && run.window_id.is_some());
            let (Some(session), Some(block)) = (&run.session_id, &run.block_id) else {
                continue;
            };
            if !open {
                continue;
            }
            if let Some(status) = self
                .rex
                .program_status(session, block)
                .ok()
                .and_then(|records| AgentStatus::from_records(&records))
            {
                agents.insert(run.id, status);
            }
        }
        if self.agents_seeded && self.config.ui.notify {
            for run in &self.db.runs {
                let Some(now) = agents.get(&run.id) else {
                    continue;
                };
                let before = self.agents.get(&run.id).map(|s| s.state);
                let changed = before != Some(now.state);
                // Idle only matters when an agent stops working; others always do.
                let worth = match now.state {
                    AgentState::Working => false,
                    AgentState::Idle => before == Some(AgentState::Working),
                    _ => true,
                };
                if changed && worth {
                    notify(&run.ticket, now);
                }
            }
        }
        self.agents = agents;
        self.agents_seeded = true;
    }

    /// Compare each surviving worktree with its mapping's base ref.
    fn refresh_git(&mut self) {
        self.git_due = Instant::now() + GIT_POLL;
        let secret = self.rex.token_envs().clone();
        // Resolve each project's base in its main checkout: inside a worktree, `HEAD`
        // would mean the worktree's own branch.
        let mut bases: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut by_path: BTreeMap<PathBuf, Option<GitProgress>> = BTreeMap::new();
        let mut git = BTreeMap::new();
        for run in self.db.runs.iter().filter(|r| r.cleaned_at.is_none()) {
            let Some(mapping) = self.config.projects.get(&run.project) else {
                continue;
            };
            let Some(base) = bases
                .entry(run.project.clone())
                .or_insert_with(|| resolve_base_commit(&mapping.repo, &mapping.base, &secret).ok())
                .clone()
            else {
                continue;
            };
            let progress = *by_path
                .entry(run.path.clone())
                .or_insert_with(|| git_progress(&run.path, &base, &secret).ok());
            if let Some(progress) = progress {
                git.insert(run.id, progress);
            }
        }
        self.git = git;
    }
}

struct RexScope<'a> {
    host: String,
    runs: &'a [Run],
}

impl RexScope<'_> {
    fn confirmed_runs<'b>(&'b self, session: &'b str) -> impl Iterator<Item = &'b Run> {
        self.runs.iter().filter(move |r| {
            r.host_id == self.host
                && r.session_id.as_deref() == Some(session)
                && r.block_id.is_some()
        })
    }

    fn tracks_session(&self, session: &str) -> bool {
        self.confirmed_runs(session).next().is_some()
    }

    fn tracks_window(&self, session: &str, window: &str) -> bool {
        self.confirmed_runs(session)
            .any(|r| r.window_id.as_deref() == Some(window))
    }

    fn tracks_block(&self, session: &str, block: &str) -> bool {
        self.confirmed_runs(session)
            .any(|r| r.block_id.as_deref() == Some(block))
    }

    fn require_window(&self, session: &str, window: &str) -> Result<()> {
        ensure!(
            self.tracks_window(session, window),
            "Rex tab is not tracked by Workgents in this session"
        );
        Ok(())
    }

    fn require_all_windows(&self, session: &str, tabs: &[Window]) -> Result<()> {
        ensure!(
            !tabs.is_empty()
                && tabs
                    .iter()
                    .all(|tab| self.tracks_window(session, &tab.window_id)),
            "Rex session has untracked tabs or no verified tabs; close individual tracked tabs instead"
        );
        Ok(())
    }
}

fn restore_jira(config_path: &Path, config: JiraConfig) -> Result<Option<(Jira, JiraConnection)>> {
    let Some(profile) = oauth_profile(config_path, &config) else {
        return Ok(None);
    };
    let Some(mut profile) = profile.open(false)? else {
        return Ok(None);
    };
    if !profile.remembered()? {
        return Ok(None);
    }
    let Some(encoded) = oauth_store::load(&profile.account)? else {
        profile.mark(false)?;
        return Ok(None);
    };
    let credential = mcp_oauth::RefreshCredential::decode(&encoded)?;
    drop(encoded);
    let authorization = match mcp_oauth::refresh(credential, &AtomicBool::new(false)) {
        Ok(authorization) => authorization,
        Err(mcp_oauth::RefreshError::Rejected) => {
            profile
                .remember(None)
                .context("Could not clear rejected Jira sign-in")?;
            return Ok(None);
        }
        Err(mcp_oauth::RefreshError::UnusableResponse(error)) => {
            // The provider may already have rotated the token on this successful HTTP
            // response. Don't keep trying the old credential after rejecting its result.
            profile.mark(false)?;
            return Err(error);
        }
        Err(mcp_oauth::RefreshError::Other(error)) => return Err(error),
    };
    // The refresh may have rotated the credential. Update it before fetching Jira data.
    let saved = profile.remember(authorization.refresh.as_ref());
    drop(profile);
    let mut client = Jira::with_token(config.clone(), Some(authorization.access_token))?;
    let mut notice = match saved {
        Ok(true) => (
            false,
            "Reconnected to Atlassian MCP using macOS Keychain.".into(),
        ),
        Ok(false) => (
            true,
            "Reconnected to Atlassian MCP for this run only.".into(),
        ),
        Err(error) => (
            true,
            format!("Reconnected, but could not save the refreshed login: {error}"),
        ),
    };
    let projects = match client.connect_projects() {
        Ok(projects) => projects,
        Err(error) => {
            let prefix = if notice.0 {
                format!("{} · ", notice.1)
            } else {
                String::new()
            };
            notice = (
                true,
                format!(
                    "{prefix}Signed in, but couldn't load projects: {error:#} · Press r to retry"
                ),
            );
            Vec::new()
        }
    };
    Ok(Some((
        client,
        JiraConnection {
            config,
            projects,
            notice,
        },
    )))
}

fn oauth_profile(config_path: &Path, config: &JiraConfig) -> Option<OAuthProfile> {
    if let JiraConfig::McpOAuth { cloud_id } = config
        && oauth_store::available()
        && !cloud_id.is_empty()
    {
        let parent = config_path.parent()?;
        let path = config_path.canonicalize().unwrap_or_else(|_| {
            parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_owned())
                .join(config_path.file_name().unwrap_or_default())
        });
        let account = oauth_profile_id(&path, cloud_id);
        let marker = path.with_file_name(format!(".workgents-oauth-{account}.lock"));
        Some(OAuthProfile { account, marker })
    } else {
        None
    }
}

fn oauth_profile_id(config_path: &Path, cloud_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(config_path.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(cloud_id.as_bytes());
    format!("{:x}", hash.finalize())
}

struct OAuthProfile {
    account: String,
    marker: PathBuf,
}

// One lock per remembered credential, independent of --state-dir. The file contains
// only a non-secret enabled/disabled bit: no tokens or account details are written to it.
struct OAuthProfileGuard {
    account: String,
    marker: File,
}

impl OAuthProfile {
    fn open(self, create: bool) -> Result<Option<OAuthProfileGuard>> {
        if create {
            fs::create_dir_all(self.marker.parent().context("Invalid Jira profile path")?)?;
        }
        let marker = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(self.marker)
        {
            Ok(marker) => marker,
            Err(error) if error.kind() == ErrorKind::NotFound && !create => return Ok(None),
            Err(error) => return Err(error).context("Could not open Jira sign-in lock"),
        };
        fs2::FileExt::try_lock_exclusive(&marker)
            .context("Could not lock Jira sign-in; check whether another Workgents instance is using this profile")?;
        Ok(Some(OAuthProfileGuard {
            account: self.account,
            marker,
        }))
    }
}

impl Drop for OAuthProfileGuard {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.marker);
    }
}

impl OAuthProfileGuard {
    fn remembered(&mut self) -> Result<bool> {
        self.marker.seek(SeekFrom::Start(0))?;
        let mut bit = Vec::new();
        (&mut self.marker).take(2).read_to_end(&mut bit)?;
        Ok(bit == b"1")
    }

    fn mark(&mut self, remembered: bool) -> Result<()> {
        let mut mark = || -> std::io::Result<()> {
            self.marker.set_len(0)?;
            self.marker.seek(SeekFrom::Start(0))?;
            self.marker
                .write_all(if remembered { b"1" } else { b"0" })?;
            self.marker.sync_all()
        };
        mark().context("Could not update Jira sign-in marker")
    }

    fn remember(&mut self, credential: Option<&mcp_oauth::RefreshCredential>) -> Result<bool> {
        // Fail closed if setting or removing the Keychain item fails. Never restore an
        // older account after a deliberate new sign-in or a local sign-out.
        self.mark(false)?;
        if let Some(credential) = credential {
            oauth_store::save(&self.account, &credential.encode()?)?;
            self.mark(true)?;
            Ok(true)
        } else {
            oauth_store::forget(&self.account)?;
            Ok(false)
        }
    }
}

fn jira_call<T>(
    slot: &mut Option<Jira>,
    cfg: &Config,
    f: impl FnOnce(&Jira) -> Result<T>,
) -> Result<T> {
    if slot.is_none() {
        *slot = Some(Jira::new(cfg.jira.clone())?);
    }
    f(slot.as_ref().unwrap())
}

fn recover_window(rex: &Rex, run: &mut Run) -> bool {
    if let Some(block) = run.block_id.as_deref()
        && let Ok(Some((session, window))) = rex.locate_block(block)
    {
        run.session_id = Some(session);
        run.window_id = Some(window);
        return true;
    }
    false
}

fn refresh_run(
    rex: &Rex,
    run: &mut Run,
    sessions: &[Session],
    windows: &mut BTreeMap<String, Result<Vec<Window>>>,
) {
    if let Some(block) = run.block_id.clone() {
        if run.window_id.is_none() {
            recover_window(rex, run);
        }
        let process = run
            .session_id
            .as_deref()
            .context("missing Rex session ID")
            .and_then(|session| rex.last_exit(session, &block));
        match process {
            Ok(Some(exit)) => run.finish(RunState::Exited, exit.code, None),
            Ok(None) => {
                run.state = RunState::Running;
                run.note = None;
            }
            Err(_) => match rex.locate_block(&block) {
                Ok(None) => run.finish(
                    RunState::Closed,
                    None,
                    Some("Rex pane no longer exists".into()),
                ),
                Ok(Some((new_session, window))) => {
                    run.state = RunState::Unknown;
                    if run
                        .window_id
                        .as_ref()
                        .is_none_or(|recorded| recorded == &window)
                    {
                        run.session_id = Some(new_session);
                        run.window_id = Some(window);
                        run.note = Some("Rex pane exists; waiting for process status".into());
                    } else {
                        run.note =
                            Some("Rex pane moved to a different tab; inspect it in Rex".into());
                    }
                }
                Err(_) => {
                    run.state = RunState::Unknown;
                    run.note = Some("Could not verify Rex pane; will check again".into());
                }
            },
        }
        return;
    }
    // No confirmed pane ID: do not send input to, or infer an exit from, an arbitrary matching tab.
    if (Utc::now() - run.started_at).num_seconds() < DISCOVERY_GRACE {
        return;
    }
    let candidates: Vec<_> = sessions
        .iter()
        .filter(|s| {
            s.label == run.project || run.session_id.as_deref() == Some(s.session_id.as_str())
        })
        .collect();
    for session in candidates {
        match windows
            .entry(session.session_id.clone())
            .or_insert_with(|| rex.windows(&session.session_id))
        {
            Ok(tabs) if tabs.iter().any(|w| w.label == ticket_label(&run.ticket)) => {
                run.state = RunState::Unknown;
                run.note = Some(
                    "Matching tab exists without a confirmed pane ID; inspect or close it in Rex"
                        .into(),
                );
                return;
            }
            Err(_) => return,
            _ => {}
        }
    }
    run.finish(
        RunState::Failed,
        None,
        Some("No matching Rex tab found after an unverified launch".into()),
    );
}

fn unique_project_session<'a>(sessions: &'a [Session], project: &str) -> Result<Option<&'a str>> {
    let mut matches = sessions.iter().filter(|s| s.label == project);
    let session = matches.next();
    ensure!(
        matches.next().is_none(),
        "multiple Rex sessions are named {project}; disambiguate in Rex before launching"
    );
    Ok(session.map(|s| s.session_id.as_str()))
}

fn validate_mapping(mapping: &mut ProjectConfig, secret: &BTreeSet<String>) -> Result<()> {
    let repo = mapping
        .repo
        .canonicalize()
        .with_context(|| format!("Opening checkout {}", mapping.repo.display()))?;
    let top = git(&repo, secret, |c| {
        c.args(["rev-parse", "--show-toplevel"]);
    })
    .context("Choose the root of a local Git checkout")?;
    ensure!(
        top.strip_suffix(b"\n") == Some(repo.as_os_str().as_encoded_bytes()),
        "Choose the root of a local Git checkout, not a subdirectory"
    );
    if mapping.base.trim().is_empty() {
        mapping.base = "HEAD".into();
    }
    resolve_base_commit(&repo, &mapping.base, secret).with_context(|| {
        format!(
            "Base ref {:?} does not resolve to a local commit",
            mapping.base
        )
    })?;
    // A root that doesn't exist yet is fine. Leave directory creation to launch.
    for path in mapping.worktrees.ancestors() {
        match path.metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "Worktree path {} is not a directory",
                    path.display()
                );
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    !path.is_symlink(),
                    "Worktree path {} is a dangling symlink",
                    path.display()
                );
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Checking worktree path {}", path.display()));
            }
        }
    }
    mapping.repo = repo;
    Ok(())
}

struct Worktree {
    path: PathBuf,
    branch: String,
    reuse: bool,
    /// A retry may find its branch kept after the worktree was cleaned up.
    resume_branch: bool,
}

impl Worktree {
    fn plan(mapping: &ProjectConfig, ticket: &str, previous: Option<&Run>) -> Result<Self> {
        let branch = ticket_branch(ticket);
        if let Some(previous) = previous {
            ensure!(
                previous.branch == branch,
                "registry branch does not match ticket"
            );
            if previous.path.symlink_metadata().is_ok() {
                return Ok(Self {
                    path: previous.path.clone(),
                    branch,
                    reuse: true,
                    resume_branch: false,
                });
            }
        }
        fs::create_dir_all(&mapping.worktrees)
            .with_context(|| format!("creating worktree root {}", mapping.worktrees.display()))?;
        let root = mapping
            .worktrees
            .canonicalize()
            .context("resolving worktree root")?;
        Ok(Self {
            path: root.join(ticket_slug(ticket)),
            branch,
            reuse: false,
            resume_branch: previous.is_some(),
        })
    }

    fn prepare(&self, mapping: &ProjectConfig, secret: &BTreeSet<String>) -> Result<()> {
        let repo = mapping
            .repo
            .canonicalize()
            .with_context(|| format!("opening repo {}", mapping.repo.display()))?;
        if self.reuse {
            let actual = self
                .path
                .canonicalize()
                .context("opening recorded worktree")?;
            ensure!(actual == self.path, "recorded worktree path has changed");
            let list = git(&repo, secret, |c| {
                c.args(["worktree", "list", "--porcelain", "-z"]);
            })?;
            ensure!(
                registered_checkout(&list, &self.path, &self.branch),
                "recorded path is not a linked worktree on {}",
                self.branch
            );
            let top = git(&self.path, secret, |c| {
                c.args(["rev-parse", "--show-toplevel"]);
            })
            .context("recorded directory is not a Git worktree")?;
            let head = git(&self.path, secret, |c| {
                c.args(["symbolic-ref", "--quiet", "HEAD"]);
            })?;
            let common_dir = |path: &Path| {
                git(path, secret, |c| {
                    c.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
                })
            };
            ensure!(
                top.strip_suffix(b"\n") == Some(self.path.as_os_str().as_encoded_bytes())
                    && head == format!("refs/heads/{}\n", self.branch).as_bytes()
                    && common_dir(&self.path)? == common_dir(&repo)?,
                "recorded directory is not the expected worktree and branch"
            );
            return Ok(());
        }
        ensure!(
            matches!(self.path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "worktree path already exists or cannot be inspected: {}",
            self.path.display()
        );
        let reference = format!("refs/heads/{}", self.branch);
        let branch_exists = git(&repo, secret, |c| {
            c.args(["show-ref", "--verify", "--quiet", "--", &reference]);
        })
        .is_ok();
        if self.resume_branch && branch_exists {
            git(&repo, secret, |c| {
                c.args(["worktree", "add", "--"])
                    .arg(&self.path)
                    .arg(&self.branch);
            })?;
            return Ok(());
        }
        let commit = resolve_base_commit(&repo, &mapping.base, secret)?;
        git(&repo, secret, |c| {
            c.args(["worktree", "add", "-b", &self.branch, "--"])
                .arg(&self.path)
                .arg(commit);
        })?;
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BranchOutcome {
    Deleted,
    /// Has commits not merged into the main checkout; never force-deleted.
    Kept,
    Missing,
}

impl BranchOutcome {
    fn label(&self) -> &'static str {
        match self {
            Self::Deleted => "merged branch deleted",
            Self::Kept => "branch kept (unmerged; delete with git branch -D)",
            Self::Missing => "branch already gone",
        }
    }
}

/// Remove a Workgents worktree without force: Git refuses if it has uncommitted or
/// untracked files, and the branch is deleted only when it is fully merged.
fn remove_worktree(
    mapping: &ProjectConfig,
    path: &Path,
    branch: &str,
    secret: &BTreeSet<String>,
) -> Result<BranchOutcome> {
    let repo = mapping
        .repo
        .canonicalize()
        .with_context(|| format!("opening repo {}", mapping.repo.display()))?;
    let list = git(&repo, secret, |c| {
        c.args(["worktree", "list", "--porcelain", "-z"]);
    })?;
    if registered_checkout(&list, path, branch) {
        let changes = git(path, secret, |c| {
            c.args(["status", "--porcelain", "--untracked-files=normal"]);
        })?;
        ensure!(
            changes.is_empty(),
            "{} has uncommitted or untracked changes; commit or discard them first",
            path.display()
        );
        git(&repo, secret, |c| {
            c.args(["worktree", "remove", "--"]).arg(path);
        })?;
    } else {
        // Someone removed it by hand; only proceed if nothing is left at the path.
        ensure!(
            path.symlink_metadata().is_err(),
            "{} is not a Workgents worktree on {branch}; leaving it alone",
            path.display()
        );
        git(&repo, secret, |c| {
            c.args(["worktree", "prune"]);
        })?;
    }
    let reference = format!("refs/heads/{branch}");
    let exists = git(&repo, secret, |c| {
        c.args(["show-ref", "--verify", "--quiet", "--", &reference]);
    })
    .is_ok();
    if !exists {
        return Ok(BranchOutcome::Missing);
    }
    Ok(
        match git(&repo, secret, |c| {
            c.args(["branch", "-d", "--", branch]);
        }) {
            Ok(_) => BranchOutcome::Deleted,
            Err(_) => BranchOutcome::Kept,
        },
    )
}

/// Commits ahead/behind `base`, the size of the branch's diff and uncommitted paths.
fn git_progress(path: &Path, base: &str, secret: &BTreeSet<String>) -> Result<GitProgress> {
    ensure!(path.is_dir(), "worktree is gone");
    let text = |args: &[&str]| -> Result<String> {
        Ok(String::from_utf8(git(path, secret, |c| {
            c.args(args);
        })?)?)
    };
    let range = format!("{base}...HEAD");
    let counts = text(&["rev-list", "--left-right", "--count", &range, "--"])?;
    let mut counts = counts.split_whitespace().map(str::parse::<u32>);
    let (behind, ahead) = match (counts.next(), counts.next()) {
        (Some(Ok(behind)), Some(Ok(ahead))) => (behind, ahead),
        _ => bail!("unexpected rev-list output"),
    };
    let mut progress = GitProgress {
        ahead,
        behind,
        ..GitProgress::default()
    };
    // "3 files changed, 10 insertions(+), 2 deletions(-)"; any part may be missing.
    for part in text(&["diff", "--shortstat", &range, "--"])?.split(',') {
        let mut words = part.split_whitespace();
        let (Some(n), Some(what)) = (words.next(), words.next()) else {
            continue;
        };
        let n = n.parse().unwrap_or(0);
        if what.starts_with("file") {
            progress.files = n;
        } else if what.starts_with("insertion") {
            progress.insertions = n;
        } else if what.starts_with("deletion") {
            progress.deletions = n;
        }
    }
    progress.dirty = text(&["status", "--porcelain", "--untracked-files=normal"])?
        .lines()
        .count() as u32;
    Ok(progress)
}

/// A macOS notification. Program text is passed as arguments, never as AppleScript.
fn notify(ticket: &str, status: &AgentStatus) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let what = match status.state {
        AgentState::Blocked => match status.kind.as_deref() {
            Some("permission") => "needs your approval",
            Some("auth") => "needs you to sign in",
            _ => "has a question",
        },
        AgentState::Done => "finished",
        AgentState::Error => "failed",
        AgentState::Idle => "is waiting for you",
        AgentState::Working => return,
    };
    let title = format!("{ticket} {what}");
    let body = status.msg.clone().unwrap_or_default();
    let _ = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title \"Workgents\" subtitle (item 1 of argv)",
            "-e",
            "end run",
        ])
        .arg(title)
        .arg(body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn resolve_base_commit(repo: &Path, base: &str, secret: &BTreeSet<String>) -> Result<String> {
    let peeled = format!("{base}^{{commit}}");
    let commit = git(repo, secret, |c| {
        c.args(["rev-parse", "--verify", "--end-of-options", &peeled]);
    })?;
    let commit = std::str::from_utf8(&commit)?.trim();
    ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "Git did not resolve base to a commit"
    );
    Ok(commit.to_owned())
}

fn registered_checkout(list: &[u8], path: &Path, branch: &str) -> bool {
    let expected = format!("branch refs/heads/{branch}");
    let mut main = true;
    let mut path_matches = false;
    let mut branch_matches = false;
    for field in list.split(|b| *b == b'\0') {
        if field.is_empty() {
            if !main && path_matches && branch_matches {
                return true;
            }
            main = false;
            path_matches = false;
            branch_matches = false;
        } else if let Some(worktree) = field.strip_prefix(b"worktree ") {
            path_matches = worktree == path.as_os_str().as_encoded_bytes();
        } else if field == expected.as_bytes() {
            branch_matches = true;
        }
    }
    false
}

fn executable(command: &str) -> Result<String> {
    let path = Path::new(command);
    let executable = |p: &Path| -> bool {
        p.metadata().is_ok_and(|m| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                m.is_file() && m.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                m.is_file()
            }
        })
    };
    let found = if path.is_absolute() {
        executable(path).then(|| path.to_path_buf())
    } else {
        ensure!(
            path.file_name() == Some(path.as_os_str()),
            "agent executable must be absolute or a name on PATH"
        );
        std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(path))
                .find(|p| executable(p))
        })
    }
    .with_context(|| format!("agent executable {command:?} is not available on PATH"))?;
    // Keep the symlink/name: some tools dispatch based on argv[0].
    found
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow!("agent executable path is not UTF-8"))
}

pub(crate) fn git(
    repo: &Path,
    secret: &BTreeSet<String>,
    setup: impl FnOnce(&mut Command),
) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).stdin(Stdio::null());
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    for key in secret {
        cmd.env_remove(key);
    }
    setup(&mut cmd);
    let out = cmd.output().context("running Git")?;
    if !out.status.success() {
        bail!("Git: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_profile_is_scoped_to_configuration_and_site() {
        let path = Path::new("/profiles/work.toml");
        let account = oauth_profile_id(path, "jira-cloud-id");
        assert_eq!(account.len(), 64);
        assert!(account.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(account, oauth_profile_id(path, "jira-cloud-id"));
        assert_ne!(account, oauth_profile_id(path, "other-cloud-id"));
        assert_ne!(
            account,
            oauth_profile_id(Path::new("/profiles/other.toml"), "jira-cloud-id")
        );
    }

    #[test]
    fn oauth_marker_serializes_operations_without_storing_credentials() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = || OAuthProfile {
            account: "test-account".into(),
            marker: dir.path().join("profile.lock"),
        };
        assert!(profile().open(false)?.is_none());
        let mut guard = profile().open(true)?.unwrap();
        assert!(!guard.remembered()?);
        assert!(profile().open(false).is_err());
        guard.mark(true)?;
        drop(guard);
        let mut guard = profile().open(false)?.unwrap();
        assert!(guard.remembered()?);
        guard.mark(false)?;
        assert!(!guard.remembered()?);
        assert_eq!(fs::read(dir.path().join("profile.lock"))?, b"0");
        Ok(())
    }

    #[test]
    fn creates_isolated_worktree_and_reuses_only_registered_branch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo)?;
        let secret = BTreeSet::new();
        git(&repo, &secret, |c| {
            c.args(["init", "-q"]);
        })?;
        git(&repo, &secret, |c| {
            c.args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "Initial",
            ]);
        })?;
        fs::write(repo.join("unstaged"), "keep me")?;
        let mapping = ProjectConfig {
            repo,
            worktrees: tmp.path().join("a b"),
            base: "HEAD".into(),
        };
        let mut valid = mapping.clone();
        valid.base.clear();
        validate_mapping(&mut valid, &secret)?;
        assert_eq!(valid.base, "HEAD");
        assert!(!mapping.worktrees.exists());
        let mut invalid = mapping.clone();
        invalid.base = "--help".into();
        assert!(validate_mapping(&mut invalid, &secret).is_err());
        invalid.base = "HEAD".into();
        invalid.worktrees = mapping.repo.join("unstaged/subdirectory");
        assert!(validate_mapping(&mut invalid, &secret).is_err());
        invalid.worktrees = mapping.worktrees.clone();
        invalid.repo = mapping.repo.join("subdirectory");
        fs::create_dir(&invalid.repo)?;
        assert!(validate_mapping(&mut invalid, &secret).is_err());
        let tree = Worktree::plan(&mapping, "APP-5", None)?;
        tree.prepare(&mapping, &secret)?;
        assert!(!tree.path.join("unstaged").exists());
        assert!(tree.prepare(&mapping, &secret).is_err());
        fs::write(tree.path.join("changed"), "keep this too")?;
        let mut retry = Worktree {
            reuse: true,
            ..tree
        };
        retry.prepare(&mapping, &secret)?;
        assert!(retry.path.join("changed").exists());
        retry.branch = "workgents/APP-6".into();
        assert!(retry.prepare(&mapping, &secret).is_err());
        retry.branch = "workgents/APP-5".into();
        fs::remove_file(retry.path.join(".git"))?;
        assert!(retry.prepare(&mapping, &secret).is_err());
        Ok(())
    }

    #[test]
    fn agent_status_takes_the_most_urgent_record_and_sanitizes_text() {
        let record =
            |state: &str, kind: Option<&str>, msg: Option<&str>| crate::rex::StatusRecord {
                state: state.into(),
                kind: kind.map(Into::into),
                msg: msg.map(Into::into),
            };
        let status = AgentStatus::from_records(&[
            record("working", None, Some("Reading files")),
            record(
                "blocked",
                Some("permission"),
                Some("Run cargo test?\u{1b}[31m"),
            ),
            record("idle", None, None),
            record("sleeping", None, None),
        ])
        .unwrap();
        assert_eq!(status.state, AgentState::Blocked);
        assert_eq!(status.kind.as_deref(), Some("permission"));
        assert_eq!(status.msg.as_deref(), Some("Run cargo test?[31m"));
        assert!(status.needs_you());
        let working =
            AgentStatus::from_records(&[record("working", Some("question"), None)]).unwrap();
        assert!(!working.needs_you());
        assert_eq!(working.kind, None, "kind only means something when blocked");
        assert!(AgentStatus::from_records(&[record("sleeping", None, None)]).is_none());
        assert!(AgentStatus::from_records(&[]).is_none());
    }

    #[test]
    fn git_progress_counts_commits_changes_and_local_edits() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let secret = BTreeSet::new();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo)?;
        let run_git = |dir: &Path, args: &[&str]| {
            git(dir, &secret, |c| {
                c.args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                    .args(args);
            })
        };
        run_git(&repo, &["init", "-q", "-b", "main"])?;
        fs::write(repo.join("a.txt"), "one\n")?;
        run_git(&repo, &["add", "a.txt"])?;
        run_git(&repo, &["commit", "-q", "-m", "base"])?;
        let mapping = ProjectConfig {
            repo: repo.clone(),
            worktrees: tmp.path().join("trees"),
            base: "HEAD".into(),
        };
        let tree = Worktree::plan(&mapping, "APP-1", None)?;
        tree.prepare(&mapping, &secret)?;
        let base = resolve_base_commit(&repo, "HEAD", &secret)?;

        let fresh = git_progress(&tree.path, &base, &secret)?;
        assert_eq!(fresh, GitProgress::default());
        assert!(fresh.disposable());

        fs::write(tree.path.join("a.txt"), "one\ntwo\nthree\n")?;
        fs::write(tree.path.join("b.txt"), "new\n")?;
        run_git(&tree.path, &["add", "a.txt", "b.txt"])?;
        run_git(&tree.path, &["commit", "-q", "-m", "work"])?;
        fs::write(tree.path.join("scratch.txt"), "wip")?;
        // The main checkout moves on too.
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "elsewhere"])?;

        let progress = git_progress(&tree.path, &base, &secret)?;
        assert_eq!((progress.ahead, progress.behind), (1, 0));
        assert_eq!(
            (progress.files, progress.insertions, progress.deletions),
            (2, 3, 0)
        );
        assert_eq!(progress.dirty, 1);
        assert!(!progress.disposable());
        let moved = resolve_base_commit(&repo, "HEAD", &secret)?;
        assert_eq!(git_progress(&tree.path, &moved, &secret)?.behind, 1);
        assert!(git_progress(&tmp.path().join("gone"), &base, &secret).is_err());
        Ok(())
    }

    #[test]
    fn cleanup_refuses_changes_and_keeps_unmerged_branches() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let secret = BTreeSet::new();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo)?;
        let run_git = |dir: &Path, args: &[&str]| {
            git(dir, &secret, |c| {
                c.args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                    .args(args);
            })
        };
        run_git(&repo, &["init", "-q", "-b", "main"])?;
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"])?;
        let mapping = ProjectConfig {
            repo: repo.clone(),
            worktrees: tmp.path().join("trees"),
            base: "HEAD".into(),
        };

        // Untouched worktree: removed, and its (merged) branch deleted.
        let clean = Worktree::plan(&mapping, "APP-1", None)?;
        clean.prepare(&mapping, &secret)?;
        assert_eq!(
            remove_worktree(&mapping, &clean.path, &clean.branch, &secret)?,
            BranchOutcome::Deleted
        );
        assert!(!clean.path.exists());

        // Dirty worktree: refused, nothing removed.
        let dirty = Worktree::plan(&mapping, "APP-2", None)?;
        dirty.prepare(&mapping, &secret)?;
        fs::write(dirty.path.join("work.txt"), "unsaved")?;
        assert!(remove_worktree(&mapping, &dirty.path, &dirty.branch, &secret).is_err());
        assert!(dirty.path.join("work.txt").exists());

        // Committed but unmerged work: worktree removed, branch kept.
        run_git(&dirty.path, &["add", "work.txt"])?;
        run_git(&dirty.path, &["commit", "-q", "-m", "work"])?;
        assert_eq!(
            remove_worktree(&mapping, &dirty.path, &dirty.branch, &secret)?,
            BranchOutcome::Kept
        );
        assert!(!dirty.path.exists());
        run_git(
            &repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/workgents/APP-2",
            ],
        )?;

        // A retry after cleanup picks the kept branch back up, commits intact.
        let mut resumed = Worktree::plan(&mapping, "APP-2", None)?;
        resumed.resume_branch = true;
        resumed.prepare(&mapping, &secret)?;
        assert!(resumed.path.join("work.txt").exists());

        // A path that is not a registered worktree is left alone.
        let stray = mapping.worktrees.join("APP-3");
        fs::create_dir_all(&stray)?;
        assert!(remove_worktree(&mapping, &stray, "workgents/APP-3", &secret).is_err());
        assert!(stray.exists());
        Ok(())
    }

    #[test]
    fn rex_scope_requires_confirmed_ids_on_the_current_host() {
        let run = Run {
            id: 1,
            project: "APP".into(),
            ticket: "APP-1".into(),
            agent: "test".into(),
            path: "tree".into(),
            branch: "workgents/APP-1".into(),
            started_at: Utc::now(),
            ended_at: Some(Utc::now()),
            state: RunState::Exited,
            exit_code: Some(0),
            session_id: Some("session:tracked".into()),
            window_id: Some("window:tracked".into()),
            block_id: Some("block:tracked".into()),
            host_id: "local".into(),
            note: None,
            cleaned_at: None,
        };
        let runs = [
            Run {
                host_id: "remote".into(),
                window_id: Some("window:remote".into()),
                ..run.clone()
            },
            Run {
                session_id: Some("session:unverified".into()),
                block_id: None,
                ..run.clone()
            },
            run,
        ];
        let scope = RexScope {
            host: "local".into(),
            runs: &runs,
        };
        assert!(scope.tracks_session("session:tracked"));
        assert!(!scope.tracks_session("APP"));
        assert!(!scope.tracks_session("session:unverified"));
        assert!(
            scope
                .require_window("session:tracked", "window:tracked")
                .is_ok()
        );
        assert!(
            scope
                .require_window("session:unverified", "window:tracked")
                .is_err()
        );
        assert!(
            scope
                .require_window("session:tracked", "window:remote")
                .is_err()
        );

        let tracked = Window {
            window_id: "window:tracked".into(),
            label: "renamed".into(),
        };
        let unrelated = Window {
            window_id: "window:unrelated".into(),
            label: "APP-1".into(),
        };
        assert!(
            scope
                .require_all_windows("session:tracked", std::slice::from_ref(&tracked))
                .is_ok()
        );
        assert!(
            scope
                .require_all_windows("session:tracked", &[tracked, unrelated])
                .is_err()
        );
    }

    #[test]
    fn refuses_ambiguous_session_names() {
        let sessions = vec![
            Session {
                session_id: "session:a".into(),
                label: "APP".into(),
            },
            Session {
                session_id: "session:b".into(),
                label: "APP".into(),
            },
        ];
        assert_eq!(
            unique_project_session(&sessions, "APP")
                .unwrap_err()
                .to_string(),
            "multiple Rex sessions are named APP; disambiguate in Rex before launching"
        );
        assert_eq!(unique_project_session(&sessions, "OTHER").unwrap(), None);
    }

    #[test]
    fn registry_is_exclusive_and_atomically_reopens() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut registry = Registry::open(dir.path())?;
        assert!(Registry::open(dir.path()).is_err());
        registry.path = dir.path().join("missing").join("runs.json");
        assert!(registry.save().is_err());
        assert!(registry.dirty);
        registry.path = dir.path().join("runs.json");
        registry.save()?;
        assert!(!registry.dirty);
        drop(registry);
        assert!(Registry::open(dir.path())?.runs.is_empty());
        Ok(())
    }
}
