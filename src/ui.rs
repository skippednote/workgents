mod activity;
mod cache;
mod dashboard;
mod issue_tree;
mod mouse;
mod projects;
mod splash;
mod theme_picker;

use self::issue_tree::{IssueRow, IssueTree};
use self::mouse::ListId;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, Stdout},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, HighlightSpacing, List, ListState, Paragraph, Wrap},
};

use crate::{
    config::{ProjectConfig, Source, ticket_label},
    engine::{Action, Engine, JiraConnection, Reply, RunState, Snapshot},
    github,
    jira::{
        DEFAULT_TOKEN_ENVS, Issue, IssueFilter, IssueListing, IssueQuery, IssueStatus, JiraConfig,
        Project, valid_token_env,
    },
    jira_setup::{Setup, SetupEvent},
    project_setup::{ProjectSetup, ProjectSetupEvent},
    rex::Window,
    theme::{IssueKind, StatusKind, spinner, theme},
};

const WINDOWS_INTERVAL: Duration = Duration::from_secs(2);
const SELECTION_DELAY: Duration = Duration::from_millis(120);

struct Screen {
    mouse: bool,
}

impl Screen {
    fn open(mouse: bool) -> io::Result<(Self, Terminal<CrosstermBackend<Stdout>>)> {
        enable_raw_mode()?;
        let guard = Self { mouse };
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableBracketedPaste, Hide)?;
        if mouse {
            execute!(out, EnableMouseCapture)?;
        }
        Ok((guard, Terminal::new(CrosstermBackend::new(out))?))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.mouse {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
        let _ = execute!(io::stdout(), Show);
        let _ = disable_raw_mode();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Projects,
    Jobs,
    Rex,
}

struct Confirmation {
    action: Action,
    title: &'static str,
    prompt: String,
}

struct PendingBrowser(Arc<AtomicBool>);

impl Drop for PendingBrowser {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct MappingEditor {
    project: String,
    form: ProjectSetup,
    saving: bool,
    error: Option<String>,
    editable: bool,
}

#[derive(Clone, Default)]
struct SearchList {
    query: String,
    rows: Vec<usize>,
    cursor: ListState,
    issue_rows: Vec<IssueRow>,
    issue_matches: Option<usize>,
}

impl SearchList {
    fn selected<'a, T>(&self, items: &'a [T]) -> Option<&'a T> {
        items.get(*self.rows.get(self.cursor.selected()?)?)
    }

    fn rebuild_visible<T, const N: usize>(
        &mut self,
        items: &[T],
        preferred: Option<&str>,
        fields: impl Fn(&T) -> [&str; N],
        visible: impl Fn(&T) -> bool,
    ) {
        let query = self.query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        self.rows.clear();
        self.issue_rows.clear();
        self.issue_matches = None;
        let mut selected = None;
        for (index, item) in items.iter().enumerate() {
            if !visible(item) {
                continue;
            }
            let fields = fields(item);
            if !words.is_empty() {
                let searchable = fields.map(str::to_lowercase);
                if !words
                    .iter()
                    .all(|word| searchable.iter().any(|field| field.contains(word)))
                {
                    continue;
                }
            }
            if preferred == fields.first().copied() {
                selected = Some(self.rows.len());
            }
            self.rows.push(index);
        }
        restore_cursor(&mut self.cursor, selected, self.rows.len());
    }
}

struct SearchEditor {
    issues: bool,
    draft: SearchList,
}

fn project_fields(project: &Project) -> [&str; 2] {
    [&project.key, &project.name]
}

fn issue_fields(issue: &Issue) -> [&str; 4] {
    [
        &issue.key,
        &issue.summary,
        &issue.status,
        issue.issue_type.as_deref().unwrap_or_default(),
    ]
}

#[derive(Clone)]
struct CachedIssues {
    project: String,
    query: IssueQuery,
    issues: Arc<Vec<Issue>>,
    tree: Arc<IssueTree>,
    incomplete: bool,
    /// When this run loaded it; `None` if it came from the saved cache.
    fetched: Option<Instant>,
}

/// How long saved lists may lag behind the screen.
const CACHE_SAVE_DELAY: Duration = Duration::from_secs(5);

/// An issue key for a list inside its project: `#42` for GitHub, Jira keys unchanged.
fn short_key(key: &str) -> &str {
    match key.rfind('#') {
        Some(at) if github::split_ticket(key).is_some() => &key[at..],
        _ => key,
    }
}

struct App {
    /// The last row clicked, for double-click detection.
    last_click: Option<(Instant, ListId, usize)>,
    ui_config: crate::theme::UiConfig,
    theme_picker: Option<theme_picker::ThemePicker>,
    /// When the startup splash appeared; `None` once the dashboard is showing.
    splash: Option<Instant>,
    page: Page,
    agent: usize,
    notice: Option<(bool, String)>,
    pending_actions: usize,
    jira_config: JiraConfig,
    /// The Projects tab (`[` and `]`): Jira projects or GitHub repositories.
    source: Source,
    /// The other tab's last project list, shown at once when switching back.
    other_projects: Vec<Project>,
    protected_token_envs: BTreeSet<String>,
    jira_setup: Option<Setup>,
    setup_editable: bool,
    jira_restoring: bool,
    jira_connecting: bool,
    jira_browser: Option<PendingBrowser>,
    jira_setup_error: Option<String>,
    mappings: BTreeMap<String, ProjectConfig>,
    mapping_editor: Option<MappingEditor>,
    confirmation: Option<Confirmation>,
    show_info: bool,
    issue_preview: Option<Issue>,
    overlay_offset: usize,
    usable_screen: bool,
    issues_visible: bool,
    projects: Vec<Project>,
    shortlist: BTreeSet<String>,
    browse_projects: bool,
    onboarding_pending: bool,
    project_list: SearchList,
    search: Option<SearchEditor>,
    issue_pane: bool,
    issue_query: IssueQuery,
    issues: Arc<Vec<Issue>>,
    issues_incomplete: bool,
    /// The issues shown are the pages so far; the rest are loading.
    issues_partial: bool,
    issue_list: SearchList,
    issue_tree: Arc<IssueTree>,
    issue_flat: bool,
    /// Client-side issue type filter (`t`), matched against Jira's type name.
    issue_kind: Option<String>,
    collapsed_issues: BTreeSet<String>,
    issue_cache: VecDeque<CachedIssues>,
    marked: BTreeSet<String>,
    projects_loading: bool,
    /// When the open tab's project list was last requested.
    projects_requested: Option<Instant>,
    /// Where the lists are saved for the next launch; `None` in tests.
    cache_path: Option<PathBuf>,
    /// When to save the lists next; `None` while nothing changed.
    cache_due: Option<Instant>,
    /// Each tab's selected project, as saved.
    saved_selection: BTreeMap<Source, String>,
    issues_pending: Option<(String, IssueQuery)>,
    issues_due: Option<Instant>,
    issues_error: Option<String>,
    snapshot: Option<Snapshot>,
    activity: Option<(i64, activity::Activity)>,
    job_cursor: ListState,
    detail_offset: usize,
    detail_page: usize,
    session_cursor: ListState,
    window_pane: bool,
    windows: Vec<Window>,
    window_cursor: ListState,
    windows_pending: Option<String>,
    windows_error: Option<String>,
    windows_due: Instant,
}

impl Default for App {
    fn default() -> Self {
        Self {
            last_click: None,
            ui_config: crate::theme::UiConfig::default(),
            theme_picker: None,
            splash: None,
            page: Page::Projects,
            agent: 0,
            notice: None,
            pending_actions: 0,
            jira_config: JiraConfig::Demo,
            source: Source::Jira,
            other_projects: Vec::new(),
            protected_token_envs: DEFAULT_TOKEN_ENVS.into_iter().map(str::to_owned).collect(),
            jira_setup: None,
            setup_editable: false,
            jira_restoring: false,
            jira_connecting: false,
            jira_browser: None,
            jira_setup_error: None,
            mappings: BTreeMap::new(),
            mapping_editor: None,
            confirmation: None,
            show_info: false,
            issue_preview: None,
            overlay_offset: 0,
            usable_screen: false,
            issues_visible: false,
            projects: Vec::new(),
            shortlist: BTreeSet::new(),
            browse_projects: false,
            onboarding_pending: false,
            project_list: SearchList::default(),
            search: None,
            issue_pane: false,
            issue_query: IssueQuery::default(),
            issues: Arc::default(),
            issues_incomplete: false,
            issues_partial: false,
            issue_list: SearchList::default(),
            issue_tree: Arc::default(),
            issue_flat: false,
            issue_kind: None,
            collapsed_issues: BTreeSet::new(),
            issue_cache: VecDeque::new(),
            marked: BTreeSet::new(),
            projects_loading: false,
            projects_requested: None,
            cache_path: None,
            cache_due: None,
            saved_selection: BTreeMap::new(),
            issues_pending: None,
            issues_due: None,
            issues_error: None,
            snapshot: None,
            activity: None,
            job_cursor: ListState::default(),
            detail_offset: 0,
            detail_page: 1,
            session_cursor: ListState::default(),
            window_pane: false,
            windows: Vec::new(),
            window_cursor: ListState::default(),
            windows_pending: None,
            windows_error: None,
            windows_due: Instant::now(),
        }
    }
}

pub fn run(mut engine: Engine) -> anyhow::Result<()> {
    let (_screen, mut terminal) = Screen::open(engine.ui.mouse)?;
    let mut app = App {
        jira_config: engine.jira_config.clone(),
        source: engine.ui.source,
        mappings: std::mem::take(&mut engine.mappings),
        shortlist: std::mem::take(&mut engine.onboarded_projects),
        splash: Some(Instant::now()),
        ui_config: engine.ui.clone(),
        ..App::default()
    };
    if let Some(name) = app
        .jira_config
        .token_env()
        .filter(|name| valid_token_env(name))
    {
        app.protected_token_envs.insert(name.to_owned());
    }
    // Show the last lists at once; fresh ones replace them as they load.
    app.cache_path = Some(cache::path(&engine.state_dir));
    app.restore_cache();
    if matches!(app.jira_config, JiraConfig::McpOAuth { .. }) {
        app.notice = Some((false, "Press s to sign in to Atlassian MCP.".into()));
        if app.can_forget_oauth() {
            match engine.begin_oauth_restore() {
                Ok(()) => {
                    app.jira_restoring = true;
                    app.notice =
                        Some((false, "Restoring Jira sign-in from macOS Keychain…".into()));
                }
                Err(error) => app.warn(&format!(
                    "Could not start Jira sign-in restore: {error} · Press s to sign in"
                )),
            }
        }
    } else {
        app.load_projects(&engine);
    }
    let mut dirty = true;
    let mut tick = Instant::now();
    loop {
        // Bound the drain so repeated snapshots never starve keyboard input.
        for _ in 0..64 {
            let Some(reply) = engine.try_recv() else {
                break;
            };
            if let Reply::Snapshot(snapshot) = &reply {
                if app.snapshot.as_ref() == Some(snapshot) {
                    continue;
                }
                // The header's "need you" badge shows on every page.
                dirty |= app.page != Page::Projects
                    || app.snapshot.as_ref().map(|s| &s.agents) != Some(&snapshot.agents);
            } else {
                dirty = true;
            }
            app.receive(reply);
        }
        if let Some(editor) = &mut app.mapping_editor
            && !editor.saving
        {
            dirty |= editor.form.poll();
        }
        // Let rapid navigation settle. A new issue load stops the previous one.
        let now = Instant::now();
        if app.jira_setup.is_none()
            && app.mapping_editor.is_none()
            && !app.waiting_for_jira()
            && app.issues_due.is_some_and(|due| due <= now)
        {
            app.load_issues(&engine);
            dirty = true;
        }
        if app.cache_due.is_some_and(|due| due <= now) {
            app.save_cache();
        }
        if app.jira_setup.is_none()
            && app.page == Page::Rex
            && app.windows_pending.is_none()
            && now >= app.windows_due
            && app.session_id().is_some()
        {
            app.load_windows(&engine);
            dirty = true;
        }
        let live_duration = app.page == Page::Jobs
            && app
                .snapshot
                .as_ref()
                .and_then(|s| s.runs.get(app.job_cursor.selected()?))
                .is_some_and(|run| run.state.is_active() && run.ended_at.is_none());
        let sessions_tick = Duration::from_secs(if live_duration { 1 } else { 60 });
        // Keep spinners moving while work is in flight.
        let animate = app.busy() || (app.page == Page::Rex && app.windows_pending.is_some());
        if dirty
            || (animate && tick.elapsed() >= Duration::from_millis(90))
            || (app.page == Page::Jobs && tick.elapsed() >= sessions_tick)
        {
            terminal.draw(|frame| app.draw(frame, &engine))?;
            dirty = false;
            tick = Instant::now();
        }
        if event::poll(Duration::from_millis(40))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if app.key(&engine, key) {
                        app.save_cache();
                        return Ok(());
                    }
                    dirty = true;
                }
                Event::Paste(text) => {
                    let text = zeroize::Zeroizing::new(text);
                    if app.setup_editable
                        && !app.jira_connecting
                        && let Some(setup) = &mut app.jira_setup
                    {
                        setup.paste(&text);
                        dirty = true;
                    } else if let Some(editor) = &mut app.mapping_editor
                        && editor.editable
                        && !editor.saving
                    {
                        editor.form.paste(&text);
                        dirty = true;
                    } else if app.search.is_some() && app.usable_screen {
                        app.search_input(&text);
                        dirty = true;
                    }
                }
                Event::Mouse(mouse)
                    if !matches!(
                        mouse.kind,
                        event::MouseEventKind::Moved | event::MouseEventKind::Drag(_)
                    ) =>
                {
                    if app.mouse(&engine, mouse) {
                        app.save_cache();
                        return Ok(());
                    }
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
    }
}

