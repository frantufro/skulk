//! The base ref agents branch from and are compared against.
//!
//! Nothing updates the base clone's local `<default_branch>` on its own, so
//! `new`, `diff`, `git-log` and `ship` fetch `origin/<default_branch>` first
//! and use it as their base. While at it they fast-forward the local branch
//! when they safely can, so it stops drifting behind.

use crate::config::{Config, OutputFormat};
use crate::error::SkulkError;
use crate::ssh::Ssh;
use crate::util::{shell_escape, shell_quote_path};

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
    /// The base clone has no local default branch.
    Missing,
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
            "missing" => Self::Missing,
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

/// The remote script behind [`sync_base`], with `@NAME@` placeholders.
///
/// Prints tab-separated lines: `base <sha>`, `updated <from> <to>`, and
/// `warn <kind> <message>`. Exits non-zero only when there is no base ref at
/// all; a failed fetch falls back to the last fetched one, never to the local
/// branch.
///
/// - The branch is assigned once to `$B`, shell-quoted, and only ever
///   expanded inside double quotes or passed to `printf` as an argument.
/// - The fetch runs in the background under a watchdog rather than `timeout`,
///   which macOS lacks. On timeout the watchdog kills git's transport children
///   (`ssh`, `git-remote-https`) before git itself, so none linger. Its
///   descriptors point at `/dev/null` so its leftover `sleep` cannot hold the
///   connection open.
/// - Every fetch attempt, failed or not, writes a stamp holding its time and
///   any warning. A stamp younger than `@MAX_AGE@` seconds skips the fetch and
///   repeats its warning, so a hanging origin costs one timeout, not one per
///   command.
/// - The update of the local branch is serialized per base clone: `flock`
///   where installed, else a `mkdir` lock removed on exit (and treated as
///   stale after a minute, in case its holder was killed).
/// - The update moves the branch with `update-ref` guarded by the old sha.
///   When the branch is checked out, `read-tree -m -u` then moves the files,
///   and the ref is put back if that fails.
const SYNC_SCRIPT: &str = r#"cd @BASE_PATH@ || exit 1
gd=$(git rev-parse --git-common-dir) || exit 1
B='@BRANCH@'
BR="origin/$B"
R="refs/remotes/origin/$B"
L="refs/heads/$B"
st="$gd/skulk-fetch-stamp"
now=$(date +%s)
last=$(sed -n 1p "$st" 2>/dev/null)
case $last in ''|*[!0-9]*) last=0;; esac
if [ $((now - last)) -ge 0 ] && [ $((now - last)) -lt @MAX_AGE@ ]; then
  sed -n '2,$p' "$st"
else
  e=$(mktemp "${TMPDIR:-/tmp}/skulk-fetch.XXXXXX") || exit 1
  GIT_TERMINAL_PROMPT=0 git fetch -q origin "$B" </dev/null >"$e" 2>&1 & p=$!
  ( sleep @TIMEOUT@; : >"$e.timeout"; pkill -P $p; kill $p ) </dev/null >/dev/null 2>&1 & w=$!
  if wait $p; then
    warning=
  elif [ -e "$e.timeout" ]; then
    warning=$(printf 'warn\tfetch\tfetching %s timed out after @TIMEOUT@s; using the last fetched %s' "$BR" "$BR")
  else
    msg=$(sed -n 's/^fatal: //p' "$e" | head -n 1)
    [ -n "$msg" ] || msg=$(tail -n 1 "$e")
    warning=$(printf 'warn\tfetch\tfetching %s failed (%s); using the last fetched %s' "$BR" "$msg" "$BR")
  fi
  kill $w 2>/dev/null
  rm -f "$e" "$e.timeout"
  { echo "$now"; [ -z "$warning" ] || printf '%s\n' "$warning"; } >"$st.$$" && mv -f "$st.$$" "$st"
  [ -z "$warning" ] || printf '%s\n' "$warning"
fi
sha=$(git rev-parse -q --verify "$R^{commit}") || {
  printf '%s does not exist in the base clone, and fetching it did not work\n' "$BR" >&2
  exit 1
}
printf 'base\t%s\n' "$sha"
old=$(git rev-parse -q --verify "$L^{commit}") || {
  printf 'warn\tmissing\tthe base clone has no local %s branch, so there was nothing to fast-forward\n' "$B"
  exit 0
}
[ "$old" = "$sha" ] && exit 0
busy() {
  @ON_BUSY@
  exit 0
}
lk="$gd/skulk-base.lock"
if command -v flock >/dev/null 2>&1; then
  exec 9>"$lk"
  flock @FLOCK_ARGS@ 9 || busy
