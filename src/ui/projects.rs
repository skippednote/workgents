use super::{issue_tree::Branch, *};

impl App {
    pub(super) fn draw_projects(&mut self, frame: &mut Frame<'_>, body: Rect) {
        // Preserve the launch guard: on a single-pane screen, issues must be on screen.
        let split = body.width >= 64 && body.height >= 4;
        let (sidebar, main) = if split {
            let width = (body.width / 4).clamp(22, 32);
            let [sidebar, _, main] = Layout::horizontal([
                Constraint::Length(width),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(body);
            (sidebar, main)
        } else if self.issue_pane {
            (Rect::default(), body)
        } else {
            (body, Rect::default())
        };
        self.issues_visible = !main.is_empty();

        if !sidebar.is_empty() {
            self.draw_project_sidebar(frame, sidebar, !split);
        }
        if main.is_empty() {
            return;
        }

        self.draw_issue_table(frame, main, !split);
    }

    fn draw_project_sidebar(&mut self, frame: &mut Frame<'_>, area: Rect, single_pane: bool) {
        let t = theme();
        // Source tabs; clicking the other one presses its key.
        let tab = |source: Source| {
            let text = format!(" {} ", source.label());
            if source == self.source {
                Span::styled(text, t.pill)
            } else {
                Span::styled(text, t.muted)
            }
        };
        let title = Line::from(vec![
            tab(Source::Jira),
            Span::styled("│", t.faint),
            tab(Source::GitHub),
        ]);
        let jira_width = title.spans[0].width() as u16;
        let other = if self.source == Source::Jira {
            Rect::new(area.x + 2 + jira_width, area.y, 8, 1)
        } else {
            Rect::new(area.x + 1, area.y, jira_width, 1)
        };
        mouse::register_key(
            other.intersection(area),
            KeyCode::Char(self.source.other().key()),
        );
        let mut block = panel_titled(title, !self.issue_pane);
        if single_pane {
            let hint = if area.width >= 30 {
                " Tab: Issues "
            } else {
                " Tab › "
            };
            block = block.title_top(Line::from(hint).right_aligned());
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let mapping = self.project().map(|p| self.mappings.contains_key(&p.key));
        let draft = self.search.as_mut().filter(|search| !search.issues);
        let editing = draft.is_some();
        let list = draft.map_or(&mut self.project_list, |search| &mut search.draft);
        let shown = list.rows.len();
        let mut content = inner;
        if (editing || !list.query.is_empty()) && content.height >= 2 {
            draw_dashboard_line(
                frame,
                &mut content,
                dashboard_search(list, editing),
                t.accent,
            );
        }
        let width = usize::from(content.width.saturating_sub(2));
        if let Some(mapped) = mapping.filter(|_| content.height > 2) {
            let line = if mapped {
                Line::from(vec![
                    Span::styled("● ", t.ok),
                    Span::styled("Repo mapped", t.muted),
                ])
            } else {
                Line::from(vec![
                    Span::styled("m ", t.key),
                    Span::styled("Map repository", t.muted),
                ])
            };
            content.height -= 1;
            let mut status = Rect::new(content.x, content.bottom(), content.width, 1);
            render_dashboard_line(frame, &mut status, line);
        }
        let rows = |index: usize| {
            let project = &self.projects[list.rows[index]];
            let mut spans = Vec::new();
            if self.browse_projects {
                spans.push(if self.shortlist.contains(&project.key) {
                    Span::styled("✓ ", t.ok)
                } else {
                    Span::styled("· ", t.faint)
                });
            }
            spans.push(if self.mappings.contains_key(&project.key) {
                Span::styled("● ", t.ok)
            } else {
                Span::styled("○ ", t.faint)
            });
            let used = spans.len() * 2;
            // GitHub rows lead with the repository name; the owner joins the description.
            let (key, name) = match project.key.split_once('/') {
                Some((owner, repo)) if github::valid_repo(&project.key) => {
                    (repo, format!("{owner} · {}", project.name))
                }
                _ => (project.key.as_str(), project.name.clone()),
            };
            let key = fit_text(key, width.saturating_sub(used).min(16));
            let remaining = width.saturating_sub(used + Span::raw(&key).width() + 1);
            spans.extend([
                Span::styled(key, t.accent),
                Span::raw(" "),
                Span::styled(fit_text(&name, remaining), t.muted),
            ]);
            Line::from(spans)
        };
        let empty = if self.projects_loading && self.source == Source::GitHub {
            "Loading repositories…"
        } else if self.projects_loading {
            "Loading projects…"
        } else if !list.query.trim().is_empty() {
            "No matching projects"
        } else if !self.browse_projects && !self.projects.is_empty() {
            "No onboarded projects · b Browse"
        } else {
            "No projects"
        };
        draw_dashboard_list(
            frame,
            content,
            VisibleList::new(content, shown, &mut list.cursor, !self.issue_pane)
                .clickable(ListId::Projects),
            rows,
            empty,
            false,
        );
        // Onboarded or Browse, with the count, in the bottom border.
        let count = if !self.browse_projects {
            format!("{shown} onboarded")
        } else if self.source == Source::GitHub {
            format!("Browse · {shown} repos")
        } else {
            format!("Browse · {shown} projects")
        };
        border_legend(frame, area, &count, &[]);
    }

    fn draw_issue_table(&mut self, frame: &mut Frame<'_>, area: Rect, single_pane: bool) {
        let project = self.project();
        let title = project.map_or_else(
            || " Issues ".into(),
            |p| {
                let reserved = if single_pane { 29 } else { 13 };
                let available = area.width.saturating_sub(reserved);
                if available < 4 {
                    " Issues ".into()
                } else {
                    format!(" Issues · {} ", fit_text(&p.key, usize::from(available)))
                }
            },
        );
        let loading = project.is_some_and(|project| {
            self.issues_due.is_some()
                || self
                    .issues_pending
                    .as_ref()
                    .is_some_and(|(key, query)| key == &project.key && *query == self.issue_query)
        });
        let empty = if project.is_none() {
            "Select a project"
        } else if loading {
            "Loading issues…"
        } else if self.issue_query == IssueQuery::default() {
            "No issues found"
        } else {
            "No matches · F Reset filters"
        };
        let mut block = panel(&title, self.issue_pane);
        if single_pane {
            let hint = if area.width >= 30 {
                " Tab: Projects "
            } else {
                " ‹ Tab "
            };
            block = block.title_top(Line::from(hint).right_aligned());
        }
        let mut content = block.inner(area);
        frame.render_widget(block, area);

        let github_project = self.project().is_some_and(|p| github::valid_repo(&p.key));
        let draft = self.search.as_mut().filter(|search| search.issues);
        let editing = draft.is_some();
        let list = draft.map_or(&mut self.issue_list, |search| &mut search.draft);
        let shown = list.rows.len();
        let loaded = self.issues.len();
        let tree = !self.issue_flat && self.issue_tree.has_links();
        // Leave one row for an empty message, or a heading plus at least one issue.
        let reserve = if shown == 0 { 1 } else { 2 };
        let status = if shown > 0 {
            self.issues_error
                .as_ref()
                .map(|error| format!("Refresh failed: {error}"))
                .or_else(|| {
                    if loading && self.issues_partial {
                        Some(format!("Loading more issues… {loaded} so far"))
                    } else if loading {
                        Some("Refreshing issues…".into())
                    } else if self.issues_incomplete {
                        Some("Partial results · more issues may exist".into())
                    } else {
                        None
                    }
                })
        } else {
            None
        };
        let t = theme();
        if content.height > reserve
            && let Some(status) = status
        {
            let style = if self.issues_error.is_some() {
                t.err
            } else {
                t.warn
            };
            let status = if loading {
                format!("{} {status}", spinner())
            } else {
                format!("! {status}")
            };
            draw_dashboard_line(frame, &mut content, status, style);
        }
        let filter = self.issue_query.filter;
        let status = self.issue_query.status;
        let chips = [
            if github_project {
                ("f", "No sprints", false)
            } else {
                ("f", filter.label(), filter != IssueFilter::All)
            },
            (
                "w",
                if self.issue_query.mine {
                    "Mine"
                } else if content.width < 32 {
                    "All"
                } else {
                    "Any owner"
                },
                self.issue_query.mine,
            ),
            ("c", status.label(), status != IssueStatus::All),
            (
                "t",
                self.issue_kind.as_deref().unwrap_or("All types"),
                self.issue_kind.is_some(),
            ),
        ];
        for line in chip_lines(chips, usize::from(content.width)) {
            if content.height <= reserve {
                break;
            }
            mouse::register_keys(
                Rect {
                    height: 1,
                    ..content
                },
                &line,
                false,
            );
            render_dashboard_line(frame, &mut content, line);
        }
        if (editing || !list.query.is_empty()) && content.height > reserve {
            draw_dashboard_line(
                frame,
                &mut content,
                dashboard_search(list, editing),
                t.accent,
            );
        }
        let icons = self.issues.iter().any(|issue| issue.issue_type.is_some());
        let columns = IssueColumns::new(content.width, icons);
        if shown > 0 && content.height >= 2 {
            let heading = columns.heading(if columns.summary >= 9 {
                "Summary"
            } else {
                "Task"
            });
            render_dashboard_line(frame, &mut content, heading);
        }
        let issue_rows = &list.issue_rows;
        let rows = |index: usize| {
            let issue = &self.issues[list.rows[index]];
            let marked = self.marked.contains(&issue.key);
            let row = issue_rows.get(index).copied().unwrap_or_default();
            let prefix = if tree {
                tree_prefix(row, columns.summary)
            } else {
                Vec::new()
            };
            let line = columns.row(issue, marked, prefix);
            if row.context {
                line.patch_style(t.faint)
            } else {
                line
            }
        };
        let empty = self.issues_error.as_deref().unwrap_or(
            if loaded > 0 && !list.query.trim().is_empty() {
                "No matching issues"
            } else if loaded > 0 && self.issue_kind.is_some() {
                "No issues of this type · t Next type"
            } else {
                empty
            },
        );
        draw_dashboard_list(
            frame,
            content,
            VisibleList::new(content, shown, &mut list.cursor, self.issue_pane)
                .clickable(ListId::Issues),
            rows,
            empty,
            self.issues_error.is_some(),
        );
        let marked = self.marked.len();
        let visible_marks = list.visible_marks(&self.issues, &self.marked);
        let counts = if area.width >= 42 {
            let partial = if self.issues_incomplete {
                " partial"
            } else {
                ""
            };
            format!("{shown}/{loaded} shown{partial} · {marked} marked")
        } else {
            let partial = if self.issues_incomplete { "+" } else { "" };
            if visible_marks < marked {
                format!("{shown}/{loaded}{partial} · {visible_marks}/{marked} marks")
            } else {
                format!("{shown}/{loaded}{partial} · {marked} marked")
            }
        };
        let counts = if visible_marks < marked && area.width >= 42 {
            format!("{counts} ({} hidden)", marked - visible_marks)
        } else {
            counts
        };
        // Say why the tree is flat, so missing parent data is visible rather than silent.
        let counts = if loaded > 0 && !self.issue_tree.has_links() && area.width >= 70 {
            let note = if self.issues.iter().any(|issue| issue.parent.is_some()) {
                "parents not in these results"
            } else {
                "no parent links"
            };
            format!("{counts} · {note}")
        } else {
            counts
        };
        let controls: &[(&str, &str)] = if tree {
            &[("Enter", "Fold"), ("v", "Flat")]
        } else if self.issue_flat && self.issue_tree.has_links() {
            &[("v", "Tree"), ("Space", "Mark"), ("l", "Launch")]
        } else {
            &[("Space", "Mark"), ("l", "Launch"), ("Tab", "Projects")]
        };
        border_legend(frame, area, &counts, controls);
    }
}

struct IssueColumns {
    key: usize,
    /// Issue type name; zero when narrow, in which case a glyph precedes the summary.
    kind: usize,
    status: usize,
    summary: usize,
    /// Whether any issue has a type, so a glyph cell is worth reserving.
    icons: bool,
}

impl IssueColumns {
    fn new(width: u16, icons: bool) -> Self {
        let width = usize::from(width);
        let key = (width / 8 + 3).clamp(5, 14);
        let status = if width >= 27 {
            (width / 5 + 2).clamp(9, 16)
        } else {
            0
        };
        let kind = if icons && width >= 90 { 12 } else { 0 };
        let summary = width.saturating_sub(5 + key + kind + status + usize::from(status > 0));
        Self {
            key,
            kind,
            status,
            summary,
            icons,
        }
    }

    fn icon_width(&self, remaining: usize) -> usize {
        if self.icons && self.kind == 0 && remaining >= 6 {
            2
        } else {
            0
        }
    }

    fn heading(&self, summary: &str) -> Line<'static> {
        let mut text = format!("    {} ", column("KEY", self.key));
        if self.kind > 0 {
            text.push_str(&format!("  {}", column("TYPE", self.kind - 2)));
        }
        if self.status > 0 {
            text.push_str(&format!("  {} ", column("STATUS", self.status - 2)));
        }
        let indent = " ".repeat(self.icon_width(self.summary));
        text.push_str(&fit_text(
            &format!("{indent}{}", summary.to_uppercase()),
            self.summary,
        ));
        Line::styled(text, theme().faint)
    }

    fn row(&self, issue: &Issue, marked: bool, prefix: Vec<Span<'static>>) -> Line<'static> {
        let t = theme();
        let kind = IssueKind::of(issue.issue_type.as_deref());
        let mut spans = vec![
            if marked {
                Span::styled("✓ ", t.ok)
            } else {
                Span::raw("  ")
            },
            Span::styled(
                format!("{} ", column(short_key(&issue.key), self.key)),
                t.muted,
            ),
        ];
        if self.kind > 0 {
            let name = issue.issue_type.as_deref().unwrap_or_default();
            spans.push(Span::styled(
                format!("{} {}", kind.icon(), column(name, self.kind - 2)),
                kind.style(t),
            ));
        }
        if self.status > 0 {
            let mut badge = status_badge(issue, self.status);
            badge.content.to_mut().push(' ');
            spans.push(badge);
        }
        let used: usize = prefix.iter().map(Span::width).sum();
        spans.extend(prefix);
        let remaining = self.summary.saturating_sub(used);
        let icon_width = self.icon_width(remaining);
        if icon_width > 0 {
            spans.push(Span::styled(format!("{} ", kind.icon()), kind.style(t)));
        }
        spans.push(Span::raw(fit_text(&issue.summary, remaining - icon_width)));
        Line::from(spans)
    }
}

/// Tree guides (`│ ├─ └─`) and a fold marker for branches.
fn tree_prefix(row: IssueRow, width: usize) -> Vec<Span<'static>> {
    let t = theme();
    // Always leave room for summary text; compress only the deepest indentation.
    if width < 8 {
        return Vec::new();
    }
    let marker = match row.branch {
        Branch::Expanded => "▾ ",
        Branch::Collapsed => "▸ ",
        Branch::Leaf => "  ",
    };
    if row.depth == 0 {
        return vec![Span::styled(marker, t.accent)];
    }
    let slots = ((width - 8) / 2).min(6);
    let mut rails = String::new();
    let levels: Vec<usize> = (1..row.depth).collect();
    let skipped = levels.len().saturating_sub(slots);
    if skipped > 0 && slots > 0 {
        rails.push_str("… ");
    }
    for &depth in levels
        .iter()
        .skip(skipped + usize::from(skipped > 0 && slots > 0))
    {
        let open = depth <= 64 && row.rails & (1 << (depth - 1)) != 0;
        rails.push_str(if open { "│ " } else { "  " });
    }
    rails.push_str(if row.last { "╰─" } else { "├─" });
    let marker = match row.branch {
        Branch::Leaf => "─ ",
        _ => marker,
    };
    vec![
        Span::styled(rails, t.faint),
        Span::styled(
            marker,
            if row.branch == Branch::Leaf {
                t.faint
            } else {
                t.accent
            },
        ),
    ]
}

fn dashboard_search(list: &SearchList, editing: bool) -> String {
    let matches = list
        .issue_matches
        .map(|n| {
            if n == 1 {
                " · 1 match".into()
            } else {
                format!(" · {n} matches")
            }
        })
        .unwrap_or_default();
    if editing {
        format!("/ Editing: {}{matches}", list.query)
    } else if list.query.is_empty() {
        "/ Search: off".into()
    } else {
        format!("/ Search: {}{matches}", list.query)
    }
}

fn chip_lines<const N: usize>(chips: [(&str, &str, bool); N], width: usize) -> Vec<Line<'static>> {
    let t = theme();
    let mut lines = Vec::new();
    let mut line = Line::default();
    for (key, label, active) in chips {
        let label = fit_text(label, width.saturating_sub(4));
        let chip_width = Span::raw(&label).width() + 4;
        if !line.spans.is_empty() {
            if line.width() + 1 + chip_width > width {
                lines.push(std::mem::take(&mut line));
            } else {
                line.push_span(" ");
            }
        }
        if active {
            line.push_span(Span::styled(format!(" {key} {label} "), t.pill));
        } else {
            line.extend([
                Span::styled(format!(" {key}"), t.key),
                Span::styled(format!(" {label} "), t.muted),
            ]);
        }
    }
    if !line.spans.is_empty() {
        lines.push(line);
    }
    lines
}

fn render_dashboard_line(frame: &mut Frame<'_>, area: &mut Rect, line: Line<'_>) {
    if !area.is_empty() {
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(area.x, area.y, area.width, 1),
        );
        area.y += 1;
        area.height -= 1;
    }
}