impl App {
    fn send(&mut self, engine: &Engine, action: Action) -> bool {
        match engine.send(action) {
            Ok(()) => true,
            Err(err) => {
                self.notice = Some((true, format!("Request failed: {err}")));
                false
            }
        }
    }

    fn queue(&mut self, engine: &Engine, action: Action, text: &str) {
        if self.send(engine, action) {
            self.pending_actions += 1;
            self.notice = Some((false, text.into()));
        }
    }

    fn warn(&mut self, text: &str) {
        self.notice = Some((true, text.into()));
    }

    fn project(&self) -> Option<&Project> {
        self.project_list.selected(&self.projects)
    }

    fn project_in_scope(&self, project: &Project) -> bool {
        self.browse_projects || self.shortlist.contains(&project.key)
    }

    fn rebuild_projects(&mut self, previous: Option<&str>, draft_key: Option<&str>) {
        let in_scope =
            |project: &Project| self.browse_projects || self.shortlist.contains(&project.key);
        self.project_list
            .rebuild_visible(&self.projects, previous, project_fields, in_scope);
        if let Some(draft) = self.search.as_mut().filter(|search| !search.issues) {
            draft
                .draft
                .rebuild_visible(&self.projects, draft_key, project_fields, in_scope);
        }
    }

    fn replace_shortlist(&mut self, shortlist: BTreeSet<String>) {
        let previous = self.project().map(|p| p.key.clone());
        let draft_key = self
            .search
            .as_ref()
            .filter(|search| !search.issues)
            .and_then(|search| search.draft.selected(&self.projects))
            .map(|p| p.key.clone());
        self.shortlist = shortlist;
        self.rebuild_projects(previous.as_deref(), draft_key.as_deref());
        if previous.as_deref() != self.project().map(|p| p.key.as_str()) {
            self.reset_issues();
        }
    }

    fn toggle_project_scope(&mut self) {
        let previous = self.project().map(|p| p.key.clone());
        self.browse_projects = !self.browse_projects;
        self.issue_pane = false;
        self.project_list.query.clear();
        self.rebuild_projects(previous.as_deref(), None);
        if previous.as_deref() != self.project().map(|p| p.key.as_str()) {
            self.reset_issues();
        }
    }

    fn start_search(&mut self) {
        self.search = Some(SearchEditor {
            issues: self.issue_pane,
            draft: if self.issue_pane {
                self.issue_list.clone()
            } else {
                self.project_list.clone()
            },
        });
    }

    fn search_input(&mut self, value: &str) {
        self.edit_search(|text| {
            const LIMIT: usize = 256;
            let remaining = LIMIT.saturating_sub(text.chars().count());
            let input: String = value.chars().take(remaining).collect();
            text.push_str(&clean(&input));
        });
    }

    fn edit_search(&mut self, edit: impl FnOnce(&mut String)) {
        let Some(search) = &mut self.search else {
            return;
        };
        edit(&mut search.draft.query);
        if search.issues {
            let key = search
                .draft
                .selected(&self.issues)
                .map(|issue| issue.key.clone());
            search.draft.rebuild_issues(
                &self.issues,
                key.as_deref(),
                (!self.issue_flat).then_some(&*self.issue_tree),
                &self.collapsed_issues,
                self.issue_kind.as_deref(),
            );
        } else {
            let key = search
                .draft
                .selected(&self.projects)
                .map(|project| project.key.clone());
            search.draft.rebuild_visible(
                &self.projects,
                key.as_deref(),
                project_fields,
                |project| self.browse_projects || self.shortlist.contains(&project.key),
            );
        }
    }

    fn apply_search(&mut self) {
        let Some(SearchEditor { issues, mut draft }) = self.search.take() else {
            return;
        };
        draft.query = draft.query.trim().to_owned();
        if issues {
            self.issue_list = draft;
        } else {
            let old = self.project().map(|project| project.key.clone());
            self.project_list = draft;
            if old.as_deref() != self.project().map(|project| project.key.as_str()) {
                self.reset_issues();
            }
        }
    }

