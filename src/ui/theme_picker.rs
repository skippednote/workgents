//! `T`: pick a colour theme with a live preview; Enter saves it to the config.

use super::*;
use crate::theme::{Depth, Theme, ThemeName, UiConfig, install};

pub(super) struct ThemePicker {
    cursor: ListState,
    /// Restored on Esc.
    original: ThemeName,
}

impl ThemePicker {
    pub(super) fn selected(&self) -> Option<usize> {
        self.cursor.selected()
    }
}

impl App {
    pub(super) fn open_theme_picker(&mut self) {
        let current = self.ui_config.theme;
        let index = ThemeName::ALL.iter().position(|&t| t == current);
        self.theme_picker = Some(ThemePicker {
            cursor: ListState::default().with_selected(index.or(Some(0))),
            original: current,
        });
    }

    fn preview_theme(&self, name: ThemeName) {
        let ui = UiConfig {
            theme: name,
            ..self.ui_config.clone()
        };
        install(Theme::build(&ui, Depth::detect(name)));
    }

    /// Returns true when the key was handled by the picker.
    pub(super) fn theme_picker_key(&mut self, engine: &Engine, code: KeyCode) {
        let Some(picker) = &mut self.theme_picker else {
            return;
        };
        let selected = picker
            .cursor
            .selected()
            .and_then(|i| ThemeName::ALL.get(i))
            .copied()
            .unwrap_or_default();
        match code {
            KeyCode::Up | KeyCode::Down => {
                move_cursor(&mut picker.cursor, ThemeName::ALL.len(), code);
                let name = picker
                    .cursor
                    .selected()
                    .and_then(|i| ThemeName::ALL.get(i))
                    .copied()
                    .unwrap_or_default();
                self.preview_theme(name);
            }
            KeyCode::Enter => {
                self.theme_picker = None;
                self.ui_config.theme = selected;
                self.preview_theme(selected);
                self.queue(engine, Action::SaveTheme(selected), "Saving theme…");
            }
            KeyCode::Esc | KeyCode::Char('T') => {
                let original = picker.original;
                self.theme_picker = None;
                self.preview_theme(original);
            }
            _ => {}
        }
    }

    pub(super) fn draw_theme_picker(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let Some(picker) = &mut self.theme_picker else {
            return;
        };
        let t = theme();
        let mono_forced = Depth::detect(ThemeName::Workgents) == Depth::Mono;
        let height = ThemeName::ALL.len() as u16 + 2 + u16::from(mono_forced);
        let dialog_area = dashboard::centered(area, 46, height);
        crate::theme::clear(frame, dialog_area);
        let block = dialog(" Theme ");
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);
        let (list, note) = if mono_forced && inner.height > 1 {
            let [list, note] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            (list, Some(note))
        } else {
            (inner, None)
        };
        let depth = Depth::detect(ThemeName::Workgents);
        let rows = |index: usize| {
            let name = ThemeName::ALL[index];
            let ui = UiConfig {
                theme: name,
                ..UiConfig::default()
            };
            let swatch = Theme::build(&ui, depth);
            let mut spans: Vec<Span<'static>> = [
                swatch.accent,
                swatch.info,
                swatch.ok,
                swatch.warn,
                swatch.err,
            ]
            .into_iter()
            .map(|style| Span::styled("●", style.remove_modifier(Modifier::BOLD)))
            .collect();
            spans.push(Span::raw("  "));
            spans.push(Span::raw(name.name()));
            if name == picker.original {
                spans.push(Span::styled("  (saved)", t.faint));
            }
            Line::from(spans)
        };
        VisibleList::new(list, ThemeName::ALL.len(), &mut picker.cursor, true)
            .clickable(ListId::Themes)
            .draw(frame, list, rows);
        if let Some(note) = note {
            frame.render_widget(
                Paragraph::new("NO_COLOR is set: colours stay off").style(t.warn),
                note,
            );
        }
        border_legend(
            frame,
            dialog_area,
            "",
            &[("Enter", "Save"), ("Esc", "Cancel")],
        );
    }
}
