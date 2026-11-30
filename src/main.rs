mod agent;
mod agent_ref;
mod base;
mod commands;
mod config;
mod display;
mod error;
mod inventory;
mod io;
mod remote;
mod ssh;
mod submit;
mod timings;
mod util;

#[cfg(test)]
mod testutil;

use std::time::Duration;

use clap::{Parser, Subcommand};

use commands::local_ops::LocalOps;
use commands::{
    completions, destroy, doctor, download, events, exec, gc, get, interact, list, new, pull, put,
    replay, restart, ship, status, update, upload, wait,
};
use config::Config;
use error::SkulkError;
use ssh::Ssh;
use timings::Timings;

// ── CLI ──────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "skulk",
    version,
    about = "Manage a fleet of AI coding agents on your own servers",
    long_about = "Manage remote Claude Code agents running on a configured SSH server via tmux.\n\nAgents are isolated Claude Code instances, each with their own git worktree\nand tmux session. Create agents to work on tasks in parallel, monitor their\noutput, and send them new instructions.\n\nConfigure via .skulk/config.toml in your project directory."
)]
pub(crate) struct Cli {
    /// Disable colored output
    #[arg(long, global = true)]
    pub(crate) no_color: bool,

    /// Output machine-readable JSON (overrides config `output_format`)
    #[arg(long, global = true, conflicts_with = "human")]
    pub(crate) json: bool,

    /// Output human-readable text (overrides config `output_format`)
    #[arg(long, global = true, conflicts_with = "json")]
    pub(crate) human: bool,