    fn search_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.search = None;
            return;
        }
        if !self.usable_screen
            || key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META)
        {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code == KeyCode::Char('u') {
                self.edit_search(String::clear);
            }
            return;
        }
        match key.code {
            KeyCode::Enter => self.apply_search(),
            KeyCode::Backspace => self.edit_search(|text| {
                text.pop();
            }),
            KeyCode::Char(c) if !c.is_control() => self.search_input(c.encode_utf8(&mut [0; 4])),
            KeyCode::Up | KeyCode::Down => {
                if let Some(search) = &mut self.search {
                    move_cursor(&mut search.draft.cursor, search.draft.rows.len(), key.code);
                }
            }
            _ => {}
        }
    }

    fn set_filter(&mut self, filter: IssueFilter) {
        self.set_issue_query(IssueQuery {
            filter,
            ..self.issue_query
        });
    }

    fn set_issue_query(&mut self, query: IssueQuery) {
        if self.issue_query != query {
            self.issue_query = query;
            self.reset_issues();
        }
    }

    fn session_id(&self) -> Option<&str> {
        Some(
            &self
                .snapshot
                .as_ref()?
                .sessions
                .get(self.session_cursor.selected()?)?
                .session_id,
        )
    }

    fn agent<'a>(&self, engine: &'a Engine) -> Option<&'a str> {
        engine.agents.get(self.agent).map(String::as_str)
    }

    /// A Jira sign-in is being restored and the Jira tab is open.
    fn restoring(&self) -> bool {
        self.source == Source::Jira && self.jira_restoring
    }

    /// The header's connection label: the Jira mode, or GitHub.
    fn source_label(&self) -> String {
        match self.source {
            Source::Jira => self.jira_config.label().into(),
            Source::GitHub => "GITHUB".into(),
        }
    }

    fn can_forget_oauth(&self) -> bool {
        crate::oauth_store::available()
            && matches!(&self.jira_config, JiraConfig::McpOAuth { cloud_id } if !cloud_id.is_empty())
    }

    fn load_projects(&mut self, engine: &Engine) {
        let restoring = self.source == Source::Jira && self.jira_restoring;
        if !self.projects_loading && !restoring {
            self.projects_loading = self.send(engine, Action::Projects(self.source));
            self.projects_requested = Some(Instant::now());
        }
    }

    /// Switch the Projects tab (`[` Jira, `]` GitHub): the other source's last list at
    /// once, then a fresh one.
    fn toggle_source(&mut self, engine: &Engine) {
        self.source = self.source.other();
        let cached = std::mem::take(&mut self.other_projects);
        self.other_projects = std::mem::take(&mut self.projects);
        self.set_projects(cached);
        self.notice = None;
        self.load_projects(engine);
        self.send(engine, Action::SaveSource(self.source));
    }

    fn load_issues(&mut self, engine: &Engine) {
        self.issues_due = None;
        let Some(project) = self.project().map(|p| p.key.clone()) else {
            return;
        };
        let query = self.issue_query;
        self.issues_error = None;
        if self.send(
            engine,
            Action::Issues {
                project: project.clone(),
                query,
            },
        ) {
            self.issues_pending = Some((project, query));
        } else {
            self.issues_error = Some("Could not request issues.".into());
        }
    }

    fn reset_issues(&mut self) {
        let project = self.project().map(|project| project.key.clone());
        let cached = project.as_deref().and_then(|project| {
            self.issue_cache
                .iter()
                .find(|entry| entry.project == project && entry.query == self.issue_query)
                .cloned()
        });
        // A filter narrower than a complete list this run loaded needs no new search.
        let mut fetch = true;
        let (issues, tree, incomplete) = match cached {
            Some(entry) => (entry.issues, entry.tree, entry.incomplete),
            None => match project.as_deref().and_then(|p| self.narrowed_issues(p)) {
                Some((issues, live)) => {
                    fetch = !live;
                    let tree = Arc::new(IssueTree::new(&issues));
                    (Arc::new(issues), tree, false)
                }
                None => Default::default(),
            },
        };
        self.issues = issues;
        self.issue_tree = tree;
        self.issues_incomplete = incomplete;
        self.issues_partial = false;
        self.rebuild_issue_rows(None, None);
        if !self.marked.is_empty() {
            self.notice = Some((false, "Marks cleared: project or filter changed.".into()));
            self.marked.clear();
        }
        self.issues_error = None;
        self.issues_due = fetch.then(|| Instant::now() + SELECTION_DELAY);
    }

    /// The current filters applied to a complete list of the same project and sprint
    /// filter for every status and assignee, and whether this run loaded that list.
    /// `None` if there is no such list or it can't tell which issues are yours.
    fn narrowed_issues(&self, project: &str) -> Option<(Vec<Issue>, bool)> {
        let query = self.issue_query;
        let wide = IssueQuery {
            filter: query.filter,
            mine: false,
            status: IssueStatus::All,
        };
        if query == wide {
            return None;
        }
        let base = self
            .issue_cache
            .iter()
            .find(|entry| entry.project == project && entry.query == wide && !entry.incomplete)?;
        let mut issues = Vec::new();
        for issue in base.issues.iter() {
            if query.status != IssueStatus::All && issue.category != Some(query.status) {
                continue;
            }
            if query.mine && !issue.mine? {
                continue;
            }
            issues.push(issue.clone());
        }
        Some((issues, base.fetched.is_some()))
    }

    /// Jira issues wait while the Keychain sign-in is being restored.
    fn waiting_for_jira(&self) -> bool {
        self.jira_restoring && self.project().is_some_and(|p| !github::valid_repo(&p.key))
    }

    fn cache_changed(&mut self) {
        if self.cache_path.is_some() && self.cache_due.is_none() {
            self.cache_due = Some(Instant::now() + CACHE_SAVE_DELAY);
        }
    }

    /// Show the lists saved by the last run, if they came from the same Jira settings.
    fn restore_cache(&mut self) {
        let Some(saved) = self.cache_path.as_deref().and_then(cache::load) else {
            return;
        };
        let same_jira = saved.jira == self.jira_config.identity();
        let usable = |key: &str| same_jira || github::valid_repo(key);
        for entry in saved.issues {
            if usable(&entry.project) {
                self.issue_cache.push_back(CachedIssues {
                    project: entry.project,
                    query: entry.query,
                    tree: Arc::new(IssueTree::new(&entry.issues)),
                    issues: Arc::new(entry.issues),
                    incomplete: entry.incomplete,
                    fetched: None,
                });
            }
        }
        let mut projects = saved.projects;
        self.saved_selection = saved.selected;
        if !same_jira {
            projects.remove(&Source::Jira);
            self.saved_selection.remove(&Source::Jira);
        }
        self.other_projects = projects.remove(&self.source.other()).unwrap_or_default();
        self.projects = projects.remove(&self.source).unwrap_or_default();
        let selected = self.saved_selection.get(&self.source).cloned();
        self.rebuild_projects(selected.as_deref(), None);
        self.reset_issues();
    }

    /// Save the lists for the next launch. Failing to save only costs that head start.
    fn save_cache(&mut self) {
        self.cache_due = None;
        let Some(path) = self.cache_path.clone() else {
            return;
        };
        if let Some(project) = self.project() {
            self.saved_selection
                .insert(self.source, project.key.clone());
        }
        let mut saved = cache::Saved::new(self.jira_config.identity());
        saved.projects.insert(self.source, self.projects.clone());
        saved
            .projects
            .insert(self.source.other(), self.other_projects.clone());
        saved.selected = self.saved_selection.clone();
        saved.issues = self
            .issue_cache
            .iter()
            .map(|entry| cache::SavedIssues {
                project: entry.project.clone(),
                query: entry.query,
                issues: entry.issues.to_vec(),
                incomplete: entry.incomplete,
            })
            .collect();
        let _ = cache::save(&path, &saved);
    }

    /// Drop saved Jira lists: the Jira site changed or the sign-in was forgotten.
    fn forget_jira_lists(&mut self) {
        self.issue_cache
            .retain(|entry| github::valid_repo(&entry.project));
        self.saved_selection.remove(&Source::Jira);
        self.cache_changed();
    }

    /// Cycle All types → each type present in the loaded issues, epics first.
    fn cycle_issue_kind(&mut self) {
        let mut kinds: Vec<&str> = self
            .issues
            .iter()
            .filter_map(|issue| issue.issue_type.as_deref())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if kinds.is_empty() {
            return self.warn("These issues have no issue types to filter by.");
        }
        let rank = |kind: &str| match IssueKind::of(Some(kind)) {
            IssueKind::Epic => 0,
            IssueKind::Story => 1,
            IssueKind::Task => 2,
            IssueKind::Bug => 3,
            IssueKind::Subtask => 4,
            _ => 5,
        };
        kinds.sort_by_key(|kind| (rank(kind), *kind));
        let next = match &self.issue_kind {
            None => Some(kinds[0]),
            Some(current) => kinds
                .iter()
                .position(|kind| kind == current)
                .and_then(|i| kinds.get(i + 1))
                .copied(),
        };
        self.issue_kind = next.map(str::to_owned);
        let key = self
            .issue_list
            .selected(&self.issues)
            .map(|issue| issue.key.clone());
        self.rebuild_issue_rows(key.as_deref(), None);
    }

    fn rebuild_issue_rows(&mut self, preferred: Option<&str>, draft_key: Option<&str>) {
        let tree = (!self.issue_flat).then_some(&*self.issue_tree);
        let kind = self.issue_kind.as_deref();
        self.issue_list
            .rebuild_issues(&self.issues, preferred, tree, &self.collapsed_issues, kind);
        if let Some(search) = self.search.as_mut().filter(|search| search.issues) {
            search.draft.rebuild_issues(
                &self.issues,
                draft_key,
                tree,
                &self.collapsed_issues,
                kind,
            );
        }
    }

    fn load_windows(&mut self, engine: &Engine) {
        self.windows_due = Instant::now() + WINDOWS_INTERVAL;
        let Some(session) = self.session_id().map(str::to_owned) else {
            return;
        };
        if self.send(engine, Action::Windows(session.clone())) {
            self.windows_pending = Some(session);
        } else {
            self.windows_error = Some("Could not request windows.".into());
        }
    }

    fn reset_windows(&mut self) {
        self.windows.clear();
        self.window_cursor = ListState::default();
        self.windows_error = None;
        self.windows_due = Instant::now() + SELECTION_DELAY;
    }

    fn set_projects(&mut self, projects: Vec<Project>) {
        self.issue_pane = false;
        self.search = None;
        self.project_list = SearchList::default();
        self.issue_list = SearchList::default();
        self.collapsed_issues.clear();
        self.issue_preview = None;
        self.projects = projects;
        self.rebuild_projects(None, None);
        self.projects_loading = false;
        self.issues_pending = None;
        self.reset_issues();
    }

    /// Use a Jira connection. A restored one keeps the selected project, since its
    /// projects were most likely already showing from the saved lists.
    fn apply_jira_connection(&mut self, connection: JiraConnection, restored: bool) {
        if connection.config.identity() != self.jira_config.identity() {
            self.forget_jira_lists();
        }
        self.jira_config = connection.config;
        if self.source != Source::Jira {
            self.other_projects = connection.projects;
        } else if restored {
            self.show_projects(connection.projects, false);
        } else {
            self.set_projects(connection.projects);
        }
        self.cache_changed();
        self.notice = Some(connection.notice);
    }

    /// Replace the open tab's projects, keeping the selection where possible.
    fn show_projects(&mut self, projects: Vec<Project>, more: bool) {
        let previous = self.project().map(|p| p.key.clone());
        let draft_key = self
            .search
            .as_ref()
            .filter(|search| !search.issues)
            .and_then(|search| search.draft.selected(&self.projects))
            .map(|p| p.key.clone());
        self.projects = projects;
        self.rebuild_projects(previous.as_deref(), draft_key.as_deref());
        if previous.as_deref() != self.project().map(|p| p.key.as_str()) {
            self.reset_issues();
            return;
        }
        // Same project: refresh its issues unless they are loading or arrived since this
        // project list was requested.
        let project = previous.unwrap_or_default();
        let query = self.issue_query;
        let loading = self.issues_due.is_some()
            || self.issues_pending.as_ref() == Some(&(project.clone(), query));
        let fresh = self.issue_cache.iter().any(|entry| {
            entry.project == project
                && entry.query == query
                && entry.fetched.is_some_and(|at| {
                    self.projects_requested
                        .is_none_or(|requested| at >= requested)
                })
        });
        if !loading && !(fresh || more) {
            self.issues_due = Some(Instant::now());
        }
    }

    /// Show issues, keeping the selected issue and marks that are still listed.
    fn show_issues(&mut self, issues: Arc<Vec<Issue>>, tree: Arc<IssueTree>, incomplete: bool) {
        let previous = self
            .issue_list
            .selected(&self.issues)
            .map(|issue| issue.key.clone());
        let draft_key = self
            .search
            .as_ref()
            .filter(|search| search.issues)
            .and_then(|search| search.draft.selected(&self.issues))
            .map(|issue| issue.key.clone());
        self.issues = issues;
        self.issue_tree = tree;
        self.issues_incomplete = incomplete;
        if !self.marked.is_empty() {
            let loaded: BTreeSet<_> = self.issues.iter().map(|i| i.key.as_str()).collect();
            self.marked.retain(|key| loaded.contains(key.as_str()));
        }
        self.rebuild_issue_rows(previous.as_deref(), draft_key.as_deref());
    }

    fn receive(&mut self, reply: Reply) {
        match reply {
            Reply::JiraConnection(result) => {
                self.jira_connecting = false;
                drop(self.jira_browser.take());
                match result {
                    Ok(connection) => {
                        // Setup saved the Jira tab as current; show it.
                        if self.source != Source::Jira {
                            self.source = Source::Jira;
                            self.other_projects = std::mem::take(&mut self.projects);
                        }
                        self.jira_setup = None;
                        self.jira_setup_error = None;
                        self.page = Page::Projects;
                        self.apply_jira_connection(connection, false);
                    }
                    Err(error) => self.jira_setup_error = Some(error),
                }
            }
            Reply::JiraRestored(result) => {
                self.jira_restoring = false;
                match result {
                    Ok(Some(connection)) => self.apply_jira_connection(connection, true),
                    Ok(None) => {
                        self.notice = Some((false, "Press s to sign in to Atlassian MCP.".into()))
                    }
                    Err(error) => self.warn(&format!(
                        "Could not restore Jira sign-in: {error} · Press s to sign in"
                    )),
                }
            }
            Reply::JiraForgotten(result) => {
                self.jira_connecting = false;
                self.jira_setup = None;
                self.jira_setup_error = None;
                if self.source == Source::Jira {
                    self.set_projects(Vec::new());
                } else {
                    self.other_projects.clear();
                }
                self.forget_jira_lists();
                self.notice = Some(match result {
                    Ok(()) => (
                        false,
                        "Jira sign-in forgotten on this Mac. Press s to sign in.".into(),
                    ),
                    Err(error) => (
                        true,
                        format!(
                            "Disconnected here, but could not forget the saved Jira sign-in: {error}"
                        ),
                    ),
                });
            }
            Reply::Projects {
                source,
                result,
                more,
            } if source != self.source => {
                // A load for the tab you just left: keep it for switching back.
                if let Ok(projects) = result {
                    self.other_projects = projects;
                    if !more {
                        self.cache_changed();
                    }
                }
            }
            Reply::Projects {
                source,
                result,
                more,
            } => {
                if !more {
                    self.projects_loading = false;
                }
                match result {
                    Ok(projects) => {
                        self.show_projects(projects, more);
                        if !more {
                            self.cache_changed();
                        }
                    }
                    Err(error) => {
                        self.notice = Some((true, format!("{}: {error}", source.label())))
                    }
                }
            }
            Reply::Issues {
                project,
                query,
                result,
                more,
            } => {
                let pending = self
                    .issues_pending
                    .as_ref()
                    .is_some_and(|(key, pending)| *key == project && *pending == query);
                let current =
                    self.project().is_some_and(|p| p.key == project) && self.issue_query == query;
                if more {
                    // Show pages as they arrive, unless a saved list is already showing.
                    if pending
                        && current
                        && (self.issues_partial || self.issues.is_empty())
                        && let Ok(listing) = result
                    {
                        let tree = Arc::new(IssueTree::new(&listing.issues));
                        self.show_issues(Arc::new(listing.issues), tree, true);
                        self.issues_partial = true;
                    }
                    return;
                }
                if pending {
                    self.issues_pending = None;
                }
                let result = result.map(|IssueListing { issues, incomplete }| CachedIssues {
                    project,
                    query,
                    tree: Arc::new(IssueTree::new(&issues)),
                    issues: Arc::new(issues),
                    incomplete,
                    fetched: Some(Instant::now()),
                });
                if let Ok(listing) = &result {
                    const CACHE_LIMIT: usize = 8;
                    self.issue_cache
                        .retain(|old| old.project != listing.project || old.query != query);
                    self.issue_cache.push_back(listing.clone());
                    if self.issue_cache.len() > CACHE_LIMIT {
                        self.issue_cache.pop_front();
                    }
                    self.cache_changed();
                }
                if !current {
                    return;
                }
                match result {
                    Ok(listing) => {
                        self.show_issues(listing.issues, listing.tree, listing.incomplete);
                        self.issues_partial = false;
                        self.issues_error = None;
                    }
                    Err(error) => self.issues_error = Some(error),
                }
            }
            Reply::Onboarding {
                project,
                onboarded,
                result,
            } => {
                self.onboarding_pending = false;
                self.pending_actions = self.pending_actions.saturating_sub(1);
                match result {
                    Ok(shortlist) => {
                        self.replace_shortlist(shortlist);
                        self.notice = Some((
                            false,
                            if onboarded {
                                format!("Added {project} to Onboarded.")
                            } else {
                                format!(
                                    "Removed {project} from Onboarded. Mapping and run history kept."
                                )
                            },
                        ));
                    }
                    Err(error) => {
                        self.notice = Some((true, format!("Could not save onboarding: {error}")))
                    }
                }
            }
            Reply::ProjectMapping {
                project,
                result,
                shortlist,
            } => {
                let editor = self
                    .mapping_editor
                    .as_mut()
                    .filter(|editor| editor.project == project);
                match result {
                    Ok(mapping) => {
                        self.mappings.insert(project.clone(), mapping);
                        if editor.is_some() {
                            self.mapping_editor = None;
                        }
                        if self.shortlist != shortlist {
                            self.replace_shortlist(shortlist);
                        }
                        self.notice =
                            Some((false, format!("Repository mapping saved for {project}.")));
                    }
                    Err(error) if let Some(editor) = editor => {
                        editor.saving = false;
                        editor.error = Some(error);
                    }
                    Err(error) => self.notice = Some((true, error)),
                }
            }
            Reply::Snapshot(snapshot) => {
                let job = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.runs.get(self.job_cursor.selected()?))
                    .map(|r| r.id);
                let session = self.session_id().map(str::to_owned);
                let job_index = job.and_then(|id| snapshot.runs.iter().position(|r| r.id == id));
                let session_index = session
                    .as_ref()
                    .and_then(|id| snapshot.sessions.iter().position(|s| &s.session_id == id));
                if job_index.is_none() {
                    self.detail_offset = 0;
                }
                restore_cursor(&mut self.job_cursor, job_index, snapshot.runs.len());
                restore_cursor(
                    &mut self.session_cursor,
                    session_index,
                    snapshot.sessions.len(),
                );
                self.snapshot = Some(snapshot);
                self.activity = None;
                if session.as_deref() != self.session_id() {
                    self.reset_windows();
                }
            }
            Reply::Windows { session, result } => {
                self.windows_pending = None;
                if self.session_id() != Some(session.as_str()) {
                    return;
                }
                self.windows_due = Instant::now() + WINDOWS_INTERVAL;
                match result {
                    Ok(windows) => {
                        let index = self
                            .window_cursor
                            .selected()
                            .and_then(|i| self.windows.get(i))
                            .and_then(|old| {
                                windows.iter().position(|w| w.window_id == old.window_id)
                            });
                        self.windows = windows;
                        restore_cursor(&mut self.window_cursor, index, self.windows.len());
                        self.windows_error = None;
                    }
                    Err(error) => self.windows_error = Some(error),
                }
            }
            Reply::Notice { error, text } => {
                self.pending_actions = self.pending_actions.saturating_sub(1);
                self.notice = Some((error, text));
                if self.show_info {
                    self.overlay_offset = 0;
                }
            }
            Reply::BackgroundError(text) => self.notice = Some((true, text)),
        }
    }

    fn key(&mut self, engine: &Engine, key: KeyEvent) -> bool {
        // Any key skips the splash without acting on the dashboard behind it.
        if self.splash.take().is_some() {
            return false;
        }
        if self.theme_picker.is_some() {
            self.theme_picker_key(engine, key.code);
            return false;
        }
        if let Some(editor) = &mut self.mapping_editor {
            if !editor.saving && (editor.editable || key.code == KeyCode::Esc) {
                match editor.form.key(key) {
                    ProjectSetupEvent::None => {}
                    ProjectSetupEvent::Cancel => self.mapping_editor = None,
                    ProjectSetupEvent::Save(mapping) => {
                        let action = Action::SaveProject {
                            project: editor.project.clone(),
                            mapping,
                        };
                        match engine.send(action) {
                            Ok(()) => {
                                editor.error = None;
                                editor.saving = true;
                            }
                            Err(err) => editor.error = Some(err.to_string()),
                        }
                    }
                }
            }
            return false;
        }
        let can_forget_oauth = self.can_forget_oauth();
        if let Some(setup) = &mut self.jira_setup {
            if self.jira_connecting {
                if key.code == KeyCode::Esc
                    && let Some(browser) = &self.jira_browser
                {
                    browser.0.store(true, Ordering::Relaxed);
                }
                return key.code == KeyCode::Char('Q');
            }
            if can_forget_oauth
                && self.setup_editable
                && key.kind == KeyEventKind::Press
                && key.modifiers == KeyModifiers::CONTROL
                && key.code == KeyCode::Char('l')
            {
                self.jira_connecting = self.send(engine, Action::ForgetJira);
                self.jira_setup_error =
                    (!self.jira_connecting).then_some("Could not request sign-out.".into());
                return false;
            }
            if self.setup_editable || key.code == KeyCode::Esc {
                match setup.key(key) {
                    SetupEvent::None => {}
                    SetupEvent::Cancel => {
                        self.jira_setup = None;
                        self.jira_setup_error = None;
                    }
                    SetupEvent::Connect { config, token } => {
                        self.jira_setup_error = None;
                        if let Some(name) = config.token_env().filter(|name| valid_token_env(name))
                        {
                            self.protected_token_envs.insert(name.to_owned());
                        }
                        if let JiraConfig::McpOAuth { cloud_id } = config {
                            match engine.begin_browser_sign_in(cloud_id) {
                                Ok(cancelled) => {
                                    self.jira_browser = Some(PendingBrowser(cancelled));
                                    self.jira_connecting = true;
                                }
                                Err(err) => {
                                    self.jira_setup_error =
                                        Some(format!("Could not start sign-in: {err}"))
                                }
                            }
                        } else {
                            self.jira_connecting =
                                self.send(engine, Action::ConnectJira { config, token });
                            if !self.jira_connecting {
                                self.jira_setup_error =
                                    Some("Could not request a connection.".into());
                            }
                        }
                    }
                }
            }
            return false;
        }
        if self.search.is_some() {
            self.search_key(key);
            return false;
        }
        let code = key.code;
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META)
        {
            return false;
        }
        if key.kind == KeyEventKind::Repeat
            && !matches!(
                code,
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
            )
        {
            return false;
        }
        if self.confirmation.is_some() {
            match code {
                KeyCode::Char('y') if key.modifiers.is_empty() && self.usable_screen => {
                    if let Some(confirm) = self.confirmation.take() {
                        self.queue(engine, confirm.action, "Close requested…");
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') => self.confirmation = None,
                KeyCode::Up | KeyCode::Down => scroll_line(&mut self.overlay_offset, code),
                _ => {}
            }
            return false;
        }
        if self.issue_preview.is_some() {
            match code {
                KeyCode::Esc | KeyCode::Char('i') => self.issue_preview = None,
                KeyCode::Up | KeyCode::Down => scroll_line(&mut self.overlay_offset, code),
                _ => {}
            }
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.usable_screen
                && !self.show_info
                && self.page == Page::Jobs
                && code == KeyCode::Char('c')
            {
                self.job_action(engine, code);
            }
            return false;
        }
        match code {
            KeyCode::Char('Q') => return true,
            KeyCode::Char('q') if self.jira_restoring => {
                self.warn("Jira sign-in is being restored. Q quits immediately.")
            }
            KeyCode::Char('q') if self.pending_actions == 0 => return true,
            KeyCode::Char('q') => {
                self.warn("Queued actions are still running. Q quits immediately.")
            }
            KeyCode::Char('T') => self.open_theme_picker(),
            KeyCode::Char('?') => {
                self.show_info = !self.show_info;
                self.overlay_offset = 0;
            }
            KeyCode::Char('s') if self.jira_restoring => {
                self.notice = Some((
                    false,
                    "Still restoring Jira sign-in from macOS Keychain…".into(),
                ));
            }
            KeyCode::Char('s') => {
                self.show_info = false;
                self.jira_setup_error = None;
                self.jira_setup = Some(Setup::new(&self.jira_config));
            }
            KeyCode::Esc if self.show_info => self.show_info = false,
            _ if !self.usable_screen => {}
            KeyCode::Up | KeyCode::Down if self.show_info => {
                scroll_line(&mut self.overlay_offset, code)
            }
            _ if self.show_info => {}
            KeyCode::Char('1') => self.page = Page::Projects,
            KeyCode::Char('2') => self.page = Page::Jobs,
            KeyCode::Esc if self.page != Page::Projects => self.notice = None,
            KeyCode::Char('3') => {
                self.page = Page::Rex;
                self.windows_due = Instant::now();
            }
            KeyCode::Char('a') if self.page != Page::Rex => {
                if engine.agents.is_empty() {
                    self.warn("No agent presets configured.");
                } else {
                    self.agent = (self.agent + 1) % engine.agents.len();
                    self.notice = Some((false, format!("Preset: {}", engine.agents[self.agent])));
                }
            }
            KeyCode::Char('r') => match self.page {
                Page::Projects => self.load_projects(engine),
                Page::Jobs | Page::Rex => {
                    if self.send(engine, Action::Refresh) {
                        self.notice = Some((false, "Refresh requested".into()));
                    }
                    if self.page == Page::Rex {
                        self.windows_due = Instant::now();
                    }
                }
            },
            _ => match self.page {
                Page::Projects => self.project_key(engine, code),
                Page::Jobs => self.jobs_key(engine, code),
                Page::Rex => self.rex_key(engine, code),
            },
        }
        false
    }

    fn project_key(&mut self, engine: &Engine, code: KeyCode) {
        match code {
            KeyCode::Tab => self.issue_pane = !self.issue_pane,
            KeyCode::Left => self.issue_pane = false,
            KeyCode::Right => self.issue_pane = true,
            KeyCode::Char('/') => self.start_search(),
            KeyCode::Char('b') => self.toggle_project_scope(),
            KeyCode::Char('[') if self.source != Source::Jira => self.toggle_source(engine),
            KeyCode::Char(']') if self.source != Source::GitHub => self.toggle_source(engine),
            KeyCode::Char('o') if !self.issue_pane => {
                if self.onboarding_pending {
                    return self.warn("Wait for the project list change to save.");
                }
                let Some(project) = self.project().map(|p| p.key.clone()) else {
                    return self.warn("Press b to browse projects and select one first.");
                };
                let onboarded = !self.shortlist.contains(&project);
                self.onboarding_pending =
                    self.send(engine, Action::SetOnboarded { project, onboarded });
                if self.onboarding_pending {
                    self.pending_actions += 1;
                    self.notice = Some((false, "Saving project shortlist…".into()));
                }
            }
            KeyCode::Esc => {
                let active = if self.issue_pane {
                    &self.issue_list
                } else {
                    &self.project_list
                };
                if !active.query.is_empty() {
                    self.start_search();
                    self.edit_search(String::clear);
                    self.apply_search();
                } else {
                    self.notice = None;
                }
            }
            KeyCode::Up | KeyCode::Down if self.issue_pane => {
                move_cursor(
                    &mut self.issue_list.cursor,
                    self.issue_list.rows.len(),
                    code,
                );
            }
            KeyCode::Up | KeyCode::Down => {
                if move_cursor(
                    &mut self.project_list.cursor,
                    self.project_list.rows.len(),
                    code,
                ) {
                    self.reset_issues();
                }
            }
            KeyCode::Char('f') if self.project().is_some_and(|p| github::valid_repo(&p.key)) => {
                self.warn("GitHub repositories have no sprints; use c for open or closed.")
            }
            KeyCode::Char('f') => {
                let filters = IssueFilter::ALL;
                let index = filters
                    .iter()
                    .position(|&filter| filter == self.issue_query.filter)
                    .unwrap();
                self.set_filter(filters[(index + 1) % filters.len()]);
            }
            KeyCode::Char('w') => self.set_issue_query(IssueQuery {
                mine: !self.issue_query.mine,
                ..self.issue_query
            }),
            KeyCode::Char('c') => {
                let statuses = IssueStatus::ALL;
                let index = statuses
                    .iter()
                    .position(|&status| status == self.issue_query.status)
                    .unwrap();
                self.set_issue_query(IssueQuery {
                    status: statuses[(index + 1) % statuses.len()],
                    ..self.issue_query
                });
            }
            KeyCode::Char('F') => {
                self.issue_kind = None;
                self.set_issue_query(IssueQuery::default());
                self.rebuild_issue_rows(None, None);
            }
            KeyCode::Char('t') => self.cycle_issue_kind(),
            KeyCode::Char('i') if self.issues_visible => {
                if let Some(issue) = self.issue_list.selected(&self.issues) {
                    self.issue_preview = Some(issue.clone());
                    self.overlay_offset = 0;
                } else {
                    self.warn("Select an issue to see its summary.");
                }
            }
            KeyCode::Enter if self.issue_pane => self.toggle_issue_branch(),
            KeyCode::Char('v') if self.issue_pane => {
                let key = self
                    .issue_list
                    .selected(&self.issues)
                    .map(|issue| issue.key.clone());
                self.issue_flat = !self.issue_flat;
                self.rebuild_issue_rows(key.as_deref(), None);
            }
            KeyCode::Char(' ') if self.issue_pane => {
                if self.selected_issue_is_context() {
                    return self.warn(
                        "Shown for context only. Clear the search (Esc) or type filter (t) to mark it.",
                    );
                }
                if let Some(issue) = self.issue_list.selected(&self.issues) {
                    if !self.marked.remove(&issue.key) {
                        self.marked.insert(issue.key.clone());
                    }
                } else {
                    self.warn("No issue selected to mark.");
                }
            }
            KeyCode::Char('m') => {
                let Some(project) = self.project().map(|p| p.key.clone()) else {
                    return self.warn("Select a project to map its repository.");
                };
                let form = ProjectSetup::with_config_dir(
                    &project,
                    self.mappings.get(&project),
                    &engine.config_dir,
                    &self.protected_token_envs,
                );
                self.mapping_editor = Some(MappingEditor {
                    project,
                    form,
                    saving: false,
                    error: None,
                    editable: false,
                });
            }
            KeyCode::Char('l') => self.launch(engine),
            _ => {}
        }
    }

    fn toggle_issue_branch(&mut self) {
        if self.issue_flat || !self.issue_tree.has_links() {
            return;
        }
        if !self.issue_list.query.is_empty() {
            return self.warn("Search keeps matching branches open. Press Esc to clear search.");
        }
        let Some(&index) = self
            .issue_list
            .cursor
            .selected()
            .and_then(|row| self.issue_list.rows.get(row))
        else {
            return;
        };
        if self.issue_tree.has_children(index) {
            let key = self.issues[index].key.clone();
            if !self.collapsed_issues.remove(&key) {
                self.collapsed_issues.insert(key.clone());
            }
            self.rebuild_issue_rows(Some(&key), None);
        }
    }

    fn selected_issue_is_context(&self) -> bool {
        self.issue_list
            .cursor
            .selected()
            .is_some_and(|row| self.issue_list.issue_row(row).context)
    }

    fn view_hides_marks(&self) -> bool {
        self.issue_list.visible_marks(&self.issues, &self.marked) < self.marked.len()
    }

    fn launch(&mut self, engine: &Engine) {
        if !self.issues_visible {
            return self.warn("Tab to the issues pane before launching.");
        }
        let Some(project) = self.project() else {
            return self.warn("Select a project first.");
        };
        if !self.mappings.contains_key(&project.key) {
            return self.warn("Project has no repository mapping. Press m to set it up.");
        }
        let Some(agent) = self.agent(engine) else {
            return self.warn("No agent presets configured.");
        };
        if self.view_hides_marks() {
            return self.warn(if self.issue_list.query.is_empty() {
                "Collapsed branches contain marks. Expand them or press v for Flat before launching."
            } else {
                "Search hides marked issues. Clear search with Esc before launching."
            });
        }
        let tickets: Vec<String> = if self.marked.is_empty() {
            if self.selected_issue_is_context() {
                return self
                    .warn("Shown for context only. Clear the search (Esc) or type filter (t) to launch it.");
            }
            self.issue_list
                .selected(&self.issues)
                .map(|issue| issue.key.clone())
                .into_iter()
                .collect()
        } else {
            self.issues
                .iter()
                .filter(|issue| self.marked.contains(&issue.key))
                .map(|issue| issue.key.clone())
                .collect()
        };
        if tickets.is_empty() {
            return self.warn("Select or mark at least one issue.");
        }
        let message = if tickets.len() == 1 {
            format!("Launching {}…", tickets[0])
        } else {
            format!("Launching {} marked issues…", tickets.len())
        };
        self.queue(
            engine,
            Action::Launch {
                project: project.key.clone(),
                tickets,
                agent: agent.into(),
            },
            &message,
        );
    }

    fn jobs_key(&mut self, engine: &Engine, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Down => {
                let len = self.snapshot.as_ref().map_or(0, |s| s.runs.len());
                if move_cursor(&mut self.job_cursor, len, code) {
                    self.detail_offset = 0;
                }
            }
            KeyCode::PageUp => {
                self.detail_offset = self.detail_offset.saturating_sub(self.detail_page)
            }
            KeyCode::PageDown => {
                self.detail_offset = self.detail_offset.saturating_add(self.detail_page)
            }
            KeyCode::Enter | KeyCode::Char('x' | 't' | 'd') => self.job_action(engine, code),
            KeyCode::Char('D') => self.confirm_bulk_cleanup(),
            _ => {}
        }
    }

    /// Ended runs whose worktree has no commits beyond the base and no local changes,
    /// one per worktree.
    fn disposable_runs(&self) -> Vec<(u64, String)> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let mut seen = BTreeSet::new();
        let busy: BTreeSet<_> = snapshot
            .runs
            .iter()
            .filter(|r| r.state.is_active())
            .map(|r| &r.path)
            .collect();
        snapshot
            .runs
            .iter()
            .rev()
            .filter(|r| r.cleaned_at.is_none() && !busy.contains(&r.path))
            .filter(|r| snapshot.git.get(&r.id).is_some_and(|g| g.disposable()))
            .filter(|r| seen.insert(r.path.clone()))
            .map(|r| (r.id, r.ticket.clone()))
            .collect()
    }

    fn confirm_bulk_cleanup(&mut self) {
        let runs = self.disposable_runs();
        if runs.is_empty() {
            return self.warn("No finished worktrees are free of unmerged or uncommitted work.");
        }
        let tickets: Vec<_> = runs.iter().map(|(_, ticket)| ticket.as_str()).collect();
        self.overlay_offset = 0;
        self.confirmation = Some(Confirmation {
            title: " Remove finished worktrees? ",
            prompt: format!(
                "Remove {} worktree{} with no commits beyond the base and no local changes: {}. \
                 Their Rex tabs close first; Git still refuses anything with changes.",
                runs.len(),
                if runs.len() == 1 { "" } else { "s" },
                tickets.join(", ")
            ),
            action: Action::CleanupMany(runs.into_iter().map(|(id, _)| id).collect()),
        });
    }

    fn job_action(&mut self, engine: &Engine, code: KeyCode) {
        let Some(run) = self
            .snapshot
            .as_ref()
            .and_then(|s| s.runs.get(self.job_cursor.selected()?))
        else {
            return self.warn("Select a run first.");
        };
        match code {
            KeyCode::Char('c') => {
                if run.state == RunState::Running {
                    self.queue(engine, Action::Interrupt(run.id), "Interrupt requested…");
                } else {
                    self.warn("Only running agents can be interrupted.");
                }
            }
            KeyCode::Char('t') => {
                if run.state.is_active() {
                    return self.warn("Only ended runs can be retried.");
                }
                let Some(agent) = self.agent(engine) else {
                    return self.warn("No agent presets configured.");
                };
                self.queue(
                    engine,
                    Action::Retry {
                        id: run.id,
                        agent: agent.into(),
                    },
                    "Retry requested on the same worktree…",
                );
            }
            KeyCode::Char('d') => {
                if run.cleaned_at.is_some() {
                    return self.warn("This run's worktree was already removed.");
                }
                if run.state.is_active() {
                    return self.warn("Stop the agent before removing its worktree.");
                }
                self.overlay_offset = 0;
                self.confirmation = Some(Confirmation {
                    title: " Remove worktree? ",
                    action: Action::Cleanup(run.id),
                    prompt: format!(
                        "{}: close its Rex tab and remove {}. Git refuses if it has \
                         uncommitted changes; {} is deleted only if merged.",
                        run.ticket,
                        run.path.display(),
                        run.branch
                    ),
                });
            }
            KeyCode::Enter | KeyCode::Char('x') => {
                let (Some(session), Some(window)) = (&run.session_id, &run.window_id) else {
                    return self.warn("This run has no Rex tab recorded.");
                };
                let live = self.snapshot.as_ref().is_some_and(|s| {
                    s.rex_error.is_none()
                        && s.sessions.iter().any(|entry| &entry.session_id == session)
                });
                if !live {
                    return self.warn("This run's Rex session is not listed as live.");
                }
                if code == KeyCode::Enter {
                    self.queue(
                        engine,
                        Action::Focus {
                            session: session.clone(),
                            window: Some(window.clone()),
                        },
                        "Focus requested…",
                    );
                } else {
                    self.overlay_offset = 0;
                    self.confirmation = Some(Confirmation {
                        title: " Close Rex tab? ",
                        action: Action::CloseWindow {
                            session: session.clone(),
                            window: window.clone(),
                        },
                        prompt: format!("{} (run #{})", run.ticket, run.id),
                    });
                }
            }
            _ => {}
        }
    }

    fn rex_key(&mut self, engine: &Engine, code: KeyCode) {
        match code {
            KeyCode::Tab => self.window_pane = !self.window_pane,
            KeyCode::Left => self.window_pane = false,
            KeyCode::Right => self.window_pane = true,
            KeyCode::Up | KeyCode::Down if self.window_pane => {
                move_cursor(&mut self.window_cursor, self.windows.len(), code);
            }
            KeyCode::Up | KeyCode::Down => {
                let len = self.snapshot.as_ref().map_or(0, |s| s.sessions.len());
                if move_cursor(&mut self.session_cursor, len, code) {
                    self.reset_windows();
                }
            }
            KeyCode::Enter | KeyCode::Char('x') => {
                let Some(session) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.sessions.get(self.session_cursor.selected()?))
                else {
                    return self.warn("Select a Rex session first.");
                };
                let window = if self.window_pane {
                    let Some(window) = self
                        .window_cursor
                        .selected()
                        .and_then(|i| self.windows.get(i))
                    else {
                        return self.warn("Select a Rex tab first.");
                    };
                    Some(window)
                } else {
                    None
                };
                if code == KeyCode::Enter {
                    self.queue(
                        engine,
                        Action::Focus {
                            session: session.session_id.clone(),
                            window: window.map(|w| w.window_id.clone()),
                        },
                        "Focus requested…",
                    );
                } else {
                    let (action, title, prompt) = if let Some(w) = window {
                        (
                            Action::CloseWindow {
                                session: session.session_id.clone(),
                                window: w.window_id.clone(),
                            },
                            " Close Rex tab? ",
                            format!(
                                "Tab: {} · Session: {}",
                                label(&w.label, &w.window_id),
                                label(&session.label, &session.session_id)
                            ),
                        )
                    } else {
                        (
                            Action::CloseSession(session.session_id.clone()),
                            " Close entire Rex session? ",
                            format!(
                                "{} · Closes all tabs. Workgents checks for unrelated tabs and panes first.",
                                label(&session.label, &session.session_id)
                            ),
                        )
                    };
                    self.overlay_offset = 0;
                    self.confirmation = Some(Confirmation {
                        action,
                        title,
                        prompt,
                    });
                }
            }
            _ => {}
        }
    }
}

