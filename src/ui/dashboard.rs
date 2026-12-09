use super::*;

const GLOBAL: &[(&str, &str)] = &[
    ("1 / 2 / 3", "Switch dashboard"),
    ("s", "Jira connection"),
    ("T", "Pick a colour theme"),
    ("r", "Refresh current view"),
    ("?", "Toggle this panel"),
    ("q", "Quit if no work is pending"),
    ("Q", "Quit immediately"),
];

const PROJECTS: &[(&str, &str)] = &[
    ("↑ / ↓", "Move selection"),
    ("Tab / ← →", "Switch panes"),
    ("/", "Search focused list"),
    ("Esc", "Clear search / notice"),
    ("[ / ]", "Jira / GitHub tab"),
    ("b", "Browse / Onboarded"),
    ("o", "Add or remove project"),
    ("m", "Map project repository"),
    ("f", "Cycle sprint / backlog"),
    ("w", "Toggle My issues"),
    ("c", "Cycle status"),
    ("t", "Cycle issue type"),
    ("F", "Reset filters"),
    ("Enter", "Expand or collapse issue branch"),
    ("v", "Switch between Tree and Flat"),
    ("Space", "Mark an issue"),
    ("l", "Launch marked / selected"),
    ("i", "Read selected issue summary"),
    ("a", "Cycle agent preset"),
];

const SESSIONS: &[(&str, &str)] = &[
    ("↑ / ↓", "Select a run"),
    ("PgUp / Dn", "Scroll run details"),
    ("Esc", "Dismiss notice"),
    ("Enter", "Focus Rex tab"),
    ("Ctrl+C", "Interrupt running agent"),
    ("x", "Close Rex tab"),
    ("a", "Cycle agent preset"),
    ("t", "Retry an ended run"),
    ("d", "Remove an ended run's worktree"),
    ("D", "Remove every finished worktree with nothing unmerged"),
];

const REX: &[(&str, &str)] = &[
    ("↑ / ↓", "Move selection"),
    ("Tab / ← →", "Switch panes"),
    ("Enter", "Focus selected tab / session"),
    ("x", "Request close"),
    ("y / n", "Confirm or decline close"),
    ("Esc", "Dismiss notice"),
];

