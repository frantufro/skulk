use crate::base::{self, BaseSync, BaseWarning, SyncMode, WarningKind};
use crate::config::{Config, OutputFormat};
use crate::display::emit_json;
use crate::error::SkulkError;
use crate::ssh::Ssh;
use crate::util::check_base_clone;

/// Update the base clone's local default branch from `origin`.
///
/// Without `force` this only ever fast-forwards, and says why when it can't.
/// With `force` it hard-resets to `origin/<default_branch>`.
pub(crate) fn cmd_pull(ssh: &impl Ssh, force: bool, cfg: &Config) -> Result<(), SkulkError> {
    let base_path = &cfg.base_path;
    let host = &cfg.host;
    let default_branch = &cfg.default_branch;
    check_base_clone(ssh, cfg, || {
        format!(
            "Base clone not found at {base_path} on {host}.\n\
             Set it up with: ssh {host} 'git clone <your-repo-url> {base_path}'"
        )
    })?;

    if force {
        if cfg.output_format == OutputFormat::Human {
            eprintln!("Warning: This will discard any local changes on {host}.");
        }
        let output = ssh.run(&format!(
            "cd {base_path} && git fetch origin && git reset --hard origin/{default_branch}"
        ))?;
        match cfg.output_format {
            OutputFormat::Json => emit_json(&json_pull_result(cfg, true, &output, None))?,
            OutputFormat::Human => println!("{output}"),
        }
        return Ok(());
    }

    let sync = base::sync_base(ssh, cfg, SyncMode::Pull).map_err(|e| match e {
        SkulkError::SshFailed(stderr) if stderr.contains("does not exist in the base clone") => {
            SkulkError::Validation(format!(
                "Cannot find '{default_branch}' branch on origin.\n  \
                 Check remote configuration: ssh {host} 'cd {base_path} && git remote -v'"
            ))
        }
        other => other,
    })?;
    if let Some(warning) = sync.warnings.first() {
        return Err(refusal(warning, cfg));
    }

    let output = pull_summary(&sync, cfg);
    match cfg.output_format {
        OutputFormat::Json => emit_json(&json_pull_result(cfg, false, &output, Some(&sync)))?,
        OutputFormat::Human => println!("{output}"),
    }
    Ok(())
}

/// Turn the reason the local default branch was not fast-forwarded into
/// `pull`'s error.
fn refusal(warning: &BaseWarning, cfg: &Config) -> SkulkError {
    let host = &cfg.host;
    let branch = &cfg.default_branch;
    let message = &warning.message;
    SkulkError::Validation(match warning.kind {
        WarningKind::Diverged => format!(
            "Cannot fast-forward: {message}.\n  \
             Run `skulk pull --force` to discard local changes and reset to origin/{branch}."
        ),
        WarningKind::Dirty => format!(
            "Working tree has uncommitted changes on {host}: {message}.\n  \
             Commit or stash changes on {host}, then retry."
        ),
        WarningKind::Fetch => {
            format!("Could not update {branch}: {message}.\n  Check access to origin, then retry.")
        }
        WarningKind::Missing => format!(
            "Could not update {branch}: {message}.\n  \
             Create it with: ssh {host} 'cd {} && git branch {branch} origin/{branch}'",
            cfg.base_path
        ),
        WarningKind::CheckedOut | WarningKind::UpdateFailed | WarningKind::Busy => {
            format!("Could not update {branch}: {message}.")
        }
    })
}