fn fit_text(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut text = clean(text);
    if text.is_ascii() {
        if text.len() > width {
            text.truncate(width - 1);
            text.push('…');
        }
    } else {
        let mut used = 0;
        let mut end = 0;
        for grapheme in Span::raw(&text).styled_graphemes(Style::default()) {
            used += Span::raw(grapheme.symbol).width();
            if used > width {
                break;
            }
            if used < width {
                end += grapheme.symbol.len();
            }
        }
        if used > width {
            text.truncate(end);
            text.push('…');
        }
    }
    text
}

// All list entries here are one terminal row. Keep the real cursor in full-list
// coordinates, and only format entries that the terminal can actually show.
struct VisibleList<'a> {
    rows: std::ops::Range<usize>,
    cursor: &'a mut ListState,
    focused: bool,
    id: Option<ListId>,
}

impl<'a> VisibleList<'a> {
    fn new(area: Rect, len: usize, cursor: &'a mut ListState, focused: bool) -> Self {
        let height = usize::from(area.height);
        let mut start = cursor.offset().min(len.saturating_sub(height));
        if height > 0
            && let Some(selected) = cursor.selected().filter(|&i| i < len)
        {
            start = start.clamp(selected.saturating_sub(height - 1), selected);
        }
        let end = start.saturating_add(height).min(len);
        *cursor.offset_mut() = start;
        Self {
            rows: start..end,
            cursor,
            focused,
            id: None,
        }
    }

