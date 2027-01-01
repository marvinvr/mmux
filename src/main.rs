mod agent;
mod agentmgr;
mod app;
mod background;
mod cli;
mod clipboard;
mod config;
mod control;
mod ctl;
mod git;
mod link;
mod notify;
mod open;
mod pane;
mod prompt;
mod restore;
mod tmux;
mod update;
mod wizard;
mod workspacemgr;
mod worktree;

fn main() -> anyhow::Result<()> {
    cli::run()
}