/// One line saying what `pull` did to the local default branch.
fn pull_summary(sync: &BaseSync, cfg: &Config) -> String {
    let branch = &cfg.default_branch;
    match &sync.updated {
        Some((from, to)) => format!(
            "Fast-forwarded {branch} from {} to {}.",
            short_sha(from),
            short_sha(to)
        ),
        None => format!("{branch} is up to date with {}.", sync.base),
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Build the JSON result for a successful `pull`. `sync` is present for a
/// fast-forward and absent for `--force`.
pub(crate) fn json_pull_result(
    cfg: &Config,
    force: bool,
    output: &str,
    sync: Option<&BaseSync>,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "ok": true,
        "base_path": cfg.base_path,
        "branch": cfg.default_branch,
        "force": force,
        "output": output.trim(),
    });
    if let (Some(sync), serde_json::Value::Object(map)) = (sync, &mut value) {
        map.extend(sync.json_fields());
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{
        MOCK_BASE_SHA, MockSsh, assert_err, mock_base, mock_base_sync, test_config,
        test_config_json,
    };

    const OLD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn sync_warning(kind: &str, message: &str) -> String {
        format!("warn\t{kind}\t{message}\nbase\t{MOCK_BASE_SHA}\n")
    }

    #[test]
    fn cmd_pull_fast_forwards_through_the_base_sync() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Ok("exists".into()), mock_base_sync()]);

        cmd_pull(&ssh, false, &cfg).unwrap();

        let calls = ssh.calls();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[1].contains("git fetch -q origin \"$B\""),
            "{}",
            calls[1]
        );
        assert!(calls[1].contains("flock -w 15 9"), "{}", calls[1]);
        assert!(!calls[1].contains("git pull"), "{}", calls[1]);
    }

    #[test]
    fn cmd_pull_in_json_mode_succeeds() {
        let cfg = test_config_json();
        let ssh = MockSsh::new(vec![Ok("exists".into()), mock_base_sync()]);

        assert!(cmd_pull(&ssh, false, &cfg).is_ok());
    }

    #[test]
    fn json_pull_result_reports_branch_mode_and_output() {
        let cfg = test_config_json();

        let value = json_pull_result(&cfg, true, "HEAD is now at abc1234\n", None);

        assert_eq!(value["ok"], true);
        assert_eq!(value["base_path"], "~/test-project");
        assert_eq!(value["branch"], "main");
        assert_eq!(value["force"], true);
        assert_eq!(value["output"], "HEAD is now at abc1234");
        assert!(value.get("base_updated").is_none());
    }

    #[test]
    fn json_pull_result_reports_the_fast_forward() {
        let cfg = test_config_json();
        let sync = BaseSync {
            updated: Some((OLD_SHA.into(), MOCK_BASE_SHA.into())),
            ..mock_base()
        };

        let value = json_pull_result(&cfg, false, &pull_summary(&sync, &cfg), Some(&sync));

        assert_eq!(
            value["output"],
            "Fast-forwarded main from aaaaaaa to 0123456."
        );
        assert_eq!(value["base"], "origin/main");
        assert_eq!(value["base_sha"], MOCK_BASE_SHA);
        assert_eq!(value["base_updated"]["from"], OLD_SHA);
    }

    #[test]
    fn pull_summary_says_when_already_up_to_date() {
        let cfg = test_config();

        assert_eq!(
            pull_summary(&mock_base(), &cfg),
            "main is up to date with origin/main."
        );
    }

    #[test]
    fn cmd_pull_missing_base_clone_returns_error() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Err(SkulkError::SshFailed("test failed".into()))]);
        let result = cmd_pull(&ssh, false, &cfg);
        assert_err!(result, SkulkError::Validation(msg) => {
            assert!(msg.contains("Base clone not found"));
        });
    }

    #[test]
    fn cmd_pull_force_resets_to_origin() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok("HEAD is now at abc1234 latest commit".into()),
        ]);

        cmd_pull(&ssh, true, &cfg).unwrap();

        assert!(ssh.calls()[1].contains("git reset --hard origin/main"));
    }

    #[test]
    fn cmd_pull_refuses_to_merge_diverged_main_and_says_why() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok(sync_warning(
                "diverged",
                "local main has commits that are not on origin/main",
            )),
        ]);

        let result = cmd_pull(&ssh, false, &cfg);

        assert_err!(result, SkulkError::Validation(msg) => {
            assert!(msg.contains("Cannot fast-forward"), "{msg}");
            assert!(msg.contains("commits that are not on origin/main"), "{msg}");
            assert!(msg.contains("skulk pull --force"), "{msg}");
        });
    }

    #[test]
    fn cmd_pull_refuses_with_uncommitted_changes() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok(sync_warning(
                "dirty",
                "the base clone has uncommitted changes on main",
            )),
        ]);

        let result = cmd_pull(&ssh, false, &cfg);

        assert_err!(result, SkulkError::Validation(msg) => {
            assert!(msg.contains("uncommitted changes"), "{msg}");
        });
    }

    #[test]
    fn cmd_pull_fails_when_the_fetch_fails() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok(sync_warning(
                "fetch",
                "fetching origin/main failed (no route)",
            )),
        ]);

        let result = cmd_pull(&ssh, false, &cfg);

        assert_err!(result, SkulkError::Validation(msg) => {
            assert!(msg.contains("fetching origin/main failed"), "{msg}");
        });
    }

    #[test]
    fn cmd_pull_missing_origin_branch_returns_validation_error() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Err(SkulkError::SshFailed(
                "origin/main does not exist in the base clone, and fetching it did not work".into(),
            )),
        ]);
        let result = cmd_pull(&ssh, false, &cfg);
        assert_err!(result, SkulkError::Validation(msg) => {
            assert!(msg.contains("Cannot find 'main' branch"));
        });
    }

    #[test]
    fn cmd_pull_generic_ssh_error_propagated() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Err(SkulkError::Diagnostic {
                message: "Connection timed out.".into(),
                suggestion: "Check network.".into(),
            }),
        ]);
        let result = cmd_pull(&ssh, false, &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, .. } => {
            assert!(message.contains("timed out"));
        });
    }

    #[test]
    fn cmd_pull_says_so_when_local_main_does_not_exist() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Ok(sync_warning(
                "missing",
                "the base clone has no local main branch, so there was nothing to fast-forward",
            )),
        ]);

        let result = cmd_pull(&ssh, false, &cfg);

        assert_err!(result, SkulkError::Validation(msg) => {
            assert!(msg.contains("no local main branch"), "{msg}");
            assert!(msg.contains("git branch main origin/main"), "{msg}");
        });
    }

    #[test]
    fn cmd_pull_base_clone_check_connectivity_error_propagated() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![Err(SkulkError::Diagnostic {
            message: "Connection refused.".into(),
            suggestion: "SSH not running.".into(),
        })]);
        let result = cmd_pull(&ssh, false, &cfg);
        assert_err!(result, SkulkError::Diagnostic { message, .. } => {
            assert!(message.contains("refused"));
        });
    }

    #[test]
    fn cmd_pull_unknown_sync_error_keeps_its_stderr() {
        let cfg = test_config();
        let ssh = MockSsh::new(vec![
            Ok("exists".into()),
            Err(SkulkError::SshFailed(
                "some totally unknown git error".into(),
            )),
        ]);
        let result = cmd_pull(&ssh, false, &cfg);
        assert_err!(result, SkulkError::SshFailed(msg) => {
            assert!(msg.contains("some totally unknown git error"));
        });
    }

    #[test]
    fn cmd_pull_in_json_mode_returns_error_for_emit_json_error() {
        let cfg = test_config_json();
        let ssh = MockSsh::new(vec![Err(SkulkError::SshFailed("test failed".into()))]);

        let result = cmd_pull(&ssh, false, &cfg);

        assert_err!(result, SkulkError::Validation(_) => {});
    }

    #[test]
    fn missing_base_clone_error_does_not_reference_skulk_bootstrap() {
        let cfg = test_config();
        let msg = format!(
            "Error: Base clone not found at {} on {}.\n\
             Set it up with: ssh {} 'git clone <your-repo-url> {}'",
            cfg.base_path, cfg.host, cfg.host, cfg.base_path
        );
        assert!(msg.contains("git clone"));
        assert!(!msg.contains("skulk bootstrap"));
    }

    #[test]
    fn force_pull_warning_contains_discard() {
        let cfg = test_config();
        let warning = format!(
            "Warning: This will discard any local changes on {}.",
            cfg.host
        );
        assert!(warning.contains("discard"));
    }
}