    /// Make each visible row a click target.
    fn clickable(mut self, id: ListId) -> Self {
        self.id = Some(id);
        self
    }

    fn draw(self, frame: &mut Frame<'_>, area: Rect, row: impl FnMut(usize) -> Line<'static>) {
        if self.rows.is_empty() || area.is_empty() {
            return;
        }
        let mut cursor = ListState::default().with_selected(
            self.cursor
                .selected()
                .filter(|i| self.rows.contains(i))
                .map(|i| i - self.rows.start),
        );
        if let Some(id) = self.id {
            for (offset, index) in self.rows.clone().enumerate() {
                let row = Rect::new(area.x, area.y + offset as u16, area.width, 1);
                mouse::register_row(row.intersection(area), id, index);
            }
        }
        let t = theme();
        let list = List::new(self.rows.map(row))
            .highlight_symbol(if t.color { "▌ " } else { "▸ " })
            .highlight_spacing(HighlightSpacing::Always);
        let selected = cursor.selected();
        frame.render_stateful_widget(list, area, &mut cursor);
        if let Some(index) = selected {
            let row = Rect::new(area.x, area.y + index as u16, area.width, 1);
            highlight_row(frame, row, self.focused);
        }
    }
}

// Patch a selection over a row without losing the colours of badges and icons on it.
fn highlight_row(frame: &mut Frame<'_>, row: Rect, focused: bool) {
    let t = theme();
    let row = row.intersection(frame.area());
    let buffer = frame.buffer_mut();
    for x in row.left()..row.right() {
        let cell = &mut buffer[(x, row.y)];
        if focused {
            cell.set_style(t.selection);
            if t.color && (cell.fg == ratatui::style::Color::Reset || Some(cell.fg) == t.base.fg) {
                cell.fg = t.selection_fg;
            }
        } else {
            cell.set_style(t.selection_idle);
        }
    }
    if t.color && !row.is_empty() {
        let marker = &mut buffer[(row.x, row.y)];
        marker.set_style(if focused { t.accent } else { t.faint });
    }
}

