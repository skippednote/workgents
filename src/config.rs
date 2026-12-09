use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::{
    github::{self, GitHubConfig},
    jira::JiraConfig,
    theme::{ThemeName, UiConfig},
};

pub const EXAMPLE: &str = include_str!("../workgents.example.toml");

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub jira: JiraConfig,
    pub github: GitHubConfig,
    pub rex: RexConfig,
    pub ui: UiConfig,
    /// Values replace presets of the same name and add any custom agents.
    pub agents: BTreeMap<String, Vec<String>>,
    pub projects: BTreeMap<String, ProjectConfig>,
    /// Missing in older configs: start with the projects that already have mappings.
    pub onboarded_projects: Option<BTreeSet<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RexConfig {
    pub client: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub repo: PathBuf,
    pub worktrees: PathBuf,
    #[serde(default = "default_base")]
    pub base: String,
}

fn default_base() -> String {
    "HEAD".into()
}

impl Config {
    pub fn load(path: &Path, required: bool) -> Result<Self> {
        let mut config: Self = match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| {
                anyhow::anyhow!("invalid config {}: {}", path.display(), e.message())
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Self::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        for (key, mapping) in &mut config.projects {
            ensure!(valid_project_key(key), "invalid project key {key:?}");
            mapping.resolve_paths(path)?;
            ensure!(!mapping.base.trim().is_empty(), "missing base for {key}");
        }
        if let Some(projects) = &config.onboarded_projects {
            for key in projects {
                ensure!(
                    valid_project_key(key),
                    "invalid onboarded project key {key:?}"
                );
            }
        }
        const PROMPT: &str = "Work on {issue}. First inspect the repository and ask me for ticket details if you cannot read them.";
        let mut agents = BTreeMap::from([
            (
                "Claude".into(),
                vec!["claude".into(), "--".into(), PROMPT.into()],
            ),
            (
                "Codex".into(),
                vec!["codex".into(), "--".into(), PROMPT.into()],
            ),
            ("Pi".into(), vec!["pi".into(), PROMPT.into()]),
        ]);
        agents.append(&mut config.agents);
        for (name, args) in &agents {
            ensure!(
                !name.trim().is_empty() && args.first().is_some_and(|s| !s.trim().is_empty()),
                "agent {name:?} must have a name and a command"
            );
        }
        config.agents = agents;
        Ok(config)
    }

    pub fn project_shortlist(&self) -> BTreeSet<String> {
        self.onboarded_projects
            .clone()
            .unwrap_or_else(|| self.projects.keys().cloned().collect())
    }
}

impl ProjectConfig {
    pub fn resolve_paths(&mut self, config_path: &Path) -> Result<()> {
        let parent = config_path.parent().context("config path has no parent")?;
        self.repo = resolve(parent, &self.repo)?;
        self.worktrees = resolve(parent, &self.worktrees)?;
        Ok(())
    }
}

/// Update only the Jira settings and never accept a token value as input.
pub fn save_jira(path: &Path, jira: &JiraConfig) -> Result<()> {
    update_config(path, |doc| {
        let mut table = Table::new();
        match jira {
            JiraConfig::Demo => table["mode"] = value("demo"),
            JiraConfig::McpOAuth { cloud_id } => {
                table["mode"] = value("mcp_oauth");
                if !cloud_id.is_empty() {
                    table["cloud_id"] = value(cloud_id);
                }
            }
            JiraConfig::Rest {
                base_url,
                email,
                token_env,
            } => {
                table["mode"] = value("rest");
                table["base_url"] = value(base_url);
                table["email"] = value(email);
                table["token_env"] = value(token_env);
            }
            JiraConfig::Mcp {
                url,
                cloud_id,
                token_env,
                email,
            } => {
                table["mode"] = value("mcp");
                table["url"] = value(url);
                table["cloud_id"] = value(cloud_id);
                if let Some(email) = email {
                    table["email"] = value(email);
                }
                table["token_env"] = value(token_env);
            }
        }
        if let Some(previous) = doc.get("jira").and_then(Item::as_table) {
            if let Some(position) = previous.position() {
                table.set_position(position);
            }
            *table.decor_mut() = previous.decor().clone();
        }
        doc["jira"] = Item::Table(table);
        Ok(())
    })
}

pub fn save_project(path: &Path, project: &str, mapping: &ProjectConfig) -> Result<()> {
    ensure!(valid_project_key(project), "invalid project key");
    let repo = mapping
        .repo
        .to_str()
        .context("checkout path must be UTF-8")?;
    let worktrees = mapping
        .worktrees
        .to_str()
        .context("worktree path must be UTF-8")?;
    update_config(path, |doc| {
        let projects = doc.as_table_mut().entry("projects").or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        });
        let inline = projects.is_inline_table();
        let projects = projects
            .as_table_like_mut()
            .context("[projects] is not a table")?;
        if !projects.contains_key(project) {
            let table = if inline {
                value(toml_edit::InlineTable::new())
            } else {
                Item::Table(Table::new())
            };
            projects.insert(project, table);
        }
        let entry = projects
            .get_mut(project)
            .and_then(Item::as_table_like_mut)
            .with_context(|| format!("[projects.{project}] is not a table"))?;
        for (key, text) in [
            ("repo", repo),
            ("worktrees", worktrees),
            ("base", &mapping.base),
        ] {
            let mut new = value(text);
            if let (Some(new), Some(old)) =
                (new.as_value_mut(), entry.get(key).and_then(Item::as_value))
            {
                *new.decor_mut() = old.decor().clone();
            }
            entry.insert(key, new);
        }
        Ok(())
    })
}

