//! The base ref agents branch from and are compared against.
//!
//! Nothing updates the base clone's local `<default_branch>` on its own, so
//! `new`, `diff`, `git-log` and `ship` fetch `origin/<default_branch>` first
//! and use it as their base. While at it they fast-forward the local branch
//! when they safely can, so it stops drifting behind.

use crate::config::{Config, OutputFormat};
use crate::error::SkulkError;
use crate::ssh::Ssh;
use crate::util::shell_quote_path;

/// The remote the base is fetched from. The config has no remote setting.
const REMOTE: &str = "origin";

/// Seconds a successful fetch counts as fresh, so `diff --stat` followed by
/// a full `diff` fetches once.
const FETCH_MAX_AGE_SECS: u32 = 30;

/// Seconds to wait for a fetch before working from the last fetched ref.
const FETCH_TIMEOUT_SECS: u32 = 15;

/// Seconds `pull` waits for another command holding the base clone's lock.
const PULL_LOCK_WAIT_SECS: u32 = 15;

/// How eagerly to fetch and to wait for the base clone's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncMode {
    /// `new`, `diff`, `git-log`, `ship`: reuse a fetch younger than
    /// [`FETCH_MAX_AGE_SECS`], and skip the local update if another command
    /// holds the lock.
    Command,
    /// `pull`: always fetch, and wait for the lock.
    Pull,
}

/// Why the local default branch was not brought up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarningKind {
    /// The fetch failed or timed out; the last fetched ref was used.
    Fetch,
    /// The local branch has commits the remote one lacks.
    Diverged,
    /// The local branch is checked out with uncommitted changes.
    Dirty,
    /// The local branch is checked out in some other worktree.
    CheckedOut,
    /// Git refused the fast-forward.
    UpdateFailed,
    /// Another command held the lock.
    Busy,
}