impl App {
    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, engine: &Engine) {
        self.draw_dashboard(frame, self.agent(engine));
    }

    pub(super) fn draw_dashboard(&mut self, frame: &mut Frame<'_>, agent: Option<&str>) {
        let screen = frame.area();
        mouse::clear_hits();
        crate::theme::paint(frame, screen);
        if self.draw_splash(frame, agent) {
            return;
        }
        if let Some(editor) = &mut self.mapping_editor {
            editor.editable = screen.width >= 24 && screen.height >= 8;
        }
        self.setup_editable = screen.width >= 50 && screen.height >= 9;
        self.usable_screen = screen.width >= 24 && screen.height >= 8;
        if !self.usable_screen {
            let hint = if let Some(editor) = &self.mapping_editor {
                if editor.saving {
                    "Saving mapping…"
                } else {
                    "Resize · Esc Cancel"
                }
            } else if self.jira_setup.is_some()
                || self.search.is_some()
                || self.show_info
                || self.issue_preview.is_some()
            {
                "Resize · Esc Back"
            } else if self.confirmation.is_some() {
                "Resize · n Cancel"
            } else {
                "Resize · q Quit"
            };
            frame.render_widget(Paragraph::new(hint).style(theme().accent), screen);
            return;
        }

        let area = screen;
        let [nav, body, footer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .areas(area);
        self.draw_nav(frame, nav, agent.unwrap_or("None"));
        let modal = self.confirmation.is_some()
            || self.show_info
            || self.issue_preview.is_some()
            || self.jira_setup.is_some()
            || self.mapping_editor.is_some()
            || self.theme_picker.is_some();
        match self.page {
            Page::Projects => self.draw_projects(frame, body),
            Page::Jobs => self.draw_jobs(frame, body),
            Page::Rex => self.draw_rex(frame, body),
        }
        self.draw_footer(frame, footer);

        if modal {
            frame.buffer_mut().set_style(body, theme().backdrop);
        }
        if self.theme_picker.is_some() {
            self.draw_theme_picker(frame, area);
        } else if self.jira_setup.is_some() {
            self.draw_jira_dialog(frame, area);
        } else if let Some(editor) = &self.mapping_editor {
            let dialog = centered(area, 74, 18);
            editor
                .form
                .draw(frame, dialog, editor.error.as_deref(), editor.saving);
        } else if let Some(confirm) = &self.confirmation {
            let width = area.width.min(68);
            let lines = vec![Line::styled(clean(&confirm.prompt), theme().bold)];
            let height = wrap_lines(lines.clone(), usize::from(width.saturating_sub(4))).len() + 4;
            let dialog = centered(area, width, height.min(usize::from(area.height)) as u16);
            crate::theme::clear(frame, dialog);
            draw_scroller(
                frame,
                dialog,
                confirm.title,
                true,
                lines,
                &mut self.overlay_offset,
            );
            border_legend(
                frame,
                dialog,
                "Confirm action",
                &[("y", "Confirm"), ("Esc", "Cancel")],
            );
        } else if let Some(issue) = &self.issue_preview {
            let t = theme();
            let width = area.width.min(80);
            let title = format!(" {} · Issue summary ", clean(&issue.key));
            let kind = StatusKind::of(&issue.status, issue.category);
            let mut meta = Vec::new();
            if let Some(name) = &issue.issue_type {
                let issue_kind = IssueKind::of(Some(name));
                meta.extend([
                    Span::styled(
                        format!("{} {}", issue_kind.icon(), clean(name)),
                        issue_kind.style(t).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" · ", t.faint),
                ]);
            }
            meta.push(Span::styled(
                format!("{} {}", kind.icon(), clean(&issue.status)),
                kind.style(t).add_modifier(Modifier::BOLD),
            ));
            let mut lines = vec![Line::from(meta)];
            if let Some(parent) = &issue.parent {
                lines.push(Line::from(vec![
                    Span::styled("Parent ", t.muted),
                    Span::raw(clean(parent)),
                ]));
            }
            lines.push(Line::default());
            lines.push(Line::styled(clean(&issue.summary), t.bold));
            let height = (wrap_lines(lines.clone(), usize::from(width.saturating_sub(4))).len()
                + 2)
            .clamp(4, usize::from(area.height));
            let dialog = centered(area, width, height as u16);
            crate::theme::clear(frame, dialog);
            draw_scroller(frame, dialog, &title, true, lines, &mut self.overlay_offset);
            border_legend(frame, dialog, "", &[("↑/↓", "Scroll"), ("Esc", "Close")]);
        } else if self.show_info {
            let width = area.width.min(94);
            let lines = help_lines(self.page, self.notice.as_ref(), width.saturating_sub(4));
            let rows = wrap_lines(lines.clone(), usize::from(width.saturating_sub(4))).len();
            let height = (rows + 2).min(usize::from(area.height.saturating_sub(2)));
            let dialog = centered(area, width, height as u16);
            crate::theme::clear(frame, dialog);
            draw_scroller(
                frame,
                dialog,
                " Keyboard controls ",
                true,
                lines,
                &mut self.overlay_offset,
            );
            border_legend(frame, dialog, "", &[("↑/↓", "Scroll"), ("Esc", "Close")]);
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.splash.is_some()
            || self.pending_actions > 0
            || self.projects_loading
            || self.jira_connecting
            || self.jira_restoring
            || self.issues_pending.is_some()
    }

    fn draw_nav(&self, frame: &mut Frame<'_>, area: Rect, agent: &str) {
        let t = theme();
        let row = Rect { height: 1, ..area };
        let compact = area.width < 38;
        let mut left = vec![Span::raw(" "), Span::styled("◆ ", t.accent)];
        if area.width >= 50 {
            left.push(Span::styled("workgents", t.bold));
            left.push(Span::raw("   "));
        } else {
            left.push(Span::raw(" "));
        }
        for (page, digit, label) in [
            (
                Page::Projects,
                "1",
                if compact {
                    self.source.label()
                } else {
                    "Projects"
                },
            ),
            (Page::Jobs, "2", if compact { "Sess" } else { "Sessions" }),
            (Page::Rex, "3", "Rex"),
        ] {
            if self.page == page {
                left.push(Span::styled(format!(" {digit} {label} "), t.pill));
            } else {
                left.extend([
                    Span::raw(" "),
                    Span::styled(digit, t.key),
                    Span::styled(format!(" {label} "), t.muted),
                ]);
            }
            if !compact {
                left.push(Span::raw(" "));
            }
        }
        let left = Line::from(left);
        mouse::register_keys(row, &left, false);
        frame.render_widget(Paragraph::new(left.clone()), row);

        // Connection state, active agent, then global keys while they fit.
        let (dot, dot_style) = if self.jira_connecting || self.restoring() || self.projects_loading
        {
            (spinner().to_string(), t.warn)
        } else if self.projects.is_empty() {
            ("○".into(), t.muted)
        } else {
            ("●".into(), t.ok)
        };
        let waiting = self.snapshot.as_ref().map_or(0, |s| {
            s.agents.values().filter(|agent| agent.needs_you()).count()
        });
        // Clicking the badge opens Sessions, where the waiting runs are.
        let badge = if waiting > 0 {
            vec![
                Span::styled("2", t.key),
                Span::styled(
                    format!(" ⚑ {waiting} need you   "),
                    t.warn.add_modifier(Modifier::BOLD),
                ),
            ]
        } else {
            Vec::new()
        };
        let connection = vec![
            Span::styled(dot, dot_style),
            Span::styled(format!(" {}", self.source_label()), t.muted),
        ];
        let agent = vec![
            Span::styled("   agent ", t.faint),
            Span::styled(clean(agent), t.accent),
            Span::raw(" "),
        ];
        // `s` is Jira setup; on the GitHub tab, offer the way back to Jira instead.
        let (source_key, source_hint) = match self.source {
            Source::Jira => ("s", " Setup  "),
            Source::GitHub => ("[", " Jira  "),
        };
        let keys = vec![
            Span::styled(source_key, t.key),
            Span::styled(source_hint, t.muted),
            Span::styled("T", t.key),
            Span::styled(" Theme  ", t.muted),
            Span::styled("?", t.key),
            Span::styled(" Keys  ", t.muted),
            Span::styled("q", t.key),
            Span::styled(" Quit", t.muted),
            Span::styled("  │  ", t.faint),
        ];
        let room = usize::from(area.width).saturating_sub(left.width() + 3);
        let width = |spans: &[Span<'_>]| spans.iter().map(Span::width).sum::<usize>();
        // Fill by priority (waiting agents, the agent preset, the connection, then the
        // global keys), but lay out left to right as keys, badge, connection, agent.
        let parts = [keys, badge, connection, agent];
        let mut used = 0;
        let mut keep = [false; 4];
        for i in [1, 3, 2, 0] {
            let w = width(&parts[i]);
            if w > 0 && used + w <= room {
                used += w;
                keep[i] = true;
            }
        }
        let right = Line::from(
            parts
                .into_iter()
                .zip(keep)
                .filter(|(_, kept)| *kept)
                .flat_map(|(part, _)| part)
                .collect::<Vec<_>>(),
        );
        mouse::register_keys(row, &right, true);
        frame.render_widget(Paragraph::new(right.right_aligned()), row);
    }

    fn draw_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let t = theme();
        let [feedback, keys] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
        let pad = |row: Rect| Rect::new(row.x + 1, row.y, row.width.saturating_sub(2), 1);
        let (feedback, keys) = (pad(feedback), pad(keys));
        let legend = self.footer(keys.width);
        mouse::register_keys(keys, &legend, false);
        frame.render_widget(Paragraph::new(legend), keys);
        if let Some(search) = &self.search {
            let (name, total) = if search.issues {
                ("Issues", self.issues.len())
            } else {
                (
                    "Projects",
                    self.projects
                        .iter()
                        .filter(|p| self.project_in_scope(p))
                        .count(),
                )
            };
            draw_search_bar(frame, feedback, &search.draft, total, Some(name));
        } else {
            let width = usize::from(feedback.width);
            let busy = self.busy();
            let (tag, tag_style, message, style) = match &self.notice {
                Some((true, text)) => (" ERR ".to_owned(), t.err_pill, text.as_str(), t.err),
                Some((false, text)) if busy => {
                    (spinner().to_string(), t.warn, text.as_str(), t.text)
                }
                Some((false, text)) => ("●".into(), t.info, text.as_str(), t.text),
                None if busy => (spinner().to_string(), t.warn, "Working…", t.muted),
                None => ("●".into(), t.faint, "Ready", t.muted),
            };
            let tag_width = Span::raw(&tag).width() + 1;
            let line = Line::from(vec![
                Span::styled(tag, tag_style),
                Span::raw(" "),
                Span::styled(fit_text(message, width.saturating_sub(tag_width)), style),
            ]);
            frame.render_widget(Paragraph::new(line), feedback);
        }
    }

    fn draw_jira_dialog(&self, frame: &mut Frame<'_>, area: Rect) {
        let Some(setup) = &self.jira_setup else {
            return;
        };
        let pending = if let Some(browser) = &self.jira_browser {
            Some(if browser.0.load(Ordering::Relaxed) {
                "Canceling sign-in…"
            } else {
                "Finish sign-in in your browser · Esc cancels"
            })
        } else {
            self.jira_connecting
                .then_some("Connecting… Q quits Workgents")
        };
        if !self.setup_editable {
            let small = centered(area, 54, 5);
            crate::theme::clear(frame, small);
            frame.render_widget(
                Paragraph::new(pending.unwrap_or("Resize to edit · Esc cancel"))
                    .block(dialog(" Jira connection "))
                    .wrap(Wrap { trim: true }),
                small,
            );
            return;
        }
        let feedback_height = self
            .jira_setup_error
            .as_ref()
            .map_or(0, |_| if area.height >= 14 { 3 } else { 1 });
        let dialog = centered(area, 80, 12 + feedback_height);
        crate::theme::clear(frame, dialog);
        let [form, feedback] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(feedback_height)])
                .areas(dialog);
        setup.draw(frame, form, pending, self.can_forget_oauth());
        if let Some(error) = &self.jira_setup_error {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" ERR ", theme().err_pill),
                    Span::styled(format!(" {}", clean(error)), theme().err),
                ]))
                .wrap(Wrap { trim: true }),
                feedback,
            );
        }
    }

    pub(super) fn footer(&self, width: u16) -> Line<'static> {
        let mut choices = Vec::new();
        let actions: &[(&str, &str)] = if self.theme_picker.is_some() {
            &[("↑/↓", "Preview"), ("Enter", "Save"), ("Esc", "Cancel")]
        } else if let Some(editor) = &self.mapping_editor {
            if editor.saving {
                &[("", "Saving mapping…")]
            } else {
                &[
                    ("Enter", "Save"),
                    ("Tab", "Field"),
                    ("→", "Complete"),
                    ("Esc", "Back"),
                ]
            }
        } else if self.jira_setup.is_some() {
            &[("Enter", "Connect"), ("Tab", "Field"), ("Esc", "Back")]
        } else if self.search.is_some() {
            &[
                ("Enter", "Apply"),
                ("Esc", "Cancel"),
                ("↑/↓", "Select"),
                ("Ctrl+U", "Clear"),
            ]
        } else if self.confirmation.is_some() {
            &[("y", "Confirm"), ("n/Esc", "Cancel")]
        } else if self.show_info || self.issue_preview.is_some() {
            &[("Esc", "Back"), ("↑/↓", "Scroll")]
        } else {
            match self.page {
                Page::Projects if self.projects.is_empty() && self.source == Source::GitHub => {
                    &[("[", "Jira"), ("r", "Retry"), ("?", "Keys"), ("q", "Quit")]
                }
                Page::Projects if self.projects.is_empty() => &[
                    ("s", "Jira setup"),
                    ("]", "GitHub"),
                    ("r", "Refresh"),
                    ("?", "Keys"),
                    ("q", "Quit"),
                ],
                Page::Projects if self.issue_pane => &[
                    ("/", "Search"),
                    ("Space", "Mark"),
                    ("l", "Launch"),
                    ("i", "Summary"),
                    ("Tab", "Projects"),
                    ("?", "Keys"),
                ],
                Page::Projects => &[
                    match self.source {
                        Source::Jira => ("]", "GitHub"),
                        Source::GitHub => ("[", "Jira"),
                    },
                    (
                        "b",
                        if self.browse_projects {
                            "Onboarded"
                        } else {
                            "Browse"
                        },
                    ),
                    (
                        "o",
                        if self
                            .project()
                            .is_some_and(|p| self.shortlist.contains(&p.key))
                        {
                            "Remove"
                        } else {
                            "Onboard"
                        },
                    ),
                    ("/", "Search"),
                    ("m", "Map repo"),
                    ("Tab", "Issues"),
                    ("?", "Keys"),
                ],
                Page::Jobs => {
                    if let Some((snapshot, run)) = self
                        .snapshot
                        .as_ref()
                        .and_then(|s| Some((s, s.runs.get(self.job_cursor.selected()?)?)))
                    {
                        if run.state != RunState::Closed
                            && run.window_id.is_some()
                            && snapshot.rex_error.is_none()
                            && snapshot
                                .sessions
                                .iter()
                                .any(|s| run.session_id.as_deref() == Some(&s.session_id))
                        {
                            choices.extend([("Enter", "Focus"), ("x", "Close tab")]);
                        }
                        if run.state == RunState::Running {
                            choices.push(("Ctrl+C", "Interrupt"));
                        }
                        if !run.state.is_active() {
                            choices.push(("t", "Retry"));
                            if run.cleaned_at.is_none() {
                                choices.push(("d", "Clean up"));
                            }
                        }
                        if !self.disposable_runs().is_empty() {
                            choices.push(("D", "Clean all"));
                        }
                    }
                    choices.extend([("↑/↓", "Move"), ("?", "Keys")]);
                    &choices
                }
                Page::Rex => {
                    if self.session_id().is_some()
                        && (!self.window_pane || self.window_cursor.selected().is_some())
                    {
                        choices.extend([
                            ("Enter", "Focus"),
                            (
                                "x",
                                if self.window_pane {
                                    "Close tab"
                                } else {
                                    "Close session"
                                },
                            ),
                        ]);
                    }
                    choices.extend([("Tab", "Pane"), ("r", "Refresh"), ("?", "Keys")]);
                    &choices
                }
            }
        };
        key_legend(width, actions)
    }
}