pub fn save_project_shortlist(path: &Path, projects: &BTreeSet<String>) -> Result<()> {
    for key in projects {
        ensure!(
            valid_project_key(key),
            "invalid onboarded project key {key:?}"
        );
    }
    update_config(path, |doc| {
        let array: toml_edit::Array = projects.iter().map(String::as_str).collect();
        let mut new = value(array);
        if let (Some(old), Some(new)) = (
            doc.get("onboarded_projects").and_then(Item::as_array),
            new.as_array_mut(),
        ) {
            *new.decor_mut() = old.decor().clone();
        }
        doc["onboarded_projects"] = new;
        Ok(())
    })
}

/// Where projects come from; the Projects panel shows one at a time.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Jira,
    GitHub,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Jira => "jira",
            Self::GitHub => "github",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Jira => "Jira",
            Self::GitHub => "GitHub",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Jira => Self::GitHub,
            Self::GitHub => Self::Jira,
        }
    }

    /// The key that opens this tab: `[` for the left one, `]` for the right one.
    pub fn key(self) -> char {
        match self {
            Self::Jira => '[',
            Self::GitHub => ']',
        }
    }
}

/// Set `[ui] source`, dropping the `[github] enabled` switch earlier builds wrote.
pub fn save_source(path: &Path, source: Source) -> Result<()> {
    update_config(path, |doc| {
        let ui = doc
            .entry("ui")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .context("[ui] in the config is not a table")?;
        ui["source"] = value(source.name());
        if let Some(github) = doc.get_mut("github").and_then(Item::as_table_mut) {
            github.remove("enabled");
            if github.is_empty() {
                doc.remove("github");
            }
        }
        Ok(())
    })
}

/// Set `[ui] theme`, keeping the rest of the file (and any `[ui.colors]`) as written.
pub fn save_theme(path: &Path, theme: ThemeName) -> Result<()> {
    update_config(path, |doc| {
        let ui = doc
            .entry("ui")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .context("[ui] in the config is not a table")?;
        ui["theme"] = value(theme.name());
        Ok(())
    })
}

