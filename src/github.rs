//! GitHub Issues as a second source: repositories are projects, issues are tickets.
//!
//! Tickets are `owner/repo#42`. The token comes from `[github] token_env`, then
//! `GH_TOKEN` or `GITHUB_TOKEN`, then `gh auth token`; it is never written anywhere.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, USER_AGENT};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::jira::{Issue, IssueListing, IssueQuery, IssueStatus, Project, valid_token_env};

const GRAPHQL: &str = "https://api.github.com/graphql";
const TIMEOUT: Duration = Duration::from_secs(30);
/// Repositories come most recently pushed first; older ones are reachable once onboarded.
const REPO_PAGES: usize = 2;
const ISSUE_PAGES: usize = 5;
pub const DEFAULT_TOKEN_ENVS: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];
const NO_DESCRIPTION: &str = "GitHub repository";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct GitHubConfig {
    /// Written by an earlier build's on/off switch; ignored and dropped on the next save.
    #[serde(rename = "enabled")]
    _enabled: Option<bool>,
    /// Read the token from this variable instead of GH_TOKEN, GITHUB_TOKEN or `gh auth token`.
    pub token_env: Option<String>,
}

/// `owner/repo` as GitHub allows the two names.
pub fn valid_repo(key: &str) -> bool {
    let Some((owner, name)) = key.split_once('/') else {
        return false;
    };
    (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `owner/repo#42` → (`owner/repo`, 42).
pub fn split_ticket(ticket: &str) -> Option<(&str, u64)> {
    let (repo, number) = ticket.rsplit_once('#')?;
    let valid = valid_repo(repo)
        && (1..=12).contains(&number.len())
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit());
    if !valid {
        return None;
    }
    Some((repo, number.parse().ok()?))
}

/// A path and branch component for a ticket: `owner/.github#42` → `github-42`.
pub fn slug(repo: &str, number: u64) -> String {
    let name = repo.rsplit_once('/').map_or(repo, |(_, name)| name);
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches('-');
    format!("{}-{number}", if name.is_empty() { "issue" } else { name })
}

/// What an agent prompt calls the ticket, with a way to read it.
pub fn describe(repo: &str, number: u64) -> String {
    format!("GitHub issue {repo}#{number} (read it with `gh issue view {number} --repo {repo}`)")
}

pub struct GitHub {
    client: Client,
    token: Zeroizing<String>,
    /// Where the token came from, for messages: `gh` or a variable name.
    pub source: String,
    login: OnceLock<String>,
}

impl GitHub {
    pub fn new(config: &GitHubConfig) -> Result<Self> {
        let (token, source) = token(config)?;
        ensure!(
            !token.is_empty() && token.bytes().all(|b| (b'!'..=b'~').contains(&b)),
            "GitHub token from {source} must be nonempty printable ASCII without spaces"
        );
        let client = Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("cannot build GitHub HTTP client")?;
        Ok(Self {
            client,
            token,
            source,
            login: OnceLock::new(),
        })
    }

    fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        let response = self
            .client
            .post(GRAPHQL)
            .bearer_auth(self.token.as_str())
            .header(USER_AGENT, concat!("workgents/", env!("CARGO_PKG_VERSION")))
            .header(ACCEPT, "application/json")
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .map_err(reqwest::Error::without_url)
            .context("GitHub request failed")?;
        match response.status() {
            StatusCode::UNAUTHORIZED => bail!(
                "GitHub rejected the token from {}; run `gh auth login` or replace it",
                self.source
            ),
            status if !status.is_success() => bail!("GitHub returned HTTP {status}"),
            _ => {}
        }
        let body: Reply<T> = response
            .json()
            .map_err(reqwest::Error::without_url)
            .context("invalid GitHub response")?;
        if let Some(error) = body.errors.into_iter().next() {
            bail!("GitHub: {}", error.message);
        }
        body.data.context("GitHub returned no data")
    }

    fn login(&self) -> Result<&str> {
        if let Some(login) = self.login.get() {
            return Ok(login);
        }
        #[derive(Deserialize)]
        struct Data {
            viewer: Viewer,
        }
        #[derive(Deserialize)]
        struct Viewer {
            login: String,
        }
        let data: Data = self.graphql("query { viewer { login } }", json!({}))?;
        Ok(self.login.get_or_init(|| data.viewer.login))
    }

    /// Repositories you own, collaborate on or reach through an organization, most recently
    /// pushed first, plus every repository in `known` that the listing missed.
    /// `on_page` sees the repositories so far after each page that has more to come.
    pub fn projects<'a>(
        &self,
        known: impl IntoIterator<Item = &'a str>,
        on_page: &mut dyn FnMut(&[Project]),
    ) -> Result<Vec<Project>> {
        const QUERY: &str = "query($cursor: String) { viewer { repositories(first: 100, after: $cursor, \
            affiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER], \
            ownerAffiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER], \
            orderBy: {field: PUSHED_AT, direction: DESC}, isArchived: false) { \
            pageInfo { hasNextPage endCursor } \
            nodes { nameWithOwner description hasIssuesEnabled } } } }";
        #[derive(Deserialize)]
        struct Data {
            viewer: Viewer,
        }
        #[derive(Deserialize)]
        struct Viewer {
            repositories: Page<Repo>,
        }
        let known: BTreeSet<&str> = known.into_iter().filter(|key| valid_repo(key)).collect();
        // Onboarded and mapped repositories the listing has not reached yet go last.
        let with_known =
            |listed: &[Project]| {
                let keys: BTreeSet<&str> = listed.iter().map(|p| p.key.as_str()).collect();
                let mut projects = listed.to_vec();
                projects.extend(known.iter().filter(|key| !keys.contains(*key)).map(|key| {
                    Project {
                        key: (*key).to_owned(),
                        name: NO_DESCRIPTION.into(),
                    }
                }));
                projects
            };
        let mut projects = Vec::new();
        let mut cursor = None::<String>;
        for i in 0..REPO_PAGES {
            let data: Data = self.graphql(QUERY, json!({ "cursor": cursor }))?;
            let page = data.viewer.repositories;
            projects.extend(page.nodes.into_iter().filter_map(Repo::project));
            match page.page_info.next() {
                Some(next) if i + 1 < REPO_PAGES => {
                    on_page(&with_known(&projects));
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(with_known(&projects))
    }

    /// Issues (never pull requests), most recently updated first. GitHub has no sprints, so
    /// `query.filter` is ignored. `on_page` sees the issues so far after each page that has
    /// more to come; returning false stops and returns them as incomplete.
    pub fn issues(
        &self,
        repo: &str,
        query: IssueQuery,
        on_page: &mut dyn FnMut(&[Issue]) -> bool,
    ) -> Result<IssueListing> {
        const QUERY: &str = "query($owner: String!, $name: String!, $cursor: String, \
            $states: [IssueState!], $filter: IssueFilters) { viewer { login } \
            repository(owner: $owner, name: $name) { \
            issues(first: 100, after: $cursor, states: $states, filterBy: $filter, \
            orderBy: {field: UPDATED_AT, direction: DESC}) { \
            pageInfo { hasNextPage endCursor } \
            nodes { number title state stateReason issueType { name } \
            parent { number repository { nameWithOwner } } \
            assignees(first: 10) { totalCount nodes { login } } \
            labels(first: 20) { nodes { name } } } } } }";
        #[derive(Deserialize)]
        struct Data {
            viewer: Login,
            repository: Option<Repository>,
        }
        #[derive(Deserialize)]
        struct Repository {
            issues: Page<GitHubIssue>,
        }
        ensure!(valid_repo(repo), "invalid GitHub repository {repo:?}");
        let (owner, name) = repo.split_once('/').unwrap();
        let states = match query.status {
            IssueStatus::All => json!(["OPEN", "CLOSED"]),
            IssueStatus::Todo | IssueStatus::InProgress => json!(["OPEN"]),
            IssueStatus::Done => json!(["CLOSED"]),
        };
        let filter = if query.mine {
            json!({ "assignee": self.login()? })
        } else {
            json!({})
        };
        let mut issues = Vec::new();
        let mut cursor = None::<String>;
        for _ in 0..ISSUE_PAGES {
            let data: Data = self.graphql(
                QUERY,
                json!({ "owner": owner, "name": name, "cursor": cursor,
                        "states": states, "filter": filter }),
            )?;
            let login = self.login.get_or_init(|| data.viewer.login);
            let page = data
                .repository
                .with_context(|| format!("GitHub repository {repo} not found or not visible"))?
                .issues;
            issues.extend(
                page.nodes
                    .into_iter()
                    .map(|issue| issue.into_issue(repo, login))
                    .filter(|issue| {
                        query.status == IssueStatus::All || issue.category == Some(query.status)
                    }),
            );
            match page.page_info.next() {
                Some(_) if !on_page(&issues) => break,
                Some(next) => cursor = Some(next),
                None => {
                    return Ok(IssueListing {
                        issues,
                        incomplete: false,
                    });
                }
            }
        }
        Ok(IssueListing {
            issues,
            incomplete: true,
        })
    }
}

fn token(config: &GitHubConfig) -> Result<(Zeroizing<String>, String)> {
    if let Some(name) = &config.token_env {
        ensure!(
            valid_token_env(name),
            "[github] token_env must be a valid variable name"
        );
        let token = std::env::var(name).map_err(|_| anyhow!("No GitHub token in {name}"))?;
        return Ok((Zeroizing::new(token), name.clone()));
    }
    for name in DEFAULT_TOKEN_ENVS {
        if let Ok(token) = std::env::var(name)
            && !token.trim().is_empty()
        {
            return Ok((Zeroizing::new(token.trim().to_owned()), name.into()));
        }
    }
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => {
                anyhow!("GitHub needs a token: install gh and run `gh auth login`, or set GH_TOKEN")
            }
            _ => anyhow!("could not run gh: {error}"),
        })?;
    let stdout = Zeroizing::new(output.stdout);
    ensure!(
        output.status.success(),
        "gh is not signed in to github.com; run `gh auth login` or set GH_TOKEN"
    );
    let token = std::str::from_utf8(&stdout).context("gh printed a token that is not UTF-8")?;
    Ok((Zeroizing::new(token.trim().to_owned()), "gh".into()))
}

