use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use zeroize::{Zeroize, Zeroizing};

use crate::jira::{ATLASSIAN_MCP_V2, DEFAULT_TOKEN_ENVS, JiraConfig, mcp_setup_url};
use crate::theme::{dialog_block, spinner, theme};

const REST_TOKEN_ENV: &str = DEFAULT_TOKEN_ENVS[0];
const MCP_TOKEN_ENV: &str = DEFAULT_TOKEN_ENVS[1];
const MAX_SETTING_BYTES: usize = 2048;
const MAX_TOKEN_BYTES: usize = 4096;
const MASK: &str = "••••••••";

// Neither the form nor its submit event implements Debug: both can own a credential.
pub enum SetupEvent {
    None,
    Cancel,
    Connect {
        config: JiraConfig,
        token: Option<Zeroizing<String>>,
    },
}

pub struct Setup {
    mode: Mode,
    original: JiraConfig,
    confirm_env: bool,
    selected: usize,
    rest: Settings,
    mcp: Settings,
    cloud_id: String,
    token: Zeroizing<String>,
}

struct Settings {
    url: String,
    email: String,
    token_env: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Demo,
    Rest,
    McpApiToken,
    McpBearer,
    McpOAuth,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Mode,
    Url,
    CloudId,
    Email,
    TokenEnv,
    Token,
}

impl Mode {
    const ALL: [Self; 5] = [
        Self::Demo,
        Self::Rest,
        Self::McpApiToken,
        Self::McpBearer,
        Self::McpOAuth,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Demo => "Demo",
            Self::Rest => "REST API token",
            Self::McpApiToken => "MCP API token",
            Self::McpBearer => "MCP bearer",
            Self::McpOAuth => "MCP browser sign-in",
        }
    }

    fn fields(self) -> &'static [Field] {
        use Field::*;
        match self {
            Self::Demo => &[Mode],
            Self::Rest => &[Mode, Url, Email, TokenEnv, Token],
            Self::McpApiToken => &[Mode, Url, CloudId, Email, TokenEnv, Token],
            Self::McpBearer => &[Mode, Url, CloudId, TokenEnv, Token],
            Self::McpOAuth => &[Mode, CloudId],
        }
    }
}

impl Field {
    fn label(self) -> &'static str {
        match self {
            Self::Mode => "Mode",
            Self::Url => "Endpoint",
            Self::CloudId => "Cloud ID",
            Self::Email => "Email",
            Self::TokenEnv => "Token env",
            Self::Token => "Token",
        }
    }
}

impl Setup {
    pub fn new(config: &JiraConfig) -> Self {
        let mut form = Self {
            mode: Mode::McpOAuth,
            original: config.clone(),
            confirm_env: false,
            selected: 0,
            rest: Settings::new("", "", REST_TOKEN_ENV),
            mcp: Settings::new(ATLASSIAN_MCP_V2, "", MCP_TOKEN_ENV),
            cloud_id: String::new(),
            token: empty_token(),
        };
        match config {
            JiraConfig::Demo => {}
            JiraConfig::McpOAuth { cloud_id } => form.cloud_id = setting(cloud_id),
            JiraConfig::Rest {
                base_url,
                email,
                token_env,
            } => {
                form.mode = Mode::Rest;
                form.rest = Settings::new(base_url, email, token_env);
            }
            JiraConfig::Mcp {
                url,
                cloud_id,
                token_env,
                email,
            } => {
                form.mode = if email.is_some() {
                    Mode::McpApiToken
                } else {
                    Mode::McpBearer
                };
                form.mcp = Settings::new(
                    mcp_setup_url(url),
                    email.as_deref().unwrap_or_default(),
                    token_env,
                );
                form.cloud_id = setting(cloud_id);
            }
        }
        form
    }

    /// The caller suppresses form input while a connection is pending.
    pub fn key(&mut self, key: KeyEvent) -> SetupEvent {
        if key.kind == KeyEventKind::Release {
            return SetupEvent::None;
        }
        let fields = self.mode.fields();
        let field = fields[self.selected];
        if key.code != KeyCode::Enter {
            self.confirm_env = false;
        }
        if key.code == KeyCode::Char('u') && key.modifiers == KeyModifiers::CONTROL {
            if field != Field::Mode {
                self.text_mut(field).zeroize();
                self.token.zeroize();
            }
            return SetupEvent::None;
        }
        if key.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return SetupEvent::None;
        }

