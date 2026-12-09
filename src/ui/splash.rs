//! The startup screen: a wordmark plus live startup checks, shown until Jira and Rex have
//! answered (or a key is pressed).

use super::*;

const WORDMARK: [&str; 3] = [
    "╻ ╻┏━┓┏━┓╻┏ ┏━╸┏━╸┏┓╻╺┳╸┏━┓",
    "┃╻┃┃ ┃┣┳┛┣┻┓┃╺┓┣╸ ┃┗┫ ┃ ┗━┓",
    "┗┻┛┗━┛╹┗╸╹ ╹┗━┛┗━╸╹ ╹ ╹ ┗━┛",
];
/// Long enough to read, short enough not to get in the way.
const MIN_SPLASH: Duration = Duration::from_millis(700);
/// Never hold the dashboard back for a slow backend; its status bar takes over.
const MAX_SPLASH: Duration = Duration::from_secs(5);

impl App {
    /// Draws the splash and returns true while it should stay up.
    pub(super) fn draw_splash(&mut self, frame: &mut Frame<'_>, agent: Option<&str>) -> bool {
        let Some(started) = self.splash else {
            return false;
        };
        let area = frame.area();
        // Saved lists are worth showing at once; fresh ones replace them as they load.
        let settled = self.snapshot.is_some()
            && (!self.projects.is_empty() || (!self.restoring() && !self.projects_loading));
        let elapsed = started.elapsed();
        if area.width < 44
            || area.height < 14
            || elapsed >= MAX_SPLASH
            || (settled && elapsed >= MIN_SPLASH)
        {
            self.splash = None;
            return false;
        }
        let t = theme();
        let checks = self.startup_checks(agent);
        let height = 3 + 2 + 2 + checks.len() as u16 + 2;
        let top = area.y + area.height.saturating_sub(height) / 2;
        // Each row: the line, its x offset and width; `None` is a blank spacer row.
        let mut rows: Vec<Option<(Line<'static>, u16, u16)>> = Vec::new();

        let mark_width = Span::raw(WORDMARK[0]).width() as u16;
        let mark_x = area.x + area.width.saturating_sub(mark_width) / 2;
        for row in WORDMARK {
            let count = row.chars().count().max(2) - 1;
            let spans = row
                .chars()
                .enumerate()
                .map(|(i, c)| Span::styled(c.to_string(), t.gradient(i as f32 / count as f32)))
                .collect::<Vec<_>>();
            rows.push(Some((Line::from(spans), mark_x, mark_width)));
        }
        rows.push(None);
        rows.push(Some((
            Line::styled("Issue → git worktree → agent in Rex", t.muted).centered(),
            area.x,
            area.width,
        )));
        rows.push(None);

        let box_width = area.width.min(52);
        let box_x = area.x + (area.width - box_width) / 2 + 4;
        for (icon, style, label, detail) in checks {
            let room = usize::from(box_width.saturating_sub(13));
            rows.push(Some((
                Line::from(vec![
                    Span::styled(format!("{icon} "), style),
                    Span::styled(format!("{label:<7}"), t.bold),
                    Span::styled(fit_text(&detail, room), t.muted),
                ]),
                box_x,
                box_width.saturating_sub(4),
            )));
        }
        rows.push(None);
        rows.push(Some((
            Line::styled(
                format!("v{} · any key to skip", env!("CARGO_PKG_VERSION")),
                t.faint,
            )
            .centered(),
            area.x,
            area.width,
        )));
        for (offset, row) in rows.into_iter().enumerate() {
            let y = top + offset as u16;
            if let Some((line, x, width)) = row.filter(|_| y < area.bottom()) {
                frame.render_widget(Paragraph::new(line), Rect::new(x, y, width, 1));
            }
        }
        true
    }

    fn startup_checks(&self, agent: Option<&str>) -> Vec<(String, Style, &'static str, String)> {
        let t = theme();
        let busy = |text: &str| (spinner().to_string(), t.warn, text.to_owned());
        let ok = |text: String| ("✓".to_owned(), t.ok, text);
        let failed = |text: &str| ("✗".to_owned(), t.err, clean(text));
        let notice = self.notice.as_ref();

        // Only the open Projects tab loads at startup; check that source.
        let github = self.source == Source::GitHub;
        let source = if self.restoring() {
            busy("Restoring sign-in from macOS Keychain…")
        } else if self.projects_loading {
            busy(if github {
                "Loading repositories…"
            } else {
                "Loading projects…"
            })
        } else if let Some((true, error)) = notice {
            failed(error)
        } else if !self.projects.is_empty() {
            let count = self.projects.len();
            ok(match (github, count) {
                (true, 1) => "1 repository".into(),
                (true, _) => format!("{count} repositories"),
                (false, 1) => format!("{} · 1 project", self.jira_config.label()),
                (false, _) => format!("{} · {count} projects", self.jira_config.label()),
            })
        } else {
            let hint = if github {
                "No repositories · run gh auth login"
            } else {
                "Not connected · press s"
            };
            (
                "○".into(),
                t.muted,
                notice.map_or_else(|| hint.into(), |(_, text)| clean(text)),
            )
        };
        let rex = match &self.snapshot {
            None => busy("Connecting…"),
            Some(snapshot) => match &snapshot.rex_error {
                Some(error) => failed(error),
                None => {
                    let sessions = snapshot.sessions.len();
                    let runs = snapshot.runs.len();
                    ok(format!(
                        "{sessions} session{} · {runs} run{}",
                        if sessions == 1 { "" } else { "s" },
                        if runs == 1 { "" } else { "s" },
                    ))
                }
            },
        };
        let agent = match agent {
            Some(name) => ok(clean(name)),
            None => failed("No agent preset available"),
        };
        [
            (self.source.label(), source),
            ("Rex", rex),
            ("Agent", agent),
        ]
        .into_iter()
        .map(|(label, (icon, style, detail))| (icon, style, label, detail))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| app.draw_dashboard(frame, Some("Claude")))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn splash_shows_live_checks_until_startup_settles() {
        let mut app = App {
            splash: Some(Instant::now()),
            jira_restoring: true,
            ..App::default()
        };
        let splash = screen(&mut app, 80, 24);
        assert!(splash.contains(WORDMARK[1]), "{splash}");
        assert!(splash.contains("Restoring sign-in from macOS Keychain…"));
        assert!(splash.contains("Rex    Connecting…"));
        assert!(splash.contains("✓ Agent  Claude"));
        assert!(!splash.contains("1 Projects"));

        // Settled, but within the minimum display time: still up.
        app.jira_restoring = false;
        app.snapshot = Some(Snapshot {
            runs: Vec::new(),
            sessions: Vec::new(),
            rex_error: None,
            ..Snapshot::default()
        });
        assert!(screen(&mut app, 80, 24).contains("0 sessions · 0 runs"));

        // Past the minimum, the dashboard takes over.
        app.splash = Some(Instant::now() - MIN_SPLASH);
        assert!(screen(&mut app, 80, 24).contains("1 Projects"));
        assert!(app.splash.is_none());
    }

    #[test]
    fn splash_checks_the_open_projects_tab() {
        let mut app = App {
            splash: Some(Instant::now()),
            source: Source::GitHub,
            // A Jira sign-in restoring in the background does not hold the GitHub tab.
            jira_restoring: true,
            projects_loading: true,
            ..App::default()
        };
        let splash = screen(&mut app, 80, 24);
        assert!(splash.contains("GitHub Loading repositories…"), "{splash}");
        assert!(!splash.contains("Keychain"), "{splash}");
        app.projects_loading = false;
        app.projects = vec![crate::jira::Project {
            key: "o/r".into(),
            name: "r".into(),
        }];
        assert!(screen(&mut app, 80, 24).contains("✓ GitHub 1 repository"));
    }

    #[test]
    fn saved_projects_end_the_splash_while_fresh_ones_load() {
        let mut app = App {
            splash: Some(Instant::now() - MIN_SPLASH),
            jira_restoring: true,
            projects_loading: true,
            projects: vec![crate::jira::Project {
                key: "APP".into(),
                name: "App".into(),
            }],
            snapshot: Some(Snapshot::default()),
            ..App::default()
        };
        assert!(screen(&mut app, 80, 24).contains("1 Projects"));
        assert!(app.splash.is_none());
    }

    #[test]
    fn small_terminals_skip_the_splash() {
        let mut app = App {
            splash: Some(Instant::now()),
            ..App::default()
        };
        assert!(screen(&mut app, 40, 12).contains("Projects"));
        assert!(app.splash.is_none());
    }
}
