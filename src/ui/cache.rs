//! The last project and issue lists, saved in the state directory so the next launch shows
//! them at once while fresh ones load.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Source;
use crate::jira::{Issue, IssueQuery, Project};

const FILE: &str = "cache.json";
/// Bump when the saved shape changes; other versions are ignored.
const VERSION: u32 = 1;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Saved {
    pub version: u32,
    /// The Jira settings the Jira lists came from (`JiraConfig::identity`).
    pub jira: String,
    pub projects: BTreeMap<Source, Vec<Project>>,
    /// The selected project on each tab.
    pub selected: BTreeMap<Source, String>,
    pub issues: Vec<SavedIssues>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct SavedIssues {
    pub project: String,
    pub query: IssueQuery,
    pub issues: Vec<Issue>,
    pub incomplete: bool,
}

pub(super) fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE)
}

/// The saved lists, or `None` if there are none or they can't be used.
pub(super) fn load(path: &Path) -> Option<Saved> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<Saved>(&bytes)
        .ok()
        .filter(|saved| saved.version == VERSION)
}

/// Replace the file in one step, readable only by you.
pub(super) fn save(path: &Path, saved: &Saved) -> Result<()> {
    let dir = path.parent().context("invalid cache path")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(tmp.as_file_mut(), saved)?;
    tmp.persist(path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

impl Saved {
    pub fn new(jira: String) -> Self {
        Self {
            version: VERSION,
            jira,
            ..Self::default()
        }
    }
}