        match key.code {
            KeyCode::Esc => {
                self.token.zeroize();
                return SetupEvent::Cancel;
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => return self.submit(),
            KeyCode::BackTab | KeyCode::Up => {
                self.selected = (self.selected + fields.len() - 1) % fields.len();
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.selected = (self.selected + fields.len() - 1) % fields.len();
            }
            KeyCode::Tab | KeyCode::Down => self.selected = (self.selected + 1) % fields.len(),
            KeyCode::Left | KeyCode::Right if field == Field::Mode => {
                let modes = Mode::ALL;
                let current = modes.iter().position(|mode| *mode == self.mode).unwrap();
                let step = if key.code == KeyCode::Right {
                    1
                } else {
                    modes.len() - 1
                };
                self.mode = modes[(current + step) % modes.len()];
                self.token.zeroize();
            }
            KeyCode::Char(ch) => self.insert(field, std::iter::once(ch)),
            KeyCode::Backspace if field == Field::Token => {
                if let Some((end, _)) = self.token.char_indices().next_back() {
                    // Dropping the old buffer also wipes the removed character.
                    let mut shorter = empty_token();
                    shorter.push_str(&self.token[..end]);
                    self.token = shorter;
                }
            }
            KeyCode::Backspace if field != Field::Mode && self.text_mut(field).pop().is_some() => {
                self.token.zeroize();
            }
            _ => {}
        }
        SetupEvent::None
    }

    pub fn paste(&mut self, text: &str) {
        self.confirm_env = false;
        self.insert(self.mode.fields()[self.selected], text.chars());
    }

    fn insert(&mut self, field: Field, chars: impl Iterator<Item = char>) {
        if field == Field::Mode {
            return;
        }
        let limit = if field == Field::Token {
            MAX_TOKEN_BYTES
        } else {
            MAX_SETTING_BYTES
        };
        if append(self.text_mut(field), chars, limit) && field != Field::Token {
            self.token.zeroize();
        }
    }

    fn settings(&self) -> &Settings {
        if self.mode == Mode::Rest {
            &self.rest
        } else {
            &self.mcp
        }
    }

    fn text_mut(&mut self, field: Field) -> &mut String {
        let settings = if self.mode == Mode::Rest {
            &mut self.rest
        } else {
            &mut self.mcp
        };
        match field {
            Field::Mode => unreachable!("mode is not a text field"),
            Field::Url => &mut settings.url,
            Field::CloudId => &mut self.cloud_id,
            Field::Email => &mut settings.email,
            Field::TokenEnv => &mut settings.token_env,
            Field::Token => &mut self.token,
        }
    }

    fn submit(&mut self) -> SetupEvent {
        let settings = self.settings();
        let clean = |value: &str| value.trim().to_owned();
        let config = match self.mode {
            Mode::Demo => JiraConfig::Demo,
            Mode::McpOAuth => JiraConfig::McpOAuth {
                cloud_id: clean(&self.cloud_id),
            },
            Mode::Rest => JiraConfig::Rest {
                base_url: clean(&settings.url),
                email: clean(&settings.email),
                token_env: settings.token_env.clone(),
            },
            Mode::McpApiToken | Mode::McpBearer => JiraConfig::Mcp {
                url: clean(&settings.url),
                cloud_id: clean(&self.cloud_id),
                token_env: settings.token_env.clone(),
                email: (self.mode == Mode::McpApiToken).then(|| clean(&settings.email)),
            },
        };
        if config.token_env().is_some() && self.token.is_empty() && config != self.original {
            // A default env name is not consent to send its contents to a new destination.
            if !self.confirm_env {
                self.confirm_env = true;
                return SetupEvent::None;
            }
        }
        self.confirm_env = false;
        let token = if config.token_env().is_none() || self.token.is_empty() {
            self.token.zeroize();
            None
        } else {
            Some(std::mem::replace(&mut self.token, empty_token()))
        };
        SetupEvent::Connect { config, token }
    }