impl WarningKind {
    fn parse(key: &str) -> Option<Self> {
        Some(match key {
            "fetch" => Self::Fetch,
            "diverged" => Self::Diverged,
            "dirty" => Self::Dirty,
            "checked-out" => Self::CheckedOut,
            "update-failed" => Self::UpdateFailed,
            "busy" => Self::Busy,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseWarning {
    pub(crate) kind: WarningKind,
    pub(crate) message: String,
}

/// What [`sync_base`] found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseSync {
    /// The ref used as the base, e.g. `origin/main`.
    pub(crate) base: String,
    /// The commit that ref pointed at.
    pub(crate) sha: String,
    /// `(from, to)` when the local default branch was fast-forwarded.
    pub(crate) updated: Option<(String, String)>,
    pub(crate) warnings: Vec<BaseWarning>,
}

impl BaseSync {
    pub(crate) fn warning_messages(&self) -> impl Iterator<Item = &str> {
        self.warnings.iter().map(|w| w.message.as_str())
    }

    /// Print the warnings to stderr in human mode; JSON carries them instead.
    pub(crate) fn print_warnings(&self, cfg: &Config) {
        if cfg.output_format == OutputFormat::Human {
            for message in self.warning_messages() {
                eprintln!("Warning: {message}");
            }
        }
    }

    /// The `base`, `base_sha` and `base_updated` fields of a JSON result.
    pub(crate) fn json_fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let updated = self.updated.as_ref().map_or(
            serde_json::Value::Null,
            |(from, to)| serde_json::json!({ "from": from, "to": to }),
        );
        let mut fields = serde_json::Map::new();
        fields.insert("base".into(), self.base.clone().into());
        fields.insert("base_sha".into(), self.sha.clone().into());
        fields.insert("base_updated".into(), updated);
        fields
    }
}

/// The ref agents branch from and are compared against, e.g. `origin/main`.
pub(crate) fn base_ref(cfg: &Config) -> String {
    format!("{REMOTE}/{}", cfg.default_branch)
}

/// Fetch the base ref and fast-forward the local default branch to it.
pub(crate) fn sync_base(
    ssh: &impl Ssh,
    cfg: &Config,
    mode: SyncMode,
) -> Result<BaseSync, SkulkError> {
    let output = ssh.run(&sync_base_command(cfg, mode))?;
    parse_sync_output(&output, cfg)
}

/// Build the remote script behind [`sync_base`].
///
/// Prints tab-separated lines: `base <sha>`, `updated <from> <to>`, and
/// `warn <kind> <message>`. Exits non-zero only when there is no base ref at
/// all; a failed fetch falls back to the last fetched one, never to the local
/// branch.
///
/// The fetch runs in the background under a watchdog rather than `timeout`,
/// which macOS lacks. On timeout the watchdog kills git's transport children
/// (`ssh`, `git-remote-https`) before git itself, so none linger. Its
/// descriptors point at `/dev/null` so its leftover `sleep` cannot hold the
/// connection open. A fresh stamp file in the
/// git dir skips the fetch. `flock`, where installed, serializes the update
/// between concurrent commands on the same base clone.
pub(crate) fn sync_base_command(cfg: &Config, mode: SyncMode) -> String {
    let base_path = shell_quote_path(&cfg.base_path);
    let branch = &cfg.default_branch;
    let base = base_ref(cfg);
    let (max_age, lock_flags) = match mode {
        SyncMode::Command => (FETCH_MAX_AGE_SECS, "-n".to_string()),
        SyncMode::Pull => (0, format!("-w {PULL_LOCK_WAIT_SECS}")),
    };
    let timeout = FETCH_TIMEOUT_SECS;
    format!(
        "cd {base_path} || exit 1; \
         gd=$(git rev-parse --git-common-dir) || exit 1; \
         R=refs/remotes/{REMOTE}/{branch}; L=refs/heads/{branch}; \
         st=\"$gd/skulk-fetch-stamp\"; \
         now=$(date +%s); last=$(cat \"$st\" 2>/dev/null); \
         case $last in ''|*[!0-9]*) last=0;; esac; \
         if [ $((now - last)) -ge 0 ] && [ $((now - last)) -lt {max_age} ]; then :; else \
           e=$(mktemp \"${{TMPDIR:-/tmp}}/skulk-fetch.XXXXXX\") || exit 1; \
           GIT_TERMINAL_PROMPT=0 git fetch -q {REMOTE} {branch} </dev/null >\"$e\" 2>&1 & p=$!; \
           ( sleep {timeout}; : >\"$e.timeout\"; pkill -P $p; kill $p ) </dev/null >/dev/null 2>&1 & w=$!; \
           if wait $p; then date +%s >\"$st\"; \
           elif [ -e \"$e.timeout\" ]; then \
             printf 'warn\\tfetch\\tfetching {base} timed out after {timeout}s; using the last fetched {base}\\n'; \
           else \
             msg=$(sed -n 's/^fatal: //p' \"$e\" | head -n 1); [ -n \"$msg\" ] || msg=$(tail -n 1 \"$e\"); \
             printf 'warn\\tfetch\\tfetching {base} failed (%s); using the last fetched {base}\\n' \"$msg\"; \
           fi; \
           kill $w 2>/dev/null; rm -f \"$e\" \"$e.timeout\"; \
         fi; \
         sha=$(git rev-parse -q --verify \"$R^{{commit}}\") || \
           {{ echo '{base} does not exist in the base clone, and fetching it did not work' >&2; exit 1; }}; \
         printf 'base\\t%s\\n' \"$sha\"; \
         old=$(git rev-parse -q --verify \"$L^{{commit}}\") || exit 0; \
         [ \"$old\" = \"$sha\" ] && exit 0; \
         if command -v flock >/dev/null 2>&1; then \
           exec 9>\"$gd/skulk-base.lock\"; \
           flock {lock_flags} 9 || {{ printf 'warn\\tbusy\\tanother command is updating {branch}; left it as is\\n'; exit 0; }}; \
           old=$(git rev-parse -q --verify \"$L^{{commit}}\") || exit 0; \
           [ \"$old\" = \"$sha\" ] && exit 0; \
         fi; \
         short=$(git rev-parse --short \"$old\"); \
         if ! git merge-base --is-ancestor \"$old\" \"$sha\"; then \
           printf 'warn\\tdiverged\\tlocal {branch} has commits that are not on {base}, so it was not fast-forwarded; left it at %s\\n' \"$short\"; exit 0; \
         fi; \
         if [ \"$(git symbolic-ref -q HEAD)\" = \"$L\" ]; then \
           if [ -n \"$(git status --porcelain --untracked-files=no)\" ]; then \
             printf 'warn\\tdirty\\tthe base clone has uncommitted changes on {branch}, so it was not fast-forwarded; left it at %s\\n' \"$short\"; exit 0; \
           fi; \
           out=$(git merge -q --ff-only \"$sha\" 2>&1) || \
             {{ printf 'warn\\tupdate-failed\\tcould not fast-forward {branch} (%s); left it at %s\\n' \"$(printf '%s' \"$out\" | tail -n 1)\" \"$short\"; exit 0; }}; \
         elif git worktree list --porcelain | grep -qx \"branch $L\"; then \
           printf 'warn\\tchecked-out\\t{branch} is checked out in another worktree, so it was not fast-forwarded; left it at %s\\n' \"$short\"; exit 0; \
         else \
           out=$(git update-ref -m 'skulk: fast-forward to {base}' \"$L\" \"$sha\" \"$old\" 2>&1) || \
             {{ printf 'warn\\tupdate-failed\\tcould not fast-forward {branch} (%s); left it at %s\\n' \"$(printf '%s' \"$out\" | tail -n 1)\" \"$short\"; exit 0; }}; \
         fi; \
         printf 'updated\\t%s\\t%s\\n' \"$old\" \"$sha\""
    )
}

/// Parse the output of [`sync_base_command`].
pub(crate) fn parse_sync_output(output: &str, cfg: &Config) -> Result<BaseSync, SkulkError> {
    let mut sha = None;
    let mut updated = None;
    let mut warnings = Vec::new();
    for line in output.lines() {
        let mut fields = line.splitn(3, '\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some("base"), Some(s), None) => sha = Some(s.to_string()),
            (Some("updated"), Some(from), Some(to)) => {
                updated = Some((from.to_string(), to.to_string()));
            }
            (Some("warn"), Some(kind), Some(message)) => {
                if let Some(kind) = WarningKind::parse(kind) {
                    warnings.push(BaseWarning {
                        kind,
                        message: message.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    let base = base_ref(cfg);
    let sha = sha.ok_or_else(|| {
        SkulkError::SshFailed(format!(
            "Could not resolve {base} in the base clone: {}",
            output.trim()
        ))
    })?;
    Ok(BaseSync {
        base,
        sha,
        updated,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{MockSsh, assert_err, test_config};

    const SHA_A: &str = "1111111111111111111111111111111111111111";
    const SHA_B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn base_ref_is_origin_slash_default_branch() {
        let mut cfg = test_config();
        cfg.default_branch = "develop".into();

        assert_eq!(base_ref(&cfg), "origin/develop");
    }

    #[test]
    fn sync_command_fetches_default_branch_from_origin() {
        let mut cfg = test_config();
        cfg.default_branch = "develop".into();

        let cmd = sync_base_command(&cfg, SyncMode::Command);

        assert!(cmd.contains("git fetch -q origin develop"), "{cmd}");
        assert!(cmd.contains("R=refs/remotes/origin/develop"), "{cmd}");
        assert!(cmd.contains("L=refs/heads/develop"), "{cmd}");
    }

    #[test]
    fn sync_command_gives_up_on_the_fetch_after_fifteen_seconds() {
        let cmd = sync_base_command(&test_config(), SyncMode::Command);

        assert!(cmd.contains("sleep 15;"), "{cmd}");
        assert!(cmd.contains("timed out after 15s"), "{cmd}");
    }

    #[test]
    fn sync_command_reuses_a_recent_fetch_except_for_pull() {
        let cfg = test_config();

        let command = sync_base_command(&cfg, SyncMode::Command);
        let pull = sync_base_command(&cfg, SyncMode::Pull);

        assert!(command.contains("-lt 30 ]"), "{command}");
        assert!(pull.contains("-lt 0 ]"), "{pull}");
    }

    #[test]
    fn sync_command_skips_a_busy_lock_except_for_pull() {
        let cfg = test_config();

        let command = sync_base_command(&cfg, SyncMode::Command);
        let pull = sync_base_command(&cfg, SyncMode::Pull);

        assert!(command.contains("flock -n 9"), "{command}");
        assert!(pull.contains("flock -w 15 9"), "{pull}");
    }

    #[test]
    fn sync_command_only_ever_fast_forwards() {
        let cmd = sync_base_command(&test_config(), SyncMode::Command);

        assert!(cmd.contains("merge-base --is-ancestor"), "{cmd}");
        assert!(cmd.contains("git merge -q --ff-only"), "{cmd}");
        assert!(cmd.contains("\"$L\" \"$sha\" \"$old\""), "{cmd}");
        assert!(!cmd.contains("reset"), "{cmd}");
    }

    #[test]
    fn parse_reads_base_sha_without_update_or_warnings() {
        let cfg = test_config();

        let sync = parse_sync_output(&format!("base\t{SHA_A}\n"), &cfg).unwrap();

        assert_eq!(sync.base, "origin/main");
        assert_eq!(sync.sha, SHA_A);
        assert_eq!(sync.updated, None);
        assert_eq!(sync.warnings, vec![]);
    }

    #[test]
    fn parse_reads_update_and_warnings() {
        let cfg = test_config();
        let output = format!(
            "warn\tfetch\tfetching origin/main failed (x)\nbase\t{SHA_B}\nupdated\t{SHA_A}\t{SHA_B}\n"
        );

        let sync = parse_sync_output(&output, &cfg).unwrap();

        assert_eq!(sync.updated, Some((SHA_A.into(), SHA_B.into())));
        assert_eq!(
            sync.warnings,
            vec![BaseWarning {
                kind: WarningKind::Fetch,
                message: "fetching origin/main failed (x)".into(),
            }]
        );
    }

    #[test]
    fn parse_returns_error_without_a_base_line() {
        let result = parse_sync_output("", &test_config());

        assert_err!(result, SkulkError::SshFailed(msg) => {
            assert!(msg.contains("origin/main"), "{msg}");
        });
    }

    #[test]
    fn json_fields_report_base_sha_and_update() {
        let sync = BaseSync {
            base: "origin/main".into(),
            sha: SHA_B.into(),
            updated: Some((SHA_A.into(), SHA_B.into())),
            warnings: vec![],
        };

        let fields = serde_json::Value::Object(sync.json_fields());

        assert_eq!(
            fields,
            serde_json::json!({
                "base": "origin/main",
                "base_sha": SHA_B,
                "base_updated": { "from": SHA_A, "to": SHA_B },
            })
        );
    }

    #[test]
    fn sync_base_propagates_ssh_errors() {
        let ssh = MockSsh::new(vec![Err(SkulkError::SshFailed("no origin/main".into()))]);

        let result = sync_base(&ssh, &test_config(), SyncMode::Command);

        assert_err!(result, SkulkError::SshFailed(_) => {});
    }
}
