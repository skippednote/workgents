use std::collections::{BTreeSet, HashMap};

use super::{Issue, SearchList, issue_fields, restore_cursor};

#[derive(Default)]
pub(super) struct IssueTree {
    roots: Vec<usize>,
    parent: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) enum Branch {
    #[default]
    Leaf,
    Expanded,
    Collapsed,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct IssueRow {
    pub depth: usize,
    pub branch: Branch,
    pub context: bool,
    /// No later sibling follows, so the connector ends here (`└`).
    pub last: bool,
    /// Bit `d - 1` is set when the ancestor at depth `d` has a later sibling (`│`).
    pub rails: u64,
}

impl IssueTree {
    pub(super) fn new(issues: &[Issue]) -> Self {
        let mut index = HashMap::with_capacity(issues.len());
        for (i, issue) in issues.iter().enumerate() {
            index.entry(issue.key.as_str()).or_insert(i);
        }
        let mut parent: Vec<_> = issues
            .iter()
            .enumerate()
            .map(|(i, issue)| {
                issue
                    .parent
                    .as_deref()
                    .and_then(|key| index.get(key).copied())
                    .filter(|&p| i != p)
            })
            .collect();

        // A broken/cyclic parent chain must not lose rows or overflow the stack.
        let mut state = vec![0; issues.len()];
        let mut path = Vec::new();
        for start in 0..parent.len() {
            let mut next = Some(start);
            while let Some(i) = next {
                match state[i] {
                    0 => {
                        state[i] = 1;
                        path.push(i);
                        next = parent[i];
                    }
                    1 => {
                        parent[i] = None;
                        break;
                    }
                    _ => break,
                }
            }
            for i in path.drain(..) {
                state[i] = 2;
            }
        }

        let mut roots = Vec::new();
        let mut children = vec![Vec::new(); issues.len()];
        for (i, parent) in parent.iter().copied().enumerate() {
            if let Some(p) = parent {
                children[p].push(i);
            } else {
                roots.push(i);
            }
        }
        Self {
            roots,
            parent,
            children,
        }
    }

    pub(super) fn has_links(&self) -> bool {
        self.roots.len() < self.parent.len()
    }

    pub(super) fn has_children(&self, index: usize) -> bool {
        self.children
            .get(index)
            .is_some_and(|children| !children.is_empty())
    }

    fn folded_ancestor(
        &self,
        issues: &[Issue],
        index: usize,
        collapsed: &BTreeSet<String>,
    ) -> Option<usize> {
        let mut ancestor = None;
        let mut next = self.parent[index];
        while let Some(i) = next {
            if collapsed.contains(&issues[i].key) {
                ancestor = Some(i);
            }
            next = self.parent[i];
        }
        ancestor
    }

    fn project(
        &self,
        issues: &[Issue],
        list: &mut SearchList,
        collapsed: &BTreeSet<String>,
        searching: bool,
    ) {
        // 0 = unrelated, 1 = ancestor context, 2 = text match. The ancestor
        // walk stops when it reaches an already included path, so it is linear.
        let included = searching.then(|| {
            let mut included = vec![0; issues.len()];
            for &i in &list.rows {
                included[i] = 2;
                let mut next = self.parent[i];
                while let Some(p) = next {
                    if included[p] != 0 {
                        break;
                    }
                    included[p] = 1;
                    next = self.parent[p];
                }
            }
            included
        });
        let include = |i: usize| included.as_ref().map_or(2, |flags| flags[i]);
        list.rows.clear();
        let mut stack: Vec<_> = self.roots.iter().rev().map(|&i| (i, 0)).collect();
        while let Some((i, depth)) = stack.pop() {
            let flag = include(i);
            if flag == 0 {
                continue;
            }
            let children = &self.children[i];
            let branch = if !children.iter().any(|&child| include(child) != 0) {
                Branch::Leaf
            } else if !searching && collapsed.contains(&issues[i].key) {
                Branch::Collapsed
            } else {
                stack.extend(children.iter().rev().map(|&child| (child, depth + 1)));
                Branch::Expanded
            };
            list.rows.push(i);
            list.issue_rows.push(IssueRow {
                depth,
                branch,
                context: flag == 1,
                ..IssueRow::default()
            });
        }
        // Walk upwards: a row continues a guide at depth d if a later row sits at d before
        // any shallower row ends that branch.
        let mut open: Vec<bool> = Vec::new();
        for row in list.issue_rows.iter_mut().rev() {
            let depth = row.depth;
            if open.len() <= depth {
                open.resize(depth + 1, false);
            }
            row.last = !open[depth];
            row.rails = (1..depth.min(65))
                .filter(|&d| open[d])
                .fold(0, |bits, d| bits | 1 << (d - 1));
            open.truncate(depth + 1);
            open[depth] = true;
        }
    }
}

impl SearchList {
    pub(super) fn rebuild_issues(
        &mut self,
        issues: &[Issue],
        preferred: Option<&str>,
        tree: Option<&IssueTree>,
        collapsed: &BTreeSet<String>,
        kind: Option<&str>,
    ) {
        self.rebuild_visible(issues, preferred, issue_fields, |issue| {
            kind.is_none_or(|kind| issue.issue_type.as_deref() == Some(kind))
        });
        let Some(tree) = tree.filter(|tree| tree.has_links()) else {
            return;
        };
        // A type filter, like a text search, keeps ancestors as dimmed context rows.
        let filtering = !self.query.trim().is_empty() || kind.is_some();
        self.issue_matches = filtering.then_some(self.rows.len());
        tree.project(issues, self, collapsed, filtering);
        let index = preferred.and_then(|key| self.rows.iter().position(|&i| issues[i].key == key));
        // When filtering, start on a match if the previous selection fell out.
        let match_index = self
            .issue_matches
            .and_then(|_| self.issue_rows.iter().position(|row| !row.context));
        let index = index
            .filter(|&i| !self.issue_rows[i].context)
            .or(match_index)
            .or(index)
            .or_else(|| {
                // Returning from Flat or clearing search can hide the selected item.
                if self.issue_matches.is_some() || collapsed.is_empty() {
                    return None;
                }
                let key = preferred?;
                let item = issues.iter().position(|issue| issue.key == key)?;
                let parent = tree.folded_ancestor(issues, item, collapsed)?;
                self.rows.iter().position(|&i| i == parent)
            });
        restore_cursor(&mut self.cursor, index, self.rows.len());
    }

    pub(super) fn issue_row(&self, index: usize) -> IssueRow {
        self.issue_rows.get(index).copied().unwrap_or_default()
    }

    pub(super) fn visible_marks(&self, issues: &[Issue], marks: &BTreeSet<String>) -> usize {
        if marks.is_empty() || (self.issue_matches.is_none() && self.rows.len() == issues.len()) {
            return marks.len();
        }
        self.rows
            .iter()
            .enumerate()
            .filter(|&(row, &i)| !self.issue_row(row).context && marks.contains(&issues[i].key))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(key: &str, parent: Option<&str>) -> Issue {
        Issue {
            key: key.into(),
            summary: format!("Summary {key}"),
            status: "Open".into(),
            parent: parent.map(str::to_owned),
            issue_type: None,
            category: None,
            mine: None,
        }
    }

    #[test]
    fn orders_by_parent_with_stable_siblings_and_missing_parent_as_root() {
        let issues = [
            issue("TASK", Some("STORY")),
            issue("ORPHAN", Some("OTHER")),
            issue("EPIC", None),
            issue("SUB", Some("TASK")),
            issue("STORY", Some("EPIC")),
            issue("STORY2", Some("EPIC")),
        ];
        let tree = IssueTree::new(&issues);
        let mut list = SearchList::default();
        list.rebuild_issues(&issues, Some("SUB"), Some(&tree), &BTreeSet::new(), None);
        assert_eq!(list.rows, [1, 2, 4, 0, 3, 5]);
        assert_eq!(
            (0..6).map(|i| list.issue_row(i).depth).collect::<Vec<_>>(),
            [0, 0, 1, 2, 3, 1]
        );
        assert_eq!(list.selected(&issues).unwrap().key, "SUB");
        assert!(!tree.has_children(3));
        assert!(tree.has_children(2));
        let collapsed = BTreeSet::from(["EPIC".into(), "STORY".into()]);
        list.rebuild_issues(&issues, Some("SUB"), Some(&tree), &collapsed, None);
        assert_eq!(list.rows, [1, 2]);
        assert_eq!(list.selected(&issues).unwrap().key, "EPIC");
    }

    #[test]
    fn collapsed_branches_and_nonmatching_ancestors_cannot_hide_search_matches() {
        let issues = [
            issue("EPIC", None),
            issue("STORY", Some("EPIC")),
            issue("SUB", Some("STORY")),
            issue("OTHER", Some("EPIC")),
        ];
        let tree = IssueTree::new(&issues);
        let mut list = SearchList::default();
        let collapsed = BTreeSet::from(["EPIC".into()]);
        list.rebuild_issues(&issues, Some("EPIC"), Some(&tree), &collapsed, None);
        assert_eq!(list.rows, [0]);
        assert_eq!(list.issue_row(0).branch, Branch::Collapsed);
        list.query = "sub".into();
        list.rebuild_issues(&issues, Some("EPIC"), Some(&tree), &collapsed, None);
        assert_eq!(list.rows, [0, 1, 2]);
        assert_eq!(list.issue_matches, Some(1));
        assert!(list.issue_row(0).context && list.issue_row(1).context);
        assert_eq!(list.selected(&issues).unwrap().key, "SUB");
        assert_eq!(
            list.visible_marks(&issues, &BTreeSet::from(["EPIC".into(), "SUB".into()])),
            1
        );
        list.rebuild_issues(&issues, None, None, &collapsed, None);
        assert_eq!(list.rows, [2]);
        assert_eq!(list.issue_matches, None);
        assert!(!list.issue_row(0).context);
    }

    #[test]
    fn malformed_cycles_cannot_drop_or_duplicate_rows() {
        let issues = [
            issue("A", Some("B")),
            issue("B", Some("C")),
            issue("C", Some("A")),
            issue("D", Some("D")),
        ];
        let tree = IssueTree::new(&issues);
        let mut list = SearchList::default();
        list.rebuild_issues(&issues, None, Some(&tree), &BTreeSet::new(), None);
        assert_eq!(list.rows, [0, 2, 1, 3]);
    }
}
