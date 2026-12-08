use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};

use crate::{
    config::ProjectConfig,
    engine::git,
    theme::{dialog_block, theme},
};

const LABELS: [(&str, &str); 3] = [
    ("Checkout *", "Repo*"),
    ("Worktree root *", "Trees*"),
    ("Base ref", "Base"),
];
const MAX_FIELD_BYTES: usize = 4096;
const MAX_SCAN_ENTRIES: usize = 1024;
const MAX_SUGGESTIONS: usize = 50;
/// Each tag needs its own `git rev-parse`; keep that bounded however long the list is.
const MAX_TAG_CHECKS: usize = 8;

pub enum ProjectSetupEvent {
    None,
    Cancel,
    Save(ProjectConfig),
}

pub struct ProjectSetup {
    project: String,
    values: [String; 3],
    selected: usize,
    error: Option<&'static str>,
    config_dir: Option<PathBuf>,
    protected_env: BTreeSet<String>,
    completion: Completion,
}

#[derive(Default)]
struct Completion {
    suggestions: Vec<String>,
    selected: usize,
    pending: Option<CompletionRequest>,
    // Keep at most one scan in flight. Its receiver can finish even after it becomes stale.
    scan: Option<(Receiver<Vec<String>>, bool)>,
}

enum CompletionRequest {
    Directories {
        config_dir: PathBuf,
        input: String,
    },
    Refs {
        repo: PathBuf,
        input: String,
        protected_env: BTreeSet<String>,
    },
}

impl CompletionRequest {
    fn scan(self) -> Vec<String> {
        match self {
            Self::Directories { config_dir, input } => scan_directories(&config_dir, &input),
            Self::Refs {
                repo,
                input,
                protected_env,
            } => scan_refs(&repo, &input, &protected_env),
        }
    }
}

impl ProjectSetup {
    #[allow(dead_code)] // Compatibility for callers without a config directory.
    pub fn new(project: &str, existing: Option<&ProjectConfig>) -> Self {
        Self::build(project, existing, None, BTreeSet::new())
    }

    #[allow(dead_code)] // The UI must supply the effective config directory.
    pub fn with_config_dir(
        project: &str,
        existing: Option<&ProjectConfig>,
        config_dir: &Path,
        protected_env: &BTreeSet<String>,
    ) -> Self {
        Self::build(
            project,
            existing,
            Some(config_dir.to_owned()),
            protected_env.clone(),
        )
    }

    fn build(
        project: &str,
        existing: Option<&ProjectConfig>,
        config_dir: Option<PathBuf>,
        protected_env: BTreeSet<String>,
    ) -> Self {
        Self {
            project: clean(project),
            values: existing.map_or_else(Default::default, |config| {
                [
                    clean(&config.repo.to_string_lossy()),
                    clean(&config.worktrees.to_string_lossy()),
                    clean(&config.base),
                ]
            }),
            selected: 0,
            error: None,
            config_dir,
            protected_env,
            completion: Completion::default(),
        }
    }

    /// Call from the UI loop, even without keyboard input. Returns true when suggestions appear.
    #[allow(dead_code)] // The UI loop must poll the background scan.
    pub fn poll(&mut self) -> bool {
        let completion = &mut self.completion;
        let mut changed = false;
        if let Some((rx, current)) = &completion.scan {
            match rx.try_recv() {
                Ok(suggestions) => {
                    if *current {
                        changed = completion.suggestions != suggestions;
                        completion.suggestions = suggestions;
                        completion.selected = 0;
                    }
                    completion.scan = None;
                }
                Err(TryRecvError::Disconnected) => completion.scan = None,
                Err(TryRecvError::Empty) => return false,
            }
        }
        if let Some(request) = completion.pending.take() {
            let (tx, rx) = mpsc::channel();
            if thread::Builder::new()
                .name("project-completion".into())
                .spawn(move || {
                    let _ = tx.send(request.scan());
                })
                .is_ok()
            {
                completion.scan = Some((rx, true));
            }
        }
        changed
    }

