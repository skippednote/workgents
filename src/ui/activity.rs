use super::*;
use crate::engine::{AgentState, AgentStatus, GitProgress, Run};

const HOURS: usize = 24;
const SPARK: [char; 9] = ['·', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

#[derive(Default)]
pub(super) struct Activity {
    starts: [usize; HOURS],
    active: usize,
    ended: usize,
    zero: usize,
    nonzero: usize,
    no_code: usize,
    /// Agents waiting on the user, from the latest snapshot.
    pub(super) waiting: usize,
}

impl Activity {
    fn from_runs(runs: &[Run], now: DateTime<Utc>) -> Self {
        let mut activity = Self::default();
        for run in runs {
            let age = now.signed_duration_since(run.started_at);
            if age >= chrono::TimeDelta::zero() {
                let hour = age.num_hours() as usize;
                if hour < HOURS {
                    activity.starts[HOURS - 1 - hour] += 1;
                }
            }
            if run.state.is_active() {
                activity.active += 1;
            } else {
                activity.ended += 1;
                match run.exit_code {
                    Some(0) => activity.zero += 1,
                    Some(_) => activity.nonzero += 1,
                    None => activity.no_code += 1,
                }
            }
        }
        activity
    }

    fn counts(&self, full: bool) -> Line<'static> {
        let t = theme();
        let sep = || Span::styled(" · ", t.faint);
        let mut spans = Vec::new();
        if self.waiting > 0 {
            spans.extend([
                Span::styled(
                    format!("⚑ {} need you", self.waiting),
                    t.warn.add_modifier(Modifier::BOLD),
                ),
                sep(),
            ]);
        }
        spans.extend([
            Span::styled("● ", if self.active > 0 { t.info } else { t.faint }),
            Span::styled(format!("{} active", self.active), t.text),
            sep(),
            Span::styled(format!("{} ended", self.ended), t.muted),
        ]);
        if full {
            spans.extend([
                sep(),
                Span::styled("✓ ", t.ok),
                Span::styled(format!("Exit 0: {}", self.zero), t.muted),
                sep(),
                Span::styled("✗ ", t.err),
                Span::styled(format!("Exit ≠0: {}", self.nonzero), t.muted),
                sep(),
                Span::styled(format!("No code: {}", self.no_code), t.muted),
            ]);
        }
        Line::from(spans)
    }

    fn chart(&self, rows: usize, columns_per_hour: usize) -> Vec<Line<'static>> {
        let peak = self.starts.iter().copied().max().unwrap_or(0);
        let t = theme();
        if peak == 0 {
            return vec![Line::styled("No run starts in the last 24h", t.muted)];
        }
        // A common count scale for every column; keep sparse activity comparable at 0–8/h.
        let scale = peak.div_ceil(8) * 8;
        let mut lines = Vec::new();
        for row in (0..rows).rev() {
            let mut spans: Vec<Span<'static>> = self
                .starts
                .iter()
                .map(|count| {
                    let steps = (count * rows * 8).div_ceil(scale);
                    let level = steps.saturating_sub(row * 8).min(8);
                    let (bar, style) = match level {
                        0 if row == 0 => ('▁', t.faint),
                        0 => (' ', t.faint),
                        level => (SPARK[level], t.accent),
                    };
                    Span::styled(
                        std::iter::repeat_n(bar, columns_per_hour).collect::<String>(),
                        style,
                    )
                })
                .collect();
            spans.push(Span::styled(
                if row == rows - 1 {
                    format!("  Scale 0–{scale}/h · Peak {peak}")
                } else {
                    String::new()
                },
                t.muted,
            ));
            lines.push(Line::from(spans));
        }
        if rows > 1 {
            let width = HOURS * columns_per_hour;
            lines.push(Line::styled(
                format!("−24h {} now", "─".repeat(width - 9)),
                t.faint,
            ));
        }
        lines
    }
}

fn top(area: Rect, height: u16) -> (Rect, Rect) {
    let height = area.height.min(height);
    (
        Rect { height, ..area },
        Rect::new(area.x, area.y + height, area.width, area.height - height),
    )
}

fn rows_height(rows: usize) -> u16 {
    u16::try_from(rows).unwrap_or(u16::MAX)
}

fn duration(run: &Run, now: DateTime<Utc>) -> String {
    run.ended_at
        .or_else(|| run.state.is_active().then_some(now))
        .map_or_else(
            || "—".into(),
            |end| {
                format_duration(
                    end.signed_duration_since(run.started_at)
                        .num_seconds()
                        .max(0),
                )
            },
        )
}