else
  ld="$lk.d"
  n=0
  until mkdir "$ld" 2>/dev/null; do
    if [ -n "$(find "$ld" -prune -mmin +1 2>/dev/null)" ] && rmdir "$ld" 2>/dev/null; then
      continue
    fi
    n=$((n + 1))
    [ "$n" -gt @LOCK_WAIT@ ] && busy
    sleep 1
  done
  trap 'rmdir "$ld" 2>/dev/null' EXIT
  trap 'exit 1' HUP INT TERM
fi
old=$(git rev-parse -q --verify "$L^{commit}") || exit 0
[ "$old" = "$sha" ] && exit 0
short=$(git rev-parse --short "$old")
left() {
  printf 'warn\t%s\t%s; left it at %s\n' "$1" "$2" "$short"
  exit 0
}
git merge-base --is-ancestor "$old" "$sha" ||
  left diverged "local $B has commits that are not on $BR, so it was not fast-forwarded"
if [ "$(git symbolic-ref -q HEAD)" = "$L" ]; then
  [ -z "$(git status --porcelain --untracked-files=no)" ] ||
    left dirty "the base clone has uncommitted changes on $B, so it was not fast-forwarded"
  out=$(git update-ref -m "skulk: fast-forward to $BR" "$L" "$sha" "$old" 2>&1) ||
    left update-failed "could not fast-forward $B ($(printf '%s' "$out" | tail -n 1))"
  if ! out=$(git read-tree -m -u "$old" "$sha" 2>&1); then
    git update-ref -m "skulk: undo fast-forward to $BR" "$L" "$old" "$sha"
    left update-failed "could not update the base clone's files to $BR ($(printf '%s' "$out" | tail -n 1))"
  fi
elif git worktree list --porcelain | grep -qxF "branch $L"; then
  left checked-out "$B is checked out in another worktree, so it was not fast-forwarded"
else
  out=$(git update-ref -m "skulk: fast-forward to $BR" "$L" "$sha" "$old" 2>&1) ||
    left update-failed "could not fast-forward $B ($(printf '%s' "$out" | tail -n 1))"
fi
printf 'updated\t%s\t%s\n' "$old" "$sha"
"#;

/// Build the remote script behind [`sync_base`]; see [`SYNC_SCRIPT`].
pub(crate) fn sync_base_command(cfg: &Config, mode: SyncMode) -> String {
    let (max_age, flock_args, lock_wait, on_busy) = match mode {
        SyncMode::Command => (FETCH_MAX_AGE_SECS, "-n".to_string(), 0, ":"),
        SyncMode::Pull => (
            0,
            format!("-w {PULL_LOCK_WAIT_SECS}"),
            PULL_LOCK_WAIT_SECS,
            r#"printf 'warn\tbusy\tanother command is updating %s; left it as is\n' "$B""#,
        ),
    };
    SYNC_SCRIPT
        .replace("@BASE_PATH@", &shell_quote_path(&cfg.base_path))
        .replace("@BRANCH@", &shell_escape(&cfg.default_branch))
        .replace("@MAX_AGE@", &max_age.to_string())
        .replace("@TIMEOUT@", &FETCH_TIMEOUT_SECS.to_string())
        .replace("@FLOCK_ARGS@", &flock_args)
        .replace("@LOCK_WAIT@", &lock_wait.to_string())
        .replace("@ON_BUSY@", on_busy)
}

