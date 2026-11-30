use crate::agent::Agent;
use crate::agent_ref::AgentRef;
use crate::base::{self, BaseSync, SyncMode};
use crate::commands::interact::{push_command, with_base_fields};
use crate::config::{Config, OutputFormat};
use crate::display::emit_json;
use crate::error::SkulkError;
use crate::ssh::Ssh;

/// Build the SSH command that verifies `gh` and `claude` exist on the remote.
///
/// Both are hard requirements for `skulk ship`: `gh` opens the PR and `claude`
/// authors the description. Prepends `$HOME/.local/bin` to PATH so Claude
/// Code's default Linux install location is discoverable — non-login SSH does
/// not source `~/.profile` / `~/.bash_profile`, so user-level PATH additions
/// defined there are absent by default. Matches the PATH the agent's tmux
/// session (a login shell) already sees and `skulk doctor`'s probe.
///
/// Emits a space-separated list of missing tool names on stdout (empty if
/// both present) and always exits 0, so the caller can report exactly which
/// tool is missing instead of conflating the two.
pub(crate) fn precheck_command() -> String {
    "PATH=\"$HOME/.local/bin:$PATH\"; \
     missing=; \
     command -v gh > /dev/null 2>&1 || missing=\"${missing:+$missing }gh\"; \
     command -v claude > /dev/null 2>&1 || missing=\"${missing:+$missing }claude\"; \
     printf '%s' \"$missing\""
        .to_string()
}

/// Build the human-readable diagnostic for a precheck that reports missing tools.
///
/// `missing` is the space-separated list of tool names emitted by
/// `precheck_command`. Lists exactly which tool(s) are absent — no "and/or"
/// hedging — and suggests the install command for each.
pub(crate) fn missing_tools_diagnostic(missing: &str, host: &str) -> SkulkError {
    let tools: Vec<&str> = missing.split_whitespace().collect();
    let joined = match tools.as_slice() {
        [one] => (*one).to_string(),
        [a, b] => format!("{a} and {b}"),
        _ => tools.join(", "),
    };
    let mut suggestions: Vec<String> = Vec::with_capacity(tools.len());
    for tool in &tools {
        match *tool {
            "gh" => suggestions.push(format!(
                "Install GitHub CLI on {host} (https://cli.github.com) and ensure it is on PATH for non-login shells."
            )),
            "claude" => suggestions.push(format!(
                "Install Claude Code on {host} (https://docs.claude.com/en/docs/claude-code/setup). If it is already installed at ~/.local/bin/claude, ensure that directory is on PATH for non-login shells (e.g. add it in ~/.bashrc)."
            )),
            _ => {}
        }
    }
    SkulkError::Diagnostic {
        message: format!("{joined} not installed on {host} (or not on PATH for non-login SSH)."),
        suggestion: suggestions.join(" "),
    }
}

/// Prompt sent to `claude -p` to author the PR description from a piped diff.
///
/// Format contract is enforced by `ship_command`'s parsing: line 1 is the title,
/// line 2 is blank, line 3+ is the markdown body. Kept short and explicit so the
/// model doesn't wrap the output in code fences or commentary.
pub(crate) const DESCRIPTION_PROMPT: &str = "Read the git diff on stdin and write a GitHub pull request description. \
     The first line is the PR title (concise, imperative, no trailing period, max 70 chars). \
     Then a blank line. Then a Markdown body explaining what changed and why. \
     Output ONLY the title and body, no preamble, no commentary, no code fences.";

