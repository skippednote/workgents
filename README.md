<p align="center">
  <img src="assets/logo.svg" alt="Workgents" width="460">
</p>

<p align="center">
  A terminal dashboard that turns Jira and GitHub issues into coding-agent sessions,<br>
  each in its own Git worktree and <a href="https://www.superlogical.com/rex/">Rex</a> tab.
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-8b7cf6"></a>
  <img alt="Rust" src="https://img.shields.io/badge/rust-2024%20edition-48a9e6">
  <img alt="Ratatui" src="https://img.shields.io/badge/TUI-ratatui-2eb67d">
</p>

<p align="center">
  <img src="assets/screenshot-issues.svg" alt="The issue tree: epics, stories and sub-tasks with type and status columns" width="900">
</p>

Pick issues from a Jira project or GitHub repository, press `l`, and Workgents creates a worktree on branch `workgents/<ticket>`, opens a Rex tab for it and starts your agent (Claude, Codex, Pi or your own preset). Each project gets a Rex session named after its key (e.g. `APP` or `owner/repo`); each issue gets a tab (e.g. `APP-42` or `repo#42`).

- **Issue tree.** Epics, stories and sub-tasks (or GitHub sub-issues) nest under their parents, with type and status colours. Filter by sprint, owner, status category, issue type or text.
- **Jira and GitHub.** The Projects panel has a Jira tab and a GitHub tab; press `[` or `]` to switch. GitHub uses the `gh` login you already have.
- **Sessions.** Run history shows outcomes, timings and each run's worktree. You can retry a run or clean up its worktree when you're done.
- **Rex.** Focus or close the sessions and tabs Workgents opened.
- **Comfortable to drive.** Every action has a key and every key hint is clickable. Themes include Solarized, Gruvbox, Nord, Dracula, Catppuccin, Tokyo Night and Rosé Pine.

<p align="center">
  <img src="assets/screenshot-sessions.svg" alt="Run history with outcomes and the run inspector" width="900">
</p>

## Quick start

