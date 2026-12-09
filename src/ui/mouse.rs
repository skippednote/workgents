//! Mouse support. Drawing records where clickable things landed this frame; a click
//! replays the matching key, so mouse and keyboard share one code path.

use std::cell::RefCell;

use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ListId {
    Projects,
    Issues,
    Runs,
    Sessions,
    Tabs,
    Themes,
}

#[derive(Clone, Copy, Debug)]
enum Hit {
    Key(KeyEvent),
    Row(ListId, usize),
}

thread_local! {
    static HITS: RefCell<Vec<(Rect, Hit)>> = const { RefCell::new(Vec::new()) };
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);

pub(super) fn clear_hits() {
    HITS.with(|hits| hits.borrow_mut().clear());
}

fn push(rect: Rect, hit: Hit) {
    if !rect.is_empty() {
        HITS.with(|hits| hits.borrow_mut().push((rect, hit)));
    }
}

/// A click on `rect` presses `code`.
pub(super) fn register_key(rect: Rect, code: KeyCode) {
    push(rect, Hit::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

pub(super) fn register_row(rect: Rect, list: ListId, index: usize) {
    push(rect, Hit::Row(list, index));
}

/// A legend's key name as the key it stands for.
fn parse_key(text: &str) -> Option<KeyEvent> {
    let code = match text {
        "Enter" => KeyCode::Enter,
        "Tab" => KeyCode::Tab,
        "Esc" | "n/Esc" => KeyCode::Esc,
        "Space" => KeyCode::Char(' '),
        "Ctrl+C" => return Some(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        "Ctrl+U" => return Some(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
        _ => {
            let mut chars = text.chars();
            let c = chars.next()?;
            if chars.next().is_some() || !c.is_ascii_graphic() {
                return None;
            }
            KeyCode::Char(c)
        }
    };
    Some(KeyEvent::new(code, KeyModifiers::NONE))
}

/// Record the key hints in a rendered line: a key span plus its label, or a filled
/// pill whose first word is the key (an active tab or filter chip).
pub(super) fn register_keys(row: Rect, line: &Line<'_>, right_aligned: bool) {
    let t = theme();
    let width = line.width() as u16;
    let mut x = if right_aligned {
        row.right().saturating_sub(width)
    } else {
        row.x
    };
    let spans = &line.spans;
    let mut i = 0;
    while i < spans.len() {
        let span = &spans[i];
        let span_width = span.width() as u16;
        let text = span.content.trim();
        let key = if span.style == t.key {
            parse_key(text).map(|key| {
                let label = spans
                    .get(i + 1)
                    .filter(|next| next.style == t.muted)
                    .map_or(0, |next| next.width() as u16);
                (key, span_width + label, 1 + usize::from(label > 0))
            })
        } else if span.style == t.pill {
            text.split_whitespace()
                .next()
                .and_then(parse_key)
                .map(|key| (key, span_width, 1))
        } else {
            None
        };
        if let Some((key, hit_width, used)) = key {
            let rect = Rect::new(x, row.y, hit_width, 1).intersection(row);
            push(rect, Hit::Key(key));
            for span in &spans[i..i + used] {
                x += span.width() as u16;
            }
            i += used;
        } else {
            x += span_width;
            i += 1;
        }
    }
}

fn hit_at(column: u16, row: u16) -> Option<Hit> {
    let position = ratatui::layout::Position::new(column, row);
    // Later entries are drawn on top (dialogs after panels), so search from the end.
    HITS.with(|hits| {
        hits.borrow()
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(position))
            .map(|(_, hit)| *hit)
    })
}

impl App {
    fn press(&mut self, engine: &Engine, code: KeyCode) -> bool {
        self.key(engine, KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn list_cursor(&self, list: ListId) -> Option<usize> {
        match list {
            ListId::Projects => self.project_list.cursor.selected(),
            ListId::Issues => self.issue_list.cursor.selected(),
            ListId::Runs => self.job_cursor.selected(),
            ListId::Sessions => self.session_cursor.selected(),
            ListId::Tabs => self.window_cursor.selected(),
            ListId::Themes => self.theme_picker.as_ref()?.selected(),
        }
    }

    /// Give the pane holding `list` the keyboard focus, as Tab would.
    fn focus_list(&mut self, engine: &Engine, list: ListId) -> bool {
        let wrong_pane = match list {
            ListId::Projects => self.page == Page::Projects && self.issue_pane,
            ListId::Issues => self.page == Page::Projects && !self.issue_pane,
            ListId::Sessions => self.page == Page::Rex && self.window_pane,
            ListId::Tabs => self.page == Page::Rex && !self.window_pane,
            ListId::Runs | ListId::Themes => false,
        };
        wrong_pane && self.press(engine, KeyCode::Tab)
    }

    /// Move a list's selection to `index` with arrow keys so every selection side effect
    /// (loading issues, previewing a theme) runs exactly as from the keyboard.
    fn select_row(&mut self, engine: &Engine, list: ListId, index: usize) -> bool {
        if self.focus_list(engine, list) {
            return true;
        }
        for _ in 0..512 {
            let Some(current) = self.list_cursor(list) else {
                break;
            };
            let code = match current.cmp(&index) {
                std::cmp::Ordering::Less => KeyCode::Down,
                std::cmp::Ordering::Greater => KeyCode::Up,
                std::cmp::Ordering::Equal => break,
            };
            if self.press(engine, code) || self.list_cursor(list) == Some(current) {
                break;
            }
        }
        false
    }

    /// Returns true to quit.
    pub(super) fn mouse(&mut self, engine: &Engine, event: MouseEvent) -> bool {
        if matches!(event.kind, MouseEventKind::Down(_)) && self.splash.take().is_some() {
            return false;
        }
        let hit = hit_at(event.column, event.row);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => match hit {
                Some(Hit::Key(key)) => self.key(engine, key),
                Some(Hit::Row(list, index)) => {
                    let now = Instant::now();
                    let double = self.last_click.is_some_and(|(at, l, i)| {
                        l == list && i == index && now.duration_since(at) <= DOUBLE_CLICK
                    });
                    self.last_click = (!double).then_some((now, list, index));
                    self.select_row(engine, list, index)
                        || (double && self.press(engine, KeyCode::Enter))
                }
                None => false,
            },
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let code = if event.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                if let Some(Hit::Row(list, _)) = hit
                    && self.focus_list(engine, list)
                {
                    return true;
                }
                self.press(engine, code)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legend_keys_become_click_targets() {
        clear_hits();
        let line = key_legend(60, &[("/", "Search"), ("Space", "Mark"), ("↑/↓", "Move")]);
        register_keys(Rect::new(0, 3, 60, 1), &line, false);
        let key = |x| match hit_at(x, 3) {
            Some(Hit::Key(key)) => Some(key.code),
            _ => None,
        };
        assert_eq!(key(0), Some(KeyCode::Char('/')));
        assert_eq!(key(4), Some(KeyCode::Char('/')), "label is clickable too");
        assert_eq!(key(10), Some(KeyCode::Char(' ')));
        assert_eq!(key(20), None, "arrows are not a single key");
        assert_eq!(key(40), None);
    }

    #[test]
    fn clicking_a_tab_and_a_row_acts_like_the_keyboard() -> io::Result<()> {
        let (engine, _dir) = Engine::for_tests();
        let mut app = App {
            projects: vec![
                Project {
                    key: "APP".into(),
                    name: "App".into(),
                },
                Project {
                    key: "WEB".into(),
                    name: "Web".into(),
                },
            ],
            browse_projects: true,
            ..App::default()
        };
        app.rebuild_projects(None, None);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 20))?;
        terminal.draw(|frame| app.draw_dashboard(frame, Some("Claude")))?;
        let click = |app: &mut App, column, row| {
            app.mouse(
                &engine,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            )
        };
        let buffer = terminal.backend().buffer().clone();
        let find = |text: &str| {
            (0..buffer.area.height).find_map(|y| {
                let row: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                row.find(text)
                    .map(|x| (Span::raw(&row[..x]).width() as u16, y))
            })
        };
        let (x, y) = find("WEB Web").unwrap();
        assert!(!click(&mut app, x, y));
        assert_eq!(app.project().map(|p| p.key.as_str()), Some("WEB"));
        let (x, y) = find("Sessions").unwrap();
        assert!(!click(&mut app, x, y));
        assert!(app.page == Page::Jobs);
        Ok(())
    }
}
