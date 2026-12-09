mod config;
mod engine;
mod fetch;
mod github;
mod jira;
mod jira_setup;
mod mcp_oauth;
mod oauth_store;
mod project_setup;
mod rex;
mod theme;
mod ui;

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use config::Config;
use directories::ProjectDirs;
use engine::Engine;

const HELP: &str = "\
workgents — issue → Git worktree → Rex agent

Usage: workgents [--config FILE] [--state-dir DIR] [--init | --paths]

  --config FILE    Read a specific TOML config (must exist unless using --init)
  --state-dir DIR  Store run history and saved lists in this directory
  --init          Create an example config without overwriting an existing file
  --paths         Print the effective config and state paths
  -h, --help      Show this help
  -V, --version   Show the version

With no config, Workgents opens in offline demo mode. Press s for Jira setup, or ] on Projects for GitHub.";

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut explicit_config = None;
    let mut explicit_state = None;
    let mut init = false;
    let mut paths = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--config") => explicit_config = Some(argument_path(args.next(), "--config")?),
            Some("--state-dir") => {
                explicit_state = Some(argument_path(args.next(), "--state-dir")?)
            }
            Some("--init") => init = true,
            Some("--paths") => paths = true,
            Some("--help" | "-h") => {
                println!("{HELP}");
                return Ok(());
            }
            Some("--version" | "-V") => {
                println!("workgents {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => bail!("unknown argument {arg:?}; see --help"),
        }
    }
    ensure!(!(init && paths), "use either --init or --paths, not both");
    let required = explicit_config.is_some();
    let defaults = ProjectDirs::from("", "", "workgents");
    let config = explicit_config
        .or_else(|| {
            defaults
                .as_ref()
                .map(|dirs| dirs.config_dir().join("config.toml"))
        })
        .context("cannot determine config directory; supply --config")?;
    if init {
        return init_config(&config);
    }
    let state = explicit_state
        .or_else(|| {
            defaults.as_ref().map(|dirs| {
                dirs.state_dir()
                    .unwrap_or_else(|| dirs.data_local_dir())
                    .to_path_buf()
            })
        })
        .context("cannot determine state directory; supply --state-dir")?;
    if paths {
        println!(
            "config: {}\nstate:  {}\ncache:  {}",
            config.display(),
            state.join("runs.json").display(),
            state.join("cache.json").display()
        );
        return Ok(());
    }
    let settings = Config::load(&config, required)?;
    let depth = theme::Depth::detect(settings.ui.theme);
    theme::install(theme::Theme::build(&settings.ui, depth));
    let engine = Engine::start(settings, config, state)?;
    ui::run(engine)
}

fn argument_path(value: Option<std::ffi::OsString>, flag: &str) -> Result<PathBuf> {
    let value = value
        .filter(|v| !v.is_empty() && !v.to_string_lossy().starts_with("--"))
        .with_context(|| format!("{flag} needs a path"))?;
    Ok(std::path::absolute(value)?)
}

fn init_config(path: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().context("config path has no parent")?)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .with_context(|| format!("creating {} (will not overwrite)", path.display()))?;
    file.write_all(config::EXAMPLE.as_bytes())?;
    println!("Created {}", path.display());
    Ok(())
}