/// Build the SSH command that generates the PR description and opens the PR.
///
/// One round-trip: writes `git diff` to a temp file, feeds it to `claude -p`,
/// splits the resulting file into title (line 1) and body (line 3+), validates
/// both are present and the title isn't a code fence, then invokes `gh pr
/// create`. The temp directory is removed on any exit (success, failure,
/// abort) via an `EXIT` trap. `base` is the fetched `origin/<default_branch>`
/// sha from [`base::sync_base`].
///
/// The diff goes through a file rather than a pipe so that `set -e` alone
/// stops on a failing `git diff` (e.g. unknown revision), instead of `claude
/// -p` writing a description of an empty diff. That keeps the script plain
/// POSIX sh: `set -o pipefail` is missing from older dash, the `/bin/sh` of
/// Debian and Ubuntu, which is what runs it in localhost mode.
pub(crate) fn ship_command(name: &str, base: &str, cfg: &Config) -> String {
    let base_path = &cfg.base_path;
    let default_branch = &cfg.default_branch;
    let branch = AgentRef::new(name, cfg).branch_name();
    let prompt = DESCRIPTION_PROMPT;
    format!(
        "set -e; \
         PATH=\"$HOME/.local/bin:$PATH\"; \
         cd {base_path}; \
         T=$(mktemp -d); trap 'rm -rf \"$T\"' EXIT; \
         git diff {base}...{branch} > \"$T/diff\"; \
         claude -p '{prompt}' < \"$T/diff\" > \"$T/desc\"; \
         head -n 1 \"$T/desc\" > \"$T/title\"; \
         tail -n +3 \"$T/desc\" > \"$T/body\"; \
         [ -s \"$T/title\" ] || {{ echo 'claude returned no title' >&2; exit 1; }}; \
         [ -s \"$T/body\" ] || {{ echo 'claude returned no body' >&2; exit 1; }}; \
         [ \"$(head -c 3 \"$T/title\")\" != '```' ] || {{ echo 'claude returned a code-fenced title' >&2; exit 1; }}; \
         gh pr create \
           --base {default_branch} \
           --head {branch} \
           --title \"$(cat \"$T/title\")\" \
           --body-file \"$T/body\""
    )
}

/// Wrap a post-push PR-creation failure with clear state recovery guidance.
///
/// By the time this is called, `git push -u origin <branch>` has already
/// succeeded — the branch lives on the remote. We intentionally do NOT roll
/// back the push: `git push origin --delete` is destructive, the user may
/// want the pushed branch regardless (to share, or to try again later), and
/// both the push and `gh pr create` are idempotent — retrying `skulk ship`
/// is safe. The wrapped message tells the user exactly which state they're
/// in so they can pick recovery (retry, manual PR, or ignore the push).
pub(crate) fn format_post_push_pr_failure(
    branch: &str,
    name: &str,
    original: &SkulkError,
) -> SkulkError {
    SkulkError::Diagnostic {
        message: format!(
            "Branch '{branch}' was pushed to origin, but `gh pr create` failed: {original}"
        ),
        suggestion: format!(
            "The branch is already on the remote. Retry with `skulk ship {name}` (push is idempotent), \
             or open the PR manually on GitHub."
        ),
    }
}

/// Build the JSON result value for a successful `ship` in machine-readable mode.
///
/// `name` is the short agent name (no prefix); `pr_url` is whatever `gh pr
/// create` printed to stdout — an empty string when the URL was unavailable.
/// `sync` says which base the description's diff was taken against.
pub(crate) fn json_ship_result(name: &str, pr_url: &str, sync: &BaseSync) -> serde_json::Value {
    with_base_fields(
        serde_json::json!({
            "ok": true,
            "agent": name,
            "pr_url": pr_url,
        }),
        sync,
    )
}