fn column(text: &str, width: usize) -> String {
    let mut text = fit_text(text, width);
    text.push_str(&" ".repeat(width.saturating_sub(Span::raw(&text).width())));
    text
}

fn label<'a>(name: &'a str, id: &'a str) -> &'a str {
    if name.trim().is_empty() { id } else { name }
}

fn scroll_line(offset: &mut usize, code: KeyCode) {
    *offset = if code == KeyCode::Up {
        offset.saturating_sub(1)
    } else {
        offset.saturating_add(1)
    };
}

fn draw_scroller(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    focused: bool,
    lines: Vec<Line<'static>>,
    offset: &mut usize,
) {
    let block = if focused {
        dialog(title)
    } else {
        panel(title, false)
    };
    let inner = block.inner(area);
    let lines = wrap_lines(lines, usize::from(inner.width));
    *offset = (*offset).min(lines.len().saturating_sub(usize::from(inner.height)));
    frame.render_widget(
        Paragraph::new(lines.into_iter().skip(*offset).collect::<Vec<_>>()).block(block),
        area,
    );
}

// Wrap before scrolling so a narrow viewport never skips the tail of a long path or notice.
fn wrap_lines(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let mut wrapped = Vec::new();
    for line in lines {
        let base = line.style;
        // Flatten to styled cells, dropping any grapheme wider than the whole row.
        let mut cells: Vec<(String, Style, usize)> = Vec::new();
        for span in &line.spans {
            let style = base.patch(span.style);
            for grapheme in span.styled_graphemes(Style::default()) {
                let size = Span::raw(grapheme.symbol).width();
                if size <= width {
                    cells.push((grapheme.symbol.to_owned(), style, size));
                }
            }
        }
        // Break after the last space that fits, unless the word that would move down is
        // longer than a row anyway (a path): then fill the row and break inside it.
        let word_width = |from: usize| -> usize {
            cells[from..]
                .iter()
                .take_while(|cell| cell.0 != " ")
                .map(|cell| cell.2)
                .sum()
        };
        let mut rows = Vec::new();
        let (mut start, mut used, mut space) = (0, 0, None);
        let mut i = 0;
        while i < cells.len() {
            let size = cells[i].2;
            if used + size > width && used > 0 {
                let cut = space
                    .filter(|&b| b > start && word_width(b) <= width)
                    .unwrap_or(i);
                rows.push(start..cut);
                start = cut;
                used = cells[start..i].iter().map(|cell| cell.2).sum();
                space = cells[start..i]
                    .iter()
                    .rposition(|cell| cell.0 == " ")
                    .map(|j| start + j + 1);
                continue;
            }
            used += size;
            if cells[i].0 == " " {
                space = Some(i + 1);
            }
            i += 1;
        }
        rows.push(start..cells.len());
        for range in rows {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (text, style, _) in &cells[range] {
                match spans.last_mut() {
                    Some(last) if last.style == *style => last.content.to_mut().push_str(text),
                    _ => spans.push(Span::styled(text.clone(), *style)),
                }
            }
            wrapped.push(Line::from(spans));
        }
    }
    wrapped
}

fn clean(text: &str) -> String {
    text.chars().map(|c| {
        // Keep all remote fields on one line and suppress terminal and bidi controls.
        if c.is_control() || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { ' ' } else { c }
    }).collect()
}

fn panel(title: &str, focused: bool) -> Block<'_> {
    panel_titled(Line::from(title), focused)
}

/// A panel whose title has its own spans; unstyled spans take the title style.
fn panel_titled(title: Line<'_>, focused: bool) -> Block<'_> {
    let t = theme();
    let (border, kind, style) = if focused {
        (t.border_focus, t.border_type_focus, t.title_focus)
    } else {
        (t.border, t.border_type, t.title)
    };
    Block::bordered()
        .border_type(kind)
        .border_style(border)
        .title(title.style(style))
}

use crate::theme::dialog_block as dialog;

fn key_legend(width: u16, actions: &[(&str, &str)]) -> Line<'static> {
    let t = theme();
    let mut line = Line::default();
    for &(key, label) in actions {
        let command = if key.is_empty() {
            label.to_owned()
        } else {
            format!("{key} {label}")
        };
        let sep = if line.spans.is_empty() {
            ""
        } else if width < 32 {
            " "
        } else {
            "  "
        };
        if line.width() + Span::raw(sep).width() + Span::raw(&command).width() > usize::from(width)
        {
            continue;
        }
        line.push_span(sep);
        if key.is_empty() {
            line.push_span(Span::styled(command, t.accent));
        } else {
            line.push_span(Span::styled(key.to_owned(), t.key));
            line.push_span(Span::styled(format!(" {label}"), t.muted));
        }
    }
    line
}

fn border_legend(frame: &mut Frame<'_>, area: Rect, status: &str, actions: &[(&str, &str)]) {
    if area.height < 3 || area.width < 5 {
        return;
    }
    // Draw into the existing bottom border, leaving the corners and content rows intact.
    let width = area.width - 2;
    let row = Rect::new(area.x + 1, area.bottom() - 1, width, 1);
    let status = if status.is_empty() {
        String::new()
    } else {
        format!(" {} ", fit_text(status, usize::from(width - 2)))
    };
    let status_width = Span::raw(&status).width() as u16;
    let mut keys = key_legend(width.saturating_sub(status_width + 3), actions);
    if !keys.spans.is_empty() {
        keys.spans.insert(0, Span::raw(" "));
        keys.push_span(" ");
        mouse::register_keys(row, &keys, true);
        frame.render_widget(Paragraph::new(keys.right_aligned()), row);
    }
    if status_width > 0 {
        frame.render_widget(
            Paragraph::new(status).style(theme().muted),
            Rect::new(row.x, row.y, status_width, 1),
        );
    }
}

fn panes(area: Rect, right_focused: bool, left_percent: u16) -> (Rect, Rect) {
    if area.width >= 54 {
        let [left, right] = Layout::horizontal([
            Constraint::Percentage(left_percent),
            Constraint::Percentage(100 - left_percent),
        ])
        .areas(area);
        (left, right)
    } else if area.height >= 6 {
        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
        (top, bottom)
    } else if right_focused {
        (Rect::default(), area)
    } else {
        (area, Rect::default())
    }
}

fn status_row(area: Rect, show: bool) -> (Rect, Option<Rect>) {
    if show && area.height >= 4 && area.width > 0 {
        let [status, content] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(area);
        (content, Some(status))
    } else {
        (area, None)
    }
}

