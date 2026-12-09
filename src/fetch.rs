//! Project and issue loads. Each runs on its own thread, so a load never waits behind Rex
//! and Git polling, Jira and GitHub load at the same time, and a newer issue load stops an
//! older one after its current page.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};

use crate::config::{Config, Source};
use crate::engine::Reply;
use crate::github::{self, GitHub, GitHubConfig};
use crate::jira::{Issue, IssueListing, IssueQuery, Jira, JiraConfig};

pub struct Fetch {
    replies: Sender<Reply>,
    jira: Mutex<JiraSlot>,
    github_config: GitHubConfig,
    github: Mutex<Option<Arc<GitHub>>>,
    /// Onboarded and mapped keys, listed under GitHub even when the API leaves them out.
    known: Mutex<Vec<String>>,
    /// Bumped by every issue load; only the latest one keeps fetching pages.
    issues_epoch: AtomicU64,
}

struct JiraSlot {
    config: JiraConfig,
    client: Option<Arc<Jira>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keys that may name GitHub repositories: the onboarded list and mapped projects.
pub fn known_keys(config: &Config) -> Vec<String> {
    config
        .project_shortlist()
        .into_iter()
        .chain(config.projects.keys().cloned())
        .collect()
}

impl Fetch {
    pub fn new(replies: Sender<Reply>, config: &Config) -> Arc<Self> {
        Arc::new(Self {
            replies,
            jira: Mutex::new(JiraSlot {
                config: config.jira.clone(),
                client: None,
            }),
            github_config: config.github.clone(),
            github: Mutex::new(None),
            known: Mutex::new(known_keys(config)),
            issues_epoch: AtomicU64::new(0),
        })
    }

    /// Use these Jira settings (and this connected client, if any) for later loads.
    pub fn set_jira(&self, config: JiraConfig, client: Option<Jira>) {
        *lock(&self.jira) = JiraSlot {
            config,
            client: client.map(Arc::new),
        };
    }

    pub fn set_known(&self, keys: Vec<String>) {
        *lock(&self.known) = keys;
    }

    fn jira(&self) -> Result<Arc<Jira>> {
        let mut slot = lock(&self.jira);
        if slot.client.is_none() {
            slot.client = Some(Arc::new(Jira::new(slot.config.clone())?));
        }
        Ok(Arc::clone(slot.client.as_ref().expect("client set above")))
    }

    fn github(&self) -> Result<Arc<GitHub>> {
        let mut github = lock(&self.github);
        if github.is_none() {
            *github = Some(Arc::new(GitHub::new(&self.github_config)?));
        }
        Ok(Arc::clone(github.as_ref().expect("client set above")))
    }

    fn reply(&self, reply: Reply) {
        let _ = self.replies.send(reply);
    }

    /// Run `work` on its own thread, or report `failed` if no thread could start.
    fn spawn(self: &Arc<Self>, work: impl FnOnce(&Self) + Send + 'static, failed: Reply) {
        let fetch = Arc::clone(self);
        if std::thread::Builder::new()
            .name("workgents-fetch".into())
            .spawn(move || work(&fetch))
            .is_err()
        {
            self.reply(failed);
        }
    }

    /// Load a tab's projects. GitHub repositories arrive a page at a time (`more`).
    pub fn projects(self: &Arc<Self>, source: Source) {
        let failed = Reply::Projects {
            source,
            result: Err("Could not start loading projects".into()),
            more: false,
        };
        self.spawn(
            move |fetch| {
                let result = match source {
                    Source::Jira => fetch.jira().and_then(|jira| jira.projects()),
                    Source::GitHub => fetch.github().and_then(|github| {
                        let known = lock(&fetch.known).clone();
                        github
                            .projects(known.iter().map(String::as_str), &mut |page| {
                                fetch.reply(Reply::Projects {
                                    source,
                                    result: Ok(page.to_vec()),
                                    more: true,
                                })
                            })
                            .with_context(|| format!("GitHub (token from {})", github.source))
                    }),
                };
                fetch.reply(Reply::Projects {
                    source,
                    result: result.map_err(|e| format!("{e:#}")),
                    more: false,
                });
            },
            failed,
        );
    }

    /// Load a project's issues, a page at a time (`more`). A newer issue load stops this
    /// one after its current page, and a stopped load sends nothing more.
    pub fn issues(self: &Arc<Self>, project: String, query: IssueQuery) {
        let epoch = self.issues_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let failed = Reply::Issues {
            project: project.clone(),
            query,
            result: Err("Could not start loading issues".into()),
            more: false,
        };
        self.spawn(
            move |fetch| {
                let mut stopped = false;
                let mut on_page = |issues: &[Issue]| {
                    if fetch.issues_epoch.load(Ordering::SeqCst) != epoch {
                        stopped = true;
                        return false;
                    }
                    fetch.reply(Reply::Issues {
                        project: project.clone(),
                        query,
                        result: Ok(IssueListing {
                            issues: issues.to_vec(),
                            incomplete: true,
                        }),
                        more: true,
                    });
                    true
                };
                let result = if github::valid_repo(&project) {
                    fetch
                        .github()
                        .and_then(|github| github.issues(&project, query, &mut on_page))
                } else {
                    fetch
                        .jira()
                        .and_then(|jira| jira.issues(&project, query, &mut on_page))
                };
                if stopped {
                    return;
                }
                fetch.reply(Reply::Issues {
                    project,
                    query,
                    result: result.map_err(|e| format!("{e:#}")),
                    more: false,
                });
            },
            failed,
        );
    }
}