    /// Use this config file, or the project directory holding
    /// `.skulk/config.toml`, instead of searching upward from the current
    /// directory
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) config: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// List all running agents on the remote server
    ///
    /// Shows name, status, uptime, and worktree path for each agent.
    /// Agents are tmux sessions with the configured session prefix.
    List,

    /// Update the base clone on the remote server to latest main
    ///
    /// Runs git pull --ff-only on the base repository. Use --force to
    /// discard local changes and hard-reset to origin/main.
    Pull {
        /// Force-reset to origin/main (discards all local changes)
        #[arg(long)]
        force: bool,
    },

    /// Create a new agent with worktree isolation
    ///
    /// Spins up a Claude Code instance in its own tmux session and git worktree.
    /// Optionally loads an initial prompt from a GitHub issue (--github) or a
    /// local text file (--from).
    New {
        /// Agent name (lowercase letters, digits, and hyphens only)
        name: String,
        /// Load initial prompt from a GitHub issue by number
        ///
        /// Fetches the issue (title, body, and all comments) via `gh` on the
        /// remote, then wraps it into a prompt for the agent. Requires `gh`
        /// installed and authenticated on the remote. Cross-repo syntax like
        /// `owner/repo#123` is not supported yet.
        #[arg(long, value_name = "ISSUE_ID", conflicts_with = "from")]
        github: Option<String>,
        /// Load initial prompt from a local text file
        ///
        /// Reads the file locally, wraps its contents into a prompt, and sends
        /// it to the agent.
        #[arg(long, value_name = "FILE")]
        from: Option<std::path::PathBuf>,
        /// Launch Claude with --remote-control so the agent is reachable from the
        /// Claude Code mobile/web app. Off by default because it triggers an upstream
        /// idle-death bug; Skulk's own commands work via tmux directly.
        /// Ignored (with a stderr warning) when harness is not `claude`.
        #[arg(long)]
        remote_control: bool,
        /// Model name passed through to the harness as `--model <name>`.
        /// Claude Code accepts short aliases (`opus`, `sonnet`, `claude-opus-4-7`).
        /// `OpenCode` requires `provider/model` (e.g. `anthropic/claude-opus-4-7`).
        /// Restricted to `[A-Za-z0-9._/-]` — shell metacharacters are rejected.
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
        /// Extra flags appended to the Claude Code launch command. The string is
        /// typed into the remote shell by tmux, so shell metacharacters (`$`,
        /// backticks, `;`, `(`, `)`, globs, whitespace) are re-evaluated by that
        /// shell. Pre-quote any value that must reach Claude literally, e.g.
        /// `--claude-args "--allowed-tools 'Bash(gh pr:*)'"`.
        #[arg(long, value_name = "ARGS")]
        claude_args: Option<String>,
    },

    /// Destroy a specific agent
    ///
    /// Kills the tmux session, removes the git worktree, and deletes the branch.
    /// Requires confirmation unless --force is passed.
    Destroy {
        /// Agent name to destroy
        name: String,
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
    },

    /// Destroy all agents at once
    ///
    /// Removes all agent sessions, worktrees, and branches including orphaned resources.
    /// Requires confirmation unless --force is passed.
    DestroyAll {
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
    },

    /// Set up skulk for this project
    ///
    /// Interactive wizard that creates .skulk/config.toml and optionally sets up
    /// the remote server (install tools, clone repo, create worktree dir).
    /// Run this first in any new project.
    Init,

    /// Verify the runtime environment is correctly set up
    ///
    /// Runs a sequence of pass/fail checks against the local config and the
    /// remote host (SSH connectivity, tmux, claude, gh, base clone, worktree
    /// directory). Useful for debugging setup issues without re-running
    /// `skulk init`. Exits non-zero if any check fails.
    Doctor,

    /// Clean up orphaned tmux sessions, worktrees, and branches
    ///
    /// Finds agent resources that are out of sync (e.g., a session without a
    /// worktree) and removes them. Use --dry-run to preview without cleaning.
    Gc {
        /// Show what would be cleaned without actually cleaning
        #[arg(long)]
        dry_run: bool,
    },

    /// Attach to an agent's live tmux session
    ///
    /// Opens an interactive terminal session. Detach with Ctrl+B then D.
    Connect {
        /// Agent name to connect to
        name: String,
    },

    /// Show git diff between the default branch and an agent's branch
    ///
    /// Runs `git diff <default_branch>...<session_prefix><name>` on the remote.
    /// Useful for reviewing an agent's changes without attaching.
    Diff {
        /// Agent name
        name: String,
        /// Show only a summary of changed files, insertions, and deletions
        #[arg(long, conflicts_with = "name_only")]
        stat: bool,
        /// Show only the paths of changed files
        #[arg(long)]
        name_only: bool,
    },

    /// Detach all clients from an agent's tmux session
    ///
    /// Useful when an agent is attached from another terminal and you can't
    /// reach the keyboard to detach with Ctrl+B D. The agent keeps running.
    Disconnect {
        /// Agent name to detach clients from
        name: String,
    },

    /// View an agent's terminal output
    ///
    /// Shows a snapshot of the agent's current terminal by default.
    /// Use --follow for real-time updates or --lines for scrollback history.
    /// Use --window to read another window of the agent's session instead,
    /// e.g. the `server` window an init hook opened.
    Logs {
        /// Agent name
        name: String,
        /// Follow output in real-time (like tail -f)
        #[arg(short, long)]
        follow: bool,
        /// Number of scrollback lines to show (default: visible pane only)
        #[arg(short, long)]
        lines: Option<u32>,
        /// Read this tmux window of the agent's session (default: the agent's own window)
        #[arg(short, long, value_name = "WINDOW")]
        window: Option<String>,
    },

    /// Restart one window of a running agent's session
    ///
    /// Kills whatever runs in the window and starts the command the window
    /// was created with again (`tmux respawn-window -k`), e.g. to restart the
    /// dev server in the `server` window without re-running the init hook.
    /// The window must have been opened with its command
    /// (`tmux new-window -n server 'bin/dev'`), not as a shell that the
    /// command was typed into. The agent's own window is never restarted.
    RestartWindow {
        /// Agent name
        name: String,
        /// Name of the tmux window to restart, e.g. `server`
        window: String,
    },

    /// Run a one-off command in an agent's worktree
    ///
    /// Runs `<cmd> [args…]` in the agent's worktree with the environment its
    /// session gets: `SKULK_*`, the worktree's `.env`, and the `env` of
    /// `.claude/settings.local.json`. Each argument reaches the command as
    /// typed, with no shell interpretation. The agent does not need to be
    /// running. Output streams and skulk exits with the command's exit code;
    /// with `--json`, stdout and stderr (1 MiB each at most) and the exit code
    /// are returned in one object, and a failing command is not a skulk error.
    Exec {
        /// Agent name
        name: String,
        /// Kill the command (and its children) after this many seconds and
        /// report exit code 124
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// The command and its arguments, after `--`
        #[arg(last = true, required = true, value_name = "CMD")]
        command: Vec<String>,
    },

    /// Send a prompt to a running agent
    ///
    /// Delivers the prompt text to the agent's Claude Code instance and
    /// confirms it was submitted, pressing Enter again if it sits in the
    /// input box. Pass the prompt
    /// positionally, or use `--from <file>` to load contents from a local
    /// text file (useful for multi-line follow-ups or code snippets).
    Send {
        /// Agent name
        name: String,
        /// The prompt text to send (omit when using --from)
        #[arg(required_unless_present = "from")]
        prompt: Option<String>,
        /// Load prompt text from a local file
        ///
        /// Reads the file locally and sends its contents verbatim — no
        /// task-assignment wrapper. Trailing newlines are trimmed; internal
        /// whitespace is preserved.
        #[arg(long, value_name = "FILE", conflicts_with = "prompt")]
        from: Option<std::path::PathBuf>,
    },

    /// Push an agent's branch to `origin`
    ///
    /// Runs `git push -u origin <session_prefix><name>` on the remote,
    /// setting upstream tracking so subsequent pushes need no arguments.
    Push {
        /// Agent name
        name: String,
    },

    /// Archive an agent — kill its tmux session but keep worktree and branch intact
    ///
    /// Non-destructive alternative to `destroy`. Stops an agent that's done
    /// (or off the rails) without losing its work. Review the branch with
    /// `skulk diff` or inspect the worktree directly on the remote.
    Archive {
        /// Agent name to archive
        name: String,
        /// Optional annotation stored on the remote as ~/.skulk/archive/<session>.txt
        /// (the file is written, empty, even without a reason)
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },

    /// Restart an agent in its existing worktree with a fresh Claude session
    ///
    /// Spins up a new tmux session running Claude in the agent's existing
    /// worktree — useful after `skulk archive`, or when a session has crashed
    /// or been killed. Claude starts with empty context; use `skulk send` or
    /// `claude --continue` inside the session to resume prior work.
    Restart {
        /// Agent name to restart
        name: String,
        /// Launch Claude with --remote-control so the agent is reachable from the
        /// Claude Code mobile/web app. Off by default because it triggers an upstream
        /// idle-death bug; Skulk's own commands work via tmux directly.
        /// Ignored (with a stderr warning) when harness is not `claude`.
        #[arg(long)]
        remote_control: bool,
        /// Model name passed through to the harness as `--model <name>`.
        /// Claude Code accepts short aliases (`opus`, `sonnet`, `claude-opus-4-7`).
        /// `OpenCode` requires `provider/model` (e.g. `anthropic/claude-opus-4-7`).
        /// Restricted to `[A-Za-z0-9._/-]` — shell metacharacters are rejected.
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
        /// Extra flags appended to the Claude Code launch command. The string is
        /// typed into the remote shell by tmux, so shell metacharacters (`$`,
        /// backticks, `;`, `(`, `)`, globs, whitespace) are re-evaluated by that
        /// shell. Pre-quote any value that must reach Claude literally, e.g.
        /// `--claude-args "--allowed-tools 'Bash(gh pr:*)'"`.
        #[arg(long, value_name = "ARGS")]
        claude_args: Option<String>,
    },

    /// Re-run an agent's original prompt on a fresh agent
    ///
    /// Reads the prompt that was sent to `<name>` at creation time and starts
    /// a new agent with the same task. The new name is auto-derived (e.g.
    /// `<name>-2`) unless `--as <new>` is given. Use `--model` to retry on a
    /// different model, or `--remote-control` / `--claude-args` to change the
    /// launch flags. Requires the source agent to have been created with a
    /// prompt (via `skulk new --from` or `--github`) — replays of
    /// prompt-less agents error out.
    Replay {
        /// Source agent to replay
        name: String,
        /// Explicit name for the new agent (skips auto-derivation)
        #[arg(long = "as", value_name = "NEW_NAME")]
        new_name: Option<String>,
        /// Launch the new agent with --remote-control. Claude Code only;
        /// ignored (with a stderr warning) when harness is not `claude`.
        #[arg(long)]
        remote_control: bool,
        /// Model to pass to the new agent's harness instance.
        /// Claude Code accepts short aliases (`opus`, `sonnet`); `OpenCode`
        /// requires `provider/model` (e.g. `anthropic/claude-opus-4-7`).
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
        /// Extra flags to append to the new agent's Claude launch
        #[arg(long, value_name = "ARGS")]
        claude_args: Option<String>,
    },

    /// Show `git log` of commits on an agent's branch not in the default branch
    ///
    /// Runs `git log <default_branch>..<session_prefix><name> --oneline` on the remote.
    /// Named `git-log` (not `log`) to avoid collision with `logs`, which shows tmux output.
    ///
    /// With --json, prints each commit's sha, subject, author and timestamps,
    /// newest first. The text output is always `--oneline`.
    GitLog {
        /// Agent name
        name: String,
        /// Maximum number of commits in the --json output (text output is not limited)
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },

    /// Push an agent's branch and open a PR with a Claude-authored description
    ///
    /// Pushes `<session_prefix><name>` to `origin`, then opens a PR via `gh pr create`
    /// with a description authored by `claude -p` from the diff against the default
    /// branch. Requires `gh` and `claude` on the remote -- detected with a clean
    /// diagnostic if either is missing.
    Ship {
        /// Agent name
        name: String,
    },

    /// Dump an agent's full tmux scrollback for archive or review
    ///
    /// Captures all available scrollback (bounded by tmux's history-limit).
    /// Prints to stdout by default, or writes to a file with --output. Use
    /// this when you want the complete session history, not just recent
    /// activity (see `skulk logs` for that).
    Transcript {
        /// Agent name
        name: String,
        /// Write transcript to this file instead of stdout
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },

    /// Show detailed status for a single agent
    ///
    /// Fleet view is `skulk list`; this is the deep look — state, uptime,
    /// branch, commits ahead of the default branch, diff summary, and
    /// worktree path, all from a single SSH roundtrip.
    Status {
        /// Agent name
        name: String,
    },

    /// Stream fleet changes as they happen, until the connection drops
    ///
    /// Holds one SSH session open. Prints a snapshot first, then a line per
    /// idle-state change, agent created and agent gone (destroyed, archived or
    /// crashed). With --json each line is a JSON object, and a heartbeat line
    /// arrives every 30s. Exits non-zero when the connection is lost.
    Events,

    /// Block until an agent has finished its current turn
    ///
    /// Polls a marker file maintained by Claude Code `Stop` and
    /// `UserPromptSubmit` hooks installed at agent creation. Returns once the
    /// agent reports `idle`. Use `--all` to wait for every running agent.
    Wait {
        /// Agent name to wait for (omit when using --all)
        #[arg(required_unless_present = "all")]
        name: Option<String>,
        /// Wait for every running agent on the host
        #[arg(long, conflicts_with = "name")]
        all: bool,
        /// Maximum seconds to wait before giving up (applies per agent with --all)
        #[arg(long, value_name = "SECS", default_value_t = 1800)]
        timeout: u64,
    },

    /// Print a shell completion script to stdout
    ///
    /// Source the output from your shell's config to enable tab completion
    /// for subcommands, flags, and live agent names. Works without a
    /// `.skulk/config.toml` — dynamic agent-name completion silently does
    /// nothing until the config and remote are set up.
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: completions::CompletionShell,
    },

    /// Update skulk to the latest version
    ///
    /// Fetches the latest release from GitHub, downloads the binary for the
    /// current platform, replaces the running binary, and prints the new version.
    Update,

    /// Hand off your current local branch and Claude session to a remote agent
    ///
    /// Bundles the committed state of the current branch and ships it to the
    /// remote via git bundle (no shared git remote needed), copies the local
    /// Claude Code conversation history into the agent's project directory, then
    /// launches a tmux session so the agent can resume the conversation.
    ///
    /// With no `--to`, creates a new agent named after the current branch.
    /// With `--to <name>`, uploads into an existing agent's worktree; pass
    /// `--force` to overwrite an existing remote Claude session.
    ///
    /// Requires a clean working tree on a named branch (not detached HEAD).
    Upload {
        /// Upload into an existing agent instead of creating a new one
        #[arg(long, value_name = "AGENT")]
        to: Option<String>,
        /// Overwrite an existing remote Claude session (only with --to)
        #[arg(long, requires = "to")]
        force: bool,
    },

    /// Copy a local file into an agent's worktree
    ///
    /// Prints the absolute path the file landed at on the remote. With no
    /// destination, the file goes to `tmp/bzworkspace-uploads/<name>`, with
    /// characters other than letters, digits, `.`, `_` and `-` replaced by
    /// `-`; when that name is taken, it is numbered (`image-1.png`,
    /// `image-2.png`, ...) so earlier paths keep their files. An explicit
    /// destination is overwritten. Paths that leave the worktree through a
    /// symlink are refused.
    Put {
        /// Agent whose worktree receives the file
        name: String,
        /// Local file to copy
        file: std::path::PathBuf,
        /// Destination relative to the agent's worktree
        dest: Option<String>,
    },

    /// Copy a file or directory out of an agent's worktree
    ///
    /// Copies one file, or a directory's files with `--recursive`, from a path
    /// relative to the agent's worktree. A file goes to <DEST> (or into it, when
    /// it is an existing directory); a directory's contents go into <DEST>.
    /// Without <DEST>, both land in the current directory under their own name.
    /// Existing local files are overwritten. Paths that leave the worktree,
    /// including through a symlink, are refused; symlinks that stay inside are
    /// copied as regular files. `--list` reports the files without copying.
    Get {
        /// Agent whose worktree holds the file
        name: String,
        /// File or directory, relative to the agent's worktree
        path: String,
        /// Local destination
        #[arg(conflicts_with = "list")]
        dest: Option<std::path::PathBuf>,
        /// Copy a directory and everything under it
        #[arg(short, long)]
        recursive: bool,
        /// List the files (and their sizes) instead of copying them
        #[arg(long)]
        list: bool,
        /// Refuse when the files total more than this many megabytes (1 MB = 1,000,000 bytes)
        #[arg(long, value_name = "MB", default_value_t = get::DEFAULT_MAX_MB)]
        max_mb: u64,
    },

    /// Bring a remote agent's branch and Claude session to a local worktree
    ///
    /// Reverse of `skulk upload`. Creates a local git worktree at `../<branch>`,
    /// copies the agent's Claude Code conversation files into the matching
    /// `~/.claude/projects/` directory, then archives the remote agent (tmux
    /// session killed, worktree and branch preserved). The local working tree
    /// must be clean. Use `--force` to overwrite an existing local worktree or
    /// Claude session.
    Download {
        /// Agent name to download
        name: String,
        /// Overwrite an existing local worktree path or Claude session
        #[arg(long)]
        force: bool,
    },
}