fn heading(title: &'static str) -> Line<'static> {
    Line::styled(title, theme().title)
}

/// Icon and colour for a run's lifecycle state and exit code.
fn run_badge(run: &Run) -> (&'static str, Style) {
    let t = theme();
    match (run.state, run.exit_code) {
        (RunState::Running, _) => ("●", t.info),
        (state, _) if state.is_active() => ("◌", t.warn),
        (_, Some(0)) => ("✓", t.ok),
        (_, Some(_)) => ("✗", t.err),
        (RunState::Closed, None) => ("○", t.muted),
        (_, None) => ("◇", t.muted),
    }
}

fn rex_guidance(run: &Run, snapshot: &Snapshot) -> &'static str {
    match (&run.session_id, &run.window_id) {
        (Some(_), Some(_)) if run.state == RunState::Closed => "Tab closed · t Retry",
        (Some(_), Some(_)) if snapshot.rex_error.is_some() => "Rex check failed · r Refresh",
        (Some(id), Some(_)) if snapshot.sessions.iter().any(|s| &s.session_id == id) => {
            "Session listed · Enter Focus · x Close tab"
        }
        (Some(_), Some(_)) => "Session not listed · r Refresh",
        _ => "No Rex tab recorded",
    }
}

/// An inspector row with its label padded so values line up.
fn detail(label: &str, value: Span<'static>) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<10}"), theme().muted),
        value,
    ])
}

fn detail_spans(label: &str, value: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = vec![Span::styled(format!("{label:<10}"), theme().muted)];
    spans.extend(value);
    Line::from(spans)
}

/// Icon, label and style for what an agent reported about itself.
pub(super) fn agent_badge(status: &AgentStatus) -> (String, &'static str, Style) {
    let t = theme();
    match status.state {
        AgentState::Working => (spinner().to_string(), "WORKING", t.info),
        AgentState::Blocked => ("⚑".into(), "NEEDS YOU", t.warn.add_modifier(Modifier::BOLD)),
        AgentState::Idle => ("◌".into(), "WAITING", t.warn),
        AgentState::Done => ("✓".into(), "DONE", t.ok),
        AgentState::Error => ("✗".into(), "ERROR", t.err),
    }
}

/// `↑3 ✎2`: commits ahead and uncommitted paths; `clean` when nothing would be lost.
fn git_summary(git: &GitProgress) -> (String, Style) {
    let t = theme();
    if git.disposable() {
        return ("clean".into(), t.faint);
    }
    let mut text = String::new();
    if git.ahead > 0 {
        text.push_str(&format!("↑{}", git.ahead));
    }
    if git.dirty > 0 {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&format!("✎{}", git.dirty));
    }
    (text, if git.dirty > 0 { t.warn } else { t.info })
}

fn inspector(run: &Run, snapshot: &Snapshot, now: DateTime<Utc>) -> Vec<Line<'static>> {
    let t = theme();
    let text = |value: &str| Span::raw(clean(value));
    let (icon, style) = run_badge(run);
    let exit = run
        .exit_code
        .map_or_else(|| "—".into(), |code| code.to_string());
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!("{icon} {}", run.state.label()),
                style.add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  exit ", t.faint),
            Span::raw(exit),
        ]),
        detail(
            "Ticket",
            Span::styled(
                clean(&if github::valid_repo(&run.project) {
                    run.ticket.clone()
                } else {
                    format!("{} / {}", run.ticket, run.project)
                }),
                t.accent,
            ),
        ),
        detail("Agent", text(&run.agent)),
    ];
    if let Some(status) = snapshot.agents.get(&run.id) {
        let (icon, label, style) = agent_badge(status);
        let mut state = vec![Span::styled(format!("{icon} {label}"), style)];
        if let Some(kind) = &status.kind {
            state.push(Span::styled(format!("  ·  {kind}"), t.muted));
        }
        lines.push(detail_spans("Now", state));
        if let Some(msg) = &status.msg {
            lines.push(detail("Says", Span::styled(clean(msg), t.text)));
        }
    }
    lines.extend([
        Line::default(),
        heading("WORKTREE"),
        detail(
            "Path",
            match run.cleaned_at {
                Some(at) => Span::styled(
                    format!(
                        "{} (removed {})",
                        clean(&run.path.to_string_lossy()),
                        at.format("%d %b %H:%M")
                    ),
                    t.faint,
                ),
                None => text(&run.path.to_string_lossy()),
            },
        ),
        detail("Branch", text(&run.branch)),
    ]);
    if let Some(git) = snapshot.git.get(&run.id) {
        let commits = if git.ahead == 0 {
            Span::styled("none ahead of the base", t.faint)
        } else {
            Span::styled(
                format!(
                    "{} ahead{}",
                    git.ahead,
                    if git.behind > 0 {
                        format!(", {} behind the base", git.behind)
                    } else {
                        " of the base".into()
                    }
                ),
                t.info,
            )
        };
        lines.push(detail("Commits", commits));
        if git.files > 0 {
            lines.push(detail_spans(
                "Changes",
                vec![
                    Span::styled(format!("+{}", git.insertions), t.ok),
                    Span::raw(" "),
                    Span::styled(format!("−{}", git.deletions), t.err),
                    Span::styled(
                        format!(
                            " in {} file{}",
                            git.files,
                            if git.files == 1 { "" } else { "s" }
                        ),
                        t.muted,
                    ),
                ],
            ));
        }
        lines.push(detail(
            "Local",
            if git.dirty > 0 {
                Span::styled(
                    format!(
                        "{} uncommitted change{}",
                        git.dirty,
                        if git.dirty == 1 { "" } else { "s" }
                    ),
                    t.warn,
                )
            } else {
                Span::styled("clean", t.ok)
            },
        ));
        if git.disposable() && !run.state.is_active() {
            lines.push(detail(
                "",
                Span::styled("Nothing to lose · d removes it", t.faint),
            ));
        }
    }
    lines.extend([
        Line::default(),
        heading("TIMING"),
        detail("Started", text(&timestamp(&run.started_at))),
        detail(
            "Ended",
            text(&run.ended_at.as_ref().map_or_else(|| "—".into(), timestamp)),
        ),
        detail("Duration", text(&duration(run, now))),
        Line::default(),
        heading("REX"),
        detail("Tab", Span::styled(rex_guidance(run, snapshot), t.muted)),
    ]);
    if let Some(note) = &run.note {
        lines.push(detail("Note", text(note)));
    }
    lines
}

