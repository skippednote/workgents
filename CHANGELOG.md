# Changelog

Notable changes to Workgents. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses [Semantic Versioning](https://semver.org/).

Add entries under **Unreleased** as changes land. `cargo release` turns that section into the new version, and the release workflow uses it as the GitHub release notes.

## [Unreleased]

### Changed

- **Faster issue lists.** Issues and GitHub repositories appear a page at a time instead of after the last page, and loads no longer wait behind Rex and Git polling. Moving to another project or filter stops the old load. `w` (Mine) and `c` (status) narrow a complete list at once instead of searching again.
- The last project and issue lists are saved in `cache.json` in the state directory and shown at once on the next launch while fresh ones load.

## [0.2.0] - 2026-12-09

### Added

- **GitHub Issues.** The Projects panel has Jira and GitHub tabs; press `[` / `]` or click a tab to switch, and Workgents reopens on the last one. Issues nest under their parent issues, with GitHub issue types, open/closed status, Mine and text filters. The token comes from `[github] token_env`, `GH_TOKEN`, `GITHUB_TOKEN` or `gh auth token`. A launch uses branch `workgents/repo-42` and Rex tab `repo#42`.
- `{issue}` in agent presets reads "Jira ticket APP-42" or "GitHub issue owner/repo#42" with the `gh issue view` command. The built-in presets use it.

## [0.1.1] - 2026-12-08

### Added

- **Agents that need you.** Sessions reads each agent's state from Rex (the program status protocol, which Claude Code reports) and shows NEEDS YOU, WAITING, DONE, ERROR or WORKING. The inspector shows the agent's own message, the header counts the agents waiting on you on every page, and macOS shows a notification when one starts waiting. Set `[ui] notify = false` to turn notifications off.
- **Branch progress.** A GIT column and an inspector section show each worktree's commits ahead of and behind the project's base ref, diff size and uncommitted files, refreshed every 15 seconds.
- `D` on Sessions removes every finished worktree with nothing unmerged or uncommitted, behind one confirmation.

### Fixed

- Focusing a tab from Rex or Sessions now switches the Rex app to that session and tab. Before, it only changed the session's active tab on the server, so nothing visibly happened unless `[rex] client` was set.

## [0.1.0] - 2026-12-08

First release.

### Added

- Jira projects and issues as a tree of epics, stories and sub-tasks, with type and status colours. Filter by sprint, owner, status category, issue type (`t`) or text.
- Launch an agent (Claude, Codex, Pi or a custom preset) per issue, each in its own Git worktree on `workgents/<ticket>` and its own Rex tab.
- Sessions: run history, outcomes, timings and a run inspector. Retry a run, or remove its worktree with `d`. Git refuses to drop uncommitted changes, and unmerged branches are kept.
- Rex page to focus or close the sessions and tabs Workgents opened.
- Jira over REST, Atlassian MCP v2 with an API token, or browser sign-in, which is remembered in the macOS Keychain.
- Themes (`T`): Workgents, Solarized, Gruvbox, Nord, Dracula, Catppuccin Mocha, Tokyo Night, Rosé Pine and mono, plus `[ui.colors]` overrides.
- Mouse support: click tabs, rows, filter chips and key hints; double-click for Enter; scroll lists.
- Startup splash with live Jira, Rex and agent checks.
- Prebuilt binaries for macOS and Linux on GitHub Releases, a shell installer, and a Nix flake that installs the release binary.

### Fixed

- The Keychain no longer asks for your login password on every launch.
- Dialog and inspector text wraps at word boundaries instead of splitting words.
- Path and Git ref suggestions show in a results panel with highlighted matches, a counter and a `git` badge on checkouts.

[Unreleased]: https://github.com/skippednote/workgents/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/skippednote/workgents/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/skippednote/workgents/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/skippednote/workgents/releases/tag/v0.1.0