impl Commands {
    /// CLI-facing name of the subcommand, used to tag dispatch errors in `run()`.
    ///
    /// Kept colocated with `Commands` (rather than derived in `run()`) so adding
    /// a new variant touches only this impl plus the dispatch match arm — not a
    /// parallel string table that can silently drift.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Commands::Init => "init",
            Commands::Doctor => "doctor",
            Commands::List => "list",
            Commands::Pull { .. } => "pull",
            Commands::New { .. } => "new",
            Commands::Destroy { .. } => "destroy",
            Commands::DestroyAll { .. } => "destroy-all",
            Commands::Gc { .. } => "gc",
            Commands::Connect { .. } => "connect",
            Commands::Diff { .. } => "diff",
            Commands::Disconnect { .. } => "disconnect",
            Commands::Logs { .. } => "logs",
            Commands::RestartWindow { .. } => "restart-window",
            Commands::Exec { .. } => "exec",
            Commands::Send { .. } => "send",
            Commands::Push { .. } => "push",
            Commands::Archive { .. } => "archive",
            Commands::Restart { .. } => "restart",
            Commands::Replay { .. } => "replay",
            Commands::GitLog { .. } => "git-log",
            Commands::Ship { .. } => "ship",
            Commands::Status { .. } => "status",
            Commands::Transcript { .. } => "transcript",
            Commands::Events => "events",
            Commands::Wait { .. } => "wait",
            Commands::Completions { .. } => "completions",
            Commands::Update => "update",
            Commands::Upload { .. } => "upload",
            Commands::Put { .. } => "put",
            Commands::Get { .. } => "get",
            Commands::Download { .. } => "download",
        }
    }
}