    fn dismiss_completion(&mut self) {
        let completion = &mut self.completion;
        completion.suggestions.clear();
        completion.selected = 0;
        completion.pending = None;
        if let Some((_, current)) = &mut completion.scan {
            *current = false;
        }
    }

    fn request_completion(&mut self) {
        self.dismiss_completion();
        let Some(config_dir) = &self.config_dir else {
            return;
        };
        let input = self.values[self.selected].clone();
        self.completion.pending = if self.selected == 2 {
            let repo = self.values[0].trim();
            if repo.is_empty() {
                return;
            }
            let Some(repo) = resolve_checkout(config_dir, repo) else {
                return;
            };
            Some(CompletionRequest::Refs {
                repo,
                input,
                protected_env: self.protected_env.clone(),
            })
        } else {
            Some(CompletionRequest::Directories {
                config_dir: config_dir.clone(),
                input,
            })
        };
    }

    /// Tab/Shift+Tab always switch fields; Right accepts or requests a completion.
    /// Up/Down select a suggestion when the list is open. Enter always submits.
    /// The caller suppresses form input while a save is pending.
    pub fn key(&mut self, key: KeyEvent) -> ProjectSetupEvent {
        if key.kind == KeyEventKind::Release {
            return ProjectSetupEvent::None;
        }
        if key.code == KeyCode::Char('u') && key.modifiers == KeyModifiers::CONTROL {
            self.values[self.selected].clear();
            self.error = None;
            self.request_completion();
            return ProjectSetupEvent::None;
        }
        if key.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return ProjectSetupEvent::None;
        }