fn draw_search_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    list: &SearchList,
    total: usize,
    editing: Option<&str>,
) {
    let counts = format!("{}/{}", list.rows.len(), total);
    let label = editing.map_or_else(
        || format!(" / {counts} "),
        |name| format!(" / {name} {counts} "),
    );
    let label_width = Span::raw(&label).width() + 1;
    let remaining = usize::from(area.width).saturating_sub(label_width);
    let mut scroll = 0;
    let query = if editing.is_some() && remaining > 0 {
        let full_width = Span::raw(&list.query).width();
        scroll = full_width.saturating_sub(remaining - 1);
        frame.set_cursor_position((
            area.x + (usize::from(area.width) - remaining + full_width - scroll) as u16,
            area.y,
        ));
        list.query.clone()
    } else {
        fit_text(&list.query, remaining)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(label, theme().pill))),
        area,
    );
    if remaining > 0 {
        let query_area = Rect::new(area.right() - remaining as u16, area.y, remaining as u16, 1);
        frame.render_widget(Paragraph::new(query).scroll((0, scroll as u16)), query_area);
    }
}

fn restore_cursor(cursor: &mut ListState, index: Option<usize>, len: usize) {
    cursor.select(if len == 0 {
        None
    } else {
        Some(index.unwrap_or(0))
    });
}

fn move_cursor(cursor: &mut ListState, len: usize, code: KeyCode) -> bool {
    let old = cursor.selected();
    let index = old.map_or(0, |i| match code {
        KeyCode::Up => i.saturating_sub(1),
        KeyCode::Down => (i + 1).min(len.saturating_sub(1)),
        _ => i,
    });
    restore_cursor(cursor, Some(index), len);
    old != cursor.selected()
}

fn field(key: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key}: "), theme().muted),
        Span::raw(clean(value)),
    ])
}

/// A centred empty, loading or error message for a list area.
fn draw_empty(frame: &mut Frame<'_>, area: Rect, text: &str, error: bool) {
    let t = theme();
    let text = clean(text);
    let (text, style) = if error {
        (format!("✗ {text}"), t.err)
    } else if text.starts_with("Loading") || text.starts_with("Awaiting") {
        (format!("{} {text}", spinner()), t.muted)
    } else {
        (text, t.muted)
    };
    let rows = wrap_lines(vec![Line::raw(text.clone())], usize::from(area.width)).len() as u16;
    let top = if area.height >= 5 {
        (area.height.saturating_sub(rows)) / 3
    } else {
        0
    };
    let area = Rect::new(area.x, area.y + top, area.width, area.height - top);
    let paragraph = Paragraph::new(text).style(style).wrap(Wrap { trim: true });
    frame.render_widget(
        if area.width >= 20 {
            paragraph.centered()
        } else {
            paragraph
        },
        area,
    );
}

/// A status word with its category icon and colour.
fn status_badge(issue: &Issue, width: usize) -> Span<'static> {
    let status = issue.status.as_str();
    let kind = StatusKind::of(status, issue.category);
    let text = if width >= 4 {
        format!("{} {}", kind.icon(), column(status, width - 2))
    } else {
        column(status, width)
    };
    Span::styled(text, kind.style(theme()))
}