// ── Main ─────────────────────────────────────────────────────────────────────

fn main() {
    io::main();
}

// Explicitly allow `too_many_lines`: `run` is the central CLI dispatcher and
// each subcommand is a small, self-contained arm. Splitting it into helpers
// per command would spread a straightforward match across the module without
// reducing complexity.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(
    cli: Cli,
    ssh: &impl Ssh,
    cfg: &Config,
    confirm: &dyn Fn(&str) -> bool,
    local: &dyn LocalOps,
    timings: &Timings,
) -> Result<(), (String, SkulkError)> {
    let cmd_name = cli.command.name();
    let result = match cli.command {
        // Handled before `run()` in `io::main` — they don't load config or touch SSH.
        Commands::Init | Commands::Completions { .. } => unreachable!(),
        Commands::Doctor => doctor::cmd_doctor(ssh, cfg),
        Commands::List => list::cmd_list(ssh, cfg),
        Commands::Pull { force } => pull::cmd_pull(ssh, force, cfg),
        Commands::New {
            name,
            github,
            from,
            remote_control,
            model,
            claude_args,
        } => {
            let env_file = new::resolve_local_env_file(cfg);
            let opts = new::NewOptions {
                name: &name,
                github: github.as_deref(),
                from: from.as_deref(),
                remote_control,
                model: model.as_deref(),
                claude_args: claude_args.as_deref(),
            };
            new::cmd_new(ssh, &opts, cfg, env_file.as_deref(), &timings.submit)
        }
        Commands::Destroy { name, force } => destroy::cmd_destroy(ssh, &name, force, cfg, confirm),
        Commands::DestroyAll { force } => destroy::cmd_destroy_all(ssh, force, cfg, confirm),
        Commands::Gc { dry_run } => gc::cmd_gc(ssh, dry_run, cfg),
        Commands::Connect { name } => interact::cmd_connect(ssh, &name, cfg),
        Commands::Diff {
            name,
            stat,
            name_only,
        } => interact::cmd_diff(
            ssh,
            &name,
            interact::DiffFormat::from_flags(stat, name_only),
            cfg,
        ),
        Commands::Disconnect { name } => interact::cmd_disconnect(ssh, &name, cfg),
        Commands::Logs {
            name,
            follow,
            lines,
            window,
        } => interact::cmd_logs(ssh, &name, follow, lines, window.as_deref(), cfg),
        Commands::RestartWindow { name, window } => {
            interact::cmd_restart_window(ssh, &name, &window, cfg)
        }
        Commands::Exec {
            name,
            timeout,
            command,
        } => exec::cmd_exec(
            ssh,
            &exec::ExecRequest {
                name: &name,
                argv: &command,
                timeout_secs: timeout,
            },
            cfg,
        ),
        Commands::Send { name, prompt, from } => {
            interact::resolve_send_prompt(prompt, from.as_deref())
                .and_then(|p| interact::cmd_send(ssh, &name, &p, cfg, &timings.submit))
        }
        Commands::Push { name } => interact::cmd_push(ssh, &name, cfg),
        Commands::Archive { name, reason } => {
            interact::cmd_archive(ssh, &name, reason.as_deref(), cfg)
        }
        Commands::Restart {
            name,
            remote_control,
            model,
            claude_args,
        } => restart::cmd_restart(
            ssh,
            &name,
            remote_control,
            model.as_deref(),
            claude_args.as_deref(),
            cfg,
        ),
        Commands::Replay {
            name,
            new_name,
            remote_control,
            model,
            claude_args,
        } => {
            let env_file = new::resolve_local_env_file(cfg);
            let opts = replay::ReplayOptions {
                name: &name,
                new_name: new_name.as_deref(),
                remote_control,
                model: model.as_deref(),
                claude_args: claude_args.as_deref(),
            };
            replay::cmd_replay(ssh, &opts, cfg, env_file.as_deref(), &timings.submit)
        }
        Commands::GitLog { name, limit } => interact::cmd_git_log(ssh, &name, limit, cfg),
        Commands::Ship { name } => ship::cmd_ship(ssh, &name, cfg),
        Commands::Status { name } => status::cmd_status(ssh, &name, cfg),
        Commands::Transcript { name, output } => {
            interact::cmd_transcript(ssh, &name, output.as_deref(), cfg)
        }
        Commands::Events => events::cmd_events(ssh, cfg, &crate::timings::SystemClock),
        Commands::Wait { name, all, timeout } => wait::run_wait(
            ssh,
            name.as_deref(),
            all,
            cfg,
            timings.wait_poll_interval,
            Duration::from_secs(timeout),
        ),
        Commands::Update => update::cmd_update(&update::UreqClient),
        Commands::Upload { to, force } => upload::cmd_upload(ssh, local, to.as_deref(), force, cfg),
        Commands::Put { name, file, dest } => put::cmd_put(ssh, &name, &file, dest.as_deref(), cfg),
        Commands::Get {
            name,
            path,
            dest,
            recursive,
            list,
            max_mb,
        } => get::cmd_get(
            ssh,
            &get::GetRequest {
                name: &name,
                path: &path,
                dest: dest.as_deref(),
                recursive,
                list,
                max_bytes: max_mb.saturating_mul(1_000_000),
            },
            cfg,
        ),
        Commands::Download { name, force } => download::cmd_download(ssh, local, &name, force, cfg),
    };

    result.map_err(|e| (cmd_name.to_string(), e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{
        MockLocalOps, MockSsh, mock_base_sync, mock_empty_inventory, mock_inventory,
        mock_inventory_single_agent, mock_list_output, mock_status_output, ssh_ok, test_config,
    };

    fn confirm_yes(_: &str) -> bool {
        true
    }

    /// A clean local repo double for dispatch tests that don't exercise upload.
    fn local() -> MockLocalOps {
        MockLocalOps::clean()
    }

    #[test]
    fn download_accepts_name_and_force_flag() {
        let cli = Cli::try_parse_from(["skulk", "download", "task", "--force"])
            .expect("parsing download --force should succeed");
        match cli.command {
            Commands::Download { name, force } => {
                assert_eq!(name, "task");
                assert!(force);
            }
            _ => panic!("expected Commands::Download"),
        }
    }

    #[test]
    fn put_accepts_agent_file_and_optional_destination() {
        let cli = Cli::try_parse_from(["skulk", "put", "task", "/tmp/a.png", "docs/a.png"])
            .expect("parsing put with a destination should succeed");
        match cli.command {
            Commands::Put { name, file, dest } => {
                assert_eq!(name, "task");
                assert_eq!(file, std::path::PathBuf::from("/tmp/a.png"));
                assert_eq!(dest.as_deref(), Some("docs/a.png"));
            }
            _ => panic!("expected Commands::Put"),
        }
    }

    #[test]
    fn put_destination_defaults_to_none() {
        let cli = Cli::try_parse_from(["skulk", "put", "task", "/tmp/a.png"])
            .expect("bare put should parse");
        match cli.command {
            Commands::Put { dest, .. } => assert_eq!(dest, None),
            _ => panic!("expected Commands::Put"),
        }
    }

    #[test]
    fn download_force_defaults_to_false() {
        let cli =
            Cli::try_parse_from(["skulk", "download", "task"]).expect("bare download should parse");
        match cli.command {
            Commands::Download { force, .. } => assert!(!force),
            _ => panic!("expected Commands::Download"),
        }
    }

    #[test]
    fn run_dispatches_list() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok(mock_list_output(1_700_000_000, "", &[]))]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::List,
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn config_flag_parses_a_path_before_the_subcommand() {
        let cli = Cli::try_parse_from(["skulk", "--config", "/p/.skulk/config.toml", "list"])
            .expect("--config should parse");

        assert_eq!(
            cli.config.as_deref(),
            Some(std::path::Path::new("/p/.skulk/config.toml"))
        );
    }

    #[test]
    fn config_flag_is_global_and_parses_after_the_subcommand() {
        let cli = Cli::try_parse_from(["skulk", "--json", "destroy", "x", "--config", "/p"])
            .expect("--config should parse after the subcommand");

        assert_eq!(cli.config.as_deref(), Some(std::path::Path::new("/p")));
    }

    #[test]
    fn config_flag_defaults_to_none() {
        let cli = Cli::try_parse_from(["skulk", "list"]).expect("list should parse");

        assert!(cli.config.is_none());
    }

    #[test]
    fn run_dispatches_pull() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("exists".into()), Ok("Already up to date.".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Pull { force: false },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_new() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok(mock_empty_inventory()),
            mock_base_sync(), // fetch origin/main
            ssh_ok(),         // worktree
            ssh_ok(),         // tmux create
            ssh_ok(),         // clear stale stored prompt (no prompt provided)
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::New {
                name: "test".into(),
                github: None,
                from: None,
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_destroy_force() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(mock_inventory_single_agent("skulk-target")),
            ssh_ok(), // kill session
            ssh_ok(), // worktree remove
            ssh_ok(), // branch delete
            ssh_ok(), // rm state file
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Destroy {
                name: "target".into(),
                force: true,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_destroy_all_force() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok(mock_empty_inventory())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::DestroyAll { force: true },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_gc() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok(mock_inventory_single_agent("skulk-healthy"))]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Gc { dry_run: true },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_connect() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok()]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Connect {
                name: "test".into(),
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_diff() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![mock_base_sync(), Ok("diff output".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Diff {
                name: "test".into(),
                stat: false,
                name_only: false,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_diff_stat() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![mock_base_sync(), Ok(" foo.rs | 2 +-".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Diff {
                name: "test".into(),
                stat: true,
                name_only: false,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_diff_name_only() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![mock_base_sync(), Ok("foo.rs".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Diff {
                name: "test".into(),
                stat: false,
                name_only: true,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn diff_flags_stat_and_name_only_are_mutually_exclusive() {
        let result = Cli::try_parse_from(["skulk", "diff", "test", "--stat", "--name-only"]);
        assert!(
            result.is_err(),
            "expected clap conflict error when both --stat and --name-only are passed"
        );
    }

    #[test]
    fn upload_force_requires_to() {
        // `--force` only makes sense in --to mode; without --to clap must reject it.
        let result = Cli::try_parse_from(["skulk", "upload", "--force"]);
        assert!(
            result.is_err(),
            "expected clap error when --force is passed without --to"
        );
    }

    #[test]
    fn new_github_and_from_are_mutually_exclusive() {
        let result = Cli::try_parse_from([
            "skulk", "new", "agent", "--github", "42", "--from", "/tmp/x",
        ]);
        assert!(
            result.is_err(),
            "expected clap conflict error when both --github and --from are passed"
        );
    }

    #[test]
    fn new_no_longer_accepts_positional_prompt() {
        // The old `skulk new <name> <prompt>` form is removed; extra positional args should error.
        let result = Cli::try_parse_from(["skulk", "new", "agent", "fix the bug"]);
        assert!(
            result.is_err(),
            "positional prompt should no longer be accepted; use --from or --github"
        );
    }

    #[test]
    fn new_accepts_github_flag() {
        let cli = Cli::try_parse_from(["skulk", "new", "agent", "--github", "42"])
            .expect("parsing --github should succeed");
        match cli.command {
            Commands::New { github, from, .. } => {
                assert_eq!(github.as_deref(), Some("42"));
                assert!(from.is_none());
            }
            _ => panic!("expected Commands::New"),
        }
    }

    #[test]
    fn new_accepts_from_flag() {
        let cli = Cli::try_parse_from(["skulk", "new", "agent", "--from", "/tmp/task.txt"])
            .expect("parsing --from should succeed");
        match cli.command {
            Commands::New { github, from, .. } => {
                assert!(github.is_none());
                assert_eq!(
                    from.as_deref().and_then(|p| p.to_str()),
                    Some("/tmp/task.txt")
                );
            }
            _ => panic!("expected Commands::New"),
        }
    }

    #[test]
    fn run_dispatches_new_with_github_flag() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("SKULK_GH_OK".into()),
            Ok(r#"{"title":"T","body":"B","comments":[]}"#.into()),
            Ok("exists".into()),
            Ok(mock_empty_inventory()),
            mock_base_sync(),                       // fetch origin/main
            ssh_ok(),                               // worktree
            ssh_ok(),                               // tmux create
            ssh_ok(),                               // persist prompt
            ssh_ok(),                               // send prompt
            crate::submit::probe_frame("busy", ""), // prompt submitted
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::New {
                name: "test".into(),
                github: Some("42".into()),
                from: None,
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_new_with_from_flag() {
        use std::io::Write;
        let cfg = test_config();
        let tmp = std::env::temp_dir().join("skulk_main_from_test.txt");
        let mut f = std::fs::File::create(&tmp).unwrap();
        writeln!(f, "Do the thing.").unwrap();

        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok(mock_empty_inventory()),
            mock_base_sync(),                       // fetch origin/main
            ssh_ok(),                               // worktree
            ssh_ok(),                               // tmux create
            ssh_ok(),                               // persist prompt
            ssh_ok(),                               // send prompt
            crate::submit::probe_frame("busy", ""), // prompt submitted
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::New {
                name: "test".into(),
                github: None,
                from: Some(tmp.clone()),
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());
        let _ = std::fs::remove_file(&tmp);
        assert!(result.is_ok());
    }

    #[test]
    fn run_new_propagates_gh_missing_error() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("SKULK_GH_MISSING".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::New {
                name: "test".into(),
                github: Some("42".into()),
                from: None,
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());
        assert!(result.is_err());
        let (cmd, err) = result.unwrap_err();
        assert_eq!(cmd, "new");
        assert!(matches!(err, SkulkError::Diagnostic { .. }));
    }

    #[test]
    fn run_dispatches_disconnect() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok()]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Disconnect {
                name: "test".into(),
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_logs() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("some log output".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Logs {
                name: "test".into(),
                follow: false,
                lines: None,
                window: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_logs_for_a_named_window() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("Listening on 3000".into())]);
        let cli = Cli::try_parse_from(["skulk", "logs", "test", "--window", "server", "-l", "20"])
            .expect("parses");

        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());

        let calls = ssh.calls();
        assert!(calls[0].contains("skulk-test:=server"), "got: {}", calls[0]);
        assert!(calls[0].contains("-S -20"), "got: {}", calls[0]);
    }

    #[test]
    fn run_dispatches_restart_window() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok()]);
        let cli =
            Cli::try_parse_from(["skulk", "restart-window", "test", "server"]).expect("parses");

        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());

        let calls = ssh.calls();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].ends_with("tmux respawn-window -k -t skulk-test:=server"),
            "got: {}",
            calls[0]
        );
    }

    #[test]
    fn run_dispatches_send() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok(), crate::submit::probe_frame("busy", "")]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Send {
                name: "test".into(),
                prompt: Some("fix bug".into()),
                from: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn send_accepts_from_flag() {
        let cli = Cli::try_parse_from(["skulk", "send", "agent", "--from", "/tmp/follow-up.txt"])
            .expect("parsing --from should succeed");
        match cli.command {
            Commands::Send { prompt, from, .. } => {
                assert!(prompt.is_none());
                assert_eq!(
                    from.as_deref().and_then(|p| p.to_str()),
                    Some("/tmp/follow-up.txt")
                );
            }
            _ => panic!("expected Commands::Send"),
        }
    }

    #[test]
    fn send_prompt_and_from_are_mutually_exclusive() {
        let result = Cli::try_parse_from(["skulk", "send", "agent", "fix bug", "--from", "/tmp/x"]);
        assert!(
            result.is_err(),
            "expected clap conflict error when both prompt and --from are passed"
        );
    }

    #[test]
    fn send_requires_prompt_or_from() {
        let result = Cli::try_parse_from(["skulk", "send", "agent"]);
        assert!(
            result.is_err(),
            "expected clap error when neither prompt nor --from is provided"
        );
    }

    #[test]
    fn run_dispatches_send_with_from_flag() {
        use std::io::Write;
        let cfg = test_config();
        let tmp = std::env::temp_dir().join("skulk_main_send_from_test.txt");
        let mut f = std::fs::File::create(&tmp).unwrap();
        writeln!(f, "Take another look at PR #42.").unwrap();

        let ssh = MockSsh::new(vec![ssh_ok(), crate::submit::probe_frame("busy", "")]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Send {
                name: "test".into(),
                prompt: None,
                from: Some(tmp.clone()),
            },
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());
        let _ = std::fs::remove_file(&tmp);
        assert!(result.is_ok());
    }

    #[test]
    fn run_send_propagates_missing_file_error() {
        let cfg = test_config();
        // No SSH calls expected: the file read fails before we touch the wire.
        let ssh = MockSsh::new(vec![]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Send {
                name: "test".into(),
                prompt: None,
                from: Some(std::path::PathBuf::from(
                    "/nonexistent/skulk_send_absent.txt",
                )),
            },
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());
        assert!(result.is_err());
        let (cmd, err) = result.unwrap_err();
        assert_eq!(cmd, "send");
        assert!(matches!(err, SkulkError::Validation(_)));
    }

    #[test]
    fn run_dispatches_push() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok()]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Push {
                name: "test".into(),
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_events_and_fails_when_the_stream_closes() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![]).with_stream_responses(vec![Ok(vec![])]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Events,
        };

        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());

        let (cmd, _) = result.expect_err("a closed stream must fail");
        assert_eq!(cmd, "events");
        assert_eq!(ssh.calls(), vec![events::events_command(&cfg)]);
    }

    #[test]
    fn run_dispatches_archive() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok(), ssh_ok()]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Archive {
                name: "test".into(),
                reason: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn archive_accepts_reason_flag() {
        let cli = Cli::try_parse_from(["skulk", "archive", "agent", "--reason", "PR merged"])
            .expect("--reason should parse");
        match cli.command {
            Commands::Archive { name, reason } => {
                assert_eq!(name, "agent");
                assert_eq!(reason.as_deref(), Some("PR merged"));
            }
            _ => panic!("expected Commands::Archive"),
        }
    }

    #[test]
    fn run_dispatches_restart() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(mock_inventory(
                &[],
                &[("skulk-test", "/path/skulk-test")],
                &["skulk-test"],
            )),
            ssh_ok(),
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Restart {
                name: "test".into(),
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_replay() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("original prompt".into()),                  // read stored prompt
            Ok(mock_inventory_single_agent("skulk-task")), // inv for name derivation
            Ok("exists".into()),                           // base clone check
            Ok(mock_inventory_single_agent("skulk-task")), // inv inside create
            mock_base_sync(),                              // fetch origin/main
            ssh_ok(),                                      // worktree
            ssh_ok(),                                      // tmux create
            ssh_ok(),                                      // persist prompt
            ssh_ok(),                                      // send prompt
            crate::submit::probe_frame("busy", ""),        // prompt submitted
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Replay {
                name: "task".into(),
                new_name: None,
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn replay_accepts_as_and_model_flags() {
        let cli = Cli::try_parse_from([
            "skulk", "replay", "task", "--as", "retry-v2", "--model", "sonnet",
        ])
        .expect("parsing --as and --model should succeed");
        match cli.command {
            Commands::Replay {
                name,
                new_name,
                model,
                ..
            } => {
                assert_eq!(name, "task");
                assert_eq!(new_name.as_deref(), Some("retry-v2"));
                assert_eq!(model.as_deref(), Some("sonnet"));
            }
            _ => panic!("expected Commands::Replay"),
        }
    }

    #[test]
    fn run_replay_surfaces_missing_prompt_as_notfound() {
        let cfg = test_config();
        // SSH returns non-zero (test -f fails) → read_stored_prompt maps to NotFound.
        let ssh = MockSsh::new(vec![Err(SkulkError::SshFailed("exit 1".into()))]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Replay {
                name: "task".into(),
                new_name: None,
                remote_control: false,
                model: None,
                claude_args: None,
            },
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());
        assert!(result.is_err());
        let (cmd, err) = result.unwrap_err();
        assert_eq!(cmd, "replay");
        assert!(matches!(err, SkulkError::NotFound(_)));
    }

    #[test]
    fn run_dispatches_git_log() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![mock_base_sync(), Ok("abc1234 first commit".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::GitLog {
                name: "test".into(),
                limit: 200,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_ship() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            ssh_ok(),                                   // precheck
            mock_base_sync(),                           // fetch origin/main
            ssh_ok(),                                   // push
            Ok("https://github.com/x/y/pull/1".into()), // gh pr create
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Ship {
                name: "test".into(),
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_status() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok(mock_status_output(
            1_700_000_200,
            "skulk-test\t1700000000\t0",
            &[("skulk-test", "/wt/skulk-test")],
            true,
            Some("idle"),
            Some(1),
            " 1 file changed, 5 insertions(+)",
        ))]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Status {
                name: "test".into(),
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_transcript() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("full scrollback output".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Transcript {
                name: "test".into(),
                output: None,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_wait_single() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![ssh_ok(), Ok("idle".into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Wait {
                name: Some("test".into()),
                all: false,
                timeout: 1800,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_wait_all() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok(mock_empty_inventory())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Wait {
                name: None,
                all: true,
                timeout: 1800,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn wait_flags_name_and_all_are_mutually_exclusive() {
        let result = Cli::try_parse_from(["skulk", "wait", "test", "--all"]);
        assert!(
            result.is_err(),
            "expected clap conflict error when both name and --all are passed"
        );
    }

    #[test]
    fn wait_requires_name_or_all() {
        let result = Cli::try_parse_from(["skulk", "wait"]);
        assert!(
            result.is_err(),
            "expected clap error when neither name nor --all is provided"
        );
    }

    #[test]
    fn wait_accepts_name_only() {
        let result = Cli::try_parse_from(["skulk", "wait", "agent"]);
        assert!(result.is_ok(), "expected parse success");
    }

    #[test]
    fn wait_accepts_all_flag_only() {
        let result = Cli::try_parse_from(["skulk", "wait", "--all"]);
        assert!(result.is_ok(), "expected parse success");
    }

    #[test]
    fn json_flag_sets_output_format_to_json() {
        use crate::config::OutputFormat;
        let cli = Cli::try_parse_from(["skulk", "--json", "list"]).expect("--json should parse");
        let mut cfg = test_config();
        if cli.json {
            cfg.output_format = OutputFormat::Json;
        } else if cli.human {
            cfg.output_format = OutputFormat::Human;
        }
        assert_eq!(cfg.output_format, OutputFormat::Json);
    }

    #[test]
    fn human_flag_sets_output_format_to_human() {
        let cli = Cli::try_parse_from(["skulk", "--human", "list"]).expect("--human should parse");
        assert!(cli.human, "expected cli.human == true");
    }

    #[test]
    fn json_and_human_are_mutually_exclusive() {
        let result = Cli::try_parse_from(["skulk", "--json", "--human", "list"]);
        assert!(
            result.is_err(),
            "expected clap conflict error when both --json and --human are passed"
        );
    }

    #[test]
    fn neither_flag_leaves_config_unchanged() {
        use crate::config::OutputFormat;
        // Config starts as Human — stays Human
        let cli = Cli::try_parse_from(["skulk", "list"]).expect("bare list should parse");
        let mut cfg = test_config(); // output_format = Human
        if cli.json {
            cfg.output_format = OutputFormat::Json;
        } else if cli.human {
            cfg.output_format = OutputFormat::Human;
        }
        assert_eq!(cfg.output_format, OutputFormat::Human);

        // Config starts as Json — stays Json
        let cli2 = Cli::try_parse_from(["skulk", "list"]).expect("bare list should parse");
        let mut cfg2 = test_config();
        cfg2.output_format = OutputFormat::Json;
        if cli2.json {
            cfg2.output_format = OutputFormat::Json;
        } else if cli2.human {
            cfg2.output_format = OutputFormat::Human;
        }
        assert_eq!(cfg2.output_format, OutputFormat::Json);
    }

    #[test]
    fn run_dispatches_doctor() {
        let cfg = test_config();
        // Single SSH roundtrip — all checks pass.
        let probe = "tmux:installed:tmux 3.3a\n\
                     harness:installed:1.2.0\n\
                     gh:installed:gh version 2.40.1\n\
                     gh-auth:yes\n\
                     base:exists\n\
                     worktree:exists\n";
        let ssh = MockSsh::new(vec![Ok(probe.into())]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Doctor,
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn run_dispatches_upload() {
        // New-agent mode happy path: inventory, git fetch, worktree+hooks,
        // rm bundle, tmux create. The injected MockLocalOps reports a clean
        // repo on branch `feature` with no Claude history.
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(mock_empty_inventory()),
            ssh_ok(), // git fetch
            ssh_ok(), // worktree + hooks
            ssh_ok(), // rm remote bundle
            ssh_ok(), // tmux create
        ]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Upload {
                to: None,
                force: false,
            },
        };
        assert!(run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero()).is_ok());
    }

    #[test]
    fn upload_accepts_to_and_force_flags() {
        let cli = Cli::try_parse_from(["skulk", "upload", "--to", "agent", "--force"])
            .expect("parsing --to and --force should succeed");
        match cli.command {
            Commands::Upload { to, force } => {
                assert_eq!(to.as_deref(), Some("agent"));
                assert!(force);
            }
            _ => panic!("expected Commands::Upload"),
        }
    }

    #[test]
    fn upload_defaults_to_new_agent_mode() {
        let cli = Cli::try_parse_from(["skulk", "upload"]).expect("bare upload should parse");
        match cli.command {
            Commands::Upload { to, force } => {
                assert!(to.is_none());
                assert!(!force);
            }
            _ => panic!("expected Commands::Upload"),
        }
    }

    #[test]
    fn run_upload_surfaces_dirty_tree_as_upload_error() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![]);
        let mut dirty = MockLocalOps::clean();
        dirty.status = Ok(" M src/main.rs\n".into());
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::Upload {
                to: None,
                force: false,
            },
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &dirty, &Timings::zero());
        assert!(result.is_err());
        let (cmd, _err) = result.unwrap_err();
        assert_eq!(cmd, "upload");
    }

    #[test]
    fn run_returns_error_with_command_name() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Err(SkulkError::Diagnostic {
            message: "Connection timed out.".into(),
            suggestion: "Check network.".into(),
        })]);
        let cli = Cli {
            no_color: true,
            json: false,
            human: false,
            config: None,
            command: Commands::List,
        };
        let result = run(cli, &ssh, &cfg, &confirm_yes, &local(), &Timings::zero());
        assert!(result.is_err());
        let (cmd_name, _err) = result.unwrap_err();
        assert_eq!(cmd_name, "list");
    }
}