fn update_config(path: &Path, edit: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    // Follow an existing symlink instead of replacing it with a regular file.
    let (path, permissions) = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => (path.canonicalize()?, Some(meta.permissions())),
        Ok(_) => anyhow::bail!("config path is not a regular file"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (path.to_owned(), None),
        Err(err) => return Err(err).context("checking the config file"),
    };
    let mut doc = match fs::read_to_string(&path) {
        Ok(text) => text
            .parse::<DocumentMut>()
            .map_err(|e| anyhow::anyhow!("cannot save to an invalid config: {}", e.message()))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => DocumentMut::new(),
        Err(err) => return Err(err).context("reading the config file"),
    };
    edit(&mut doc)?;
    let parent = path.parent().context("config path has no parent")?;
    fs::create_dir_all(parent).context("creating the config directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).context("creating the config update")?;
    tmp.write_all(doc.to_string().as_bytes())?;
    if let Some(permissions) = permissions {
        tmp.as_file().set_permissions(permissions)?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(&path).context("replacing the config file")?;
    Ok(())
}

fn resolve(parent: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty(),
        "repo and worktree paths must not be empty"
    );
    if let Ok(suffix) = path.strip_prefix("~") {
        let home = directories::BaseDirs::new().context("cannot resolve home directory")?;
        return Ok(home.home_dir().join(suffix));
    }
    Ok(parent.join(path))
}

/// A Jira project key (`APP`) or a GitHub repository (`owner/repo`).
pub fn valid_project_key(key: &str) -> bool {
    valid_jira_key(key) || github::valid_repo(key)
}

fn valid_jira_key(key: &str) -> bool {
    key.len() <= 64
        && key.starts_with(|c: char| c.is_ascii_uppercase())
        && key
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
}

/// `APP-12` in Jira project `APP`, or `owner/repo#12` in GitHub repository `owner/repo`.
pub fn valid_ticket_key(project: &str, ticket: &str) -> bool {
    if let Some((repo, _)) = github::split_ticket(ticket) {
        return repo == project;
    }
    valid_jira_key(project)
        && ticket.split_once('-').is_some_and(|(p, n)| {
            p == project && !n.is_empty() && n.len() <= 20 && n.bytes().all(|b| b.is_ascii_digit())
        })
}

/// The ticket as a worktree directory and branch name component. Jira keys are used as
/// they are; `owner/repo#12` becomes `repo-12`.
pub fn ticket_slug(ticket: &str) -> String {
    match github::split_ticket(ticket) {
        Some((repo, number)) => github::slug(repo, number),
        None => ticket.to_owned(),
    }
}

/// The branch Workgents creates for a ticket.
pub fn ticket_branch(ticket: &str) -> String {
    format!("workgents/{}", ticket_slug(ticket))
}

/// The ticket without its owner, for Rex tabs and narrow columns: `repo#12`.
pub fn ticket_label(ticket: &str) -> &str {
    match github::split_ticket(ticket) {
        Some((repo, _)) => &ticket[repo.find('/').map_or(0, |i| i + 1)..],
        None => ticket,
    }
}

/// How agent prompts refer to the ticket (`{issue}`).
pub fn ticket_description(ticket: &str) -> String {
    match github::split_ticket(ticket) {
        Some((repo, number)) => github::describe(repo, number),
        None => format!("Jira ticket {ticket}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_names_are_safe_as_branch_and_path_components() {
        assert!(valid_ticket_key("PROJ_1", "PROJ_1-123"));
        for ticket in [
            "PROJ_1-",
            "PROJ_1-../2",
            "PROJ_1-3 --foo",
            "OTHER-1",
            "-1",
            "PROJ_1-２",
        ] {
            assert!(!valid_ticket_key("PROJ_1", ticket), "{ticket}");
        }
        assert!(valid_ticket_key("o/r", "o/r#12"));
        for (project, ticket) in [
            ("o/r", "o/x#1"),
            ("o/r", "o/r#"),
            ("o/r", "o/r-1"),
            ("O", "o/r#1"),
        ] {
            assert!(!valid_ticket_key(project, ticket), "{ticket}");
        }
        assert_eq!(ticket_branch("APP-7"), "workgents/APP-7");
        assert_eq!(ticket_branch("o/.github#7"), "workgents/github-7");
        assert_eq!(ticket_label("o/r#7"), "r#7");
        assert_eq!(ticket_label("APP-7"), "APP-7");
    }

    #[test]
    fn projects_tab_is_saved_and_old_switch_dropped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[github]\nenabled = true\n# mine\ntoken_env = 'MY_GH'\n",
        )?;
        assert_eq!(Config::load(&path, true)?.ui.source, Source::Jira);
        save_source(&path, Source::GitHub)?;
        let config = Config::load(&path, true)?;
        assert_eq!(config.ui.source, Source::GitHub);
        assert_eq!(config.github.token_env.as_deref(), Some("MY_GH"));
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("# mine") && !text.contains("enabled"));

        fs::write(&path, "[github]\nenabled = true\n")?;
        save_source(&path, Source::Jira)?;
        assert!(!fs::read_to_string(&path)?.contains("[github]"));
        Ok(())
    }

    #[test]
    fn jira_setup_updates_only_jira_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let rest = JiraConfig::Rest {
            base_url: "https://example.atlassian.net".into(),
            email: "user@example.test".into(),
            token_env: "CUSTOM_JIRA_TOKEN".into(),
        };
        save_jira(&path, &rest)?;
        assert!(matches!(
            Config::load(&path, true)?.jira,
            JiraConfig::Rest { .. }
        ));
        let others = "\n# keep these settings\n[projects.APP]\nrepo = 'repo'\nworktrees = 'trees'\n\n[agents]\nExample = ['example']\n";
        fs::write(&path, format!("{}{others}", fs::read_to_string(&path)?))?;
        let mcp = JiraConfig::Mcp {
            url: "https://mcp.atlassian.com/v1/mcp".into(),
            cloud_id: "example".into(),
            email: None,
            token_env: "CUSTOM_MCP_TOKEN".into(),
        };
        save_jira(&path, &mcp)?;
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains(others));
        assert!(!saved.contains("user@example.test"));
        assert!(!saved.contains("base_url"));
        assert!(matches!(Config::load(&path, true)?.jira,
            JiraConfig::Mcp { token_env, email: None, .. } if token_env == "CUSTOM_MCP_TOKEN"));
        let oauth = JiraConfig::McpOAuth {
            cloud_id: "resolved-site".into(),
        };
        save_jira(&path, &oauth)?;
        assert!(Config::load(&path, true)?.jira == oauth);
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains(others));
        assert!(!saved.contains("token_env"));
        assert!(!saved.contains("CUSTOM_MCP_TOKEN"));
        let invalid = "not valid TOML = @";
        fs::write(&path, invalid)?;
        assert!(save_jira(&path, &rest).is_err());
        assert_eq!(fs::read_to_string(&path)?, invalid);
        Ok(())
    }

    #[test]
    fn shortlist_migrates_mappings_but_an_explicit_empty_list_stays_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let previous = "# keep Jira\n[jira]\nmode = 'demo'\n\n[projects.APP]\nrepo = 'repo'\nworktrees = 'trees'\n";
        fs::write(&path, previous)?;
        assert_eq!(
            Config::load(&path, true)?.project_shortlist(),
            BTreeSet::from(["APP".into()])
        );
        let picked = BTreeSet::from(["WEB".into()]);
        save_project_shortlist(&path, &picked)?;
        assert_eq!(Config::load(&path, true)?.project_shortlist(), picked);
        assert!(fs::read_to_string(&path)?.contains(previous));
        save_project_shortlist(&path, &BTreeSet::new())?;
        let loaded = Config::load(&path, true)?;
        assert!(loaded.project_shortlist().is_empty());
        assert!(loaded.projects.contains_key("APP"));
        Ok(())
    }

    #[test]
    fn saving_a_theme_keeps_comments_and_colour_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "# mine\n[jira]\nmode = 'demo'\n\n[ui]\ntheme = 'nord' # pick\n\n[ui.colors]\naccent = '#ebcb8b'\n",
        )?;
        save_theme(&path, ThemeName::GruvboxDark)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.starts_with("# mine\n[jira]"), "{text}");
        assert!(text.contains("accent = '#ebcb8b'"), "{text}");
        let config = Config::load(&path, true)?;
        assert_eq!(config.ui.theme, ThemeName::GruvboxDark);
        assert!(config.ui.colors.accent.is_some());

        let fresh = dir.path().join("fresh.toml");
        save_theme(&fresh, ThemeName::Dracula)?;
        assert_eq!(Config::load(&fresh, true)?.ui.theme, ThemeName::Dracula);
        Ok(())
    }

    #[test]
    fn project_mapping_round_trips_without_rewriting_other_sections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let unchanged = "# keep Jira login\n[jira]\nmode = 'mcp_oauth'\ncloud_id = 'example'\n\n[agents]\nCustom = ['bin']\n\n[projects.WEB]\nrepo = 'web'\nworktrees = 'web-trees'\n";
        fs::write(&path, unchanged)?;
        let mut mapping = ProjectConfig {
            repo: "app checkouts/main".into(),
            worktrees: "app worktrees".into(),
            base: "HEAD".into(),
        };
        mapping.resolve_paths(&path)?;
        save_project(&path, "APP", &mapping)?;
        assert!(fs::read_to_string(&path)?.starts_with(unchanged));
        assert_eq!(Config::load(&path, true)?.projects["APP"], mapping);
        mapping.base = "origin/main".into();
        save_project(&path, "APP", &mapping)?;
        assert_eq!(Config::load(&path, true)?.projects["APP"], mapping);
        assert!(save_project(&path, "../WEB", &mapping).is_err());
        let inline = "projects = { WEB = { repo = 'web', worktrees = 'web-trees' } }\n";
        fs::write(&path, inline)?;
        save_project(&path, "APP", &mapping)?;
        let loaded = Config::load(&path, true)?;
        assert_eq!(loaded.projects["APP"], mapping);
        assert_eq!(loaded.projects["WEB"].repo, dir.path().join("web"));
        Ok(())
    }

    #[test]
    fn packaged_example_parses() {
        let _: Config = toml::from_str(EXAMPLE).unwrap();
    }
}