fn timestamp(time: &DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn format_duration(seconds: i64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jira::IssueListing;
    use ratatui::backend::TestBackend;

    fn jira_projects(result: Result<Vec<Project>, String>) -> Reply {
        Reply::Projects {
            source: Source::Jira,
            result,
            more: false,
        }
    }

    #[test]
    fn source_tabs_keep_each_list() {
        let (engine, _dir) = Engine::for_tests();
        let mut app = App::default();
        let project = |key: &str| Project {
            key: key.into(),
            name: key.into(),
        };
        app.receive(jira_projects(Ok(vec![project("APP")])));
        // A list for the hidden tab waits there instead of replacing this one.
        app.receive(Reply::Projects {
            source: Source::GitHub,
            result: Ok(vec![project("o/r")]),
            more: false,
        });
        assert_eq!(app.projects[0].key, "APP");
        app.toggle_source(&engine);
        assert_eq!(app.source, Source::GitHub);
        assert_eq!(app.projects[0].key, "o/r");
        assert!(app.projects_loading, "a fresh GitHub list is requested");
        app.toggle_source(&engine);
        assert_eq!(app.projects[0].key, "APP");
    }

    #[test]
    fn oauth_restore_does_not_open_setup_or_switch_the_current_page() {
        let mut app = App {
            page: Page::Jobs,
            jira_restoring: true,
            ..App::default()
        };
        let config = JiraConfig::McpOAuth {
            cloud_id: "cloud-one".into(),
        };
        app.receive(Reply::JiraRestored(Ok(Some(JiraConnection {
            config,
            projects: vec![Project {
                key: "ARC".into(),
                name: "Arcade".into(),
            }],
            notice: (false, "Restored".into()),
        }))));
        assert!(app.page == Page::Jobs);
        assert_eq!(app.projects.len(), 1);
        assert!(!app.jira_restoring);
        assert!(app.jira_setup.is_none());
        app.receive(Reply::JiraForgotten(Ok(())));
        assert!(app.projects.is_empty());
        assert!(matches!(app.jira_config, JiraConfig::McpOAuth { .. }));
        assert!(app.page == Page::Jobs);
    }

    #[test]
    fn oauth_restore_without_credentials_leaves_local_views_open() {
        let mut app = App {
            page: Page::Rex,
            jira_restoring: true,
            ..App::default()
        };
        app.receive(Reply::JiraRestored(Ok(None)));
        assert!(!app.jira_restoring);
        assert!(app.jira_setup.is_none());
        assert!(app.page == Page::Rex);
        assert!(app.notice.unwrap().1.contains("Press s"));
    }

    #[test]
    fn sanitizes_controls_without_losing_unicode() {
        assert_eq!(
            clean("Jira\n\t\x1b\u{009b}\u{202e}日本語"),
            "Jira     日本語"
        );
    }

    #[test]
    fn project_and_filter_changes_clear_marks_and_ignore_stale_issues() {
        let mut app = App {
            shortlist: BTreeSet::from(["ARCADE".into()]),
            ..App::default()
        };
        app.receive(jira_projects(Ok(vec![Project {
            key: "ARCADE".into(),
            name: "Arcade".into(),
        }])));
        let previous_query = app.issue_query;
        let issue = || Issue {
            key: "ARCADE-1".into(),
            summary: "Insert coin".into(),
            status: "Open".into(),
            parent: None,
            issue_type: None,
            category: None,
            mine: None,
        };
        let reply = || Reply::Issues {
            project: "ARCADE".into(),
            query: previous_query,
            result: Ok(IssueListing {
                issues: vec![issue()],
                incomplete: true,
            }),
            more: false,
        };
        app.receive(reply());
        assert_eq!(app.issues.len(), 1);
        assert!(app.issues_incomplete);
        app.marked.insert("ARCADE-1".into());
        app.set_issue_query(IssueQuery {
            mine: true,
            status: IssueStatus::InProgress,
            ..previous_query
        });
        app.receive(reply());
        assert!(!app.issues_incomplete);
        assert!(app.marked.is_empty());
        assert!(app.issues.is_empty());
        assert_eq!(app.issue_list.cursor.selected(), None);
    }

    #[test]
    fn switching_projects_reuses_only_matching_cached_results() {
        let mut app = App {
            browse_projects: true,
            ..App::default()
        };
        app.receive(jira_projects(Ok(["APP", "WEB"]
            .into_iter()
            .map(|key| Project {
                key: key.into(),
                name: key.into(),
            })
            .collect())));
        let query = app.issue_query;
        let reply = |project: &str| Reply::Issues {
            project: project.into(),
            query,
            result: Ok(IssueListing {
                issues: vec![Issue {
                    key: format!("{project}-1"),
                    summary: project.into(),
                    status: "Open".into(),
                    parent: None,
                    issue_type: None,
                    category: None,
                    mine: None,
                }],
                incomplete: false,
            }),
            more: false,
        };
        app.receive(reply("APP"));
        let cached = Arc::clone(&app.issues);
        app.issues_pending = Some(("APP".into(), query));
        app.project_list.cursor.select(Some(1));
        app.reset_issues();
        assert!(app.issues.is_empty());
        assert!(app.issues_pending.is_some());
        app.receive(reply("APP"));
        assert!(app.issues.is_empty());
        assert!(app.issues_pending.is_none());
        app.receive(reply("WEB"));
        assert_eq!(app.issue_list.selected(&app.issues).unwrap().key, "WEB-1");
        app.project_list.cursor.select(Some(0));
        app.reset_issues();
        assert_eq!(app.issue_list.selected(&app.issues).unwrap().key, "APP-1");
        assert!(app.issues_due.is_some());
        assert!(!Arc::ptr_eq(&cached, &app.issues)); // The late result updated APP's cache.
        let projects = std::mem::take(&mut app.projects);
        app.set_projects(projects);
        assert_eq!(app.issues.len(), 1, "a tab switch keeps the lists");
        let projects = std::mem::take(&mut app.projects);
        app.apply_jira_connection(
            JiraConnection {
                config: JiraConfig::McpOAuth {
                    cloud_id: "another-site".into(),
                },
                projects,
                notice: (false, String::new()),
            },
            false,
        );
        assert!(app.issues.is_empty()); // Never reuse results across Jira sites.
    }

    fn listing(project: &str, query: IssueQuery, issues: Vec<Issue>, more: bool) -> Reply {
        Reply::Issues {
            project: project.into(),
            query,
            result: Ok(IssueListing {
                issues,
                incomplete: more,
            }),
            more,
        }
    }

    fn issue(key: &str, category: IssueStatus, mine: Option<bool>) -> Issue {
        Issue {
            key: key.into(),
            summary: key.into(),
            status: category.label().into(),
            category: Some(category),
            mine,
            ..Issue::default()
        }
    }

    #[test]
    fn narrower_filters_use_a_complete_list_without_searching_again() {
        let mut app = App {
            browse_projects: true,
            ..App::default()
        };
        app.receive(jira_projects(Ok(vec![Project {
            key: "APP".into(),
            name: "App".into(),
        }])));
        let all = IssueQuery::default();
        app.issues_pending = Some(("APP".into(), all));
        app.receive(listing(
            "APP",
            all,
            vec![
                issue("APP-1", IssueStatus::Todo, Some(true)),
                issue("APP-2", IssueStatus::Done, Some(true)),
                issue("APP-3", IssueStatus::Todo, Some(false)),
            ],
            false,
        ));
        let keys = |app: &App| app.issues.iter().map(|i| i.key.clone()).collect::<Vec<_>>();

        app.set_issue_query(IssueQuery {
            mine: true,
            status: IssueStatus::Todo,
            ..all
        });
        assert_eq!(keys(&app), ["APP-1"]);
        assert!(app.issues_due.is_none(), "no new search");

        app.set_issue_query(IssueQuery {
            status: IssueStatus::Done,
            ..all
        });
        assert_eq!(keys(&app), ["APP-2"]);
        assert!(app.issues_due.is_none());

        // A sprint filter is Jira's to apply.
        app.set_issue_query(IssueQuery {
            filter: IssueFilter::ActiveSprint,
            ..all
        });
        assert!(app.issues.is_empty());
        assert!(app.issues_due.is_some());

        // An unknown assignee means Mine must be searched.
        app.set_issue_query(all);
        app.receive(listing(
            "APP",
            all,
            vec![issue("APP-1", IssueStatus::Todo, None)],
            false,
        ));
        app.issues_due = None;
        app.set_issue_query(IssueQuery { mine: true, ..all });
        assert!(app.issues_due.is_some());
    }

    #[test]
    fn issue_pages_show_as_they_arrive_unless_a_saved_list_is_up() {
        let mut app = App {
            browse_projects: true,
            ..App::default()
        };
        app.receive(jira_projects(Ok(vec![Project {
            key: "APP".into(),
            name: "App".into(),
        }])));
        let query = IssueQuery::default();
        let page = |n: usize| {
            (1..=n)
                .map(|i| issue(&format!("APP-{i}"), IssueStatus::Todo, None))
                .collect::<Vec<_>>()
        };
        app.issues_pending = Some(("APP".into(), query));
        app.receive(listing("APP", query, page(1), true));
        assert_eq!(app.issues.len(), 1);
        assert!(app.issues_partial && app.issues_pending.is_some());
        app.receive(listing("APP", query, page(2), true));
        assert_eq!(app.issues.len(), 2);
        app.receive(listing("APP", query, page(3), false));
        assert_eq!(app.issues.len(), 3);
        assert!(!app.issues_partial && app.issues_pending.is_none());

        // A full list is already showing: pages wait for the complete result.
        app.issues_pending = Some(("APP".into(), query));
        app.receive(listing("APP", query, page(1), true));
        assert_eq!(app.issues.len(), 3);
        app.receive(listing("APP", query, page(4), false));
        assert_eq!(app.issues.len(), 4);
    }

    #[test]
    fn saved_lists_come_back_on_the_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = cache::path(dir.path());
        let mut app = App {
            browse_projects: true,
            cache_path: Some(path.clone()),
            ..App::default()
        };
        app.receive(jira_projects(Ok(["APP", "WEB"]
            .into_iter()
            .map(|key| Project {
                key: key.into(),
                name: key.into(),
            })
            .collect())));
        app.project_list.cursor.select(Some(1));
        let query = IssueQuery::default();
        app.receive(listing(
            "WEB",
            query,
            vec![issue("WEB-7", IssueStatus::Todo, None)],
            false,
        ));
        assert!(app.cache_due.is_some());
        app.save_cache();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&path).unwrap().permissions()
            ) & 0o777,
            0o600
        );

        let mut next = App {
            browse_projects: true,
            cache_path: Some(path.clone()),
            ..App::default()
        };
        next.restore_cache();
        assert_eq!(next.projects.len(), 2);
        assert_eq!(next.project().unwrap().key, "WEB", "selection restored");
        assert_eq!(next.issues[0].key, "WEB-7");
        assert!(next.issues_due.is_some(), "and refreshed");

        // Lists from another Jira site are not shown.
        let mut other = App {
            browse_projects: true,
            cache_path: Some(path),
            jira_config: JiraConfig::McpOAuth {
                cloud_id: "another-site".into(),
            },
            ..App::default()
        };
        other.restore_cache();
        assert!(other.projects.is_empty() && other.issue_cache.is_empty());
    }

    #[test]
    fn clipping_preserves_graphemes_and_terminal_cell_width() {
        assert_eq!(fit_text("plain", 4), "pla…");
        assert_eq!(fit_text("e\u{301}🙂xy", 4), "e\u{301}🙂…");
        assert_eq!(fit_text("e\u{301}🙂xy", 3), "e\u{301}…");
        assert_eq!(fit_text("🏳️‍🌈", 2), "🏳️‍🌈");
        assert_eq!(fit_text("日本", 4), "日本");
    }

    #[test]
    fn onboarding_changes_project_scope_without_removing_a_mapping() {
        let mut app = App::default();
        app.mappings.insert(
            "WEB".into(),
            ProjectConfig {
                repo: "/repo".into(),
                worktrees: "/trees".into(),
                base: "HEAD".into(),
            },
        );
        app.receive(jira_projects(Ok(vec![
            Project {
                key: "APP".into(),
                name: "Apps".into(),
            },
            Project {
                key: "WEB".into(),
                name: "Website".into(),
            },
        ])));
        assert!(app.project_list.rows.is_empty());
        app.toggle_project_scope();
        assert_eq!(app.project_list.rows, vec![0, 1]);
        app.start_search();
        app.search_input("web");
        app.apply_search();
        assert_eq!(app.project().unwrap().key, "WEB");
        app.receive(Reply::Onboarding {
            project: "WEB".into(),
            onboarded: true,
            result: Ok(BTreeSet::from(["WEB".into()])),
        });
        app.toggle_project_scope();
        assert_eq!(app.project_list.rows, vec![1]);
        assert!(app.project_list.query.is_empty());
        app.receive(Reply::Onboarding {
            project: "WEB".into(),
            onboarded: false,
            result: Ok(BTreeSet::new()),
        });
        assert!(app.project().is_none());
        assert!(app.mappings.contains_key("WEB"));
    }

    #[test]
    fn live_project_search_only_switches_projects_on_apply() {
        let mut app = App {
            usable_screen: true,
            shortlist: BTreeSet::from(["APP".into(), "WEB".into()]),
            ..App::default()
        };
        app.receive(jira_projects(Ok(vec![
            Project {
                key: "APP".into(),
                name: "Applications".into(),
            },
            Project {
                key: "WEB".into(),
                name: "Café website".into(),
            },
        ])));
        app.issues_due = None;
        app.marked.insert("APP-1".into());
        app.start_search();
        app.search_input("CAFÉ weB");
        assert_eq!(app.search.as_ref().unwrap().draft.rows, vec![1]);
        assert_eq!(app.project().unwrap().key, "APP");
        assert!(app.issues_due.is_none());
        app.search_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.project().unwrap().key, "APP");
        assert!(app.marked.contains("APP-1"));
        app.start_search();
        app.search_input("web");
        app.search_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.project().unwrap().key, "WEB");
        assert!(app.issues_due.is_some());
        assert!(app.marked.is_empty());
        app.start_search();
        app.edit_search(String::clear);
        app.apply_search();
        assert_eq!(app.project().unwrap().key, "WEB");
        assert_eq!(app.project_list.rows, vec![0, 1]);
    }

    #[test]
    fn issue_search_intersects_sprint_filter_and_retains_marks_on_refresh() {
        let mut app = App {
            issue_pane: true,
            shortlist: BTreeSet::from(["APP".into()]),
            ..App::default()
        };
        app.receive(jira_projects(Ok(vec![Project {
            key: "APP".into(),
            name: "App".into(),
        }])));
        app.set_filter(IssueFilter::ActiveSprint);
        let alpha = || Issue {
            key: "APP-1".into(),
            summary: "Add caching".into(),
            status: "In Progress".into(),
            parent: None,
            issue_type: None,
            category: None,
            mine: None,
        };
        let beta = || Issue {
            key: "APP-2".into(),
            summary: "Cache screenshots".into(),
            status: "Open".into(),
            parent: None,
            issue_type: None,
            category: None,
            mine: None,
        };
        let reply = |issues| Reply::Issues {
            project: "APP".into(),
            query: IssueQuery {
                filter: IssueFilter::ActiveSprint,
                ..IssueQuery::default()
            },
            result: Ok(IssueListing {
                issues,
                incomplete: false,
            }),
            more: false,
        };
        app.receive(reply(vec![alpha(), beta()]));
        app.marked.insert("APP-1".into());
        app.start_search();
        app.search_input("APP-2 SCREEN open");
        app.receive(reply(vec![beta(), alpha()]));
        app.apply_search();
        assert_eq!(app.issue_list.selected(&app.issues).unwrap().key, "APP-2");
        assert_eq!(app.issue_query.filter, IssueFilter::ActiveSprint);
        assert!(app.view_hides_marks());
        app.start_search();
        app.edit_search(String::clear);
        app.apply_search();
        assert!(!app.view_hides_marks());
        assert!(app.marked.contains("APP-1"));
    }

    #[test]
    fn header_and_footer_follow_the_projects_tab() -> io::Result<()> {
        let mut app = App::default();
        let mut terminal = Terminal::new(TestBackend::new(144, 30))?;
        let mut header = |app: &mut App| -> io::Result<(String, String)> {
            terminal.draw(|frame| app.draw_dashboard(frame, Some("Pi")))?;
            let buffer = terminal.backend().buffer();
            let row = |y: u16| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            };
            Ok((row(0), row(buffer.area.height - 1)))
        };
        let (top, bottom) = header(&mut app)?;
        assert!(top.contains("s Setup") && top.contains("DEMO"), "{top}");
        assert!(
            bottom.contains("s Jira setup") && bottom.contains("] GitHub"),
            "{bottom}"
        );

        app.source = Source::GitHub;
        let (top, bottom) = header(&mut app)?;
        assert!(top.contains("[ Jira") && top.contains("GITHUB"), "{top}");
        assert!(!top.contains("Setup"), "{top}");
        assert!(
            bottom.contains("[ Jira") && !bottom.contains("setup"),
            "{bottom}"
        );
        Ok(())
    }

    #[test]
    fn help_and_jira_setup_leave_the_dashboard_visible() -> io::Result<()> {
        let mut app = App {
            show_info: true,
            notice: Some((true, "An example notice".into())),
            ..App::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(144, 45))?;
        terminal.draw(|frame| app.draw_dashboard(frame, Some("Pi")))?;
        let screen = |terminal: &Terminal<TestBackend>| {
            let buffer = terminal.backend().buffer();
            (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let help = screen(&terminal);
        assert!(help.contains("◆ workgents"));
        assert!(help.contains("Keyboard controls"));
        assert!(help.contains("Cycle sprint / backlog"));
        assert!(help.contains("LAST ERROR"));
        assert!(help.contains("Onboarded"));

        app.show_info = false;
        app.jira_setup = Some(Setup::new(&app.jira_config));
        terminal.draw(|frame| app.draw_dashboard(frame, Some("Pi")))?;
        let setup = screen(&terminal);
        assert!(setup.contains("Jira connection"));
        assert!(setup.contains("Enter opens browser"));
        assert!(setup.contains("Jira │ GitHub"));
        assert!(app.setup_editable);
        Ok(())
    }

    #[test]
    fn mono_theme_keeps_terminal_colours_and_colour_theme_uses_them() -> io::Result<()> {
        use crate::theme::{Depth, Theme, UiConfig, install};
        let set_depth = |depth| install(Theme::build(&UiConfig::default(), depth));
        use ratatui::style::Color;
        for depth in [Depth::Mono, Depth::Ansi256, Depth::TrueColor] {
            set_depth(depth);
            for (width, height) in [(24, 8), (50, 9), (80, 24), (164, 46)] {
                let mut terminal = Terminal::new(TestBackend::new(width, height))?;
                let mut app = App::default();
                for page in [Page::Projects, Page::Jobs, Page::Rex] {
                    app.page = page;
                    terminal.draw(|frame| app.draw_dashboard(frame, Some("Claude")))?;
                    let cells = terminal.backend().buffer().content();
                    let plain = cells
                        .iter()
                        .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset);
                    assert_eq!(plain, depth == Depth::Mono, "{depth:?} {width}x{height}");
                }
            }
        }
        set_depth(Depth::TrueColor);
        Ok(())
    }

    #[test]
    fn wraps_at_word_boundaries_and_hard_breaks_long_words() {
        let text = |lines: Vec<Line<'static>>| -> Vec<String> {
            lines.iter().map(ToString::to_string).collect()
        };
        assert_eq!(
            text(wrap_lines(
                vec![Line::from("close its tab and remove it")],
                12
            )),
            ["close its ", "tab and ", "remove it"]
        );
        // A word longer than a row stays where it starts and breaks inside.
        assert_eq!(
            text(wrap_lines(
                vec![Line::from("at /home/dev/worktrees ok")],
                10
            )),
            ["at /home/d", "ev/worktre", "es ok"]
        );
        assert_eq!(text(wrap_lines(vec![Line::default()], 5)), [""]);
    }

    #[test]
    fn wraps_details_at_terminal_cell_width() {
        let lines = wrap_lines(vec![field("Path", "/日本語")], 6);
        assert_eq!(
            lines,
            vec![
                Line::from(vec![Span::styled("Path: ", theme().muted)]),
                Line::from("/日本"),
                Line::from("語"),
            ]
        );
    }
}