        let previous = self.selected;
        let count = self.values.len();
        let choices = self.completion.suggestions.len();
        match key.code {
            KeyCode::Esc if key.kind == KeyEventKind::Press => {
                self.dismiss_completion();
                if choices == 0 {
                    return ProjectSetupEvent::Cancel;
                }
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => return self.submit(),
            KeyCode::Up if choices > 0 => {
                self.completion.selected = (self.completion.selected + choices - 1) % choices;
            }
            KeyCode::Down if choices > 0 => {
                self.completion.selected = (self.completion.selected + 1) % choices;
            }
            KeyCode::Right if key.kind == KeyEventKind::Press => {
                if let Some(suggestion) = self.completion.suggestions.get(self.completion.selected)
                {
                    self.values[self.selected].clone_from(suggestion);
                    self.error = None;
                    self.dismiss_completion();
                } else if !self
                    .completion
                    .scan
                    .as_ref()
                    .is_some_and(|(_, current)| *current)
                {
                    self.request_completion();
                }
            }
            KeyCode::BackTab | KeyCode::Up => self.selected = (self.selected + count - 1) % count,
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.selected = (self.selected + count - 1) % count;
            }
            KeyCode::Tab | KeyCode::Down => self.selected = (self.selected + 1) % count,
            KeyCode::Char(ch) => self.insert(std::iter::once(ch)),
            KeyCode::Backspace if self.values[self.selected].pop().is_some() => {
                self.error = None;
                self.request_completion();
            }
            _ => {}
        }
        if self.selected != previous {
            if self.selected == 2 {
                self.request_completion();
            } else {
                self.dismiss_completion();
            }
        }
        ProjectSetupEvent::None
    }

    pub fn paste(&mut self, text: &str) {
        self.insert(text.chars());
    }

    fn insert(&mut self, chars: impl Iterator<Item = char>) {
        let value = &mut self.values[self.selected];
        let old_len = value.len();
        for ch in chars.filter(|&ch| field_char(ch)) {
            if value.len() + ch.len_utf8() > MAX_FIELD_BYTES {
                break;
            }
            value.push(ch);
        }
        if value.len() != old_len {
            self.error = None;
            self.request_completion();
        }
    }

    fn submit(&mut self) -> ProjectSetupEvent {
        self.dismiss_completion();
        let [repo, worktrees, base] = self.values.each_ref().map(|value| value.trim());
        for (index, (value, error)) in [
            (repo, "Checkout path is required."),
            (worktrees, "Worktree root is required."),
        ]
        .into_iter()
        .enumerate()
        {
            if value.is_empty() {
                self.selected = index;
                self.error = Some(error);
                return ProjectSetupEvent::None;
            }
        }
        self.error = None;
        ProjectSetupEvent::Save(ProjectConfig {
            repo: PathBuf::from(repo),
            worktrees: PathBuf::from(worktrees),
            base: if base.is_empty() { "HEAD" } else { base }.into(),
        })
    }

    pub fn draw(&self, frame: &mut Frame<'_>, area: Rect, status: Option<&str>, saving: bool) {
        let area = area.intersection(frame.area());
        if area.is_empty() {
            return;
        }
        crate::theme::clear(frame, area);
        let t = theme();
        let title = format!(" Project mapping · {} ", self.project);
        let block = dialog_block(&title);
        let body = if area.width >= 3 && area.height >= 3 {
            let body = block.inner(area);
            frame.render_widget(block, area);
            body
        } else {
            area
        };

        let message = if saving {
            Some(status.unwrap_or("Saving project mapping…"))
        } else {
            self.error.or(status)
        };
        let footer_rows = u16::from(body.height > 1 || message.is_some());
        let field_rows = usize::from(body.height - footer_rows).min(self.values.len());
        let first = (self.selected + 1).saturating_sub(field_rows);
        for (index, &(long, short)) in LABELS.iter().enumerate().skip(first).take(field_rows) {
            let y = body.y + (index - first) as u16;
            let selected = index == self.selected && !saving;
            let style = if selected { t.field_selected() } else { t.base };
            let (label, label_width) = if body.width >= 23 {
                (long, 17)
            } else if body.width >= 10 {
                (short, 6)
            } else {
                (short, body.width / 2)
            };
            frame.render_widget(
                Paragraph::new(label).style(if selected { style } else { t.muted }),
                Rect::new(body.x, y, label_width, 1),
            );
            let value = if self.values[index].is_empty() {
                [
                    "local Git checkout",
                    "directory for ticket worktrees",
                    "(HEAD)",
                ][index]
            } else {
                &self.values[index]
            };
            let width = body.width - label_width;
            let scroll = if index == self.selected && !saving && !self.values[index].is_empty() {
                Span::raw(value)
                    .width()
                    .saturating_sub(usize::from(width))
                    .min(usize::from(u16::MAX)) as u16
            } else {
                0
            };
            frame.render_widget(
                Paragraph::new(value).style(style).scroll((0, scroll)),
                Rect::new(body.x + label_width, y, width, 1),
            );
        }
        let suggestions = &self.completion.suggestions;
        let footer_start = body.y + field_rows as u16;
        let remaining = body.height - field_rows as u16;
        let footer = self.footer(message, saving, body.width);
        // Telescope-style results: a bordered panel with a counter, highlighted matches
        // and a clear selection bar. Small dialogs fall back to an inline list.
        let footer_rows = (footer.len() as u16).min(remaining.saturating_sub(1));
        let panel =
            !saving && !suggestions.is_empty() && body.width >= 30 && remaining >= footer_rows + 3;
        let results_rows = if saving || suggestions.is_empty() {
            0
        } else if panel {
            (remaining - footer_rows).min(suggestions.len() as u16 + 2)
        } else {
            // On compact terminals, keep a suggestion visible and truncate the footer first.
            remaining
                .saturating_sub(footer_rows.min(3))
                .min(suggestions.len() as u16)
                .max(u16::from(remaining > 0))
        };
        let results_area = Rect::new(body.x, footer_start, body.width, results_rows);
        if results_rows > 0 {
            self.draw_results(frame, results_area, panel);
        }
        frame.render_widget(
            Paragraph::new(footer).wrap(Wrap { trim: true }),
            Rect::new(
                body.x,
                footer_start + results_rows,
                body.width,
                remaining - results_rows,
            ),
        );
    }

    fn footer(&self, message: Option<&str>, saving: bool, width: u16) -> Vec<Line<'static>> {
        let t = theme();
        let mut footer = Vec::new();
        if let Some(message) = message {
            footer.push(Line::styled(
                clean(message),
                if self.error.is_some() && !saving {
                    t.err
                } else {
                    t.accent
                },
            ));
        }
        if saving {
            return footer;
        }
        let open = !self.completion.suggestions.is_empty();
        let can_suggest =
            self.config_dir.is_some() && (self.selected < 2 || !self.values[0].trim().is_empty());
        let mut keys = vec![
            ("Enter", "save"),
            ("Esc", if open { "hide" } else { "cancel" }),
        ];
        if open {
            keys.extend([("↑↓", "select"), ("→", "accept")]);
        } else if can_suggest {
            keys.push(("→", "suggest"));
        }
        keys.extend([("Tab", "field"), ("Ctrl+U", "clear")]);
        let mut line = Line::default();
        for (key, label) in keys {
            let piece = format!("{key} {label}");
            let sep = if line.spans.is_empty() { "" } else { "  " };
            if line.width() + sep.len() + Span::raw(&piece).width() > usize::from(width) {
                footer.push(std::mem::take(&mut line));
            } else if !sep.is_empty() {
                line.push_span(sep);
            }
            line.push_span(Span::styled(key, t.key));
            line.push_span(Span::styled(format!(" {label}"), t.muted));
        }
        footer.push(line);
        footer.push(Line::styled("* Required · Base defaults to HEAD", t.faint));
        footer
    }

    fn draw_results(&self, frame: &mut Frame<'_>, area: Rect, panel: bool) {
        let t = theme();
        let suggestions = &self.completion.suggestions;
        let refs = self.selected == 2;
        let value = &self.values[self.selected];
        let inner = if panel {
            let listing = if refs {
                " Git refs ".to_owned()
            } else {
                let dir = value
                    .rfind(std::path::is_separator)
                    .map_or("./", |i| &value[..=i]);
                format!(" {} ", clean(dir))
            };
            let total = if suggestions.len() >= MAX_SUGGESTIONS {
                format!("{}+", suggestions.len())
            } else {
                suggestions.len().to_string()
            };
            let counter = format!(" {}/{total} ", self.completion.selected + 1);
            let room = usize::from(area.width.saturating_sub(counter.len() as u16 + 6));
            let block = Block::bordered()
                .border_type(ratatui::widgets::BorderType::Rounded)
                .border_style(t.border)
                .title(Span::styled(fit(&listing, room), t.title_focus))
                .title_top(Line::styled(counter, t.muted).right_aligned());
            let inner = block.inner(area);
            frame.render_widget(block, area);
            inner
        } else {
            area
        };
        let rows = usize::from(inner.height);
        let end = self.completion.selected;
        let start = (end + 1)
            .saturating_sub(rows)
            .min(suggestions.len().saturating_sub(rows));
        // The typed text is the last path component for directories, the whole value for refs.
        let query = if refs {
            value.trim()
        } else {
            value
                .rsplit(std::path::is_separator)
                .next()
                .unwrap_or_default()
        };
        for (row, suggestion) in suggestions.iter().skip(start).take(rows).enumerate() {
            let selected = start + row == end;
            let name = if refs {
                suggestion.as_str()
            } else {
                suggestion
                    .trim_end_matches(std::path::is_separator)
                    .rsplit(std::path::is_separator)
                    .next()
                    .unwrap_or(suggestion)
            };
            let base = if selected { t.field_selected() } else { t.text };
            let mut spans = vec![Span::styled(
                if selected { "> " } else { "  " },
                base.patch(t.accent),
            )];
            let hit = (!query.is_empty())
                .then(|| name.find(query))
                .flatten()
                .map(|at| at..at + query.len());
            match hit {
                Some(range) => {
                    spans.push(Span::styled(name[..range.start].to_owned(), base));
                    spans.push(Span::styled(
                        name[range.clone()].to_owned(),
                        base.patch(t.accent),
                    ));
                    spans.push(Span::styled(name[range.end..].to_owned(), base));
                }
                None => spans.push(Span::styled(name.to_owned(), base)),
            }
            if !refs {
                spans.push(Span::styled("/", base.patch(t.faint)));
            }
            let row_area = Rect::new(inner.x, inner.y + row as u16, inner.width, 1);
            frame.render_widget(Paragraph::new(Line::from(spans)).style(base), row_area);
            // A checkout is what the first field wants; mark directories that are one.
            let is_repo = !refs
                && self
                    .config_dir
                    .as_deref()
                    .and_then(|dir| resolve_checkout(dir, suggestion))
                    .is_some_and(|path| path.join(".git").exists());
            if is_repo && inner.width >= 24 {
                let badge = Line::from(Span::styled("git ", base.patch(t.ok))).right_aligned();
                frame.render_widget(Paragraph::new(badge), row_area);
            }
        }
    }
}

fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let tail: String = text
        .chars()
        .rev()
        .take(width.saturating_sub(2))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!(" …{}", tail.trim_start())
}

fn completion_query<'a>(config_dir: &Path, input: &'a str) -> Option<(PathBuf, &'a str, &'a str)> {
    let input = match input.trim_start() {
        "~" => "~/",
        input => input,
    };
    let split = input.rfind(std::path::is_separator).map_or(0, |i| i + 1);
    let (directory, prefix) = input.split_at(split);
    let path = resolve_checkout(
        config_dir,
        if directory.is_empty() { "." } else { directory },
    )?;
    Some((path, directory, prefix))
}

fn resolve_checkout(config_dir: &Path, repo: &str) -> Option<PathBuf> {
    let mut mapping = ProjectConfig {
        repo: repo.into(),
        worktrees: ".".into(),
        base: String::new(),
    };
    // Reuse config path resolution without canonicalizing the spelling in the field.
    mapping
        .resolve_paths(&config_dir.join("config.toml"))
        .ok()?;
    Some(mapping.repo)
}

fn scan_directories(config_dir: &Path, input: &str) -> Vec<String> {
    let Some((path, directory, prefix)) = completion_query(config_dir, input) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut suggestions = Vec::new();
    for entry in entries.take(MAX_SCAN_ENTRIES).flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(prefix) || !name.chars().all(field_char) {
            continue;
        }
        let directory =
            if directory.is_empty() && (name == "~" || name.starts_with(char::is_whitespace)) {
                "./"
            } else {
                directory
            };
        if directory.len() + name.len() < MAX_FIELD_BYTES
            && entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()))
        {
            suggestions.push(format!("{directory}{name}/"));
        }
    }
    suggestions.sort_unstable();
    suggestions.truncate(MAX_SUGGESTIONS);
    suggestions
}