Install Git, a recent stable Rust toolchain, [Rex](https://www.superlogical.com/rex/) and whichever agent CLIs you want to use. Start Rex and make sure `rex whoami --json` works. For a preview without Jira credentials or a repository mapping:

```sh
cargo run --locked
```

### Install

Prebuilt binaries for macOS (Apple Silicon and Intel) and Linux (x86_64 and arm64) are on [GitHub Releases](https://github.com/skippednote/workgents/releases). With Nix (flakes enabled), install and upgrade the latest release without compiling:

```sh
nix profile add github:skippednote/workgents
nix profile upgrade workgents          # after a new release
```

`nix run github:skippednote/workgents` runs it once without installing, and `.#workgents-src` builds the current checkout from source instead. Without Nix, use the installer attached to each release:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/skippednote/workgents/releases/latest/download/workgents-installer.sh | sh
```

Or build it yourself with `cargo install --path . --locked`. Then:

```sh
workgents --init       # create a starter config; does not overwrite
workgents --paths      # see the config and run-history locations
workgents
```

You can pass `--config ./workgents.toml` or `--state-dir ./workgents-state` to override the defaults. Restart Workgents after editing the config. The included [`workgents.example.toml`](workgents.example.toml) shows all sections.

## Connect Jira from the TUI

1. Press `s` to open **Jira connection**. **MCP browser sign-in** is preselected for a new connection. Use `←`/`→` on the Mode row to switch modes and `Tab` to move between fields.
2. Press `Enter` to open Atlassian’s login and consent page in your default browser. Sign in, grant Jira read access, and return to Workgents. Leave **Cloud ID** blank to detect a single site, or enter the Cloud ID of the site you want to use. `Esc` cancels a pending browser sign-in. The browser must run on the same machine as Workgents to reach the local callback.
3. Projects refresh on success; a failed connection leaves the previous one active. On macOS, if Atlassian grants offline access, Workgents stores the **refresh credential** in Keychain and reconnects on the next launch without opening the browser. It reads and writes the item through Apple's `/usr/bin/security` tool, as `gh` and other CLIs do, so one "Always Allow" survives rebuilding Workgents. The trade-off is that any process running as you can read that item with `security` without a prompt. A sign-in saved by an older build is moved over on first launch, which may prompt one last time. Access tokens stay in memory. No credentials go in TOML or run history.

If there is no saved credential, Atlassian revokes it, or Keychain is unavailable, press `s` and sign in again. On platforms without Keychain support, browser sign-in lasts only for the current run. To remove the saved sign-in for this config and site and disconnect locally, press `s`, then `Ctrl+L`. This does not sign you out of your browser or close agent sessions. The `.workgents-oauth-*.lock` file beside the config coordinates reconnects; it contains only a non-secret enabled/disabled flag.

You can still choose **REST API token**, **MCP API token** (email and token), **MCP bearer** (provisioned credential), or **Demo** (offline). For a token mode, enter the requested details, then type or paste the token into the masked **Token** field. Alternatively, launch with `JIRA_API_TOKEN` (REST) or `ATLASSIAN_MCP_TOKEN` (MCP) set and leave **Token** blank. If the settings changed, press `Enter` again to confirm sending the env token. To use a custom variable, save its name first by connecting with a pasted token, then set the variable before the next launch. Only enter credentials for endpoints you trust.

### Optional file-based Jira configuration

To configure a connection outside the TUI, edit `[jira]` in the config printed by `workgents --paths`. For browser sign-in use `mode = "mcp_oauth"` and optionally `cloud_id`. When Workgents can't reconnect from Keychain, press `s` and `Enter` to open the browser. For token modes, put only the environment variable name in TOML and set its value in the environment that launches Workgents.

**Jira Cloud REST with a personal API token:**

```toml
[jira]
mode = "rest"
base_url = "https://example.atlassian.net"
email = "you@example.com"
token_env = "JIRA_API_TOKEN"
```

Export `JIRA_API_TOKEN` before starting Workgents. For a scoped token that uses Atlassian's API gateway, use `base_url = "https://api.atlassian.com/ex/jira/YOUR_CLOUD_ID"` instead. The account and token need read access to the current user (`/myself`), projects, and issues.

**Atlassian Rovo MCP v2 (Streamable HTTP):**

```toml
[jira]
mode = "mcp"
url = "https://mcp.atlassian.com/v2/mcp?tools=all"
cloud_id = "YOUR_CLOUD_ID"  # site URL also works if accepted by your MCP server
email = "you@example.com"  # Basic auth with a user API token
token_env = "ATLASSIAN_MCP_TOKEN"
```

The TUI defaults to v2. If you already saved Atlassian's v1 endpoint, press `s` to review the prefilled v2 URL and reconnect; the saved settings change only after a successful connection. Workgents uses Atlassian's `?tools=all` catalog to call `listJiraProjects` and `searchJiraIssuesUsingJql` directly.

Enter your personal API token in the TUI or export `ATLASSIAN_MCP_TOKEN` before starting Workgents. **MCP bearer** (omit `email` in TOML) accepts a provisioned v2 bearer credential, such as a service-account key. For API-token auth, your organization must [enable that auth method](https://support.atlassian.com/atlassian-ai-gateway/docs/configure-authentication-via-api-token/) and allow Jira read and search operations. V1 OAuth access tokens don't carry over to v2. Workgents does not reuse another app's MCP login or refresh tokens. For offline sample issues, use `mode = "demo"`.

## GitHub Issues

The Projects panel has two tabs, **Jira** and **GitHub**. Press `[` for Jira, `]` for GitHub, or click a tab; each tab keeps its own list, and Workgents opens on the tab you used last (`[ui] source = "jira"` or `"github"`). GitHub is contacted only once you open its tab. Repositories you own, collaborate on or reach through an organization are listed, most recently pushed first (the latest 200, plus any you have onboarded or mapped). Archived repositories and repositories with issues turned off are left out.

Workgents needs a token with read access to the repositories' issues. It uses the first of:

1. the variable named by `[github] token_env`,
2. `GH_TOKEN` or `GITHUB_TOKEN`,
3. `gh auth token`, so if `gh auth status` says you are logged in there is nothing to set up.

The token stays in memory; nothing is written to the config, Keychain or run history.

```toml
[github]  # optional; only needed to read the token from a custom variable
token_env = "WORKGENTS_GITHUB_TOKEN"
```

GitHub concepts map onto the Jira ones like this:

| Workgents | GitHub |
| --- | --- |
| Project | Repository, `owner/repo` (shown as the repository name, then the owner) |
| Ticket | Issue, `owner/repo#42` (shown as `#42`); pull requests are left out |
| Tree | Sub-issues under their parent issue |
| Type (`t`) | The issue type (Bug, Feature, Task), else a `bug`, `enhancement`, `epic` or `task` label, else Issue |
| Status (`c`) | Open → To Do, open and assigned (or labelled `in progress`) → In Progress, closed → Done |
| Mine (`w`) | Assigned to you |
| Sprint (`f`) | None; GitHub has no sprints |

Up to 500 issues load per repository and filter, most recently updated first; with more, the list says the results are partial. A launch uses branch `workgents/repo-42`, worktree directory `repo-42` and Rex tab `repo#42`. The agent is told to read the issue with `gh issue view 42 --repo owner/repo`.

## Onboard projects

The **Projects** screen starts on your **Onboarded** shortlist. Press `b` to browse all visible projects or repositories on the open tab, use `/` to find one, then highlight it and press `o` to add it. Repeat for any other projects and press `b` to return to the shortlist. Press `o` on a project already onboarded to remove it from the shortlist; its mapping, worktrees, and run history are kept.

The shortlist is saved in your config. If you already had repository mappings before setting a shortlist, those projects are included by default. Use one config per Jira site.

## Map projects to local checkouts

Highlight a project on the **Projects** screen and press `m`. `+` marks a mapped project. In either path field, start typing for matching directories or press `→` to show suggestions. Use `↑`/`↓` to choose and `→` to accept. You can type a worktree directory that doesn't exist yet. In **Base ref**, the same controls complete local branches, remote-tracking branches, and commit tags from the selected checkout. For example, typing `main` can suggest `origin/main` without fetching. `Tab` switches fields, `Ctrl+U` clears the current field, and `Enter` validates and saves. `Esc` dismisses suggestions first, then closes the form. Press `m` again to edit the mapping; changes take effect immediately without moving existing worktrees.

Mappings are saved in the config file and can also be edited there. Use a separate `--config` and `--state-dir` for each Jira site; project mappings, Rex names, and run history use Jira keys, which can overlap between sites.

```toml
[projects.APP]
repo = "~/code/app"
worktrees = "~/code/worktrees/app"
base = "origin/main"

[projects.WEB]
repo = "~/code/web"
worktrees = "~/code/worktrees/web"

[projects."skippednote/workgents"]  # a GitHub repository; quote the key
repo = "~/code/workgents"
worktrees = "~/code/worktrees/workgents"
```

`base` defaults to `HEAD`; Workgents uses the local ref and does not fetch. Relative paths are relative to the config file. Each ticket gets a subdirectory of `worktrees`, and the parent is created if needed. For a launch test with demo data, map the `DEMO` project to a disposable Git repo with at least one commit.

**Agent presets:** Claude, Codex, and Pi are built in. Add or replace presets using an argv array:

```toml
[agents]
"Pi (custom)" = ["pi", "--model", "my-model", "Work on {issue} in {project}."]
```

The executable must be in an absolute directory on `PATH` or specified by absolute path. Arguments support `{project}`, `{ticket}` (`APP-42`, `owner/repo#42`) and `{issue}` (`Jira ticket APP-42`, or `GitHub issue owner/repo#42` with the `gh issue view` command to read it); they aren't evaluated by a shell. Built-in presets open interactively with the ticket key. Configure Jira access separately in each agent if you want it to read the full ticket, or supply the details in the agent tab. Workgents does not pass its Jira credential to the agent.

## Controls

| Screen | Keys |
| --- | --- |
| **1 Projects** | `Tab` or `←`/`→` to switch panes, `↑`/`↓` to move, `/` to search, `[` / `]` for the Jira / GitHub tab, `b` to switch between Onboarded and Browse, `o` to add or remove the selected project, `m` to map its repo, `w` to toggle My issues, `c` to cycle status, `t` to cycle issue type, `f` to cycle sprint/backlog (Jira only), `F` to reset filters, `Enter` to expand or collapse a branch, `v` to switch Tree/Flat, `Space` to mark issues, `i` to read the selected issue's full summary, `a` to cycle agent, `l` to launch. |
| **2 Sessions** | View agent runs and their history. `↑`/`↓` to select a run, `PgUp`/`PgDn` for details, `Enter` to focus the tab, `Ctrl+C` to send an interrupt, `x` to close the tab, `a` to choose an agent, `t` to retry an ended run, `d` to remove an ended run's worktree, `D` to remove every finished worktree with nothing unmerged. |
| **3 Rex** | Control live Rex sessions and tabs tracked by Workgents. `Tab` or `←`/`→` switches panes, `Enter` focuses the selected session or tab, and `x` requests a close. |
| **Any** | `T` opens the theme picker, `s` opens Jira setup, `r` refreshes the current view, `?` opens help and recent status, and `y` confirms a close (`n` or `Esc` cancels). `q` quits without closing agents (wait for queued actions to finish); `Q` quits immediately. |

The issue tree follows parent links: Epic → Story or Task → Sub-task in Jira (including custom levels when Jira reports them), and sub-issues on GitHub. `Enter` expands or collapses the selected branch; `v` switches between Tree and Flat. Issues whose parents aren’t in the loaded results (for example, because of sprint or status filters) stay visible at the top level. Marking a parent does not mark its children.

Press `/` in either pane to filter as you type. Project search matches key and name; issue search matches key, summary, status, and issue type within the current filter. Matching is case-insensitive, and all search words must match. In Tree mode, matching issues stay visible even in collapsed branches, with dimmed nonmatching ancestors for context. Context rows can be inspected but not marked or launched. `↑`/`↓` selects a result, `Enter` keeps the filter, and `Esc` cancels the edit or clears an applied search. Marks survive text search and folding; reveal all marked issues before launching a batch.

The issues pane shows all issues for the selected project by default. Press `w` to show only tickets assigned to you. Press `c` to cycle **All statuses**, **To Do**, **In Progress**, or **Done**. These are Jira status categories; each ticket row still shows its actual workflow status. Personal, status, sprint, and text filters can be combined. This view is read-only; **2 Sessions** separately tracks local agent runs. The issue list takes the available space. Press `i` to open the full summary without leaving the list. Issues appear a page at a time as they load, and moving to another project or filter stops the old load. When you return to a recently viewed project and filter, its results appear while Workgents refreshes them. With a complete list loaded for every status and owner, `w` and `c` narrow it at once instead of searching again (for Jira, Workgents looks up your account ID once per run to know which issues are yours). At narrow widths, `Tab` switches between the project and issue panes. The bottom bar shows shortcuts for the current pane; `?` opens a keyboard reference over the dashboard. Outside a dialog, `Esc` clears the focused search first, then dismisses the latest notice. You can browse issues without a repository mapping. Filters use project-wide JQL rather than a particular board's configuration. Backlog means unfinished issues in neither an active nor a future sprint. Marks are scoped to the current project and filter. If Jira reports more issues but omits the pagination cursor, Workgents shows the returned issues with a partial-results warning.

**3 Rex** talks to the local server. It shows open tabs that Workgents recorded and the project sessions containing them. Before closing a tab or session, Workgents checks for unrelated tabs or panes and refuses the close if it finds any. Focusing a tab switches your Rex app to that session and tab. With one Rex app connected this needs no setup; with several, set `[rex] client = "my-mac"` to pick which app switches.

## Mouse

Click a tab, a list row, a filter chip, or any key hint in the footer and panel borders; a click does what that key does. Double-click a row for `Enter` (fold a branch, focus a Rex tab). The wheel scrolls the list under the pointer. While Workgents captures the mouse, hold Option (macOS) or Shift to select text in most terminals, or set `[ui] mouse = false`.

## Themes

Press `T` to pick a theme with a live preview; `Enter` saves it to `[ui] theme` in the config and `Esc` restores the previous one. Or set it in the config:

```toml
[ui]
theme = "gruvbox-dark"
```

| Theme | Notes |
| --- | --- |
| `workgents` | Default. Violet accents on your terminal's own background. |
| `solarized-dark`, `solarized-light` | Solarized base and accent colors. |
| `gruvbox-dark`, `gruvbox-light` | Gruvbox with orange accents. |
| `nord`, `dracula`, `catppuccin-mocha`, `tokyo-night`, `rose-pine` | Their published palettes. |
| `mono` | Your terminal's colors only, with bold and reverse video. |

Named themes other than `workgents` paint their own background. Set `transparent = true` to keep your terminal's background and text color. To adjust a theme, override any of its colors with `#rrggbb` values:

```toml
[ui]
theme = "nord"

[ui.colors]
accent = "#ebcb8b"
selection = "#3b4252"
```

The keys are `background`, `foreground`, `accent`, `accent2` (second stop of the splash gradient), `muted`, `faint`, `border`, `ok`, `warn`, `err`, `info`, `selection`, `selection_text` and `pill_text`. Colors are exact when `COLORTERM` is `truecolor` or `24bit`, and mapped to the nearest of 256 colors otherwise. Setting `NO_COLOR` always uses `mono`.

## Agents that need you

Agents report their state to Rex (the [program status protocol](https://www.superlogical.com/rex/docs/build/program-status)), and Claude Code does this already. **2 Sessions** shows it in the STATE column: **NEEDS YOU** when the agent asks for permission or an answer, WAITING when it is idle at its prompt, DONE or ERROR when it finishes, and WORKING otherwise. The inspector shows the agent's own message, the header shows how many agents need you from any page (click it to jump to Sessions), and macOS shows a notification when an agent starts waiting. Set `[ui] notify = false` to turn the notifications off.

## Branch progress

Every 15 seconds Workgents compares each surviving worktree with its project's base ref. The GIT column shows commits ahead (`↑3`) and uncommitted files (`✎2`), or `clean` when removing the worktree would lose nothing. The inspector adds the diff size (`+120 −34 in 7 files`) and how far the base has moved. `D` removes every ended run's worktree that is `clean`, behind one confirmation, and Git still refuses anything with changes.

## History and safety

Workgents keeps the last project and issue lists (up to 8 project-and-filter lists) and each tab's selected project in `cache.json` under the state directory, readable only by you, so the next launch shows them at once while fresh ones load. Lists from a different Jira site are ignored, and forgetting the Jira sign-in drops the Jira lists. Delete the file to clear it.

Workgents persists run history in `runs.json` under the state directory: ticket, agent, path, branch, Rex IDs, start, observed end, duration shown in the UI, and exit code when Rex reports one. Polling resumes when you reopen the dashboard, so the observed end can be later than the actual exit. The Sessions dashboard shows exit outcomes and the selected run's worktree, timing, and Rex details. On larger terminals it also plots starts per hour over the last 24 hours. These are local lifecycle stats, not agent usage, token counts, or Jira completion metrics.

Rex keeps the tab open on process exit so output is available. `Ctrl+C` may only cancel the agent's current operation. Close an old tab before retrying the ticket; retry reuses the recorded checkout if it is still registered on the expected branch, keeping local changes. To clean up an ended run, press `d` on **2 Sessions** and confirm. Workgents closes the run's Rex tab if it is still open, then runs `git worktree remove` without `--force`, so Git refuses if the worktree has uncommitted or untracked files. The `workgents/<ticket>` branch is deleted only if it is fully merged (`git branch -d`); otherwise it is kept and the notice says so. It only touches worktrees it recorded that are still registered on their `workgents/` branch. A retry after cleanup creates a fresh worktree and picks up a kept branch with its commits. If Rex could not confirm a launch, check the Rex app directly before retrying: the dashboard may not show an untracked tab. The app does not transition Jira issues, commit changes, or push branches.

## Development

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

### Releasing

Releases use [cargo-release](https://github.com/crate-ci/cargo-release) and [dist](https://github.com/axodotdev/cargo-dist). Note user-facing changes under **Unreleased** in [CHANGELOG.md](CHANGELOG.md) as they land; releasing moves them under the new version, and that section becomes the GitHub release notes.

```sh
cargo release patch --execute   # or minor / major
```

That bumps the version, commits, tags `vX.Y.Z` and pushes. The tag runs `.github/workflows/release.yml`, which builds the four binaries and publishes the GitHub Release with an installer and checksums. It then calls `nix-release.yml`, which records the release's URLs and hashes in `nix/release.json` on `main`, so the flake's default package becomes the new binary.

## License

[MIT](LICENSE)