fn history_row(
    run: Option<&Run>,
    width: u16,
    now: DateTime<Utc>,
    (agent, git): (Option<&AgentStatus>, Option<&GitProgress>),
) -> Line<'static> {
    let t = theme();
    // Cell budget after the border and the list's selection marker.
    let width = usize::from(width.saturating_sub(4));
    let cleaned = run.is_some_and(|r| r.cleaned_at.is_some());
    // While the agent reports its own state, that says more than the process state.
    let reported = agent.filter(|_| !cleaned).map(agent_badge);
    let state = match (run, &reported) {
        (None, _) => "STATE",
        (Some(_), _) if cleaned => "CLEANED",
        (Some(_), Some((_, label, _))) => label,
        (Some(r), None) => r.state.label(),
    };
    let ticket = run.map_or("TICKET", |r| ticket_label(&r.ticket));
    let (icon, state_style) = if cleaned {
        ("⊖".to_owned(), t.faint)
    } else if let Some((icon, _, style)) = &reported {
        (icon.clone(), *style)
    } else {
        let (icon, style) = run.map_or((" ", t.faint), run_badge);
        (icon.to_owned(), style)
    };
    let base = if run.is_none() { t.faint } else { t.text };
    let pick = |style: Style| if run.is_some() { style } else { base };
    if width < 15 {
        return Line::from(vec![
            Span::styled(format!("{icon} "), state_style),
            Span::styled(
                fit_text(&format!("{ticket} {state}"), width.saturating_sub(2)),
                base,
            ),
        ]);
    }
    // Fixed columns, added while they fit; spare width stays at the end of the row.
    let mut rest = width - 2;
    let ticket_width = rest.saturating_sub(9).clamp(6, 13);
    rest -= ticket_width.min(rest);
    let mut spans = vec![
        Span::styled(format!("{icon} "), state_style),
        Span::styled(column(ticket, ticket_width), pick(t.accent)),
    ];
    let mut add = |text: String, style: Style, rest: &mut usize| {
        let cell = Span::raw(&text).width();
        if cell <= *rest {
            *rest -= cell;
            spans.push(Span::styled(text, style));
        }
    };
    add(
        format!(" {}", column(state, 9)),
        pick(state_style),
        &mut rest,
    );
    let (changes, changes_style) = match (run, git) {
        (None, _) => ("GIT".to_owned(), base),
        (Some(_), Some(git)) => git_summary(git),
        (Some(_), None) => ("—".to_owned(), t.faint),
    };
    add(
        format!(" {}", column(&changes, 7)),
        changes_style,
        &mut rest,
    );
    add(
        format!(" {}", column(run.map_or("AGENT", |r| &r.agent), 8)),
        base,
        &mut rest,
    );
    add(
        format!(
            " {}",
            run.map_or_else(
                || column("START UTC", 11),
                |r| column(&r.started_at.format("%d %H:%M").to_string(), 11),
            )
        ),
        pick(t.muted),
        &mut rest,
    );
    add(
        format!(
            " {}",
            column(&run.map_or_else(|| "TIME".into(), |r| duration(r, now)), 8)
        ),
        pick(t.muted),
        &mut rest,
    );
    add(
        format!(
            " {}",
            run.map_or_else(|| "RUN".into(), |r| format!("#{}", r.id))
        ),
        pick(t.faint),
        &mut rest,
    );
    Line::from(spans)
}