    pub fn draw(&self, frame: &mut Frame<'_>, area: Rect, pending: Option<&str>, can_forget: bool) {
        let connecting = pending.is_some();
        crate::theme::clear(frame, area);
        let t = theme();
        let block = dialog_block(" Jira connection ");
        let body = block.inner(area);
        frame.render_widget(block, area);
        if body.is_empty() {
            return;
        }

        let fields = self.mode.fields();
        let help = if let Some(message) = pending {
            vec![Line::styled(format!("{} {message}", spinner()), t.warn)]
        } else {
            let prompt = if self.mode == Mode::McpOAuth {
                "Enter opens browser · Esc cancels"
            } else if self.confirm_env {
                "Enter again to use the env token · Esc cancel"
            } else {
                "Enter connect · Esc cancel"
            };
            let mut lines = vec![Line::default(), Line::styled(prompt, t.accent)];
            if body.height >= 3 {
                lines.push(Line::styled(
                    "Tab/↑/↓ switch field · ←/→ change mode",
                    t.muted,
                ));
                match self.mode {
                    Mode::Demo => {}
                    Mode::McpOAuth => {
                        lines.push(Line::styled(
                            "Leave Cloud ID blank if you use one site.",
                            t.muted,
                        ));
                        if crate::oauth_store::available() {
                            lines.push(Line::styled(
                                "macOS Keychain can remember this sign-in.",
                                t.muted,
                            ));
                        }
                    }
                    _ => lines.push(Line::styled(
                        "Ctrl+U clears field · Enter token last",
                        t.muted,
                    )),
                }
                if self.mode != Mode::McpOAuth {
                    lines.push(Line::styled(
                        "Only non-secret settings are saved on success.",
                        t.muted,
                    ));
                }
                if can_forget {
                    lines.push(Line::styled(
                        "Ctrl+L forgets this site's sign-in on this Mac.",
                        t.muted,
                    ));
                }
            }
            lines
        };
        let help_rows = if connecting {
            1
        } else {
            (help.len() as u16).min(body.height.saturating_sub(1))
        };
        let field_rows = usize::from(body.height - help_rows).min(fields.len());
        let first = (self.selected + 1).saturating_sub(field_rows);
        for (offset, &field) in fields.iter().skip(first).take(field_rows).enumerate() {
            let selected = !connecting && first + offset == self.selected;
            let style = if selected { t.field_selected() } else { t.base };
            let row = Rect::new(body.x, body.y + offset as u16, body.width, 1);
            let label_width = row.width.min(12);
            let label = format!(" {} ", field.label());
            frame.render_widget(
                Paragraph::new(label).style(if selected { style } else { t.muted }),
                Rect::new(row.x, row.y, label_width, 1),
            );
            let value = self.visible_value(field);
            let width = row.width - label_width;
            let scroll = if selected && field != Field::Mode && field != Field::Token {
                Span::raw(value).width().saturating_sub(usize::from(width)) as u16
            } else {
                0
            };
            frame.render_widget(
                Paragraph::new(value).style(style).scroll((0, scroll)),
                Rect::new(row.x + label_width, row.y, width, 1),
            );
        }
        frame.render_widget(
            Paragraph::new(help).wrap(Wrap { trim: true }),
            Rect::new(
                body.x,
                body.y + field_rows as u16,
                body.width,
                body.height - field_rows as u16,
            ),
        );
    }

    fn visible_value(&self, field: Field) -> &str {
        let settings = self.settings();
        match field {
            Field::Mode => self.mode.label(),
            Field::Url => &settings.url,
            Field::CloudId if self.mode == Mode::McpOAuth && self.cloud_id.is_empty() => {
                "(detect site)"
            }
            Field::CloudId => &self.cloud_id,
            Field::Email => &settings.email,
            Field::TokenEnv => &settings.token_env,
            Field::Token if self.token.is_empty() => "(blank uses token env)",
            Field::Token => MASK,
        }
    }
}