fn draw_dashboard_line(frame: &mut Frame<'_>, area: &mut Rect, text: String, style: Style) {
    let text = fit_text(&text, usize::from(area.width));
    render_dashboard_line(frame, area, Line::styled(text, style));
}

fn draw_dashboard_list(
    frame: &mut Frame<'_>,
    area: Rect,
    list: VisibleList<'_>,
    row: impl FnMut(usize) -> Line<'static>,
    empty: &str,
    error: bool,
) {
    if area.is_empty() {
        return;
    }
    if list.rows.is_empty() {
        draw_empty(frame, area, empty, error);
    } else {
        list.draw(frame, area, row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn app() -> App {
        let mut app = App {
            issue_pane: true,
            shortlist: BTreeSet::from(["APP".into()]),
            projects: vec![Project {
                key: "APP".into(),
                name: "Example".into(),
            }],
            issues: vec![
                Issue {
                    key: "APP-1".into(),
                    status: "In Progress".into(),
                    summary: "Alpha summary".into(),
                    parent: None,
                    issue_type: None,
                    category: None,
                    mine: None,
                },
                Issue {
                    key: "APP-123".into(),
                    status: "Open".into(),
                    summary: "Beta summary".into(),
                    parent: None,
                    issue_type: None,
                    category: None,
                    mine: None,
                },
            ]
            .into(),
            marked: BTreeSet::from(["APP-1".into()]),
            ..App::default()
        };
        app.rebuild_projects(None, None);
        app.rebuild_issue_rows(None, None);
        app
    }

    fn lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    fn large_app() -> App {
        let mut app = app();
        app.issues = Arc::new(
            (0..5_000)
                .map(|i| Issue {
                    key: format!("APP-{i}"),
                    status: "In Progress".into(),
                    summary: format!(
                        "Issue {i}: Fix the rendering of long Jira issue lists • example text"
                    ),
                    parent: None,
                    issue_type: None,
                    category: None,
                    mine: None,
                })
                .collect(),
        );
        app.rebuild_issue_rows(None, None);
        app
    }

    #[test]
    fn compact_dashboard_keeps_table_and_shortcuts_visible_when_scrolled() -> io::Result<()> {
        let mut app = large_app();
        app.issue_list.cursor.select(Some(4_999));
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        terminal.draw(|frame| app.draw_dashboard(frame, Some("Pi")))?;
        let screen = lines(&terminal);
        assert!(screen.iter().filter(|row| row.contains("Issue 49")).count() >= 15);
        let selected = screen
            .iter()
            .find(|row| row.contains("▌   APP-4999"))
            .unwrap();
        assert!(selected.contains("Fix the rend"), "{selected}");
        assert!(screen[23].contains("/ Search  Space Mark  l Launch  i Summary"));
        assert!(!screen.iter().any(|row| row.contains("Search: off")));
        Ok(())
    }

    #[test]
    #[ignore = "manual render timing"]
    fn time_large_issue_table() -> io::Result<()> {
        let mut app = large_app();
        for (width, height) in [(80, 24), (160, 50)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height))?;
            let start = Instant::now();
            for i in 0..30 {
                app.issue_list.cursor.select(Some(i * 121));
                terminal.draw(|frame| app.draw_dashboard(frame, Some("Pi")))?;
            }
            eprintln!("{width}x{height}: {:.2?}/frame", start.elapsed() / 30);
        }
        Ok(())
    }

    #[test]
    fn dashboard_aligns_columns_and_reports_hidden_marks() -> io::Result<()> {
        let mut app = app();
        app.issues_incomplete = true;
        app.mappings.insert(
            "APP".into(),
            ProjectConfig {
                repo: "/private/repo-marker".into(),
                worktrees: "/private/worktree-marker".into(),
                base: "private-base-marker".into(),
            },
        );
        app.issue_query.mine = true;
        app.issue_query.filter = IssueFilter::ActiveSprint;
        let mut terminal = Terminal::new(TestBackend::new(124, 24))?;
        terminal.draw(|frame| app.draw_projects(frame, frame.area()))?;
        let screen = lines(&terminal);
        let col = |row: &str, text: &str| Span::raw(row.split_once(text).unwrap().0).width();
        let heading = screen.iter().find(|row| row.contains("SUMMARY")).unwrap();
        let alpha = screen
            .iter()
            .find(|row| row.contains("Alpha summary"))
            .unwrap();
        let beta = screen
            .iter()
            .find(|row| row.contains("Beta summary"))
            .unwrap();
        assert_eq!(col(heading, "SUMMARY"), col(alpha, "Alpha summary"));
        assert_eq!(col(heading, "SUMMARY"), col(beta, "Beta summary"));
        assert_eq!(col(heading, "STATUS"), col(alpha, "In Progress"));
        assert_eq!(col(heading, "STATUS"), col(beta, "Open"));
        assert_eq!(col(heading, "KEY"), col(alpha, "APP-1"));
        assert_eq!(col(heading, "KEY") - 5, 31 + 1);
        assert!(
            screen
                .iter()
                .any(|row| row.contains(" f Active sprint   w Mine   c All statuses "))
        );
        assert!(screen.iter().any(|row| row.contains("✓ APP-1")));
        assert!(screen.iter().any(|row| row.contains("◐ In Progress")));

        app.start_search();
        app.search_input("Beta");
        app.apply_search();
        terminal.draw(|frame| app.draw_projects(frame, frame.area()))?;
        let screen = lines(&terminal);
        assert!(screen.iter().any(|row| row.contains("/ Search: Beta")));
        assert!(
            screen
                .iter()
                .any(|row| row.contains("1/2 shown partial · 1 marked (1 hidden)"))
        );
        assert!(screen.iter().any(|row| row.contains("● Repo mapped")));
        assert!(!screen.iter().any(|row| row.contains("private")));
        Ok(())
    }

    #[test]
    fn narrow_dashboard_shows_only_the_active_pane_and_keeps_draft_search() -> io::Result<()> {
        let mut app = app();
        app.issue_pane = false;
        let mut terminal = Terminal::new(TestBackend::new(42, 12))?;
        terminal.draw(|frame| app.draw_projects(frame, frame.area()))?;
        let screen = lines(&terminal).join("\n");
        assert!(screen.contains("Jira │ GitHub"));
        assert!(screen.contains("Tab: Issues"));
        assert!(!screen.contains("Issues ·"));
        assert!(!app.issues_visible);

        app.issue_pane = true;
        app.start_search();
        app.search_input("Beta");
        terminal.draw(|frame| app.draw_projects(frame, frame.area()))?;
        let screen = lines(&terminal).join("\n");
        assert!(screen.contains("Issues ·"));
        assert!(screen.contains("Tab: Projects"));
        assert!(screen.contains("/ Editing: Beta"));
        assert!(screen.contains("Beta summary"));
        assert!(!screen.contains("Alpha summary"));
        assert!(!screen.contains("Onboarded"));
        assert!(app.issues_visible);
        assert!(app.issue_list.query.is_empty());
        Ok(())
    }

    #[test]
    fn type_filter_keeps_matches_and_their_ancestors_for_context() {
        let issue = |key: &str, parent: Option<&str>, kind: &str| Issue {
            key: key.into(),
            summary: format!("{key} summary"),
            status: "To Do".into(),
            parent: parent.map(Into::into),
            issue_type: Some(kind.into()),
            category: None,
            mine: None,
        };
        let mut app = App {
            issues: Arc::new(vec![
                issue("APP-1", None, "Epic"),
                issue("APP-2", Some("APP-1"), "Story"),
                issue("APP-3", Some("APP-2"), "Subtask"),
                issue("APP-4", None, "Bug"),
            ]),
            ..app()
        };
        app.issue_tree = Arc::new(IssueTree::new(&app.issues));
        app.rebuild_issue_rows(None, None);
        let keys = |app: &App| -> Vec<(String, bool)> {
            app.issue_list
                .rows
                .iter()
                .zip(&app.issue_list.issue_rows)
                .map(|(&i, row)| (app.issues[i].key.clone(), row.context))
                .collect()
        };
        assert_eq!(keys(&app).len(), 4);
        // Epic first, then Story, then Bug, then Subtask, then back to all.
        app.cycle_issue_kind();
        assert_eq!(app.issue_kind.as_deref(), Some("Epic"));
        app.cycle_issue_kind();
        assert_eq!(app.issue_kind.as_deref(), Some("Story"));
        assert_eq!(
            keys(&app),
            [("APP-1".into(), true), ("APP-2".into(), false)],
            "the epic stays as dimmed context"
        );
        app.cycle_issue_kind();
        assert_eq!(app.issue_kind.as_deref(), Some("Bug"));
        assert_eq!(keys(&app), [("APP-4".into(), false)]);
        app.cycle_issue_kind();
        app.cycle_issue_kind();
        assert_eq!(app.issue_kind, None);
        assert_eq!(keys(&app).len(), 4);
    }

    #[test]
    fn issue_table_preserves_loading_empty_and_search_states() -> io::Result<()> {
        let mut app = app();
        let mut terminal = Terminal::new(TestBackend::new(80, 12))?;
        let mut screen = |app: &mut App| -> io::Result<String> {
            terminal.draw(|frame| app.draw_projects(frame, frame.area()))?;
            Ok(lines(&terminal).join("\n"))
        };
        app.reset_issues();
        assert!(screen(&mut app)?.contains("Loading issues…"));
        app.issues_due = None;
        assert!(screen(&mut app)?.contains("No issues found"));
        app.issue_query.status = IssueStatus::Done;
        assert!(screen(&mut app)?.contains("No matches · F Reset filters"));
        app.issues_error = Some("Jira unavailable".into());
        assert!(screen(&mut app)?.contains("Jira unavailable"));
        Ok(())
    }
}