/// Whether `s` is a full SHA-1 or SHA-256 object name. The base sha is put
/// into later remote commands unquoted, so nothing else may pass.
fn is_full_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse the output of [`sync_base_command`].
pub(crate) fn parse_sync_output(output: &str, cfg: &Config) -> Result<BaseSync, SkulkError> {
    let mut sha = None;
    let mut updated = None;
    let mut warnings = Vec::new();
    for line in output.lines() {
        let mut fields = line.splitn(3, '\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some("base"), Some(s), None) if is_full_sha(s) => sha = Some(s.to_string()),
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
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use crate::testutil::{MockSsh, assert_err, test_config, unique_temp_path};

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

        assert!(cmd.contains("B='develop'"), "{cmd}");
        assert!(cmd.contains("git fetch -q origin \"$B\""), "{cmd}");
        assert!(!cmd.contains('@'), "unreplaced placeholder: {cmd}");
    }

    #[test]
    fn sync_command_gives_up_on_the_fetch_after_fifteen_seconds() {
        let cmd = sync_base_command(&test_config(), SyncMode::Command);

        assert!(cmd.contains("( sleep 15;"), "{cmd}");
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
        assert!(command.contains("-gt 0 ]"), "{command}");
        assert!(pull.contains("flock -w 15 9"), "{pull}");
        assert!(pull.contains("-gt 15 ]"), "{pull}");
    }

    #[test]
    fn sync_command_only_ever_fast_forwards() {
        let cmd = sync_base_command(&test_config(), SyncMode::Command);

        assert!(cmd.contains("merge-base --is-ancestor"), "{cmd}");
        assert!(
            cmd.contains("git read-tree -m -u \"$old\" \"$sha\""),
            "{cmd}"
        );
        assert_eq!(cmd.matches("\"$L\" \"$sha\" \"$old\"").count(), 2, "{cmd}");
        assert!(!cmd.contains("reset"), "{cmd}");
        assert!(!cmd.contains("git merge "), "{cmd}");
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
    fn parse_rejects_a_base_that_is_not_a_full_sha() {
        let result = parse_sync_output("base\t$(reboot)\n", &test_config());

        assert_err!(result, SkulkError::SshFailed(_) => {});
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

    /// Runs the real script with `sh` against throwaway repos: a bare
    /// `origin` whose `branch` is one commit ahead of the base clone's local
    /// `branch`, which the base clone has checked out.
    struct Repos {
        root: PathBuf,
        cfg: Config,
        stale: String,
        tip: String,
    }

    impl Repos {
        fn new(branch: &str) -> Self {
            let root = unique_temp_path("skulk-base");
            std::fs::create_dir_all(&root).unwrap();
            let seed = root.join("seed");
            let origin = root.join("origin.git");
            let base = root.join("base");
            git(
                &root,
                &["init", "-q", "--bare", "-b", branch, path(&origin)],
            );
            git(&root, &["init", "-q", "-b", branch, path(&seed)]);
            git(&seed, &["commit", "-q", "--allow-empty", "-m", "one"]);
            git(&seed, &["push", "-q", path(&origin), branch]);
            git(&root, &["clone", "-q", path(&origin), path(&base)]);
            git(&seed, &["commit", "-q", "--allow-empty", "-m", "two"]);
            git(&seed, &["push", "-q", path(&origin), branch]);
            let cfg = Config {
                base_path: path(&base).to_string(),
                default_branch: branch.to_string(),
                ..test_config()
            };
            let stale = git(&base, &["rev-parse", "HEAD"]);
            let tip = git(&seed, &["rev-parse", "HEAD"]);
            Self {
                root,
                cfg,
                stale,
                tip,
            }
        }

        fn base(&self) -> PathBuf {
            self.root.join("base")
        }

        fn lock_dir(&self) -> PathBuf {
            self.base().join(".git/skulk-base.lock.d")
        }

        fn local_branch(&self) -> String {
            let local = format!("refs/heads/{}", self.cfg.default_branch);
            git(&self.base(), &["rev-parse", &local])
        }

        /// Run the script; `without_flock` hides `flock` from it.
        fn sync(&self, mode: SyncMode, without_flock: bool) -> BaseSync {
            let mut sh = Command::new("/bin/sh");
            sh.arg("-c").arg(sync_base_command(&self.cfg, mode));
            sh.current_dir(&self.root);
            if without_flock {
                sh.env("PATH", self.path_without_flock());
            }
            let out = sh.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_sync_output(&stdout, &self.cfg).unwrap()
        }

        /// A `PATH` holding links to the tools the script uses, minus `flock`.
        fn path_without_flock(&self) -> PathBuf {
            let bin = self.root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let path = std::env::var_os("PATH").unwrap_or_default();
            for tool in [
                "git", "date", "sed", "mktemp", "sleep", "pkill", "rm", "mv", "head", "tail",
                "find", "mkdir", "rmdir", "grep", "cat",
            ] {
                if let Some(found) = std::env::split_paths(&path)
                    .map(|dir| dir.join(tool))
                    .find(|candidate| candidate.is_file())
                {
                    let _ = std::os::unix::fs::symlink(found, bin.join(tool));
                }
            }
            bin
        }
    }

    impl Drop for Repos {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn path(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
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

    #[test]
    fn script_handles_a_branch_name_full_of_shell_metacharacters() {
        let repos = Repos::new("a;b'c%sd$(touch${IFS}PWNED)\"q`x`");

        let sync = repos.sync(SyncMode::Command, false);

        assert_eq!(sync.sha, repos.tip);
        assert_eq!(sync.updated, Some((repos.stale.clone(), repos.tip.clone())));
        assert_eq!(sync.warnings, vec![]);
        assert_eq!(repos.local_branch(), repos.tip);
        assert!(!repos.root.join("PWNED").exists());
        assert!(!repos.base().join("PWNED").exists());
    }

    #[test]
    fn script_quotes_the_branch_in_its_warnings() {
        let repos = Repos::new("x%sy'z");
        git(
            &repos.base(),
            &["commit", "-q", "--allow-empty", "-m", "local"],
        );

        let sync = repos.sync(SyncMode::Command, false);

        assert_eq!(sync.warnings.len(), 1, "{:?}", sync.warnings);
        assert_eq!(sync.warnings[0].kind, WarningKind::Diverged);
        assert!(
            sync.warnings[0]
                .message
                .starts_with("local x%sy'z has commits that are not on origin/x%sy'z"),
            "{}",
            sync.warnings[0].message
        );
    }

    #[test]
    fn script_falls_back_to_a_mkdir_lock_without_flock() {
        let repos = Repos::new("main");

        let sync = repos.sync(SyncMode::Command, true);

        assert_eq!(sync.updated, Some((repos.stale.clone(), repos.tip.clone())));
        assert_eq!(repos.local_branch(), repos.tip);
        assert!(!repos.lock_dir().exists(), "lock released on exit");
    }

    #[test]
    fn script_skips_the_update_while_the_mkdir_lock_is_held() {
        let repos = Repos::new("main");
        std::fs::create_dir(repos.lock_dir()).unwrap();

        let sync = repos.sync(SyncMode::Command, true);

        assert_eq!(sync.sha, repos.tip, "the base is still usable");
        assert_eq!(sync.updated, None);
        assert_eq!(sync.warnings, vec![]);
        assert_eq!(repos.local_branch(), repos.stale);
        assert!(
            repos.lock_dir().exists(),
            "someone else's lock is left alone"
        );
    }

    #[test]
    fn script_breaks_a_mkdir_lock_left_by_a_killed_command() {
        let repos = Repos::new("main");
        std::fs::create_dir(repos.lock_dir()).unwrap();
        let touched = Command::new("touch")
            .args(["-t", "202001010000", path(&repos.lock_dir())])
            .status()
            .unwrap();
        assert!(touched.success());

        let sync = repos.sync(SyncMode::Command, true);

        assert_eq!(repos.local_branch(), repos.tip);
        assert!(sync.updated.is_some());
    }

    #[test]
    fn script_reuses_a_failed_fetch_and_its_warning_for_thirty_seconds() {
        let repos = Repos::new("main");
        let origin = repos.root.join("origin.git");
        let moved = repos.root.join("origin.gone");
        std::fs::rename(&origin, &moved).unwrap();
        let first = repos.sync(SyncMode::Command, false);
        std::fs::rename(&moved, &origin).unwrap();

        let second = repos.sync(SyncMode::Command, false);

        assert_eq!(first.warnings.len(), 1, "{:?}", first.warnings);
        assert_eq!(first.warnings[0].kind, WarningKind::Fetch);
        assert_eq!(second.warnings, first.warnings, "warning repeated");
        assert_ne!(second.sha, repos.tip, "no new fetch within the window");
        let pull = repos.sync(SyncMode::Pull, false);
        assert_eq!(pull.sha, repos.tip, "pull always fetches");
    }

    #[test]
    fn script_says_so_when_there_is_no_local_branch() {
        let repos = Repos::new("main");
        git(&repos.base(), &["checkout", "-q", "--detach"]);
        git(&repos.base(), &["branch", "-q", "-D", "main"]);

        let sync = repos.sync(SyncMode::Command, false);

        assert_eq!(sync.sha, repos.tip);
        assert_eq!(sync.warnings.len(), 1, "{:?}", sync.warnings);
        assert_eq!(sync.warnings[0].kind, WarningKind::Missing);
        assert!(
            sync.warnings[0].message.contains("no local main branch"),
            "{}",
            sync.warnings[0].message
        );
    }
}