fn scan_refs(repo: &Path, input: &str, protected_env: &BTreeSet<String>) -> Vec<String> {
    let git_local = |args: &[&str]| {
        git(repo, protected_env, |cmd| {
            cmd.env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "")
                .args(args);
        })
    };
    let Ok(refs) = git_local(&[
        "-c",
        "core.warnAmbiguousRefs=true",
        "for-each-ref",
        &format!("--count={MAX_SCAN_ENTRIES}"),
        "--format=%(refname)%00%(refname:short)%00%(symref)",
        "refs/heads/",
        "refs/remotes/",
        "refs/tags/",
    ]) else {
        return Vec::new();
    };

    let input = input.trim();
    let mut matches = Vec::new();
    for line in refs.split(|&byte| byte == b'\n').take(MAX_SCAN_ENTRIES) {
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let mut parts = line.split('\0');
        let (Some(full), Some(short), Some(symref)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if [full, short].into_iter().any(|name| {
            name.is_empty() || name.len() > MAX_FIELD_BYTES || !name.chars().all(field_char)
        }) {
            continue;
        }
        let (name, tag, remote_branch) = if let Some(name) = full.strip_prefix("refs/heads/") {
            (name, false, None)
        } else if let Some(name) = full.strip_prefix("refs/remotes/") {
            if !symref.is_empty() {
                continue; // origin/HEAD is an alias, not a branch.
            }
            (name, false, name.split_once('/').map(|(_, branch)| branch))
        } else if let Some(name) = full.strip_prefix("refs/tags/") {
            (name, true, None)
        } else {
            continue;
        };
        let direct = [name, short, full];
        let rank = if direct.contains(&input) {
            0
        } else if direct.iter().any(|name| name.starts_with(input)) {
            1
        } else if remote_branch == Some(input) {
            2
        } else if remote_branch.is_some_and(|branch| branch.starts_with(input)) {
            3
        } else {
            continue;
        };
        matches.push((rank, full, short, tag));
    }
    matches.sort_unstable();

    let mut suggestions = Vec::new();
    let mut tag_checks = 0;
    for (_, full, short, tag) in matches {
        // Peel tags individually so missing or non-commit objects cannot hide branches.
        // Bound those extra Git calls even when none of the checked tags qualify.
        if tag {
            if tag_checks == MAX_TAG_CHECKS {
                continue;
            }
            tag_checks += 1;
            if git_local(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{full}^{{commit}}"),
            ])
            .is_err()
            {
                continue;
            }
        }
        suggestions.push(short.to_owned());
        if suggestions.len() == MAX_SUGGESTIONS {
            break;
        }
    }
    suggestions
}

