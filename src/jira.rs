use std::collections::HashSet;
use std::io::BufRead;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, Url};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use zeroize::Zeroizing;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PROJECT_PAGE_SIZE: usize = 50;
const ISSUE_PAGE_SIZE: usize = 100;
const MCP_PROTOCOL: &str = "2025-06-18";
const MCP_SESSION_HEADER: &str = "mcp-session-id";
const MCP_VERSION_HEADER: &str = "mcp-protocol-version";

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum JiraConfig {
    #[default]
    Demo,
    Rest {
        base_url: String,
        email: String,
        token_env: String,
    },
    Mcp {
        url: String,
        cloud_id: String,
        token_env: String,
        email: Option<String>,
    },
    #[serde(rename = "mcp_oauth")]
    McpOAuth {
        #[serde(default)]
        cloud_id: String,
    },
}

pub const DEFAULT_TOKEN_ENVS: [&str; 2] = ["JIRA_API_TOKEN", "ATLASSIAN_MCP_TOKEN"];
pub const ATLASSIAN_MCP_V2: &str = "https://mcp.atlassian.com/v2/mcp?tools=all";

fn is_official_mcp(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("mcp.atlassian.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn is_mcp_v2(url: &Url) -> bool {
    url.path().trim_end_matches('/') == "/v2/mcp"
}

// Prefill the upgrade in setup rather than forwarding a saved credential automatically.
pub fn mcp_setup_url(value: &str) -> &str {
    if Url::parse(value).is_ok_and(|url| {
        is_official_mcp(&url)
            && url.query().is_none()
            && matches!(
                url.path().trim_end_matches('/'),
                "/v1/mcp" | "/v1/mcp/authv2" | "/v2/mcp"
            )
    }) {
        ATLASSIAN_MCP_V2
    } else {
        value
    }
}

impl JiraConfig {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Demo => "DEMO",
            Self::Rest { .. } => "JIRA / TOKEN",
            Self::Mcp { url, .. } if Url::parse(url).is_ok_and(|url| is_mcp_v2(&url)) => {
                "JIRA / MCP V2"
            }
            Self::Mcp { .. } => "JIRA / MCP",
            Self::McpOAuth { .. } => "JIRA / MCP V2 OAUTH",
        }
    }

    /// Which Jira site these settings reach, to tell whether saved lists still apply.
    pub fn identity(&self) -> String {
        match self {
            Self::Demo => "demo".into(),
            Self::Rest { base_url, .. } => format!("rest {base_url}"),
            Self::Mcp { url, cloud_id, .. } => format!("mcp {url} {cloud_id}"),
            Self::McpOAuth { cloud_id } => format!("oauth {cloud_id}"),
        }
    }

    pub fn token_env(&self) -> Option<&str> {
        match self {
            Self::Demo | Self::McpOAuth { .. } => None,
            Self::Rest { token_env, .. } | Self::Mcp { token_env, .. } => Some(token_env),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Project {
    pub key: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Issue {
    pub key: String,
    pub summary: String,
    pub status: String,
    pub parent: Option<String>,
    pub issue_type: Option<String>,
    /// Jira's status category; `All` never appears here.
    pub category: Option<IssueStatus>,
    /// Assigned to you; `None` when the source could not tell.
    #[serde(default)]
    pub mine: Option<bool>,
}

pub struct IssueListing {
    pub issues: Vec<Issue>,
    pub incomplete: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub enum IssueFilter {
    ActiveSprint,
    Backlog,
    FutureSprint,
    #[default]
    All,
}

impl IssueFilter {
    pub const ALL: [Self; 4] = [
        Self::ActiveSprint,
        Self::Backlog,
        Self::FutureSprint,
        Self::All,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ActiveSprint => "Active sprint",
            Self::Backlog => "Backlog",
            Self::FutureSprint => "Future sprint",
            Self::All => "All issues",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct IssueQuery {
    pub filter: IssueFilter,
    pub mine: bool,
    pub status: IssueStatus,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub enum IssueStatus {
    #[default]
    All,
    Todo,
    InProgress,
    Done,
}

impl IssueStatus {
    pub const ALL: [Self; 4] = [Self::All, Self::Todo, Self::InProgress, Self::Done];

    pub fn label(self) -> &'static str {
        self.category().unwrap_or("All statuses")
    }

    fn category(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Todo => Some("To Do"),
            Self::InProgress => Some("In Progress"),
            Self::Done => Some("Done"),
        }
    }
}

/// A Jira client and, once looked up, your account ID (for Mine).
pub struct Jira(Backend, OnceLock<Option<String>>);

enum Backend {
    Demo,
    Rest(Http),
    Mcp {
        http: Http,
        cloud_id: String,
        oauth: bool,
    },
}

impl Jira {
    pub fn new(config: JiraConfig) -> Result<Self> {
        Self::with_token(config, None)
    }

    pub fn with_token(config: JiraConfig, token: Option<Zeroizing<String>>) -> Result<Self> {
        Ok(Self(
            match config {
                JiraConfig::Demo => Backend::Demo,
                JiraConfig::Rest {
                    base_url,
                    email,
                    token_env,
                } => Backend::Rest(Http::new(&base_url, &token_env, Some(email), token, false)?),
                JiraConfig::Mcp {
                    url,
                    cloud_id,
                    token_env,
                    email,
                } => {
                    ensure!(!cloud_id.trim().is_empty(), "Jira MCP cloud_id is empty");
                    Backend::Mcp {
                        http: Http::new(&url, &token_env, email, token, true)?,
                        cloud_id,
                        oauth: false,
                    }
                }
                JiraConfig::McpOAuth { cloud_id } => {
                    let token = token.context("Press s and Enter to sign in to Atlassian MCP")?;
                    Backend::Mcp {
                        http: Http::new(
                            ATLASSIAN_MCP_V2,
                            DEFAULT_TOKEN_ENVS[1],
                            None,
                            Some(token),
                            true,
                        )?,
                        cloud_id,
                        oauth: true,
                    }
                }
            },
            OnceLock::new(),
        ))
    }

    pub fn connect_projects(&mut self) -> Result<Vec<Project>> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        if let Backend::Mcp {
            http,
            cloud_id,
            oauth: true,
        } = &mut self.0
        {
            let mut session = McpSession::initialize(http, Some(deadline))?;
            if cloud_id.is_empty() {
                let resources = session
                    .call("getAccessibleAtlassianResources", json!({}))
                    .context("Could not detect your Atlassian site. Enter its Cloud ID in Jira setup and try again")?;
                *cloud_id = only_cloud_id(&resources)?;
            }
            return session.v2_projects(cloud_id);
        }
        if let Backend::Rest(http) = &self.0 {
            // Project search may succeed anonymously; verify the account first.
            let identity: Value = send(
                http.request_until(Method::GET, http.rest_url("myself"), Some(deadline))?
                    .header(ACCEPT, "application/json"),
                "Jira REST authentication",
            )?
            .json()
            .map_err(|_| anyhow::anyhow!("Jira REST did not return an account"))?;
            ensure!(
                identity["accountId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()),
                "Jira REST did not return an authenticated account"
            );
        }
        self.projects_until(Some(deadline))
    }

    pub fn oauth_cloud_id(&self) -> Option<&str> {
        match &self.0 {
            Backend::Mcp {
                cloud_id,
                oauth: true,
                ..
            } => Some(cloud_id),
            _ => None,
        }
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        self.projects_until(None)
    }

    fn projects_until(&self, deadline: Option<Instant>) -> Result<Vec<Project>> {
        match &self.0 {
            Backend::Demo => Ok(vec![Project {
                key: "DEMO".into(),
                name: "Workgents Demo".into(),
            }]),
            Backend::Rest(http) => {
                let url = http.rest_url("project/search");
                collect_projects(PROJECT_PAGE_SIZE, |start_at| {
                    send(
                        http.request_until(Method::GET, url.clone(), deadline)?
                            .header(ACCEPT, "application/json")
                            .query(&[("startAt", start_at), ("maxResults", PROJECT_PAGE_SIZE)]),
                        "Jira REST projects",
                    )?
                    .json::<ProjectPage>()
                    .map_err(reqwest::Error::without_url)
                    .context("invalid Jira REST project page")
                    .map(Projects::Paged)
                })
            }
            Backend::Mcp { http, cloud_id, .. } => {
                let mut session = McpSession::initialize(http, deadline)?;
                if is_mcp_v2(&http.url) {
                    return session.v2_projects(cloud_id);
                }
                collect_projects(PROJECT_PAGE_SIZE, |start_at| {
                    session.call(
                        "getVisibleJiraProjects",
                        json!({
                            "cloudId": cloud_id, "action": "view", "expandIssueTypes": false,
                            "startAt": start_at, "maxResults": PROJECT_PAGE_SIZE,
                        }),
                    )
                })
            }
        }
    }

    /// Every matching issue. `on_page` sees the issues so far after each page that has
    /// more to come; returning false stops the search and returns them as incomplete.
    pub fn issues(
        &self,
        project: &str,
        query: IssueQuery,
        on_page: &mut dyn FnMut(&[Issue]) -> bool,
    ) -> Result<IssueListing> {
        std::thread::scope(|scope| {
            // Look up your account alongside the first page, once per client.
            let lookup = self.1.get().is_none().then(|| scope.spawn(|| self.me()));
            let (mut listing, assignees) = self.search_issues(project, query, on_page)?;
            let me = match lookup {
                Some(lookup) => lookup.join().ok().flatten(),
                None => self.me(),
            };
            // Mark your issues so Mine can be applied to this list without another search.
            for (issue, assignee) in listing.issues.iter_mut().zip(assignees) {
                issue.mine = match assignee {
                    Assignee::Unknown => None,
                    Assignee::Nobody => Some(false),
                    Assignee::Account(id) => me.map(|me| me == id),
                };
            }
            Ok(listing)
        })
    }

    /// Your account ID, looked up once per client; `None` if Jira would not say.
    fn me(&self) -> Option<&str> {
        self.1.get_or_init(|| self.account_id().ok()).as_deref()
    }

    fn account_id(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Account {
            #[serde(rename = "accountId", alias = "account_id")]
            account_id: String,
        }
        let account: Account = match &self.0 {
            Backend::Demo => return Ok(DEMO_ACCOUNT.into()),
            Backend::Rest(http) => send(
                http.request_until(Method::GET, http.rest_url("myself"), None)?
                    .header(ACCEPT, "application/json"),
                "Jira REST account",
            )?
            .json()
            .map_err(reqwest::Error::without_url)
            .context("invalid Jira REST account")?,
            Backend::Mcp { http, .. } => {
                McpSession::initialize(http, None)?.call("atlassianUserInfo", json!({}))?
            }
        };
        ensure!(
            !account.account_id.is_empty(),
            "Jira returned no account ID"
        );
        Ok(account.account_id)
    }

    fn search_issues(
        &self,
        project: &str,
        query: IssueQuery,
        on_page: &mut dyn FnMut(&[Issue]) -> bool,
    ) -> Result<(IssueListing, Vec<Assignee>)> {
        let jql = issue_jql(project, query)?;
        match &self.0 {
            Backend::Demo => {
                let issues = demo_issues(project, query);
                let assignees = issues
                    .iter()
                    .map(|issue| match issue.mine {
                        Some(true) => Assignee::Account(DEMO_ACCOUNT.into()),
                        _ => Assignee::Nobody,
                    })
                    .collect();
                Ok((
                    IssueListing {
                        issues,
                        incomplete: false,
                    },
                    assignees,
                ))
            }
            Backend::Rest(http) => {
                let url = http.rest_url("search/jql");
                collect_issues(&jql, on_page, |args| {
                    send(
                        http.request_until(Method::POST, url.clone(), None)?
                            .header(ACCEPT, "application/json")
                            .json(&args),
                        "Jira REST issue search",
                    )?
                    .json()
                    .map_err(reqwest::Error::without_url)
                    .context("invalid Jira REST issue page")
                })
            }
            Backend::Mcp { http, cloud_id, .. } => {
                let mut session = McpSession::initialize(http, None)?;
                // Atlassian v2 filters even requested fields through its response view, and
                // the default compact view can drop parent links and status categories.
                // Servers without the argument reject it, so retry with the default view.
                let view = is_mcp_v2(&http.url).then_some("evidence");
                let mut search = |view: Option<&str>| {
                    collect_issues(&jql, &mut *on_page, |mut args| {
                        args["cloudId"] = json!(cloud_id);
                        if let Some(view) = view {
                            args["view"] = json!(view);
                        }
                        session
                            .call::<McpIssuePage>("searchJiraIssuesUsingJql", args)
                            .map(IssuePage::from)
                    })
                };
                match search(view) {
                    Err(_) if view.is_some() => search(None),
                    result => result,
                }
            }
        }
    }
}

fn only_cloud_id(result: &Value) -> Result<String> {
    let resources = result.as_array().or_else(|| result["resources"].as_array());
    let ids: HashSet<_> = resources
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item["id"]
                .as_str()
                .or_else(|| item["cloudId"].as_str())
                .filter(|s| !s.is_empty())
        })
        .collect();
    match ids.len() {
        0 => {
            bail!("No Atlassian site was returned. Enter its Cloud ID in Jira setup and try again.")
        }
        1 => Ok(ids.into_iter().next().expect("one site ID").to_owned()),
        _ => bail!(
            "More than one Atlassian site is available. Enter its Cloud ID in Jira setup and try again."
        ),
    }
}

fn issue_jql(project: &str, query: IssueQuery) -> Result<String> {
    let mut bytes = project.bytes();
    ensure!(
        bytes.next().is_some_and(|b| b.is_ascii_uppercase())
            && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
        "invalid Jira project key"
    );
    let sprint_clause = match query.filter {
        IssueFilter::ActiveSprint => " AND sprint IN openSprints()",
        IssueFilter::Backlog => {
            " AND statusCategory != Done AND (sprint IS EMPTY OR (sprint NOT IN openSprints() AND sprint NOT IN futureSprints()))"
        }
        IssueFilter::FutureSprint => " AND sprint IN futureSprints()",
        IssueFilter::All => "",
    };
    let mut jql = format!(r#"project = "{project}"{sprint_clause}"#);
    if query.mine {
        jql.push_str(" AND assignee = currentUser()");
    }
    if let Some(category) = query.status.category() {
        jql.push_str(&format!(r#" AND statusCategory = "{category}""#));
    }
    jql.push_str(" ORDER BY key ASC");
    Ok(jql)
}

fn demo_issues(project: &str, query: IssueQuery) -> Vec<Issue> {
    if project != "DEMO" {
        return Vec::new();
    }
    [
        (
            IssueFilter::ActiveSprint,
            "DEMO-1",
            "Build the issue picker",
            IssueStatus::InProgress,
            true,
            Some("DEMO-4"),
            "Story",
        ),
        (
            IssueFilter::Backlog,
            "DEMO-2",
            "Document the Jira setup",
            IssueStatus::Todo,
            true,
            Some("DEMO-4"),
            "Task",
        ),
        (
            IssueFilter::FutureSprint,
            "DEMO-3",
            "Add a project overview",
            IssueStatus::Todo,
            false,
            Some("DEMO-1"),
            "Sub-task",
        ),
        (
            IssueFilter::ActiveSprint,
            "DEMO-4",
            "Create the demo project",
            IssueStatus::Done,
            true,
            None,
            "Epic",
        ),
    ]
    .into_iter()
    .filter(|(group, _, _, status, mine, _, _)| {
        (query.filter == IssueFilter::All || query.filter == *group)
            && (!query.mine || *mine)
            && (query.status == IssueStatus::All || query.status == *status)
    })
    .map(
        |(_, key, summary, status, mine, parent, issue_type)| Issue {
            key: key.into(),
            summary: summary.into(),
            status: status.label().into(),
            parent: parent.map(str::to_owned),
            issue_type: Some(issue_type.into()),
            category: Some(status),
            mine: Some(mine),
        },
    )
    .collect()
}

struct Http {
    client: Client,
    url: Url,
    email: Option<String>,
    token: Zeroizing<String>,
}

impl Http {
    fn new(
        url: &str,
        token_env: &str,
        email: Option<String>,
        token: Option<Zeroizing<String>>,
        mcp: bool,
    ) -> Result<Self> {
        let mut url = Url::parse(url).context("invalid Jira endpoint URL")?;
        // Use Atlassian's flat tool catalog so read-only tools can be called directly.
        let official_v2 = mcp && is_official_mcp(&url) && is_mcp_v2(&url);
        if official_v2 && url.query().is_none() {
            url.set_query(Some("tools=all"));
        }
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && local),
            "Jira endpoint must use HTTPS (HTTP is allowed only on loopback)"
        );
        ensure!(
            url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && (url.query().is_none() || (official_v2 && url.query() == Some("tools=all")))
                && url.fragment().is_none(),
            "Jira endpoint must have a host and no embedded credentials or fragment; only official MCP v2 supports ?tools=all"
        );
        if let Some(email) = &email {
            ensure!(
                !email.trim().is_empty() && !email.contains(':'),
                "invalid Jira Basic auth email"
            );
        }
        ensure!(
            valid_token_env(token_env),
            "Jira token environment variable must be a valid variable name"
        );
        let token = match token {
            Some(token) => token,
            None => Zeroizing::new(std::env::var(token_env).map_err(|_| {
                anyhow::anyhow!("No Jira token in {token_env}; enter one in Jira setup (s)")
            })?),
        };
        ensure!(
            !token.is_empty() && token.bytes().all(|b| (b'!'..=b'~').contains(&b)),
            "Jira token must be nonempty and contain only printable ASCII without spaces"
        );
        let mut client = Client::builder().redirect(reqwest::redirect::Policy::none());
        if local {
            client = client.no_proxy();
        }
        let client = client.build().context("cannot build Jira HTTP client")?;
        Ok(Self {
            client,
            url,
            email,
            token,
        })
    }

    fn request_until(
        &self,
        method: Method,
        url: Url,
        deadline: Option<Instant>,
    ) -> Result<RequestBuilder> {
        // During setup, every request shares a deadline. Other requests each have a timeout.
        let timeout = deadline.map_or(REQUEST_TIMEOUT, |end| {
            end.saturating_duration_since(Instant::now())
        });
        ensure!(!timeout.is_zero(), "Jira connection timed out");
        let request = self.client.request(method, url).timeout(timeout);
        Ok(match &self.email {
            Some(email) => request.basic_auth(email, Some(self.token.as_str())),
            None => request.bearer_auth(self.token.as_str()),
        })
    }

    fn rest_url(&self, resource: &str) -> Url {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .expect("HTTP URL has path segments")
            .pop_if_empty()
            .extend(["rest", "api", "3"])
            .extend(resource.split('/'));
        url
    }
}

pub fn valid_token_env(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn send(request: RequestBuilder, operation: &str) -> Result<Response> {
    let response = request
        .send()
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("{operation} request failed"))?;
    ensure!(
        response.status().is_success(),
        "{operation} returned HTTP {}",
        response.status()
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectPage {
    #[serde(alias = "projects")]
    values: Vec<Project>,
    start_at: Option<usize>,
    max_results: Option<usize>,
    total: Option<usize>,
    is_last: Option<bool>,
    next_page: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Projects {
    Paged(ProjectPage),
    List(Vec<Project>),
}

fn collect_projects(
    page_size: usize,
    mut fetch: impl FnMut(usize) -> Result<Projects>,
) -> Result<Vec<Project>> {
    let mut projects = Vec::new();
    let mut seen = HashSet::new();
    let mut offset = 0;
    loop {
        let (values, has_more) = match fetch(offset)? {
            Projects::List(values) => {
                let has_more = values.len() >= page_size;
                (values, has_more)
            }
            Projects::Paged(page) => {
                ensure!(
                    page.start_at.is_none_or(|start| start == offset),
                    "Jira returned an unexpected project page offset"
                );
                let end = offset + page.values.len();
                let has_next_link = page.next_page.is_some_and(|url| !url.is_empty());
                let more_by_total = page.total.map(|total| end < total);
                ensure!(
                    page.is_last != Some(true) || (!has_next_link && more_by_total != Some(true)),
                    "Jira returned conflicting project pagination metadata"
                );
                let has_more = has_next_link
                    || page
                        .is_last
                        .map(|last| !last)
                        .or(more_by_total)
                        .unwrap_or_else(|| {
                            page.values.len()
                                >= page
                                    .max_results
                                    .filter(|&size| size > 0)
                                    .unwrap_or(page_size)
                        });
                (page.values, has_more)
            }
        };
        ensure!(
            !has_more || !values.is_empty(),
            "Jira project pagination made no progress"
        );
        offset += values.len();
        for project in values {
            ensure!(
                seen.insert(project.key.clone()),
                "Jira repeated a project across results; pagination may be unsupported or the project list changed"
            );
            projects.push(project);
        }
        if !has_more {
            return Ok(projects);
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuePage {
    issues: Vec<JiraIssue>,
    next_page_token: Option<String>,
    is_last: Option<bool>,
    total: Option<usize>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum McpIssuePage {
    Flat(IssuePage),
    Connection { issues: IssueConnection },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueConnection {
    nodes: Vec<JiraIssue>,
    total_count: Option<usize>,
    remaining_count: Option<usize>,
    page_info: Option<IssuePageInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuePageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl From<McpIssuePage> for IssuePage {
    fn from(page: McpIssuePage) -> Self {
        let connection = match page {
            McpIssuePage::Flat(page) => return page,
            McpIssuePage::Connection { issues } => issues,
        };
        let has_next = connection
            .page_info
            .as_ref()
            .is_some_and(|page| page.has_next_page);
        let remaining = connection.remaining_count.unwrap_or(0);
        Self {
            issues: connection.nodes,
            is_last: Some(!has_next && remaining == 0),
            next_page_token: connection
                .page_info
                .filter(|page| page.has_next_page)
                .and_then(|page| page.end_cursor),
            total: connection.total_count,
        }
    }
}

#[derive(Deserialize)]
struct JiraIssue {
    key: String,
    fields: IssueFields,
}

#[derive(Deserialize)]
struct IssueFields {
    summary: String,
    status: Option<JiraIssueStatus>,
    parent: Option<JiraIssueParent>,
    #[serde(rename = "issuetype")]
    issue_type: Option<JiraIssueType>,
    /// Missing (`None`) is not the same as unassigned (`Some(None)`).
    #[serde(default, deserialize_with = "present")]
    assignee: Option<Option<JiraAssignee>>,
}

#[derive(Deserialize)]
struct JiraAssignee {
    #[serde(rename = "accountId")]
    account_id: Option<String>,
}

/// Deserializes a field that is present, including as null, to `Some`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct JiraIssueType {
    name: Option<String>,
}

#[derive(Deserialize)]
struct JiraIssueParent {
    key: Option<String>,
}

#[derive(Deserialize)]
struct JiraIssueStatus {
    name: String,
    #[serde(rename = "statusCategory")]
    category: Option<JiraStatusCategory>,
}

#[derive(Deserialize)]
struct JiraStatusCategory {
    key: Option<String>,
}

impl JiraIssueStatus {
    fn category(&self) -> Option<IssueStatus> {
        match self.category.as_ref()?.key.as_deref()? {
            "new" => Some(IssueStatus::Todo),
            "indeterminate" => Some(IssueStatus::InProgress),
            "done" => Some(IssueStatus::Done),
            _ => None,
        }
    }
}

/// Who an issue is assigned to, as far as the search said.
enum Assignee {
    /// The response left the field out.
    Unknown,
    Nobody,
    Account(String),
}

const DEMO_ACCOUNT: &str = "demo";

fn collect_issues(
    jql: &str,
    on_page: &mut dyn FnMut(&[Issue]) -> bool,
    mut fetch: impl FnMut(Value) -> Result<IssuePage>,
) -> Result<(IssueListing, Vec<Assignee>)> {
    let mut issues = Vec::new();
    let mut assignees = Vec::new();
    let mut seen_tokens = HashSet::new();
    let mut args = json!({
        "jql": jql, "fields": ["summary", "status", "parent", "issuetype", "assignee"],
        "maxResults": ISSUE_PAGE_SIZE,
    });
    loop {
        let page = fetch(args.clone())?;
        for issue in page.issues {
            assignees.push(match issue.fields.assignee {
                None => Assignee::Unknown,
                Some(None) => Assignee::Nobody,
                Some(Some(JiraAssignee {
                    account_id: Some(id),
                })) => Assignee::Account(id),
                Some(Some(_)) => Assignee::Unknown,
            });
            let category = issue
                .fields
                .status
                .as_ref()
                .and_then(JiraIssueStatus::category);
            issues.push(Issue {
                key: issue.key,
                summary: issue.fields.summary,
                category,
                status: issue
                    .fields
                    .status
                    .map_or_else(|| "Unknown".into(), |status| status.name),
                parent: issue.fields.parent.and_then(|parent| parent.key),
                issue_type: issue
                    .fields
                    .issue_type
                    .and_then(|issue_type| issue_type.name),
                mine: None,
            });
        }
        if let Some(token) = page.next_page_token.filter(|token| !token.is_empty()) {
            ensure!(
                seen_tokens.insert(token.clone()),
                "Jira repeated an issue page token"
            );
            if !on_page(&issues) {
                return Ok((
                    IssueListing {
                        issues,
                        incomplete: true,
                    },
                    assignees,
                ));
            }
            args["nextPageToken"] = json!(token);
        } else {
            let incomplete =
                page.is_last == Some(false) || page.total.is_some_and(|total| total > issues.len());
            ensure!(
                !incomplete || !issues.is_empty(),
                "Jira reported matches but returned no issues or next page token"
            );
            return Ok((IssueListing { issues, incomplete }, assignees));
        }
    }
}

struct McpSession<'a> {
    http: &'a Http,
    deadline: Option<Instant>,
    session_id: Option<HeaderValue>,
    version: Option<HeaderValue>,
    next_id: u64,
}

impl<'a> McpSession<'a> {
    fn initialize(http: &'a Http, deadline: Option<Instant>) -> Result<Self> {
        let mut session = Self {
            http,
            deadline,
            session_id: None,
            version: None,
            next_id: 2,
        };
        let response = session.post(
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                    "protocolVersion": MCP_PROTOCOL, "capabilities": {},
                    "clientInfo": {"name": "workgents", "version": env!("CARGO_PKG_VERSION")},
                }
            }),
            "Jira MCP initialize",
        )?;
        session.session_id = response.headers().get(MCP_SESSION_HEADER).cloned();
        let result = read_rpc(response, 1).context("Jira MCP initialize failed")?;
        let version = result["protocolVersion"]
            .as_str()
            .context("Jira MCP did not negotiate a protocol version")?;
        ensure!(
            matches!(version, "2025-03-26" | "2025-06-18" | "2025-11-25"),
            "Jira MCP negotiated an unsupported Streamable HTTP protocol version"
        );
        session.version = Some(HeaderValue::from_str(version)?);
        session.post(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            "Jira MCP initialized notification",
        )?;
        Ok(session)
    }

    fn post(&self, body: &Value, operation: &str) -> Result<Response> {
        let mut request = self
            .http
            .request_until(Method::POST, self.http.url.clone(), self.deadline)?
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(version) = &self.version {
            request = request.header(MCP_VERSION_HEADER, version);
        }
        if let Some(session_id) = &self.session_id {
            request = request.header(MCP_SESSION_HEADER, session_id);
        }
        send(request.json(body), operation)
    }

    fn rpc(&mut self, method: &str, params: Value, operation: &str) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let response = self.post(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            operation,
        )?;
        read_rpc(response, id).with_context(|| format!("{operation} failed"))
    }

    fn call<T: DeserializeOwned>(&mut self, name: &str, arguments: Value) -> Result<T> {
        let operation = format!("Jira MCP {name}");
        let result = self.rpc(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            &operation,
        )?;
        let decoded = if is_mcp_v2(&self.http.url) {
            decode_mcp_v2_tool_result(result)
        } else {
            decode_tool_result(result)
        };
        decoded.with_context(|| format!("{operation} failed"))
    }

    fn tool_properties(&mut self, name: &str) -> Result<serde_json::Map<String, Value>> {
        let mut params = json!({});
        let mut cursors = HashSet::new();
        loop {
            let result = self.rpc("tools/list", params, "Jira MCP tool catalog")?;
            let tools = result["tools"]
                .as_array()
                .context("invalid Jira MCP tool catalog")?;
            if let Some(tool) = tools.iter().find(|tool| tool["name"] == name) {
                return tool["inputSchema"]["properties"]
                    .as_object()
                    .cloned()
                    .context("Jira MCP project tool has no input properties");
            }
            let Some(cursor) = result["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                bail!(
                    "Jira MCP does not expose {name}; check Jira read permissions and use the v2 flat tool catalog (?tools=all)"
                );
            };
            ensure!(
                cursors.insert(cursor.to_owned()),
                "Jira MCP tool catalog repeated a cursor"
            );
            params = json!({"cursor": cursor});
        }
    }

    fn v2_projects(&mut self, cloud_id: &str) -> Result<Vec<Project>> {
        const TOOL: &str = "listJiraProjects";
        let props = self.tool_properties(TOOL)?;
        let size_key = ["maxResults", "limit"]
            .into_iter()
            .find(|key| props.contains_key(*key));
        let offset_key = ["startAt", "offset"]
            .into_iter()
            .find(|key| props.contains_key(*key));
        let page_size = size_key
            .and_then(|key| props[key]["maximum"].as_u64())
            .filter(|&n| n > 0 && n < PROJECT_PAGE_SIZE as u64)
            .map_or(PROJECT_PAGE_SIZE, |n| n as usize);
        collect_projects(page_size, |offset| {
            let mut args = json!({"cloudId": cloud_id});
            if let Some(key) = size_key {
                args[key] = json!(page_size);
            }
            if let Some(key) = offset_key {
                args[key] = json!(offset);
            } else {
                ensure!(
                    offset == 0,
                    "Jira MCP project tool did not expose offset pagination"
                );
            }
            if props.contains_key("expandIssueTypes") {
                args["expandIssueTypes"] = json!(false);
            }
            if props.contains_key("action") {
                args["action"] = json!("view");
            }
            self.call(TOOL, args)
        })
    }
}

fn read_rpc(response: Response, id: u64) -> Result<Value> {
    let is_sse = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"));
    let message = if is_sse {
        read_sse(std::io::BufReader::new(response), id)?
    } else {
        response
            .json()
            .map_err(reqwest::Error::without_url)
            .context("invalid MCP JSON response")?
    };
    ensure!(
        message["jsonrpc"] == "2.0" && message["id"].as_u64() == Some(id),
        "invalid or mismatched MCP JSON-RPC response"
    );
    if !message["error"].is_null() {
        bail!(
            "MCP JSON-RPC error (code {})",
            message["error"]["code"]
                .as_i64()
                .map_or_else(|| "unknown".into(), |code| code.to_string())
        );
    }
    message
        .get("result")
        .cloned()
        .context("MCP JSON-RPC response is missing its result")
}

fn read_sse(mut reader: impl BufRead, id: u64) -> Result<Value> {
    let mut line = String::new();
    let mut data = String::new();
    let mut first = true;
    while reader
        .read_line(&mut line)
        .context("cannot read MCP event stream")?
        != 0
    {
        let text = line.trim_end_matches(['\r', '\n']);
        let text = if first {
            text.trim_start_matches('\u{feff}')
        } else {
            text
        };
        first = false;
        if text.is_empty() && !data.trim().is_empty() {
            let message: Value =
                serde_json::from_str(&data).context("invalid JSON in MCP event stream")?;
            if message["id"].as_u64() == Some(id) && message.get("method").is_none() {
                return Ok(message);
            }
        }
        if text.is_empty() {
            data.clear();
        } else if let Some(value) = text.strip_prefix("data:") {
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
            data.push('\n');
        }
        line.clear();
    }
    bail!("MCP event stream ended before the JSON-RPC response")
}

fn decode_mcp_v2_tool_result<T: DeserializeOwned>(result: Value) -> Result<T> {
    let mut payload: Value = decode_tool_result(result)?;
    check_mcp_v2_payload(&payload)?;
    // Atlassian v2 wraps the tool payload in `data`, including when the MCP
    // transport delivers it as a single JSON text block. Older payloads can be bare.
    if let Some(data) = payload
        .as_object_mut()
        .and_then(|object| object.remove("data"))
    {
        ensure!(
            data.is_object() || data.is_array(),
            "Invalid Jira MCP v2 data envelope"
        );
        check_mcp_v2_payload(&data)?;
        payload = data;
    }
    serde_json::from_value(payload)
        .map_err(|_| anyhow::anyhow!("Unexpected Jira MCP v2 response shape"))
}

fn check_mcp_v2_payload(payload: &Value) -> Result<()> {
    if let Some(status) = payload["statusCode"]
        .as_u64()
        .filter(|n| (400..=599).contains(n))
    {
        bail!("Jira MCP tool returned HTTP {status}; check site access and Jira permissions");
    }
    ensure!(
        !payload
            .get("error")
            .is_some_and(|error| !error.is_null() && error != &Value::Bool(false)),
        "Jira MCP tool refused the request; check site access and Jira permissions"
    );
    Ok(())
}

fn decode_tool_result<T: DeserializeOwned>(result: Value) -> Result<T> {
    ensure!(
        result["isError"] != true,
        "MCP tool reported an error; check Jira permissions and configuration"
    );
    if let Some(structured) = result
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        return serde_json::from_value(structured.clone())
            .context("invalid MCP structured tool result");
    }
    if let Some(content) = result["content"].as_array() {
        let mut texts = content
            .iter()
            .filter(|item| item["type"] == "text")
            .filter_map(|item| item["text"].as_str());
        let text = texts
            .next()
            .context("MCP tool result contains no JSON text")?;
        ensure!(
            texts.next().is_none(),
            "MCP tool returned multiple text blocks; cannot safely decode a single page"
        );
        return serde_json::from_str(text).context("invalid JSON in MCP tool result");
    }
    bail!("MCP tool result has neither structured content nor JSON text")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_is_offline_and_filters_issues() {
        let jira = Jira::new(JiraConfig::default()).unwrap();
        let projects = jira.projects().unwrap();
        assert_eq!(projects[0].key, "DEMO");
        for (filter, expected) in IssueFilter::ALL.into_iter().zip([
            &["DEMO-1", "DEMO-4"][..],
            &["DEMO-2"],
            &["DEMO-3"],
            &["DEMO-1", "DEMO-2", "DEMO-3", "DEMO-4"],
        ]) {
            let query = IssueQuery {
                filter,
                ..IssueQuery::default()
            };
            let listing = jira.issues("DEMO", query, &mut |_| true).unwrap();
            let keys: Vec<_> = listing
                .issues
                .iter()
                .map(|issue| issue.key.as_str())
                .collect();
            assert_eq!(keys, expected);
            assert!(!listing.incomplete);
        }
        assert!(
            jira.issues("OTHER", IssueQuery::default(), &mut |_| true)
                .unwrap()
                .issues
                .is_empty()
        );
    }

    #[test]
    fn demo_exposes_a_complete_tree_without_changing_filters() -> Result<()> {
        let jira = Jira::new(JiraConfig::Demo)?;
        let listing = jira.issues("DEMO", IssueQuery::default(), &mut |_| true)?;
        let metadata: Vec<_> = listing
            .issues
            .iter()
            .map(|issue| {
                (
                    issue.key.as_str(),
                    issue.parent.as_deref(),
                    issue.issue_type.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            metadata,
            [
                ("DEMO-1", Some("DEMO-4"), Some("Story")),
                ("DEMO-2", Some("DEMO-4"), Some("Task")),
                ("DEMO-3", Some("DEMO-1"), Some("Sub-task")),
                ("DEMO-4", None, Some("Epic")),
            ]
        );
        let future = jira.issues(
            "DEMO",
            IssueQuery {
                filter: IssueFilter::FutureSprint,
                ..IssueQuery::default()
            },
            &mut |_| true,
        )?;
        assert_eq!(future.issues.len(), 1);
        assert_eq!(future.issues[0].parent.as_deref(), Some("DEMO-1"));
        Ok(())
    }

    #[test]
    fn demo_composes_sprint_personal_and_status_filters() {
        let jira = Jira::new(JiraConfig::Demo).unwrap();
        let mut query = IssueQuery {
            filter: IssueFilter::FutureSprint,
            mine: true,
            status: IssueStatus::Todo,
        };
        assert!(
            jira.issues("DEMO", query, &mut |_| true)
                .unwrap()
                .issues
                .is_empty()
        );
        query.mine = false;
        let issues = jira.issues("DEMO", query, &mut |_| true).unwrap().issues;
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "DEMO-3");
        assert_eq!(issues[0].status, "To Do");

        query.mine = true;
        query.filter = IssueFilter::Backlog;
        let issues = jira.issues("DEMO", query, &mut |_| true).unwrap().issues;
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "DEMO-2");
        query.status = IssueStatus::Done;
        assert!(
            jira.issues("DEMO", query, &mut |_| true)
                .unwrap()
                .issues
                .is_empty()
        );

        query.filter = IssueFilter::ActiveSprint;
        let issues = jira.issues("DEMO", query, &mut |_| true).unwrap().issues;
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "DEMO-4");
        assert_eq!(issues[0].status, "Done");
        query.status = IssueStatus::InProgress;
        let issues = jira.issues("DEMO", query, &mut |_| true).unwrap().issues;
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "DEMO-1");
        assert_eq!(issues[0].status, "In Progress");
    }

    #[test]
    fn jql_validates_keys_and_applies_filters() {
        for key in ["", "2DEMO", "demo", "DEMO OR status=Done", "DEMO\"", "DÉMO"] {
            assert!(issue_jql(key, IssueQuery::default()).is_err(), "{key:?}");
        }
        for (filter, clause) in IssueFilter::ALL.into_iter().zip([
            " AND sprint IN openSprints()",
            " AND statusCategory != Done AND (sprint IS EMPTY OR (sprint NOT IN openSprints() AND sprint NOT IN futureSprints()))",
            " AND sprint IN futureSprints()",
            "",
        ]) {
            for (status, status_clause) in IssueStatus::ALL.into_iter().zip([
                "",
                r#" AND statusCategory = "To Do""#,
                r#" AND statusCategory = "In Progress""#,
                r#" AND statusCategory = "Done""#,
            ]) {
                for (mine, mine_clause) in [(false, ""), (true, " AND assignee = currentUser()")] {
                    let query = IssueQuery { filter, mine, status };
                    assert_eq!(
                        issue_jql("DEMO_2", query).unwrap(),
                        format!(r#"project = "DEMO_2"{clause}{mine_clause}{status_clause} ORDER BY key ASC"#)
                    );
                }
            }
        }
    }

    #[test]
    fn configs_deserialize_with_optional_mcp_email() {
        assert!(matches!(serde_json::from_value::<JiraConfig>(json!({
            "mode": "mcp", "url": "https://mcp.example/mcp", "cloud_id": "site", "token_env": "MCP_TOKEN"
        })).unwrap(), JiraConfig::Mcp { email: None, .. }));
    }

    #[test]
    fn projects_use_actual_page_progress() {
        let mut offsets = Vec::new();
        let projects = collect_projects(PROJECT_PAGE_SIZE, |offset| {
            offsets.push(offset);
            Ok(Projects::Paged(serde_json::from_value(json!({
                "values": [{"key": format!("P{offset}"), "name": "Example"}],
                "startAt": offset, "maxResults": 2, "total": 2,
            }))?))
        })
        .unwrap();
        assert_eq!(offsets, [0, 1]);
        assert_eq!(projects.len(), 2);
    }

    #[test]
    fn rest_paths_preserve_the_cloud_gateway_prefix() {
        for (base, expected) in [
            (
                "https://example.atlassian.net",
                "https://example.atlassian.net/rest/api/3/project/search",
            ),
            (
                "https://api.atlassian.com/ex/jira/cloud-id/",
                "https://api.atlassian.com/ex/jira/cloud-id/rest/api/3/project/search",
            ),
        ] {
            let http = Http {
                client: Client::new(),
                url: Url::parse(base).unwrap(),
                email: None,
                token: Zeroizing::new(String::new()),
            };
            assert_eq!(http.rest_url("project/search").as_str(), expected);
        }
    }

    #[test]
    fn projects_reject_stalled_pagination() {
        assert!(
            collect_projects(PROJECT_PAGE_SIZE, |_| Ok(Projects::Paged(
                serde_json::from_value(json!({
                    "values": [], "isLast": false,
                }))?
            )))
            .is_err()
        );
    }

    #[test]
    fn issues_follow_tokens_and_reject_missing_or_repeated_tokens() {
        let mut requests = Vec::new();
        let issues = collect_issues("project = DEMO", &mut |_| true, |args| {
            requests.push(args);
            let number = requests.len();
            let mut page = json!({ "issues": [{"key": format!("DEMO-{number}"),
                "fields": {"summary": "Example", "status": {"name": "To Do"}}}], "isLast": number == 2 });
            if number == 1 { page["nextPageToken"] = json!("cursor"); }
            Ok(serde_json::from_value(page)?)
        }).unwrap().0;
        assert_eq!(issues.issues.len(), 2);
        assert!(!issues.incomplete);
        assert!(requests[0].get("nextPageToken").is_none());
        assert_eq!(requests[1]["nextPageToken"], "cursor");
        for request in &requests {
            assert_eq!(
                request["fields"],
                json!(["summary", "status", "parent", "issuetype", "assignee"])
            );
        }
        assert!(
            collect_issues("", &mut |_| true, |_| Ok(serde_json::from_value(
                json!({"issues": [], "isLast": false})
            )?))
            .is_err()
        );
        assert!(
            collect_issues("", &mut |_| true, |_| Ok(serde_json::from_value(
                json!({"issues": [], "nextPageToken": "repeat"})
            )?))
            .is_err()
        );
    }

    #[test]
    fn issue_pages_show_progress_and_stop_when_asked() {
        let page = |number: usize, last: bool| {
            let mut page = json!({ "issues": [{"key": format!("DEMO-{number}"),
                "fields": {"summary": "Example", "assignee": if number == 1 {
                    json!({"accountId": "me"}) } else { json!(null) }}}], "isLast": last });
            if !last {
                page["nextPageToken"] = json!(format!("cursor-{number}"));
            }
            serde_json::from_value(page).unwrap()
        };
        let mut seen = Vec::new();
        let mut fetched = 0;
        let (listing, assignees) = collect_issues(
            "",
            &mut |issues| {
                seen.push(issues.len());
                false
            },
            |_| {
                fetched += 1;
                Ok(page(fetched, false))
            },
        )
        .unwrap();
        assert_eq!(
            (fetched, seen),
            (1, vec![1]),
            "stopped after the first page"
        );
        assert!(listing.incomplete);
        assert!(matches!(&assignees[..], [Assignee::Account(id)] if id == "me"));

        let mut fetched = 0;
        let (listing, assignees) = collect_issues("", &mut |_| true, |_| {
            fetched += 1;
            Ok(page(fetched, fetched == 3))
        })
        .unwrap();
        assert_eq!(listing.issues.len(), 3);
        assert!(!listing.incomplete);
        assert!(matches!(assignees[1], Assignee::Nobody));
    }

    #[test]
    fn demo_issues_say_which_are_yours() {
        let jira = Jira::new(JiraConfig::Demo).unwrap();
        let issues = jira
            .issues("DEMO", IssueQuery::default(), &mut |_| true)
            .unwrap()
            .issues;
        let mine: Vec<_> = issues.iter().map(|i| (i.key.as_str(), i.mine)).collect();
        assert_eq!(
            mine,
            [
                ("DEMO-1", Some(true)),
                ("DEMO-2", Some(true)),
                ("DEMO-3", Some(false)),
                ("DEMO-4", Some(true)),
            ]
        );
    }

    #[test]
    fn issue_pages_extract_explicit_parent_keys_and_type_names() -> Result<()> {
        let issues = json!([
            {"key": "APP-1", "fields": {"summary": "Linked", "parent": {"id": "42", "key": "OTHER-2"}, "issuetype": {"name": "Custom Type"}}},
            {"key": "APP-2", "fields": {"summary": "Missing parent", "issuetype": {"subtask": true}}},
            {"key": "APP-3", "fields": {"summary": "Null parent", "parent": null, "issuetype": null}},
            {"key": "APP-4", "fields": {"summary": "Missing key", "parent": {"id": "42"}}},
            {"key": "APP-5", "fields": {"summary": "Null key", "parent": {"key": null}, "issuetype": {"name": null}}},
        ]);
        let flat = json!({"issues": issues, "isLast": true});
        let connection = json!({"data": {"issues": {"nodes": issues, "totalCount": 5}}});
        let rest: IssuePage = serde_json::from_value(flat.clone())?;
        let legacy: McpIssuePage = decode_tool_result(json!({"structuredContent": flat}))?;
        let v2: McpIssuePage =
            decode_mcp_v2_tool_result(json!({"structuredContent": {"data": flat}}))?;
        let v2_connection: McpIssuePage =
            decode_mcp_v2_tool_result(json!({"structuredContent": connection}))?;

        for page in [rest, legacy.into(), v2.into(), v2_connection.into()] {
            let mut page = Some(page);
            let listing = collect_issues("", &mut |_| true, |_| Ok(page.take().unwrap()))?.0;
            let metadata: Vec<_> = listing
                .issues
                .iter()
                .map(|issue| (issue.parent.as_deref(), issue.issue_type.as_deref()))
                .collect();
            assert_eq!(
                metadata,
                [
                    (Some("OTHER-2"), Some("Custom Type")),
                    (None, None),
                    (None, None),
                    (None, None),
                    (None, None),
                ]
            );
            assert!(!listing.incomplete);
        }
        Ok(())
    }

    #[test]
    fn mcp_sse_ignores_notifications_and_accepts_multiline_responses() {
        let stream = b": keepalive\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\r\n\r\n\
            event: message\r\ndata: {\"jsonrpc\":\"2.0\",\r\ndata: \"id\":2,\"result\":{}}\r\n\r\n";
        assert_eq!(read_sse(&stream[..], 2).unwrap()["result"], json!({}));
        assert!(read_sse(&stream[..], 3).is_err());
    }

    #[test]
    fn official_mcp_v2_uses_flat_catalog_and_does_not_allow_other_queries() -> Result<()> {
        let http = |url, mcp| {
            Http::new(
                url,
                "JIRA_TEST",
                None,
                Some(Zeroizing::new("test-token".into())),
                mcp,
            )
        };
        assert_eq!(
            http("https://mcp.atlassian.com/v2/mcp", true)?.url.as_str(),
            ATLASSIAN_MCP_V2
        );
        assert_eq!(http(ATLASSIAN_MCP_V2, true)?.url.as_str(), ATLASSIAN_MCP_V2);
        assert!(http(ATLASSIAN_MCP_V2, false).is_err());
        for url in [
            "https://mcp.atlassian.com/v2/mcp?tools=all&secret=test",
            "https://mcp.atlassian.com/v1/mcp?tools=all",
            "https://mcp.atlassian.com.other.test/v2/mcp?tools=all",
        ] {
            assert!(http(url, true).is_err());
            assert_eq!(mcp_setup_url(url), url);
        }
        Ok(())
    }

    #[test]
    fn mcp_v1_project_tool_still_works() -> Result<()> {
        mock_project_session(false, false)
    }

    #[test]
    fn mcp_v2_discovers_and_pages_project_tool() -> Result<()> {
        mock_project_session(true, false)
    }

    #[test]
    fn mcp_oauth_uses_bearer_and_resolves_site_before_listing_projects() -> Result<()> {
        mock_project_session(true, true)
    }

    #[test]
    fn mcp_oauth_requires_sign_in_and_never_chooses_between_sites() {
        let cfg = JiraConfig::McpOAuth {
            cloud_id: String::new(),
        };
        assert!(matches!(Jira::new(cfg), Err(err) if err.to_string().contains("sign in")));
        assert!(only_cloud_id(&json!([{"id":"alpha"}, {"cloudId":"beta"}])).is_err());
        assert!(only_cloud_id(&json!([])).is_err());
        assert_eq!(
            only_cloud_id(&json!({"resources": [{"cloudId":"alpha"}, {"id":"alpha"}]})).unwrap(),
            "alpha"
        );
    }

    fn mock_project_session(v2: bool, oauth: bool) -> Result<()> {
        use std::{
            io::{BufReader, Read, Write},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let path = if v2 { "/v2/mcp" } else { "/v1/mcp" };
        let url = format!("http://{}{path}", listener.local_addr()?);
        let server = std::thread::spawn(move || -> Result<()> {
            let mut steps = vec!["initialize", "notifications/initialized"];
            if oauth {
                steps.push("site discovery");
            }
            let catalog_start = steps.len();
            if v2 {
                steps.extend(["tools/list", "tools/list", "tools/call", "tools/call"]);
            } else {
                steps.push("tools/call");
            }
            if oauth {
                steps.extend(["initialize", "notifications/initialized", "issue search"]);
            }
            for (step, expected) in steps.into_iter().enumerate() {
                let (mut conn, _) = listener.accept()?;
                conn.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut request = BufReader::new(&mut conn);
                let mut line = String::new();
                request.read_line(&mut line)?;
                assert_eq!(line.trim_end(), format!("POST {path} HTTP/1.1"));
                let mut headers = std::collections::BTreeMap::new();
                loop {
                    line.clear();
                    ensure!(request.read_line(&mut line)? > 0, "incomplete HTTP headers");
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').context("invalid HTTP header")?;
                    headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
                }
                let mut body = vec![0; headers["content-length"].parse()?];
                request.read_exact(&mut body)?;
                let body: Value = serde_json::from_slice(&body)?;
                assert_eq!(
                    body["method"],
                    if matches!(expected, "site discovery" | "issue search") {
                        "tools/call"
                    } else {
                        expected
                    }
                );
                assert_eq!(
                    headers["authorization"],
                    if v2 && !oauth {
                        "Basic dUBleGFtcGxlLnRlc3Q6bW9jay10b2tlbg=="
                    } else {
                        "Bearer mock-token"
                    }
                );
                let (status, extra, response) = match expected {
                    "initialize" => {
                        assert!(!headers.contains_key(MCP_SESSION_HEADER));
                        ("200 OK", "mcp-session-id: mock-session\r\ncontent-type: application/json\r\n", json!({
                            "jsonrpc": "2.0", "id": body["id"], "result": {"protocolVersion": MCP_PROTOCOL}
                        }).to_string())
                    }
                    "notifications/initialized" => {
                        assert!(body.get("id").is_none());
                        assert_eq!(headers[MCP_SESSION_HEADER], "mock-session");
                        ("202 Accepted", "", String::new())
                    }
                    "site discovery" => {
                        assert_eq!(headers[MCP_SESSION_HEADER], "mock-session");
                        assert_eq!(
                            body["params"],
                            json!({"name": "getAccessibleAtlassianResources", "arguments": {}})
                        );
                        ("200 OK", "content-type: application/json\r\n", json!({
                            "jsonrpc": "2.0", "id": body["id"], "result": {
                                "content": [{"type": "text", "text": json!({"data": {"resources": [{"cloudId": "test-cloud"}]}}).to_string()}]
                            }
                        }).to_string())
                    }
                    "issue search" => {
                        assert_eq!(body["params"]["name"], "searchJiraIssuesUsingJql");
                        assert_eq!(body["params"]["arguments"]["cloudId"], "test-cloud");
                        assert_eq!(
                            body["params"]["arguments"]["jql"],
                            "project = \"APP\" ORDER BY key ASC"
                        );
                        assert_eq!(
                            body["params"]["arguments"]["fields"],
                            json!(["summary", "status", "parent", "issuetype", "assignee"])
                        );
                        assert_eq!(body["params"]["arguments"]["view"], "evidence");
                        let data = json!({"data": {"issues": {
                            "nodes": [{"key": "APP-1", "fields": {"summary": "Example", "status": {"name": "Verified", "statusCategory": {"key": "done"}}, "parent": {"key": "APP-2"}, "issuetype": {"name": "Task"}}}],
                            "totalCount": 1, "remainingCount": 0,
                            "pageInfo": {"hasNextPage": false, "endCursor": null}
                        }}});
                        (
                            "200 OK",
                            "content-type: application/json\r\n",
                            json!({
                                "jsonrpc": "2.0", "id": body["id"], "result": {
                                    "content": [{"type": "text", "text": data.to_string()}]
                                }
                            })
                            .to_string(),
                        )
                    }
                    "tools/list" => {
                        assert_eq!(headers[MCP_VERSION_HEADER], MCP_PROTOCOL);
                        assert_eq!(headers[MCP_SESSION_HEADER], "mock-session");
                        let result = if step == catalog_start {
                            assert_eq!(body["params"], json!({}));
                            json!({"tools": [{"name": "searchJiraIssuesUsingJql"}], "nextCursor": "catalog-page-2"})
                        } else {
                            assert_eq!(body["params"]["cursor"], "catalog-page-2");
                            json!({"tools": [{"name": "listJiraProjects", "inputSchema": {
                                "type": "object", "properties": {
                                    "cloudId": {"type": "string"}, "startAt": {"type": "integer"},
                                    "maxResults": {"type": "integer", "maximum": 20}
                                }
                            }}]})
                        };
                        (
                            "200 OK",
                            "content-type: application/json\r\n",
                            json!({
                                "jsonrpc": "2.0", "id": body["id"], "result": result
                            })
                            .to_string(),
                        )
                    }
                    _ => {
                        assert_eq!(headers[MCP_VERSION_HEADER], MCP_PROTOCOL);
                        assert_eq!(headers[MCP_SESSION_HEADER], "mock-session");
                        let args = &body["params"]["arguments"];
                        let (offset, key, last) = if v2 {
                            assert_eq!(body["params"]["name"], "listJiraProjects");
                            let offset = step - catalog_start - 2;
                            assert_eq!(
                                *args,
                                json!({"cloudId": "test-cloud", "startAt": offset, "maxResults": 20})
                            );
                            (offset, if offset == 0 { "APP" } else { "WEB" }, offset == 1)
                        } else {
                            assert_eq!(body["params"]["name"], "getVisibleJiraProjects");
                            assert_eq!(args["action"], "view");
                            (0, "APP", true)
                        };
                        assert_eq!(args["cloudId"], "test-cloud");
                        let result = if v2 {
                            let page = json!({"data": {
                                "values": [{"id": "10001", "key": key, "name": "Test App"}],
                                "startAt": offset, "maxResults": 20, "total": 2, "isLast": last,
                            }});
                            json!({"content": [{"type": "text", "text": page.to_string()}]})
                        } else {
                            json!({"structuredContent": {"values": [{"key": key, "name": "Test App"}], "startAt": offset, "isLast": last}})
                        };
                        let message = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
                        (
                            "200 OK",
                            "content-type: text/event-stream\r\n",
                            format!("data: {message}\n\n"),
                        )
                    }
                };
                write!(
                    conn,
                    "HTTP/1.1 {status}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                )?;
            }
            Ok(())
        });
        let mut jira = Jira(
            Backend::Mcp {
                http: Http::new(
                    &url,
                    "UNUSED_WORKGENTS_TEST_TOKEN",
                    (v2 && !oauth).then(|| "u@example.test".into()),
                    Some(Zeroizing::new("mock-token".into())),
                    true,
                )?,
                cloud_id: if oauth {
                    String::new()
                } else {
                    "test-cloud".into()
                },
                oauth,
            },
            OnceLock::new(),
        );
        let projects = if oauth {
            jira.connect_projects()?
        } else {
            jira.projects()?
        };
        assert_eq!(jira.oauth_cloud_id(), oauth.then_some("test-cloud"));
        if oauth {
            // Skip the account lookup, which would race the scripted requests.
            let _ = jira.1.set(None);
            let listing = jira.issues("APP", IssueQuery::default(), &mut |_| true)?;
            assert_eq!(listing.issues[0].key, "APP-1");
            assert_eq!(listing.issues[0].parent.as_deref(), Some("APP-2"));
            assert_eq!(listing.issues[0].issue_type.as_deref(), Some("Task"));
            assert_eq!(listing.issues[0].status, "Verified");
            assert_eq!(listing.issues[0].category, Some(IssueStatus::Done));
            assert!(!listing.incomplete);
        }
        server.join().expect("mock MCP server panicked")?;
        let keys: Vec<_> = projects
            .iter()
            .map(|project| project.key.as_str())
            .collect();
        assert_eq!(
            keys,
            if v2 {
                &["APP", "WEB"][..]
            } else {
                &["APP"][..]
            }
        );
        Ok(())
    }

    #[test]
    fn mcp_v2_decodes_bare_and_enveloped_projects() {
        for payload in [
            json!({"data": {"values": [], "isLast": true}, "appliedContentFormat": "markdown"}),
            json!({"values": [], "isLast": true}),
        ] {
            let result =
                decode_mcp_v2_tool_result::<Projects>(json!({"structuredContent": payload}));
            assert!(
                matches!(result, Ok(Projects::Paged(page)) if page.values.is_empty() && page.is_last == Some(true))
            );
        }
        assert!(matches!(
            decode_mcp_v2_tool_result::<Projects>(json!({"structuredContent": {"data": []}})),
            Ok(Projects::List(projects)) if projects.is_empty()
        ));
    }

    #[test]
    fn mcp_v2_rejects_malformed_pages_and_vendor_errors_without_leaking_payloads() {
        for (payload, expected) in [
            (json!({"data": null, "values": []}), "data envelope"),
            (
                json!({"data": {"values": "private-data"}}),
                "response shape",
            ),
            (
                json!({"data": {"values": [{"key": "private-data"}]}}),
                "response shape",
            ),
            (
                json!({"error": true, "data": {"values": []}, "message": "private-data"}),
                "refused",
            ),
            (
                json!({"data": {"error": true, "statusCode": 403, "message":"private-data"}}),
                "HTTP 403",
            ),
        ] {
            let err = decode_mcp_v2_tool_result::<Projects>(json!({"structuredContent": payload}))
                .err()
                .expect("malformed page accepted");
            assert!(err.to_string().contains(expected), "{err}");
            assert!(!err.to_string().contains("private-data"));
        }
    }

    #[test]
    fn mcp_v2_decodes_enveloped_jql_text() {
        let payload = json!({"data": {
            "issues": [{"key": "APP-1", "fields": {"summary": "Example", "status": {"name": "To Do"}}}],
            "nextPageToken": "cursor", "isLast": false,
        }});
        let page: IssuePage = decode_mcp_v2_tool_result(
            json!({"content": [{"type": "text", "text": payload.to_string()}]}),
        )
        .unwrap();
        assert_eq!(page.issues[0].key, "APP-1");
        assert_eq!(page.next_page_token.as_deref(), Some("cursor"));
        assert_eq!(page.is_last, Some(false));
    }

    #[test]
    fn mcp_connection_follows_cursor_and_retains_partial_results() {
        for truncated in [false, true] {
            let mut calls = 0;
            let (listing, _) = collect_issues("", &mut |_| true, |args: Value| {
                calls += 1;
                if calls == 1 {
                    assert!(args.get("nextPageToken").is_none());
                } else {
                    assert_eq!(args["nextPageToken"], "next");
                }
                let has_next = !truncated && calls == 1;
                let page = json!({"issues": {
                    "nodes": [{"key": format!("APP-{calls}"), "fields": {"summary": "Example"}}],
                    "totalCount": 2, "remainingCount": 2 - calls,
                    "pageInfo": {"hasNextPage": has_next, "endCursor": if has_next {"next"} else {"terminal"}},
                }});
                Ok(serde_json::from_value::<McpIssuePage>(page)?.into())
            }).unwrap();
            assert_eq!(calls, if truncated { 1 } else { 2 });
            assert_eq!(listing.issues.len(), calls);
            assert_eq!(listing.issues[0].status, "Unknown");
            assert_eq!(listing.incomplete, truncated);
        }
    }

    #[test]
    fn mcp_decodes_structured_and_json_text_results() {
        let project = json!({"key": "DEMO", "name": "Example"});
        let structured: Projects =
            decode_tool_result(json!({"structuredContent": {"projects": [project]}})).unwrap();
        assert!(matches!(structured, Projects::Paged(page) if page.values[0].key == "DEMO"));
        let text: Projects = decode_tool_result(
            json!({"content": [{"type": "text", "text": json!([project]).to_string()}]}),
        )
        .unwrap();
        assert!(matches!(text, Projects::List(projects) if projects[0].key == "DEMO"));
        assert!(decode_tool_result::<Projects>(json!({"isError": true})).is_err());
    }
}