fn table(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    focus: bool,
    contents: (Line<'_>, usize, impl FnMut(usize) -> Line<'static>),
    (cursor, id): (&mut ListState, ListId),
    (empty, error): (&str, bool),
) {
    if area.is_empty() {
        return;
    }
    let (header, len, row) = contents;
    let block = panel(title, focus);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if len == 0 {
        draw_empty(frame, inner, empty, error);
    } else if !inner.is_empty() {
        // At the smallest heights, keep the selection visible instead of just its header.
        let inner = if inner.height >= 2 && inner.width >= 7 {
            let (head, rest) = top(inner, 1);
            let header_area = Rect::new(head.x + 2, head.y, head.width - 2, head.height);
            frame.render_widget(Paragraph::new(header).style(theme().faint), header_area);
            rest
        } else {
            inner
        };
        VisibleList::new(inner, len, cursor, focus)
            .clickable(id)
            .draw(frame, inner, row);
    }
}

fn render_telemetry(frame: &mut Frame<'_>, area: Rect, activity: Option<&Activity>) -> Rect {
    if area.width < 100 || area.height < 26 {
        let (body, status) = status_row(area, true);
        if let Some(status) = status {
            let counts = activity.map_or_else(
                || Line::styled(format!("{} Loading runs…", spinner()), theme().muted),
                |a| a.counts(area.width >= 38),
            );
            frame.render_widget(Paragraph::new(counts), status);
        }
        return body;
    }
    let (summary, body) = top(area, 6);
    let chart = |columns| {
        activity.map_or_else(
            || vec![Line::styled("Awaiting run history…", theme().muted)],
            |a| a.chart(3, columns),
        )
    };
    let counts = activity.map_or_else(
        || Line::styled("Loading runs…", theme().muted),
        |a| a.counts(true),
    );
    {
        let [trend, _, outcomes] = Layout::horizontal([
            Constraint::Percentage(62),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(summary);
        frame.render_widget(
            // Stretch the hours across the panel, leaving room for the scale label.
            Paragraph::new(chart(
                (usize::from(trend.width.saturating_sub(2)).saturating_sub(26) / HOURS).max(1),
            ))
            .block(panel(" Run starts · Last 24h ", false)),
            trend,
        );
        let totals = activity.map_or_else(
            || vec![counts],
            |a| {
                let t = theme();
                let stat = |icon: &str, style: Style, label: &str, value: usize| {
                    Line::from(vec![
                        Span::styled(format!("{icon} "), style),
                        Span::styled(format!("{label:<9}"), t.muted),
                        Span::styled(value.to_string(), t.bold),
                    ])
                };
                let mut totals = Vec::new();
                if a.waiting > 0 {
                    totals.push(Line::from(vec![
                        Span::styled("⚑ ", t.warn),
                        Span::styled(
                            format!("{} need you", a.waiting),
                            t.warn.add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
                totals.extend([
                    stat("●", t.info, "Active", a.active),
                    stat("○", t.muted, "Ended", a.ended),
                    Line::from(vec![
                        Span::styled("✓ ", t.ok),
                        Span::styled(format!("Exit 0: {}", a.zero), t.muted),
                        Span::styled(" · ", t.faint),
                        Span::styled("✗ ", t.err),
                        Span::styled(format!("Exit ≠0: {}", a.nonzero), t.muted),
                        Span::styled(" · ", t.faint),
                        Span::styled(format!("No code: {}", a.no_code), t.muted),
                    ]),
                ]);
                totals
            },
        );
        frame.render_widget(
            Paragraph::new(totals).block(panel(" Run totals · All history ", false)),
            outcomes,
        );
    }
    body
}

impl App {
    pub(super) fn draw_jobs(&mut self, frame: &mut Frame<'_>, body: Rect) {
        let now = Utc::now();
        let runs = self
            .snapshot
            .as_ref()
            .map_or(&[][..], |s| s.runs.as_slice());
        let minute = now.timestamp().div_euclid(60);
        if self.snapshot.is_some()
            && self
                .activity
                .as_ref()
                .is_none_or(|(cached, _)| *cached != minute)
        {
            self.activity = Some((minute, Activity::from_runs(runs, now)));
        }
        // Agent states change far more often than the per-minute activity cache.
        let waiting = self.snapshot.as_ref().map_or(0, |s| {
            s.agents.values().filter(|agent| agent.needs_you()).count()
        });
        if let Some((_, activity)) = &mut self.activity {
            activity.waiting = waiting;
        }
        let activity = self
            .snapshot
            .as_ref()
            .and(self.activity.as_ref())
            .map(|(_, activity)| activity);
        let body = render_telemetry(frame, body, activity);
        let (mut list, mut detail) = if body.width < 54 && body.height < 6 {
            let [list, detail] =
                Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
                    .areas(body);
            (list, detail)
        } else {
            panes(body, false, if body.width >= 100 { 50 } else { 46 })
        };
        let selected = self.job_cursor.selected().and_then(|i| runs.get(i));
        let (title, lines) = match (selected, &self.snapshot) {
            (Some(run), Some(snapshot)) => (
                format!(" Run #{} · Inspector ", run.id),
                inspector(run, snapshot, now),
            ),
            _ if runs.is_empty() && self.snapshot.is_some() => (
                " Run inspector ".into(),
                vec![
                    Line::styled("Nothing has run yet.", theme().bold),
                    Line::styled("Mark issues in 1 Projects with Space,", theme().muted),
                    Line::styled("then press l to launch an agent.", theme().muted),
                ],
            ),
            _ => (
                " Run inspector ".into(),
                vec![Line::styled("Select a run", theme().muted)],
            ),
        };
        let lines = wrap_lines(lines, usize::from(detail.width.saturating_sub(2)));
        // Side by side, both panels fill the height; stacked, a short table gives its
        // spare rows to the inspector.
        if body.width < 54 && body.height >= 6 {
            list.height = list
                .height
                .min(rows_height(runs.len().max(1)).saturating_add(3));
            detail.y = list.bottom();
            detail.height = body.bottom() - detail.y;
        }
        table(
            frame,
            list,
            " Run history ",
            true,
            (
                history_row(None, list.width, now, (None, None)),
                runs.len(),
                |i| {
                    let run = &runs[i];
                    let snapshot = self.snapshot.as_ref();
                    history_row(
                        Some(run),
                        list.width,
                        now,
                        (
                            snapshot.and_then(|s| s.agents.get(&run.id)),
                            snapshot.and_then(|s| s.git.get(&run.id)),
                        ),
                    )
                },
            ),
            (&mut self.job_cursor, ListId::Runs),
            (
                if self.snapshot.is_none() {
                    "Loading runs…"
                } else {
                    "No runs yet"
                },
                false,
            ),
        );
        border_legend(
            frame,
            list,
            &activity.map_or_else(String::new, |_| format!("{} tracked", runs.len())),
            &[("↑/↓", "Move")],
        );

        let title = fit_text(&title, usize::from(detail.width.saturating_sub(2)));
        let block = panel(&title, false);
        let visible = usize::from(block.inner(detail).height);
        self.detail_page = visible.saturating_sub(1).max(1);
        self.detail_offset = self.detail_offset.min(lines.len().saturating_sub(visible));
        let scrolls = lines.len() > visible;
        frame.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(self.detail_offset)
                    .take(visible)
                    .collect::<Vec<_>>(),
            )
            .block(block),
            detail,
        );
        if scrolls {
            border_legend(frame, detail, "", &[("PgUp/PgDn", "Scroll")]);
        }
    }

    pub(super) fn draw_rex(&mut self, frame: &mut Frame<'_>, body: Rect) {
        let snapshot = self.snapshot.as_ref();
        let sessions = snapshot.map_or(&[][..], |s| s.sessions.as_slice());
        let rex_error = snapshot.and_then(|s| s.rex_error.as_deref());
        let selected = self.session_cursor.selected().and_then(|i| sessions.get(i));
        let loading = selected.is_some_and(|s| {
            self.windows_pending.as_deref() == Some(s.session_id.as_str())
                || self.windows_due <= Instant::now() + SELECTION_DELAY
        });
        let tab_status = match (
            selected,
            self.windows_error.is_some(),
            loading,
            self.windows.len(),
        ) {
            (None, _, _, _) => "Select a Rex session".into(),
            (_, true, _, 0) => "Tabs check failed".into(),
            (_, true, _, count) => format!("{count} cached tabs · Check failed"),
            (_, false, true, 0) => "Loading tabs…".into(),
            (_, false, true, count) => format!("{count} tracked tabs · Refreshing"),
            (_, false, false, count) => format!("{count} tracked tabs in selection"),
        };
        let summary = match (snapshot, rex_error) {
            (None, _) => "Loading Rex…".into(),
            (_, Some(error)) => format!("{} listed · Rex: {}", sessions.len(), clean(error)),
            _ => format!("{} tracked sessions · {tab_status}", sessions.len()),
        };
        let (body, status) = status_row(body, rex_error.is_some() || body.height >= 7);
        if let Some(status) = status {
            let t = theme();
            let (icon, style) = match (snapshot, rex_error) {
                (None, _) => (spinner().to_string(), t.warn),
                (_, Some(_)) => ("✗".into(), t.err),
                _ if sessions.is_empty() => ("○".into(), t.muted),
                _ => ("●".into(), t.ok),
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(format!("{icon} "), style),
                    Span::styled(
                        fit_text(&summary, usize::from(status.width.saturating_sub(2))),
                        if rex_error.is_some() { t.err } else { t.muted },
                    ),
                ])),
                status,
            );
        }
        let (mut session_area, mut tab_area) = panes(body, self.window_pane, 40);
        // Side by side, both panes fill the height; stacked, a short session list gives its
        // spare rows to the tabs.
        if !session_area.is_empty() && !tab_area.is_empty() && body.width < 54 {
            session_area.height = session_area
                .height
                .min(rows_height(sessions.len().max(1)).saturating_add(3));
            tab_area.y = session_area.bottom();
            tab_area.height = body.bottom() - tab_area.y;
        }
        let (tabs, status) = status_row(
            tab_area,
            self.windows_error.is_some() && !self.windows.is_empty(),
        );
        if let (Some(status), Some(error)) = (status, &self.windows_error) {
            frame.render_widget(
                Paragraph::new(fit_text(
                    &format!("✗ Tabs: {error}"),
                    usize::from(status.width),
                ))
                .style(theme().err),
                status,
            );
        }
        tab_area = tabs;
        let receipt = selected
            .zip(
                self.window_cursor
                    .selected()
                    .and_then(|i| self.windows.get(i)),
            )
            .map(|(session, tab)| {
                let mut lines = vec![
                    field("Tab", label(&tab.label, &tab.window_id)),
                    field("Tab ID", &tab.window_id),
                    field("Session ID", &session.session_id),
                ];
                if self.windows_error.is_some() || rex_error.is_some() {
                    lines.push(Line::from("Last listed selection · r Refresh"));
                }
                wrap_lines(lines, usize::from(tab_area.width.saturating_sub(2)))
            });
        let receipt = receipt.filter(|lines| {
            tab_area.width >= 36 && tab_area.height >= rows_height(lines.len()).saturating_add(8)
        });
        // The tab list fills the pane; the receipt for the selected tab sits at the bottom.
        let (tab_area, receipt) = if let Some(lines) = receipt {
            let height = rows_height(lines.len()).saturating_add(2);
            let (tabs, rest) = top(tab_area, tab_area.height.saturating_sub(height));
            (tabs, Some((rest, lines)))
        } else {
            (tab_area, None)
        };
        let tabs_title = selected.map_or_else(
            || " Rex tabs ".into(),
            |s| format!(" Tabs · {} ", label(&s.label, &s.session_id)),
        );
        let tabs_title = fit_text(&tabs_title, usize::from(tab_area.width.saturating_sub(2)));
        table(
            frame,
            session_area,
            " Rex sessions ",
            !self.window_pane,
            (Line::from("SESSION"), sessions.len(), |i| {
                Line::from(vec![
                    Span::styled("◇ ", theme().accent),
                    Span::raw(clean(label(&sessions[i].label, &sessions[i].session_id))),
                ])
            }),
            (&mut self.session_cursor, ListId::Sessions),
            (
                rex_error.unwrap_or(if snapshot.is_none() {
                    "Loading Rex…"
                } else {
                    "No tracked Rex sessions"
                }),
                rex_error.is_some(),
            ),
        );
        table(
            frame,
            tab_area,
            &tabs_title,
            self.window_pane,
            (Line::from("TAB"), self.windows.len(), |i| {
                Line::from(vec![
                    Span::styled("▫ ", theme().muted),
                    Span::raw(clean(label(
                        &self.windows[i].label,
                        &self.windows[i].window_id,
                    ))),
                ])
            }),
            (&mut self.window_cursor, ListId::Tabs),
            (
                self.windows_error.as_deref().unwrap_or(if loading {
                    "Loading tabs…"
                } else if selected.is_none() {
                    "Select a Rex session"
                } else {
                    "No tracked Rex tabs"
                }),
                self.windows_error.is_some(),
            ),
        );
        border_legend(
            frame,
            session_area,
            &format!("{} listed", sessions.len()),
            &[("Tab", "Tabs"), ("Enter", "Focus")],
        );
        let count = if self.windows_error.is_some() {
            format!("{} cached", self.windows.len())
        } else {
            format!("{} listed", self.windows.len())
        };
        border_legend(
            frame,
            tab_area,
            &count,
            &[("Tab", "Sessions"), ("Enter", "Focus")],
        );
        if let Some((area, lines)) = receipt {
            frame.render_widget(
                Paragraph::new(lines).block(panel(" Selected tab · Receipt ", false)),
                area,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::Session;
    use ratatui::backend::TestBackend;

    fn run(start: DateTime<Utc>, state: &str, code: Option<i32>) -> Run {
        serde_json::from_value(serde_json::json!({
            "id": 42, "project": "APP", "ticket": "APP-17", "agent": "codex",
            "started_at": start, "state": state, "exit_code": code,
            "path": "/tmp/worktrees/a-very-long-component-that-must-wrap-without-losing-its-tail/final-path",
            "branch": "workgents/APP-17", "session_id": "session:exact",
            "window_id": "window:exact", "note": "Retained run note",
            "host_id": "host", "block_id": "pane:tracked"
        })).unwrap()
    }

    fn app(runs: Vec<Run>) -> App {
        App {
            job_cursor: ListState::default().with_selected((!runs.is_empty()).then_some(0)),
            session_cursor: ListState::default().with_selected(Some(0)),
            window_cursor: ListState::default().with_selected(Some(1)),
            snapshot: Some(Snapshot {
                runs,
                sessions: vec![Session {
                    session_id: "session:exact".into(),
                    label: "Dev".into(),
                }],
                rex_error: None,
                ..Snapshot::default()
            }),
            windows: vec![
                Window {
                    window_id: "window:other".into(),
                    label: "Agent".into(),
                },
                Window {
                    window_id: "window:exact".into(),
                    label: "Agent".into(),
                },
            ],
            windows_due: Instant::now() + WINDOWS_INTERVAL,
            ..App::default()
        }
    }

    fn screen(width: u16, height: u16, draw: impl FnOnce(&mut Frame<'_>)) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn starts_use_rolling_hour_buckets_and_recorded_outcomes() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let offset = |seconds| now - chrono::TimeDelta::seconds(seconds);
        let runs = vec![
            run(now, "unknown", None),
            run(offset(3599), "starting", None),
            run(offset(3600), "exited", Some(0)),
            run(offset(86399), "failed", Some(2)),
            run(offset(86400), "closed", None),
            run(offset(-1), "running", None),
        ];
        let activity = Activity::from_runs(&runs, now);
        assert_eq!(
            (activity.starts[0], activity.starts[22], activity.starts[23]),
            (1, 1, 2)
        );
        assert_eq!(activity.starts.iter().sum::<usize>(), 4);
        assert_eq!(
            (
                activity.active,
                activity.ended,
                activity.zero,
                activity.nonzero,
                activity.no_code
            ),
            (3, 3, 1, 1, 1)
        );
        assert!(
            activity.chart(1, 1)[0]
                .to_string()
                .contains("Scale 0–8/h · Peak 2")
        );
        let burst = Activity::from_runs(&vec![runs[0].clone(); 9], now);
        assert!(
            burst.chart(1, 1)[0]
                .to_string()
                .contains("Scale 0–16/h · Peak 9")
        );
        assert_eq!(duration(&runs[5], now), "00:00:00");
        assert_eq!(duration(&runs[4], now), "—");
    }

    #[test]
    fn sessions_render_table_and_wrap_exact_worktree() {
        let run = run(Utc::now() - chrono::TimeDelta::minutes(20), "running", None);
        let path_field = format!("Path      {}", run.path.display());
        let mut app = app(vec![run]);
        let compact = screen(80, 16, |frame| app.draw_jobs(frame, frame.area()));
        assert!(!compact.contains("Run starts · Last 24h"));
        for text in [
            "1 active · 0 ended",
            "TICKET",
            "STATE",
            "GIT",
            "APP-17",
            "Run #42 · Inspector",
            "WORKTREE",
            "PgUp/PgDn Scroll",
        ] {
            assert!(compact.contains(text), "missing {text}:\n{compact}");
        }
        let path_rows = compact
            .lines()
            .skip_while(|line| !line.contains("│Path "))
            .take_while(|line| !line.contains("│Branch "))
            .filter_map(|line| line.rsplit('│').nth(1))
            .map(str::trim_end)
            .collect::<String>();
        assert_eq!(path_rows, path_field, "\n{compact}");
        app.detail_offset = 100;
        let scrolled = screen(80, 16, |frame| app.draw_jobs(frame, frame.area()));
        assert!(app.detail_offset > 0 && app.detail_offset < 100);
        assert!(scrolled.contains("Retained run note"));
        let wide = screen(160, 46, |frame| app.draw_jobs(frame, frame.area()));
        assert!(wide.contains("Run totals · All history"));
        assert!(wide.contains("Run starts · Last 24h"));
        assert!(wide.contains("Scale 0–8/h · Peak 1"));
        assert!(wide.contains("START UTC"));
        assert!(wide.contains("Enter Focus · x Close tab"));
        assert_eq!(app.detail_offset, 0);
    }

    #[test]
    fn sessions_show_agent_state_git_progress_and_cleanable_runs() {
        use crate::engine::{AgentState, AgentStatus, GitProgress};
        let start = Utc::now() - chrono::TimeDelta::minutes(5);
        let mut asking = run(start, "running", None);
        asking.id = 1;
        asking.ticket = "APP-1".into();
        asking.path = "/tmp/trees/APP-1".into();
        let mut finished = run(start, "exited", Some(0));
        finished.id = 2;
        finished.ticket = "APP-2".into();
        finished.path = "/tmp/trees/APP-2".into();
        let mut app = app(vec![asking, finished]);
        let snapshot = app.snapshot.as_mut().unwrap();
        snapshot.agents.insert(
            1,
            AgentStatus {
                state: AgentState::Blocked,
                kind: Some("permission".into()),
                msg: Some("Allow cargo test?".into()),
            },
        );
        snapshot.git.insert(
            1,
            GitProgress {
                ahead: 3,
                files: 2,
                insertions: 40,
                deletions: 4,
                dirty: 2,
                ..GitProgress::default()
            },
        );
        snapshot.git.insert(2, GitProgress::default());

        let jobs = screen(160, 46, |frame| app.draw_jobs(frame, frame.area()));
        for text in [
            "⚑ 1 need you",
            "NEEDS YOU",
            "↑3 ✎2",
            "clean",
            "GIT",
            "Allow cargo test?",
            "permission",
            "+40",
            "2 uncommitted changes",
        ] {
            assert!(jobs.contains(text), "missing {text}:\n{jobs}");
        }
        assert_eq!(app.disposable_runs(), [(2, "APP-2".to_owned())]);

        // The header badge shows on every page.
        let mut terminal = Terminal::new(TestBackend::new(140, 20)).unwrap();
        terminal
            .draw(|frame| app.draw_dashboard(frame, Some("Claude")))
            .unwrap();
        let header: String = (0..140)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(header.contains("⚑ 1 need you"), "{header}");
    }

    #[test]
    fn empty_and_loading_activity_are_distinct() {
        let mut app = app(vec![]);
        let empty = screen(80, 20, |frame| app.draw_jobs(frame, frame.area()));
        assert!(empty.contains("0 active · 0 ended"));
        assert!(empty.contains("No runs yet"));
        let wide = screen(160, 46, |frame| app.draw_jobs(frame, frame.area()));
        assert!(wide.contains("No run starts in the last 24h"));
        app.snapshot = None;
        let loading = screen(80, 20, |frame| app.draw_jobs(frame, frame.area()));
        assert!(loading.contains("Loading runs…"));
        assert!(!loading.contains("0 active"));
    }

    #[test]
    fn rex_receipt_uses_selection_ids_even_when_labels_match() {
        let mut app = app(vec![]);
        app.window_pane = true;
        let rex = screen(80, 20, |frame| app.draw_rex(frame, frame.area()));
        for text in [
            "1 tracked sessions · 2 tracked tabs in selection",
            "Selected tab · Receipt",
            "Tab ID: window:exact",
            "Session ID: session:exact",
        ] {
            assert!(rex.contains(text), "missing {text}:\n{rex}");
        }
        assert!(!rex.contains("window:other"));
        app.windows_error = Some("Tab inventory failed".into());
        let cached = screen(160, 46, |frame| app.draw_rex(frame, frame.area()));
        assert!(cached.contains("2 cached tabs · Check failed"));
        assert!(cached.contains("Last listed selection"));
        assert!(cached.contains("Tab inventory failed"));
        let narrow = screen(35, 4, |frame| app.draw_rex(frame, frame.area()));
        assert!(!narrow.contains("Receipt"));
        assert!(narrow.contains("Agent"));
        assert!(!narrow.contains("Rex sessions"));
    }
}