fn field_char(ch: char) -> bool {
    !ch.is_control()
        && !matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean(value: &str) -> String {
    value.chars().filter(|&ch| field_char(ch)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn press(form: &mut ProjectSetup, code: KeyCode) -> ProjectSetupEvent {
        form.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn requires_paths_and_defaults_blank_base() {
        let mut form = ProjectSetup::new("APP", None);
        assert!(matches!(
            press(&mut form, KeyCode::Enter),
            ProjectSetupEvent::None
        ));
        assert_eq!(form.selected, 0);
        form.paste(" ./répo\r\n\t\u{2028}\x1b ");
        assert!(matches!(
            press(&mut form, KeyCode::Enter),
            ProjectSetupEvent::None
        ));
        assert_eq!(form.selected, 1);
        form.paste("~/trees");
        press(&mut form, KeyCode::Tab);
        form.paste("   ");
        let ProjectSetupEvent::Save(config) = press(&mut form, KeyCode::Enter) else {
            panic!("expected complete mapping");
        };
        assert_eq!(config.repo, PathBuf::from("./répo"));
        assert_eq!(config.worktrees, PathBuf::from("~/trees"));
        assert_eq!(config.base, "HEAD");
    }

    #[test]
    fn prefills_mapping_and_supports_jira_style_editing() {
        let existing = ProjectConfig {
            repo: "/repo".into(),
            worktrees: "/trees".into(),
            base: "old".into(),
        };
        let mut form = ProjectSetup::new("APP", Some(&existing));
        press(&mut form, KeyCode::BackTab);
        form.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        form.paste("main界");
        press(&mut form, KeyCode::Backspace);
        let ProjectSetupEvent::Save(config) = press(&mut form, KeyCode::Enter) else {
            panic!("expected edited mapping");
        };
        assert_eq!(config.repo, existing.repo);
        assert_eq!(config.worktrees, existing.worktrees);
        assert_eq!(config.base, "main");
        assert!(matches!(
            press(&mut form, KeyCode::Esc),
            ProjectSetupEvent::Cancel
        ));
    }

    #[test]
    fn scans_directory_prefixes_and_preserves_path_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("my repos");
        for name in ["alpha", "alpha tools", "beta"] {
            fs::create_dir_all(parent.join(name)).unwrap();
        }
        fs::write(parent.join("alpha.txt"), "").unwrap();
        fs::create_dir(dir.path().join("~")).unwrap();

        assert_eq!(scan_directories(dir.path(), "my r"), ["my repos/"]);
        assert_eq!(
            scan_directories(dir.path(), "./my repos/al"),
            ["./my repos/alpha tools/", "./my repos/alpha/"]
        );
        assert_eq!(
            scan_directories(dir.path(), "my repos/alpha "),
            ["my repos/alpha tools/"]
        );
        assert_eq!(scan_directories(dir.path(), "./~"), ["./~/"]);
        assert!(scan_directories(dir.path(), "does-not-exist/").is_empty());
        let parent = parent.to_str().unwrap();
        assert_eq!(
            scan_directories(dir.path(), &format!("{parent}/b")),
            [format!("{parent}/beta/")]
        );
    }

    #[test]
    fn expands_home_for_lookup_only() {
        let dir = tempfile::tempdir().unwrap();
        let Some(home) = directories::BaseDirs::new() else {
            return;
        };
        assert_eq!(
            completion_query(dir.path(), "~/my repos/al"),
            Some((home.home_dir().join("my repos"), "~/my repos/", "al"))
        );
        assert_eq!(
            completion_query(dir.path(), "~"),
            Some((home.home_dir().to_owned(), "~/", ""))
        );
    }

    fn await_completion(form: &mut ProjectSetup) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut changed = false;
        loop {
            changed |= form.poll();
            if form.completion.scan.is_none() && form.completion.pending.is_none() {
                return changed;
            }
            assert!(std::time::Instant::now() < deadline, "scan did not finish");
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn ignores_stale_scans_and_accepts_only_on_right_arrow() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["apartment", "apple", "apricot", "banana"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut form = ProjectSetup::with_config_dir("APP", None, dir.path(), &BTreeSet::new());
        form.paste("a");
        assert!(!form.poll()); // Launch the scan for `a` without receiving its result.
        form.paste("p");
        form.paste("r");
        assert!(await_completion(&mut form));
        assert_eq!(form.completion.suggestions, ["apricot/"]);
        assert!(!form.poll());

        press(&mut form, KeyCode::Backspace);
        assert!(await_completion(&mut form));
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Up);
        let mut terminal = Terminal::new(TestBackend::new(55, 11)).unwrap();
        terminal
            .draw(|frame| form.draw(frame, frame.area(), None, false))
            .unwrap();
        let contents: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(contents.contains("> apple/"));
        assert!(contents.contains("→ accept"));
        assert!(contents.contains("Base ref"));
        let mut compact = Terminal::new(TestBackend::new(24, 8)).unwrap();
        compact
            .draw(|frame| form.draw(frame, frame.area(), None, false))
            .unwrap();
        let contents: String = compact
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(contents.contains("> apple/"));
        press(&mut form, KeyCode::Right);
        assert_eq!(form.values[0], "apple/");
        assert!(form.completion.suggestions.is_empty());

        press(&mut form, KeyCode::Tab);
        form.paste("banana");
        assert!(await_completion(&mut form));
        assert!(matches!(
            press(&mut form, KeyCode::Esc),
            ProjectSetupEvent::None
        ));
        assert!(form.completion.suggestions.is_empty());
        assert!(matches!(
            press(&mut form, KeyCode::Esc),
            ProjectSetupEvent::Cancel
        ));
    }

    #[test]
    fn tab_keeps_base_reachable_and_enter_saves_freeform_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("checkout")).unwrap();
        let mut form = ProjectSetup::with_config_dir("APP", None, dir.path(), &BTreeSet::new());
        form.paste("checkout");
        assert!(await_completion(&mut form));
        press(&mut form, KeyCode::Tab);
        assert_eq!(form.selected, 1);
        assert_eq!(form.values[0], "checkout");
        press(&mut form, KeyCode::Right);
        assert!(!form.poll()); // The empty field matches checkout, but we're leaving it.
        press(&mut form, KeyCode::Tab);
        assert!(!await_completion(&mut form));
        press(&mut form, KeyCode::BackTab);
        form.paste("new worktrees/next");
        assert!(!await_completion(&mut form));
        press(&mut form, KeyCode::Tab);
        form.paste("HEAD~2");
        assert_eq!(form.selected, 2);
        let ProjectSetupEvent::Save(mapping) = press(&mut form, KeyCode::Enter) else {
            panic!("expected a freeform worktree root and base to save");
        };
        assert_eq!(mapping.worktrees, PathBuf::from("new worktrees/next"));
        assert_eq!(mapping.base, "HEAD~2");
    }

    #[test]
    fn completes_cached_remote_main_when_local_main_is_unborn() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("my checkout");
        fs::create_dir(&repo).unwrap();
        let protected_env = BTreeSet::new();
        let git = |args: &[&str]| {
            git(&repo, &protected_env, |cmd| {
                cmd.args(args);
            })
        };
        git(&["init", "-q", "--template=", "--initial-branch=seed"]).unwrap();
        git(&[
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
        ])
        .unwrap();
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ])
        .unwrap();
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "tag.gpgSign=false",
            "tag",
            "-am",
            "Release",
            "release/v1",
        ])
        .unwrap();
        git(&["update-ref", "refs/tags/release/tree", "HEAD^{tree}"]).unwrap();
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        assert!(git(&["rev-parse", "--verify", "main^{commit}"]).is_err());

        let existing = ProjectConfig {
            repo: "my checkout".into(),
            worktrees: "trees".into(),
            base: String::new(),
        };
        let mut form =
            ProjectSetup::with_config_dir("APP", Some(&existing), dir.path(), &protected_env);
        press(&mut form, KeyCode::BackTab);
        assert!(await_completion(&mut form));
        assert_eq!(
            form.completion.suggestions,
            ["seed", "origin/main", "release/v1"]
        );
        for ch in "main".chars() {
            press(&mut form, KeyCode::Char(ch));
        }
        assert!(await_completion(&mut form));
        assert_eq!(form.completion.suggestions, ["origin/main"]);

        let mut terminal = Terminal::new(TestBackend::new(55, 11)).unwrap();
        terminal
            .draw(|frame| form.draw(frame, frame.area(), None, false))
            .unwrap();
        let contents: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(contents.contains("> origin/main"));
        assert!(!contents.contains("origin/main/"));

        press(&mut form, KeyCode::Right);
        assert_eq!(form.values[2], "origin/main");
        assert!(form.completion.suggestions.is_empty());
        press(&mut form, KeyCode::Right);
        assert!(await_completion(&mut form));
        assert_eq!(form.completion.suggestions, ["origin/main"]);
        form.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(await_completion(&mut form));
        assert_eq!(
            form.completion.suggestions,
            ["seed", "origin/main", "release/v1"]
        );
        form.paste("main");
        assert!(await_completion(&mut form));
        press(&mut form, KeyCode::Right);
        let ProjectSetupEvent::Save(mapping) = press(&mut form, KeyCode::Enter) else {
            panic!("expected the accepted ref to save");
        };
        assert_eq!(mapping.base, "origin/main");
        assert!(git(&["rev-parse", "--verify", "origin/main^{commit}"]).is_ok());

        git(&["update-ref", "refs/heads/main", "refs/heads/seed"]).unwrap();
        assert_eq!(
            scan_refs(&repo, "main", &protected_env),
            ["main", "origin/main"]
        );
    }

    #[test]
    fn renders_status_and_tiny_areas() {
        let form = ProjectSetup::new("A\x1bPP", None);
        let mut terminal = Terminal::new(TestBackend::new(52, 10)).unwrap();
        terminal
            .draw(|frame| form.draw(frame, frame.area(), Some("Checking\n path"), true))
            .unwrap();
        let contents: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(contents.contains("Project mapping · APP"));
        assert!(contents.contains("Checking path"));
        assert!(contents.contains("(HEAD)"));
        assert!(!contents.contains("Enter save"));
        terminal
            .draw(|frame| form.draw(frame, Rect::new(0, 0, 1, 1), None, false))
            .unwrap();
    }
}