/// Push an agent's branch and open a PR with a Claude-authored description.
///
/// Four SSH round-trips, in order:
///   1. Verify `gh` and `claude` are installed on the remote.
///   2. Fetch `origin/<default_branch>`, the base the description's diff is
///      taken against (see [`base::sync_base`]).
///   3. Push the branch with upstream tracking (reusing `push_command`).
///   4. Generate the description via `claude -p` and open the PR via `gh pr create`.
///
/// In `Human` mode the PR URL printed by `gh pr create` is forwarded to stdout
/// on success. In `Json` mode a machine-readable object is emitted instead.
///
/// Partial-failure policy: if step 2 succeeds but step 3 fails, the branch
/// stays on the remote (we do not roll back the push — see
/// `format_post_push_pr_failure`). The returned error tells the user what
/// state they're in and how to recover.
pub(crate) fn cmd_ship(ssh: &impl Ssh, name: &str, cfg: &Config) -> Result<(), SkulkError> {
    let agent = Agent::resolve(name, cfg)?;
    let host = &cfg.host;
    let branch = agent.branch_name();

    let missing = ssh.run(&precheck_command())?;
    if !missing.is_empty() {
        return Err(missing_tools_diagnostic(&missing, host));
    }

    let sync = base::sync_base(ssh, cfg, SyncMode::Command)?;
    sync.print_warnings(cfg);

    ssh.run(&push_command(name, cfg))
        .map_err(|e| agent.classify(e))?;

    let output = ssh.run(&ship_command(name, &sync.sha, cfg)).map_err(|e| {
        let classified = agent.classify(e);
        format_post_push_pr_failure(&branch, name, &classified)
    })?;

    match cfg.output_format {
        OutputFormat::Json => {
            let pr_url = output.trim();
            emit_json(&json_ship_result(name, pr_url, &sync))?;
        }
        OutputFormat::Human => {
            if !output.is_empty() {
                println!("{output}");
            }
            eprintln!("Opened PR for {branch}.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{
        MOCK_BASE_SHA, MockSsh, assert_err, mock_base, mock_base_sync, ssh_ok, test_config,
    };

    // ── precheck_command ──────────────────────────────────────────────────

    #[test]
    fn precheck_command_checks_gh_and_claude() {
        let cmd = precheck_command();
        assert!(cmd.contains("command -v gh"));
        assert!(cmd.contains("command -v claude"));
    }

    #[test]
    fn precheck_command_silences_stdout_and_stderr() {
        let cmd = precheck_command();
        assert!(cmd.contains("> /dev/null 2>&1"));
    }

    #[test]
    fn precheck_command_prepends_local_bin_to_path() {
        // ~/.local/bin is Claude Code's default install location on Linux.
        // Non-login SSH does not source ~/.profile, so without this prefix
        // `command -v claude` misses installations there.
        let cmd = precheck_command();
        assert!(
            cmd.contains("PATH=\"$HOME/.local/bin:$PATH\""),
            "precheck must prepend ~/.local/bin to PATH: {cmd}"
        );
    }

    #[test]
    fn precheck_command_emits_missing_tools_to_stdout() {
        let cmd = precheck_command();
        assert!(
            cmd.contains("printf '%s' \"$missing\""),
            "precheck must print the missing-tools list to stdout: {cmd}"
        );
    }

    // ── missing_tools_diagnostic ──────────────────────────────────────────

    #[test]
    fn missing_tools_diagnostic_names_single_tool() {
        let err = missing_tools_diagnostic("claude", "bluebubble");
        assert_err!(Err::<(), _>(err), SkulkError::Diagnostic { message, suggestion } => {
            assert!(message.contains("claude"));
            assert!(!message.contains("gh"));
            assert!(message.contains("bluebubble"));
            assert!(suggestion.contains("claude"));
        });
    }

    #[test]
    fn missing_tools_diagnostic_names_both_tools() {
        let err = missing_tools_diagnostic("gh claude", "bluebubble");
        assert_err!(Err::<(), _>(err), SkulkError::Diagnostic { message, suggestion } => {
            assert!(message.contains("gh"));
            assert!(message.contains("claude"));
            assert!(message.contains("and"));
            assert!(suggestion.contains("cli.github.com"));
            assert!(suggestion.contains("claude"));
        });
    }

    #[test]
    fn missing_tools_diagnostic_mentions_path_in_suggestion() {
        // Claude Code installs to ~/.local/bin by default on Linux; the fix
        // must nudge the user toward adding that to non-login PATH.
        let err = missing_tools_diagnostic("claude", "bluebubble");
        assert_err!(Err::<(), _>(err), SkulkError::Diagnostic { suggestion, .. } => {
            assert!(suggestion.contains(".local/bin") || suggestion.contains("PATH"));
        });
    }

    // ── ship_command ──────────────────────────────────────────────────────

    #[test]
    fn ship_command_runs_in_base_path() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(cmd.contains(&format!("cd {}", cfg.base_path)));
    }

    #[test]
    fn ship_command_prepends_local_bin_to_path() {
        // The `claude -p` invocation needs the same PATH fix as precheck:
        // without it, `claude` installed at ~/.local/bin is not found over
        // non-login SSH even though precheck reported it present.
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(
            cmd.contains("PATH=\"$HOME/.local/bin:$PATH\""),
            "ship_command must prepend ~/.local/bin to PATH: {cmd}"
        );
    }

    #[test]
    fn ship_command_avoids_shell_options_older_dash_lacks() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(!cmd.contains("pipefail"), "{cmd}");
        assert!(
            !cmd.contains("| claude"),
            "a pipe would hide git diff's status: {cmd}"
        );
    }

    #[test]
    fn ship_command_uses_set_e_for_fail_fast() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(cmd.contains("set -e"), "ship_command must set -e: {cmd}");
    }

    #[test]
    fn ship_command_uses_session_prefix_and_default_branch() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(cmd.contains("abc1234...skulk-feat"), "{cmd}");
        assert!(cmd.contains("--base main"));
        assert!(cmd.contains("--head skulk-feat"));
    }

    #[test]
    fn ship_command_uses_configured_default_branch() {
        let mut cfg = test_config();
        cfg.default_branch = "develop".into();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(cmd.contains("abc1234...skulk-feat"), "{cmd}");
        assert!(cmd.contains("--base develop "), "{cmd}");
    }

    #[test]
    fn ship_command_pipes_diff_to_claude() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(
            cmd.contains("git diff abc1234...skulk-feat > \"$T/diff\";"),
            "{cmd}"
        );
        assert!(cmd.contains("< \"$T/diff\" > \"$T/desc\""), "{cmd}");
    }

    #[test]
    fn ship_command_invokes_gh_pr_create_with_title_and_body_file() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(cmd.contains("gh pr create"));
        assert!(cmd.contains("--title"));
        assert!(cmd.contains("--body-file"));
    }

    #[test]
    fn ship_command_cleans_up_temp_dir_via_exit_trap() {
        // EXIT trap fires on success, failure, and `set -e` aborts -- so
        // cleanup always runs without needing to capture exit codes manually.
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(
            cmd.contains("trap 'rm -rf \"$T\"' EXIT"),
            "ship_command must register an EXIT trap to clean up: {cmd}"
        );
    }

    #[test]
    fn ship_command_aborts_on_empty_title() {
        // Guards against `claude -p` returning malformed output (one-line
        // response, empty file, etc.) that would otherwise produce a PR with
        // an empty title.
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(
            cmd.contains("[ -s \"$T/title\" ]"),
            "ship_command must validate title file is non-empty: {cmd}"
        );
    }

    #[test]
    fn ship_command_aborts_on_empty_body() {
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(
            cmd.contains("[ -s \"$T/body\" ]"),
            "ship_command must validate body file is non-empty: {cmd}"
        );
    }

    #[test]
    fn ship_command_rejects_code_fenced_title() {
        // Claude sometimes wraps output in ```markdown fences despite the
        // prompt's instructions; a fenced title would land verbatim in the PR.
        let cfg = test_config();
        let cmd = ship_command("feat", "abc1234", &cfg);
        assert!(
            cmd.contains("'```'"),
            "ship_command must reject titles starting with code fences: {cmd}"
        );
    }

    #[test]
    fn description_prompt_specifies_title_body_format() {
        assert!(DESCRIPTION_PROMPT.to_lowercase().contains("title"));
        assert!(DESCRIPTION_PROMPT.to_lowercase().contains("body"));
        assert!(DESCRIPTION_PROMPT.to_lowercase().contains("blank line"));
    }

    #[test]
    fn description_prompt_contains_no_single_quotes() {
        // The prompt is interpolated inside a single-quoted shell argument; an
        // apostrophe would terminate the quoting and break the command.
        assert!(
            !DESCRIPTION_PROMPT.contains('\''),
            "prompt must not contain single quotes"
        );
    }

    // ── cmd_ship ──────────────────────────────────────────────────────────

    #[test]
    fn cmd_ship_runs_precheck_fetch_push_then_ship_in_order() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(String::new()),                           // precheck: no missing tools
            mock_base_sync(),                            // fetch origin/main
            ssh_ok(),                                    // push
            Ok("https://github.com/x/y/pull/42".into()), // gh pr create
        ]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        let calls = ssh.calls();
        assert_eq!(calls.len(), 4);
        assert!(calls[0].contains("command -v gh"));
        assert!(calls[1].contains("git fetch -q origin \"$B\""));
        assert!(calls[2].contains("git push -u origin skulk-feat"));
        assert!(calls[3].contains("gh pr create"));
        assert!(calls[3].contains(&format!("git diff {MOCK_BASE_SHA}...skulk-feat")));
    }

    #[test]
    fn cmd_ship_does_not_push_when_the_base_ref_is_missing() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(String::new()),
            Err(SkulkError::SshFailed("origin/main does not exist".into())),
        ]);

        let result = cmd_ship(&ssh, "feat", &cfg);

        assert!(result.is_err());
        assert_eq!(ssh.calls().len(), 2, "no push after a failed fetch");
    }

    #[test]
    fn cmd_ship_rejects_invalid_name() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![]);
        let result = cmd_ship(&ssh, "bad name", &cfg);
        assert!(matches!(result, Err(SkulkError::Validation(_))));
    }

    #[test]
    fn cmd_ship_diagnoses_missing_claude_only() {
        // Real-world case: gh lives in /usr/bin (found) but claude is at
        // ~/.local/bin (not on non-login PATH). Error must name only claude,
        // not "gh and/or claude".
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("claude".into())]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, suggestion } => {
            assert!(message.contains("claude"));
            assert!(!message.contains("gh "));
            assert!(!message.contains(" gh"));
            assert!(suggestion.contains("claude"));
        });
    }

    #[test]
    fn cmd_ship_diagnoses_missing_gh_only() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("gh".into())]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, .. } => {
            assert!(message.contains("gh"));
            assert!(!message.contains("claude"));
        });
    }

    #[test]
    fn cmd_ship_diagnoses_both_missing() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("gh claude".into())]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, suggestion } => {
            assert!(message.contains("gh"));
            assert!(message.contains("claude"));
            assert!(suggestion.contains("cli.github.com"));
            assert!(suggestion.contains("claude"));
        });
    }

    #[test]
    fn cmd_ship_passes_through_precheck_ssh_errors() {
        // SSH-level failures (connection timeouts, auth rejection, etc.)
        // must surface as-is rather than be misreported as missing tools.
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Err(SkulkError::Diagnostic {
            message: "Connection timed out.".into(),
            suggestion: "Check network.".into(),
        })]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, .. } => {
            assert!(message.contains("timed out"));
        });
    }

    #[test]
    fn cmd_ship_classifies_push_branch_not_found() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(String::new()), // precheck OK (no missing tools)
            mock_base_sync(),  // fetch origin/main
            Err(SkulkError::SshFailed(
                "error: src refspec skulk-nope does not match any".into(),
            )),
        ]);
        let result = cmd_ship(&ssh, "nope", &cfg);
        assert_err!(result, SkulkError::NotFound(msg) => {
            assert!(msg.contains("nope"));
        });
    }

    #[test]
    fn cmd_ship_propagates_pr_creation_failure_with_push_context() {
        // Partial-failure policy: push succeeded, PR creation failed. The user
        // needs to know the branch is already pushed so they don't expect to
        // start over -- retry is idempotent.
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(String::new()), // precheck OK
            mock_base_sync(),  // fetch origin/main
            ssh_ok(),          // push OK
            Err(SkulkError::SshFailed(
                "a pull request for branch \"skulk-feat\" already exists".into(),
            )),
        ]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, suggestion } => {
            assert!(
                message.contains("skulk-feat") && message.contains("pushed"),
                "must tell user the branch was pushed: {message}"
            );
            assert!(
                message.contains("already exists"),
                "must preserve the original gh error: {message}"
            );
            assert!(
                suggestion.contains("skulk ship feat"),
                "must suggest retry with skulk ship: {suggestion}"
            );
            assert!(
                suggestion.to_lowercase().contains("idempotent")
                    || suggestion.to_lowercase().contains("already on the remote"),
                "must clarify why retry is safe: {suggestion}"
            );
        });
    }

    #[test]
    fn cmd_ship_does_not_roll_back_pushed_branch_on_pr_failure() {
        // Partial-failure policy: we intentionally do NOT delete the remote
        // branch when PR creation fails. `git push origin --delete` is
        // destructive and the user may want the pushed branch regardless.
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            ssh_ok(),         // precheck
            mock_base_sync(), // fetch origin/main
            ssh_ok(),         // push
            Err(SkulkError::SshFailed("gh pr create failed".into())),
        ]);
        let _ = cmd_ship(&ssh, "feat", &cfg);
        let calls = ssh.calls();
        assert_eq!(
            calls.len(),
            4,
            "must not run any cleanup (e.g. push --delete) after PR failure: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("push") && c.contains("--delete")),
            "must not roll back the push: {calls:?}"
        );
    }

    // ── format_post_push_pr_failure ───────────────────────────────────────

    #[test]
    fn format_post_push_pr_failure_announces_pushed_state() {
        let original = SkulkError::SshFailed("boom".into());
        let err = format_post_push_pr_failure("skulk-feat", "feat", &original);
        let SkulkError::Diagnostic {
            message,
            suggestion,
        } = err
        else {
            panic!("expected Diagnostic");
        };
        assert!(message.contains("skulk-feat"));
        assert!(message.contains("pushed"));
        assert!(
            message.contains("boom"),
            "original error text must survive: {message}"
        );
        assert!(suggestion.contains("skulk ship feat"));
    }

    #[test]
    fn format_post_push_pr_failure_preserves_diagnostic_body() {
        // When classification already promoted the raw error to a Diagnostic
        // (e.g. connection timeout during `gh pr create`), the underlying
        // message must still surface so the user can diagnose.
        let original = SkulkError::Diagnostic {
            message: "Connection to testhost timed out.".into(),
            suggestion: "Check your network connection.".into(),
        };
        let err = format_post_push_pr_failure("skulk-feat", "feat", &original);
        let SkulkError::Diagnostic { message, .. } = err else {
            panic!("expected Diagnostic");
        };
        assert!(
            message.contains("timed out"),
            "underlying diagnostic must appear in wrapped message: {message}"
        );
    }

    #[test]
    fn cmd_ship_succeeds_with_empty_gh_output() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(String::new()),
            mock_base_sync(),
            ssh_ok(),
            ssh_ok(),
        ]);
        assert!(cmd_ship(&ssh, "feat", &cfg).is_ok());
    }

    // ── JSON output ───────────────────────────────────────────────────────

    #[test]
    fn ship_json_result_includes_ok_and_pr_url() {
        let val = json_ship_result(
            "feat",
            "https://github.com/owner/repo/pull/123",
            &mock_base(),
        );
        assert_eq!(val["ok"], true);
        assert_eq!(val["base"], "origin/main");
        assert_eq!(val["base_sha"], MOCK_BASE_SHA);
        assert_eq!(val["warnings"], serde_json::json!([]));
        assert_eq!(val["pr_url"], "https://github.com/owner/repo/pull/123");
        assert_eq!(val["agent"], "feat");
    }

    #[test]
    fn ship_human_mode_unchanged() {
        // Human mode still produces the existing output (PR URL printed to
        // stdout, "Opened PR for..." printed to stderr). We verify the call
        // succeeds and does NOT return JSON — specifically that cmd_ship with
        // OutputFormat::Human still returns Ok(()).
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok(String::new()),                           // precheck
            mock_base_sync(),                            // fetch origin/main
            ssh_ok(),                                    // push
            Ok("https://github.com/x/y/pull/99".into()), // gh pr create
        ]);
        let result = cmd_ship(&ssh, "feat", &cfg);
        assert!(result.is_ok(), "human mode must still succeed: {result:?}");
    }

    // ── ship_command under a POSIX sh ─────────────────────────────────────

    /// Runs the real script with `dash` (the `/bin/sh` of Debian and Ubuntu)
    /// where installed, else `/bin/sh`, against a throwaway base clone and
    /// stub `claude` / `gh` in `$HOME/.local/bin`.
    struct ShipRun {
        root: std::path::PathBuf,
    }

    impl ShipRun {
        fn new() -> Self {
            let root = crate::testutil::unique_temp_path("skulk-ship");
            let base = root.join("base");
            let bin = root.join("home/.local/bin");
            std::fs::create_dir_all(&base).unwrap();
            std::fs::create_dir_all(&bin).unwrap();
            git(&base, &["init", "-q", "-b", "main"]);
            git(&base, &["commit", "-q", "--allow-empty", "-m", "initial"]);
            git(&base, &["checkout", "-q", "-b", "skulk-feat"]);
            std::fs::write(base.join("feature.txt"), "feature\n").unwrap();
            git(&base, &["add", "feature.txt"]);
            git(&base, &["commit", "-q", "-m", "feature"]);
            git(&base, &["checkout", "-q", "main"]);
            stub(
                &bin.join("claude"),
                "cat > \"$HOME/claude-input\"\nprintf 'Title\\n\\nBody\\n'\n",
            );
            stub(
                &bin.join("gh"),
                "echo \"$@\" > \"$HOME/gh-args\"\necho https://example.test/pull/1\n",
            );
            Self { root }
        }

        fn shell() -> &'static str {
            let has_dash = std::process::Command::new("dash")
                .args(["-c", "exit 0"])
                .status()
                .is_ok_and(|s| s.success());
            if has_dash { "dash" } else { "/bin/sh" }
        }

        fn run(&self, base: &str) -> std::process::Output {
            let cfg = Config {
                base_path: self.root.join("base").to_string_lossy().into_owned(),
                ..test_config()
            };
            std::process::Command::new(Self::shell())
                .arg("-c")
                .arg(ship_command("feat", base, &cfg))
                .env("HOME", self.root.join("home"))
                .output()
                .unwrap()
        }

        fn main_sha(&self) -> String {
            git(&self.root.join("base"), &["rev-parse", "main"])
        }

        fn home_file(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.root.join("home").join(name)).ok()
        }
    }

    impl Drop for ShipRun {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=skulk-test",
                "-c",
                "user.email=t@example.com",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn stub(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn ship_command_runs_under_posix_sh() {
        let run = ShipRun::new();

        let out = run.run(&run.main_sha());

        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "https://example.test/pull/1"
        );
        let input = run.home_file("claude-input").expect("claude ran");
        assert!(input.contains("+feature"), "{input}");
        let gh_args = run.home_file("gh-args").expect("gh ran");
        assert!(gh_args.contains("--title Title"), "{gh_args}");
    }

    #[test]
    fn ship_command_under_posix_sh_stops_when_git_diff_fails() {
        let run = ShipRun::new();

        let out = run.run("0000000000000000000000000000000000000000");

        assert!(!out.status.success());
        assert_eq!(run.home_file("claude-input"), None, "claude must not run");
        assert_eq!(run.home_file("gh-args"), None, "no PR from an empty diff");
    }
}