#[derive(Deserialize)]
struct Reply<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Deserialize)]
struct GraphQlError {
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    page_info: PageInfo,
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl PageInfo {
    fn next(self) -> Option<String> {
        self.end_cursor.filter(|_| self.has_next_page)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repo {
    name_with_owner: String,
    description: Option<String>,
    has_issues_enabled: bool,
}

impl Repo {
    fn project(self) -> Option<Project> {
        (self.has_issues_enabled && valid_repo(&self.name_with_owner)).then(|| Project {
            key: self.name_with_owner,
            name: self
                .description
                .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| NO_DESCRIPTION.into()),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitHubIssue {
    number: u64,
    title: String,
    state: String,
    state_reason: Option<String>,
    issue_type: Option<Named>,
    parent: Option<Parent>,
    assignees: Assignees,
    labels: Nodes<Named>,
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Parent {
    number: u64,
    repository: ParentRepo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParentRepo {
    name_with_owner: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Assignees {
    total_count: u64,
    #[serde(default)]
    nodes: Vec<Login>,
}

impl Assignees {
    /// Whether `login` is assigned; `None` if the list was cut short without it.
    fn include(&self, login: &str) -> Option<bool> {
        if self.nodes.iter().any(|node| node.login == login) {
            Some(true)
        } else {
            (self.total_count <= self.nodes.len() as u64).then_some(false)
        }
    }
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

impl GitHubIssue {
    fn into_issue(self, repo: &str, login: &str) -> Issue {
        let labels: Vec<String> = self
            .labels
            .nodes
            .into_iter()
            .map(|l| l.name.to_lowercase())
            .collect();
        let started = self.assignees.total_count > 0
            || labels
                .iter()
                .any(|l| matches!(l.as_str(), "in progress" | "in-progress" | "wip" | "doing"));
        let (status, category) = match (self.state.as_str(), self.state_reason.as_deref()) {
            ("OPEN", _) if started => ("In progress", IssueStatus::InProgress),
            ("OPEN", _) => ("Open", IssueStatus::Todo),
            (_, Some("NOT_PLANNED")) => ("Not planned", IssueStatus::Done),
            (_, Some("DUPLICATE")) => ("Duplicate", IssueStatus::Done),
            _ => ("Closed", IssueStatus::Done),
        };
        // Repositories without issue types often say the same with a label.
        let issue_type = self.issue_type.map(|t| t.name).or_else(|| {
            labels.iter().find_map(|label| {
                let name = match label.as_str() {
                    "bug" => "Bug",
                    "epic" => "Epic",
                    "enhancement" | "feature" => "Feature",
                    "task" | "chore" => "Task",
                    _ => return None,
                };
                Some(name.to_owned())
            })
        });
        Issue {
            key: format!("{repo}#{}", self.number),
            summary: self.title,
            status: status.into(),
            parent: self
                .parent
                .map(|p| format!("{}#{}", p.repository.name_with_owner, p.number)),
            issue_type: Some(issue_type.unwrap_or_else(|| "Issue".into())),
            category: Some(category),
            mine: self.assignees.include(login),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_keys_follow_github_names() {
        for key in ["cli/cli", "skippednote/workgents", "a-b/c.d_e", "o/.github"] {
            assert!(valid_repo(key), "{key}");
        }
        for key in [
            "cli", "/cli", "cli/", "-x/y", "x/-y", "x/..", "x/.", "x/y/z", "x/y z", "x/y#1", "APP",
        ] {
            assert!(!valid_repo(key), "{key}");
        }
    }

    #[test]
    fn tickets_split_into_repository_and_number() {
        assert_eq!(split_ticket("cli/cli#42"), Some(("cli/cli", 42)));
        for ticket in [
            "cli/cli#",
            "cli/cli#042",
            "cli/cli#4 2",
            "cli#4",
            "cli/cli#-1",
            "APP-1",
        ] {
            assert_eq!(split_ticket(ticket), None, "{ticket}");
        }
    }

    #[test]
    fn slugs_are_safe_path_and_branch_components() {
        assert_eq!(slug("cli/cli", 42), "cli-42");
        assert_eq!(slug("o/.github", 7), "github-7");
        assert_eq!(slug("o/a.b..c", 1), "a-b--c-1");
        assert_eq!(slug("o/...", 3), "issue-3");
    }

    fn issue(value: Value) -> Issue {
        serde_json::from_value::<GitHubIssue>(value)
            .unwrap()
            .into_issue("o/r", "me")
    }

    #[test]
    fn mine_is_known_only_from_a_full_assignee_list() {
        let assigned = |total: u64, logins: &[&str]| {
            issue(json!({
                "number": 1, "title": "T", "state": "OPEN", "stateReason": null,
                "issueType": null, "parent": null, "labels": {"nodes": []},
                "assignees": {"totalCount": total,
                    "nodes": logins.iter().map(|l| json!({"login": l})).collect::<Vec<_>>()},
            }))
            .mine
        };
        assert_eq!(assigned(0, &[]), Some(false));
        assert_eq!(assigned(1, &["me"]), Some(true));
        assert_eq!(assigned(2, &["you", "them"]), Some(false));
        assert_eq!(
            assigned(11, &["you"]),
            None,
            "a cut-short list cannot rule you out"
        );
        assert_eq!(assigned(11, &["me"]), Some(true));
    }

    #[test]
    fn issues_map_state_type_and_parent() {
        let open = issue(json!({
            "number": 3, "title": "Crash", "state": "OPEN", "stateReason": null,
            "issueType": null, "parent": {"number": 1, "repository": {"nameWithOwner": "o/r"}},
            "assignees": {"totalCount": 0}, "labels": {"nodes": [{"name": "Bug"}]}
        }));
        assert_eq!(open.key, "o/r#3");
        assert_eq!(open.parent.as_deref(), Some("o/r#1"));
        assert_eq!(open.issue_type.as_deref(), Some("Bug"));
        assert_eq!(
            (open.status.as_str(), open.category),
            ("Open", Some(IssueStatus::Todo))
        );

        let started = issue(json!({
            "number": 4, "title": "Epic", "state": "OPEN", "stateReason": "REOPENED",
            "issueType": {"name": "Feature"}, "parent": null,
            "assignees": {"totalCount": 1}, "labels": {"nodes": []}
        }));
        assert_eq!(started.issue_type.as_deref(), Some("Feature"));
        assert_eq!(started.category, Some(IssueStatus::InProgress));

        let dropped = issue(json!({
            "number": 5, "title": "x", "state": "CLOSED", "stateReason": "NOT_PLANNED",
            "issueType": null, "parent": null,
            "assignees": {"totalCount": 0}, "labels": {"nodes": []}
        }));
        assert_eq!(dropped.issue_type.as_deref(), Some("Issue"));
        assert_eq!(
            (dropped.status.as_str(), dropped.category),
            ("Not planned", Some(IssueStatus::Done))
        );
    }

    #[test]
    fn repositories_without_issues_are_skipped() {
        let repo = |issues| Repo {
            name_with_owner: "o/r".into(),
            description: Some("  Two\n words ".into()),
            has_issues_enabled: issues,
        };
        assert_eq!(repo(false).project(), None);
        assert_eq!(repo(true).project().unwrap().name, "Two words");
    }
}