impl Settings {
    fn new(url: &str, email: &str, token_env: &str) -> Self {
        Self {
            url: setting(url),
            email: setting(email),
            token_env: setting(token_env),
        }
    }
}

fn setting(value: &str) -> String {
    let mut text = String::new();
    append(&mut text, value.chars(), MAX_SETTING_BYTES);
    text
}

fn empty_token() -> Zeroizing<String> {
    // Avoid reallocating and leaving an old copy of typed credentials behind.
    Zeroizing::new(String::with_capacity(MAX_TOKEN_BYTES))
}

fn append(text: &mut String, chars: impl Iterator<Item = char>, limit: usize) -> bool {
    let original_len = text.len();
    for ch in chars.filter(|ch| !ch.is_control()) {
        if text.len() + ch.len_utf8() > limit {
            break;
        }
        text.push(ch);
    }
    text.len() != original_len
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn press(form: &mut Setup, code: KeyCode) -> SetupEvent {
        form.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn demo_form() -> Setup {
        let mut form = Setup::new(&JiraConfig::Demo);
        press(&mut form, KeyCode::Right);
        form
    }

    fn screen(form: &Setup, connecting: bool) -> String {
        let mut terminal = Terminal::new(TestBackend::new(62, 14)).unwrap();
        terminal
            .draw(|frame| {
                form.draw(
                    frame,
                    frame.area(),
                    connecting.then_some("Connecting…"),
                    false,
                )
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn typed_and_pasted_token_stays_masked_and_moves_out_on_submit() {
        let mut form = demo_form();
        press(&mut form, KeyCode::Right);
        press(&mut form, KeyCode::BackTab);
        for ch in "typed-test".chars() {
            press(&mut form, KeyCode::Char(ch));
        }
        let typed = screen(&form, false);
        assert!(typed.contains(MASK));
        assert!(!typed.contains("typed-test"));
        assert!(typed.contains("Enter connect"));
        assert!(typed.contains("Only non-secret settings are saved"));

        form.paste("\n-pasted-test界\x1b\t");
        press(&mut form, KeyCode::Backspace);
        let pasted = screen(&form, false);
        assert_eq!(pasted, typed);
        assert!(!pasted.contains("pasted-test"));
        let SetupEvent::Connect {
            token: Some(token), ..
        } = press(&mut form, KeyCode::Enter)
        else {
            panic!("expected submitted credential");
        };
        assert_eq!(token.as_str(), "typed-test-pasted-test");
        let pending = screen(&form, true);
        assert!(!pending.contains(MASK));
        assert!(pending.contains("Connecting…"));
        assert!(matches!(press(&mut form, KeyCode::Enter), SetupEvent::None));
        assert!(screen(&form, false).contains("Enter again to use the env token"));
        assert!(matches!(
            press(&mut form, KeyCode::Enter),
            SetupEvent::Connect { token: None, .. }
        ));
    }

    #[test]
    fn modes_prefill_settings_and_preserve_custom_env_names() {
        let mut form = demo_form();
        form.paste("ignored on mode");
        assert!(matches!(
            press(&mut form, KeyCode::Enter),
            SetupEvent::Connect {
                config: JiraConfig::Demo,
                token: None,
            }
        ));
        press(&mut form, KeyCode::Right);
        assert!(matches!(press(&mut form, KeyCode::Enter), SetupEvent::None));
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::Rest { token_env, .. }, token: None,
        } if token_env == REST_TOKEN_ENV)
        );
        press(&mut form, KeyCode::Right);
        assert!(matches!(press(&mut form, KeyCode::Enter), SetupEvent::None));
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::Mcp { url, token_env, email: Some(_), .. }, token: None,
        } if url == ATLASSIAN_MCP_V2 && token_env == MCP_TOKEN_ENV)
        );
        press(&mut form, KeyCode::Right);
        assert!(matches!(press(&mut form, KeyCode::Enter), SetupEvent::None));
        assert!(matches!(
            press(&mut form, KeyCode::Enter),
            SetupEvent::Connect {
                config: JiraConfig::Mcp { email: None, .. },
                token: None,
            }
        ));
        press(&mut form, KeyCode::Right);
        assert!(form.mode == Mode::McpOAuth);
        press(&mut form, KeyCode::Right);
        assert!(form.mode == Mode::Demo);

        let mut form = Setup::new(&JiraConfig::Mcp {
            url: "https://mcp.example.test".into(),
            cloud_id: "test-cloud".into(),
            token_env: "CUSTOM_MCP_TOKEN".into(),
            email: Some("user@example.test".into()),
        });
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::Mcp { url, cloud_id, token_env, email: Some(email) }, token: None,
        } if url == "https://mcp.example.test" && cloud_id == "test-cloud"
            && token_env == "CUSTOM_MCP_TOKEN" && email == "user@example.test")
        );
        press(&mut form, KeyCode::Right);
        assert!(matches!(press(&mut form, KeyCode::Enter), SetupEvent::None));
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::Mcp { token_env, email: None, .. }, token: None,
        } if token_env == "CUSTOM_MCP_TOKEN")
        );
    }

    #[test]
    fn new_setup_defaults_to_browser_sign_in_without_a_token() {
        let mut form = Setup::new(&JiraConfig::Demo);
        let text = screen(&form, false);
        assert!(text.contains("MCP browser sign-in"));
        assert!(text.contains("Enter opens browser"));
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::McpOAuth { cloud_id }, token: None,
        } if cloud_id.is_empty())
        );
        press(&mut form, KeyCode::Tab);
        form.paste(" test-cloud ");
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::McpOAuth { cloud_id }, token: None,
        } if cloud_id == "test-cloud")
        );
    }

    #[test]
    fn opening_legacy_atlassian_settings_prefills_v2_but_does_not_auto_submit() {
        let mut form = Setup::new(&JiraConfig::Mcp {
            url: "https://mcp.atlassian.com/v1/mcp".into(),
            cloud_id: "site".into(),
            token_env: MCP_TOKEN_ENV.into(),
            email: None,
        });
        assert_eq!(form.visible_value(Field::Url), ATLASSIAN_MCP_V2);
        assert!(matches!(press(&mut form, KeyCode::Enter), SetupEvent::None));
        assert!(
            matches!(press(&mut form, KeyCode::Enter), SetupEvent::Connect {
            config: JiraConfig::Mcp { url, cloud_id, .. }, token: None,
        } if url == ATLASSIAN_MCP_V2 && cloud_id == "site")
        );
    }

    #[test]
    fn setting_changes_and_cancel_clear_the_token() {
        let mut form = Setup::new(&JiraConfig::Mcp {
            url: ATLASSIAN_MCP_V2.into(),
            cloud_id: "test-cloud".into(),
            token_env: MCP_TOKEN_ENV.into(),
            email: Some("user@example.test".into()),
        });
        for field in [Field::Url, Field::CloudId, Field::Email, Field::TokenEnv] {
            form.selected = form.mode.fields().len() - 1;
            form.paste("discard-me");
            form.selected = form.mode.fields().iter().position(|f| *f == field).unwrap();
            form.paste("\n");
            assert!(!form.token.is_empty());
            press(&mut form, KeyCode::Backspace);
            assert!(form.token.is_empty());
        }

        form.selected = form.mode.fields().len() - 1;
        form.paste("discard-me");
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Right);
        assert!(form.token.is_empty());
        press(&mut form, KeyCode::Up);
        form.paste("discard-me");
        assert!(matches!(press(&mut form, KeyCode::Esc), SetupEvent::Cancel));
        assert!(form.token.is_empty());
    }

    #[test]
    fn paste_limits_are_utf8_safe() {
        let mut form = demo_form();
        press(&mut form, KeyCode::Right);
        press(&mut form, KeyCode::Tab);
        let chars = "界".repeat(MAX_TOKEN_BYTES);
        form.paste(&chars);
        assert_eq!(form.rest.url.len(), MAX_SETTING_BYTES / 3 * 3);
        press(&mut form, KeyCode::Up);
        press(&mut form, KeyCode::BackTab);
        form.paste(&chars);
        assert_eq!(form.token.len(), MAX_TOKEN_BYTES / 3 * 3);
    }
}