pub(super) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn help_lines(page: Page, notice: Option<&(bool, String)>, width: u16) -> Vec<Line<'static>> {
    let (section, commands) = match page {
        Page::Projects => ("PROJECTS", PROJECTS),
        Page::Jobs => ("SESSIONS", SESSIONS),
        Page::Rex => ("REX", REX),
    };
    let t = theme();
    let mut lines = vec![Line::styled(" GLOBAL ", t.heading)];
    lines.extend(command_rows(GLOBAL, width));
    lines.extend([
        Line::default(),
        Line::styled(format!(" {section} "), t.heading),
    ]);
    lines.extend(command_rows(commands, width));
    if let Some((is_error, text)) = notice {
        lines.extend([
            Line::default(),
            Line::styled(
                if *is_error {
                    " LAST ERROR "
                } else {
                    " LAST NOTICE "
                },
                if *is_error { t.err_pill } else { t.heading },
            ),
        ]);
        lines.push(Line::styled(
            clean(text),
            if *is_error { t.err } else { t.text },
        ));
    }
    lines
}

fn command_rows<'a>(
    commands: &'a [(&str, &str)],
    width: u16,
) -> impl Iterator<Item = Line<'static>> + 'a {
    let cols = if width >= 76 { 2 } else { 1 };
    let cell = usize::from(width) / cols;
    commands.chunks(cols).map(move |chunk| {
        let mut spans = Vec::new();
        for &(key, description) in chunk {
            let key_space = if cell >= 27 { 12 } else { 10 };
            let key = column(key, key_space);
            let description = if cols > 1 {
                column(description, cell.saturating_sub(key_space + 1))
            } else {
                description.to_owned()
            };
            spans.extend([
                Span::raw(" "),
                Span::styled(key, theme().key),
                Span::raw(description),
            ]);
        }
        Line::from(spans)
    })
}
