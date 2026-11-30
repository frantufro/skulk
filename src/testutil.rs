use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::commands::init::Prompter;
use crate::commands::local_ops::LocalOps;
use crate::config::{Config, OutputFormat};
use crate::error::SkulkError;
use crate::inventory::AgentInventory;
use crate::ssh::{LineStream, Ssh, StdoutMode, StreamRecv};

/// Matches a `Result<_, SkulkError>` against an expected error variant.
///
/// The `Ok` arm panics with a clear message; a mismatched error variant panics
/// with the actual variant so test failures are diagnosable.
///
/// ```ignore
/// assert_err!(result, SkulkError::NotFound(msg) => {
///     assert!(msg.contains("foo"));
/// });
/// ```
macro_rules! assert_err {
    ($result:expr, $variant:pat => $body:block) => {
        match $result.expect_err("expected Err, got Ok") {
            $variant => $body,
            other => panic!("unexpected error variant: {other:?}"),
        }
    };
}
pub(crate) use assert_err;

/// A path in the system temp dir that is unique per process, call and moment.
/// The directory is not created.
pub(crate) fn unique_temp_path(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    std::env::temp_dir().join(format!("{prefix}_{}_{nanos}_{n}", std::process::id()))
}

/// Short-hand for a successful, empty SSH response.
///
/// Returns a wrapped `Ok` rather than the bare `String` so the same call shape
/// can sit next to [`ssh_err`] inside `MockSsh::new(vec![...])`, which expects
/// `Result<String, SkulkError>`. Removing the wrap would force every call site
/// to write `Ok(ssh_ok())` instead.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn ssh_ok() -> Result<String, SkulkError> {
    Ok(String::new())
}

/// Short-hand for an `SshFailed` error with the given message.
pub(crate) fn ssh_err(msg: &str) -> Result<String, SkulkError> {
    Err(SkulkError::SshFailed(msg.to_string()))
}

/// Sha that [`mock_base_sync`] reports for `origin/main`.
pub(crate) const MOCK_BASE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// Mock output of a base sync that found `origin/main` and changed nothing.
// Returns `Result` so it can sit in a `MockSsh::new(vec![...])` response list.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn mock_base_sync() -> Result<String, SkulkError> {
    Ok(format!("base\t{MOCK_BASE_SHA}\n"))
}

/// The parsed form of [`mock_base_sync`].
pub(crate) fn mock_base() -> crate::base::BaseSync {
    crate::base::BaseSync {
        base: "origin/main".into(),
        sha: MOCK_BASE_SHA.into(),
        updated: None,
        warnings: vec![],
    }
}

/// Builds a `Config` with known values for testing.
pub(crate) fn test_config() -> Config {
    test_config_with_format(OutputFormat::Human)
}

/// Builds a `Config` with known values for testing, with the given output format.
pub(crate) fn test_config_with_format(output_format: OutputFormat) -> Config {
    Config {
        host: "testhost".to_string(),
        session_prefix: "skulk-".to_string(),
        base_path: "~/test-project".to_string(),
        worktree_base: "~/test-project-worktrees".to_string(),
        default_branch: "main".to_string(),
        harness: "claude".to_string(),
        init_script: None,
        auto_approve_permissions: false,
        url_file: None,
        mcp_config_path: None,
        output_format,
        root_dir: None,
    }
}

/// Builds a `Config` set to JSON output mode for testing JSON-output paths.
pub(crate) fn test_config_json() -> Config {
    Config {
        output_format: OutputFormat::Json,
        ..test_config()
    }
}

pub(crate) struct MockSsh {
    pub responses: RefCell<VecDeque<Result<String, SkulkError>>>,
    pub upload_responses: RefCell<VecDeque<Result<(), SkulkError>>>,
    pub download_responses: RefCell<VecDeque<Result<(), SkulkError>>>,
    pub stream_responses: RefCell<VecDeque<Result<Vec<StreamRecv>, SkulkError>>>,
    pub input_responses: RefCell<VecDeque<Result<InputRun, SkulkError>>>,
    inputs: RefCell<Vec<Vec<u8>>>,
    calls: RefCell<Vec<String>>,
}

/// A scripted result of [`Ssh::run_with_input`]: exit code, stdout, and the
/// stderr lines replayed through `on_stderr`.
pub(crate) struct InputRun {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<Vec<u8>>,
}

/// A [`LineStream`] that replays a fixed script, then reports `Closed`.
pub(crate) struct ScriptedStream(pub VecDeque<StreamRecv>);

impl LineStream for ScriptedStream {
    fn recv(&mut self, _timeout: std::time::Duration) -> StreamRecv {
        self.0.pop_front().unwrap_or_else(|| {
            StreamRecv::Closed(SkulkError::SshFailed("mock stream ended".into()))
        })
    }
}

impl MockSsh {
    pub fn new(responses: Vec<Result<String, SkulkError>>) -> Self {
        Self {
            responses: RefCell::new(responses.into()),
            upload_responses: RefCell::new(VecDeque::new()),
            download_responses: RefCell::new(VecDeque::new()),
            stream_responses: RefCell::new(VecDeque::new()),
            input_responses: RefCell::new(VecDeque::new()),
            inputs: RefCell::new(Vec::new()),
            calls: RefCell::new(Vec::new()),
        }
    }

    /// Queue responses for `upload_file` calls. If the queue is empty when
    /// `upload_file` is called, the mock returns `Ok(())`.
    pub fn with_upload_responses(mut self, responses: Vec<Result<(), SkulkError>>) -> Self {
        self.upload_responses = RefCell::new(responses.into());
        self
    }

    /// Queue responses for `download_file` calls. If the queue is empty when
    /// `download_file` is called, the mock returns `Ok(())`.
    pub fn with_download_responses(mut self, responses: Vec<Result<(), SkulkError>>) -> Self {
        self.download_responses = RefCell::new(responses.into());
        self
    }

    /// Queue results for `stream` calls: a script of reads to replay, or an
    /// error from starting the stream. An empty queue panics.
    pub fn with_stream_responses(
        mut self,
        responses: Vec<Result<Vec<StreamRecv>, SkulkError>>,
    ) -> Self {
        self.stream_responses = RefCell::new(responses.into());
        self
    }

    /// Queue responses for `run_with_input` calls.
    pub fn with_input_responses(mut self, responses: Vec<Result<InputRun, SkulkError>>) -> Self {
        self.input_responses = RefCell::new(responses.into());
        self
    }

    /// The stdin payloads passed to `run_with_input`, in call order.
    pub fn inputs(&self) -> Vec<Vec<u8>> {
        self.inputs.borrow().clone()
    }

    /// Returns the commands passed to `run`, `interactive`, `upload_file`, and
    /// `download_file`, in call order. `upload_file` calls are recorded as
    /// `UPLOAD <local>:<remote>` and `download_file` calls as
    /// `DOWNLOAD <remote>:<local>` strings so tests can assert ordering.
    pub fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl Ssh for MockSsh {
    fn run(&self, cmd: &str) -> Result<String, SkulkError> {
        self.calls.borrow_mut().push(cmd.to_string());
        self.responses
            .borrow_mut()
            .pop_front()
            .expect("MockSsh: unexpected extra SSH call")
    }

    fn interactive(&self, cmd: &str) -> Result<std::process::ExitStatus, SkulkError> {
        self.calls.borrow_mut().push(cmd.to_string());
        Ok(std::process::ExitStatus::default())
    }

    fn upload_file(&self, local_path: &Path, remote_path: &str) -> Result<(), SkulkError> {
        self.calls
            .borrow_mut()
            .push(format!("UPLOAD {}:{remote_path}", local_path.display()));
        self.upload_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(()))
    }

    fn download_file(&self, remote_path: &str, local_path: &Path) -> Result<(), SkulkError> {
        self.calls
            .borrow_mut()
            .push(format!("DOWNLOAD {remote_path}:{}", local_path.display()));
        self.download_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(()))
    }

    fn stream(&self, cmd: &str) -> Result<Box<dyn LineStream>, SkulkError> {
        self.calls.borrow_mut().push(cmd.to_string());
        let script = self
            .stream_responses
            .borrow_mut()
            .pop_front()
            .expect("MockSsh: unexpected stream call")?;
        Ok(Box::new(ScriptedStream(script.into())))
    }

    fn run_with_input(
        &self,
        cmd: &str,
        input: &[u8],
        _stdout: StdoutMode,
        on_stderr: &mut dyn FnMut(&[u8]),
    ) -> Result<(Option<i32>, Vec<u8>), SkulkError> {
        self.calls.borrow_mut().push(cmd.to_string());
        self.inputs.borrow_mut().push(input.to_vec());
        let run = self
            .input_responses
            .borrow_mut()
            .pop_front()
            .expect("MockSsh: unexpected run_with_input call")?;
        for line in &run.stderr {
            on_stderr(line);
        }
        Ok((run.code, run.stdout))
    }
}

/// Helper: shorthand for `mock_inventory(&[], &[], &[])`.
pub(crate) fn mock_empty_inventory() -> String {
    mock_inventory(&[], &[], &[])
}

/// Helper: fully-healthy single-agent inventory. `name` is the full
/// session-prefixed name (e.g. `"skulk-target"`); session, worktree branch,
/// and worktree path all key off that name.
pub(crate) fn mock_inventory_single_agent(name: &str) -> String {
    let path = format!("/path/{name}");
    mock_inventory(&[name], &[(name, &path)], &[name])
}

/// Helper: build an `AgentInventory` struct directly. Used by tests that
/// exercise pure-logic functions consuming the struct (e.g. `gc_find_orphans`).
/// `worktrees` is given as `(branch, path)` pairs for parity with
/// [`mock_inventory`].
pub(crate) fn make_inventory(
    sessions: &[&str],
    worktrees: &[(&str, &str)],
    branches: &[&str],
) -> AgentInventory {
    let mut worktree_map = HashMap::new();
    for (branch, path) in worktrees {
        worktree_map.insert((*branch).to_string(), (*path).to_string());
    }
    AgentInventory {
        sessions: sessions.iter().map(|s| (*s).to_string()).collect(),
        worktrees: worktree_map,
        branches: branches.iter().map(|s| (*s).to_string()).collect(),
    }
}

/// Helper: build a mock inventory response with the given sessions, worktrees, and branches.
pub(crate) fn mock_inventory(
    sessions: &[&str],
    worktrees: &[(&str, &str)],
    branches: &[&str],
) -> String {
    let mut out = String::new();
    out.push_str("__SESSIONS_START__\n");
    for s in sessions {
        out.push_str(s);
        out.push('\n');
    }
    out.push_str("__SESSIONS_END__\n");
    out.push_str("__WORKTREES_START__\n");
    for (branch, path) in worktrees {
        writeln!(
            out,
            "worktree {path}\nHEAD abc123\nbranch refs/heads/{branch}\n"
        )
        .expect("writing to String is infallible");
    }
    out.push_str("__WORKTREES_END__\n");
    out.push_str("__BRANCHES_START__\n");
    for b in branches {
        writeln!(out, "  {b}").expect("writing to String is infallible");
    }
    out.push_str("__BRANCHES_END__\n");
    out
}

pub(crate) struct MockPrompter {
    responses: VecDeque<String>,
}

impl MockPrompter {
    pub fn new(responses: Vec<&str>) -> Self {
        Self {
            responses: responses.into_iter().map(ToString::to_string).collect(),
        }
    }
}

impl Prompter for MockPrompter {
    fn prompt(&mut self, _message: &str) -> Result<String, SkulkError> {
        self.responses
            .pop_front()
            .ok_or_else(|| SkulkError::Validation("MockPrompter: no more responses".into()))
    }

    fn confirm(&mut self, _message: &str, default_yes: bool) -> Result<bool, SkulkError> {
        let response = self
            .responses
            .pop_front()
            .ok_or_else(|| SkulkError::Validation("MockPrompter: no more responses".into()))?;
        let answer = response.trim().to_lowercase();
        if answer.is_empty() {
            return Ok(default_yes);
        }
        Ok(answer == "y" || answer == "yes")
    }
}

/// Helper: build a mock `list_command` response with epoch, tmux sessions, and worktrees.
/// The state section is emitted empty; use [`mock_list_output_with_state`] to
/// populate Stop-hook state files for idle-column tests.
pub(crate) fn mock_list_output(epoch: i64, tmux_lines: &str, worktrees: &[(&str, &str)]) -> String {
    mock_list_output_with_state(epoch, tmux_lines, worktrees, &[])
}

/// Helper: build a mock `status_command` response.
///
/// Sections mirror the delimited layout emitted by `status_command`: epoch,
/// tmux, worktrees porcelain, branch-exists probe, Stop/`UserPromptSubmit`
/// hook marker contents, rev-list count, and `git diff --stat` summary line.
///
/// `tmux_lines` is inserted verbatim so callers can also pass a `no server
/// running…` line to exercise the stopped-agent path.
pub(crate) fn mock_status_output(
    epoch: i64,
    tmux_lines: &str,
    worktrees: &[(&str, &str)],
    branch_exists: bool,
    state_marker: Option<&str>,
    commits_ahead: Option<u32>,
    diffstat_line: &str,
) -> String {
    let mut out = String::new();
    writeln!(out, "__EPOCH__{epoch}__EPOCH__").expect("writing to String is infallible");
    out.push_str("__TMUX_START__\n");
    out.push_str(tmux_lines);
    if !tmux_lines.is_empty() && !tmux_lines.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("__TMUX_END__\n");
    out.push_str("__WORKTREES_START__\n");
    for (branch, path) in worktrees {
        writeln!(
            out,
            "worktree {path}\nHEAD abc123\nbranch refs/heads/{branch}\n"
        )
        .expect("writing to String is infallible");
    }
    out.push_str("__WORKTREES_END__\n");
    out.push_str("__BRANCH_EXISTS_START__\n");
    out.push_str(if branch_exists { "yes\n" } else { "no\n" });
    out.push_str("__BRANCH_EXISTS_END__\n");
    out.push_str("__STATE_START__\n");
    if let Some(m) = state_marker {
        out.push_str(m);
        if !m.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("__STATE_END__\n");
    out.push_str("__REVCOUNT_START__\n");
    if let Some(c) = commits_ahead {
        writeln!(out, "{c}").expect("writing to String is infallible");
    }
    out.push_str("__REVCOUNT_END__\n");
    out.push_str("__DIFFSTAT_START__\n");
    out.push_str(diffstat_line);
    if !diffstat_line.is_empty() && !diffstat_line.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("__DIFFSTAT_END__\n");
    out
}

/// Helper: build the `__URL_START__` / `__URL_END__` section that
/// `status_command` appends, holding the url file's contents verbatim (empty
/// when the file is missing).
pub(crate) fn mock_url_section(contents: &str) -> String {
    format!("__URL_START__\n{contents}\n__URL_END__\n")
}

/// Helper: build the `__STATE_MTIME_START__` / `__STATE_MTIME_END__`
/// section that `status_command` appends: the idle marker's epoch mtime, or
/// nothing when the marker is missing.
pub(crate) fn mock_state_mtime_section(mtime: Option<i64>) -> String {
    let mtime = mtime.map_or(String::new(), |m| m.to_string());
    format!("__STATE_MTIME_START__\n{mtime}\n__STATE_MTIME_END__\n")
}

/// Helper: build the `__URLS_START__` / `__URLS_END__` section that
/// `list_command` appends: one `<worktree path>\t<first line of url_file>`
/// line per worktree whose url file exists.
pub(crate) fn mock_urls_section(entries: &[(&str, &str)]) -> String {
    let mut out = String::from("__URLS_START__\n");
    for (path, url) in entries {
        writeln!(out, "{path}\t{url}").expect("writing to String is infallible");
    }
    out.push_str("__URLS_END__\n");
    out
}

/// Helper: like [`mock_list_output`] but also injects Stop/`UserPromptSubmit`
/// hook marker entries as `(session_name, marker_content)` pairs, where
/// `marker_content` is the literal string the hooks would have written
/// (`"idle"` or `"busy"`).
pub(crate) fn mock_list_output_with_state(
    epoch: i64,
    tmux_lines: &str,
    worktrees: &[(&str, &str)],
    state: &[(&str, &str)],
) -> String {
    let mut out = String::new();
    writeln!(out, "__EPOCH__{epoch}__EPOCH__").expect("writing to String is infallible");
    out.push_str("__TMUX_START__\n");
    out.push_str(tmux_lines);
    if !tmux_lines.is_empty() && !tmux_lines.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("__TMUX_END__\n");
    out.push_str("__WORKTREES_START__\n");
    for (branch, path) in worktrees {
        writeln!(
            out,
            "worktree {path}\nHEAD abc123\nbranch refs/heads/{branch}\n"
        )
        .expect("writing to String is infallible");
    }
    out.push_str("__WORKTREES_END__\n");
    out.push_str("__STATE_START__\n");
    for (name, content) in state {
        writeln!(out, "{name} {content}").expect("writing to String is infallible");
    }
    out.push_str("__STATE_END__\n");
    out
}

/// Configurable [`LocalOps`] double for `skulk upload` and `skulk download`
/// tests.
///
/// Each field backs one trait method. Defaults (via [`MockLocalOps::clean`])
/// describe a clean working tree on branch `feature` with no Claude session
/// history, so the happy path needs no overrides.
///
/// The `removed` vec records both `remove_file` (upload's temp-bundle cleanup)
/// and `remove_dir_all` (download's `--force` / rollback cleanup) calls, so
/// either command's tests can assert the relevant path was removed. The
/// `created_worktrees` / `removed_worktrees` vecs back `create_local_worktree`
/// / `remove_local_worktree` for the download flow.
pub(crate) struct MockLocalOps {
    // Upload-oriented fields.
    pub status: Result<String, SkulkError>,
    pub branch: Result<String, SkulkError>,
    pub bundle: Result<(), SkulkError>,
    pub projects_dir: PathBuf,
    pub files: Result<Vec<PathBuf>, SkulkError>,
    pub root: PathBuf,
    pub bundle_path: PathBuf,
    pub remove: Result<(), SkulkError>,
    pub removed: RefCell<Vec<PathBuf>>,
    // Download-oriented fields.
    pub cwd: PathBuf,
    pub existing_paths: HashSet<PathBuf>,
    pub worktree_result: RefCell<Option<Result<(), SkulkError>>>,
    pub created_worktrees: RefCell<Vec<(String, PathBuf)>>,
    pub removed_worktrees: RefCell<Vec<PathBuf>>,
}

impl MockLocalOps {
    /// A clean working tree on branch `feature` with no Claude session history.
    pub fn clean() -> Self {
        Self {
            status: Ok(String::new()),
            branch: Ok("feature".into()),
            bundle: Ok(()),
            projects_dir: PathBuf::from("/home/user/.claude/projects"),
            files: Ok(vec![]),
            root: PathBuf::from("/home/local/skulk"),
            bundle_path: PathBuf::from("/tmp/skulk-upload-feature.bundle"),
            remove: Ok(()),
            removed: RefCell::new(vec![]),
            cwd: PathBuf::from("/home/user/project"),
            existing_paths: HashSet::new(),
            worktree_result: RefCell::new(None),
            created_worktrees: RefCell::new(Vec::new()),
            removed_worktrees: RefCell::new(Vec::new()),
        }
    }

    /// Mark the working tree as dirty with the given `git status --porcelain`.
    pub fn with_dirty(mut self, status: &str) -> Self {
        self.status = Ok(status.to_string());
        self
    }

    /// Register a path that [`LocalOps::path_exists`] should report as present.
    pub fn with_existing(mut self, path: &str) -> Self {
        self.existing_paths.insert(PathBuf::from(path));
        self
    }

    /// Make the next [`LocalOps::create_local_worktree`] call return `err`.
    pub fn with_worktree_err(self, err: SkulkError) -> Self {
        *self.worktree_result.borrow_mut() = Some(Err(err));
        self
    }
}

impl LocalOps for MockLocalOps {
    fn git_status(&self) -> Result<String, SkulkError> {
        self.status.clone()
    }
    fn claude_projects_dir(&self) -> PathBuf {
        self.projects_dir.clone()
    }
    fn git_current_branch(&self) -> Result<String, SkulkError> {
        self.branch.clone()
    }
    fn create_git_bundle(&self, _branch: &str, _dest: &Path) -> Result<(), SkulkError> {
        self.bundle.clone()
    }
    fn list_dir_files(&self, _dir: &Path) -> Result<Vec<PathBuf>, SkulkError> {
        self.files.clone()
    }
    fn project_root(&self) -> PathBuf {
        self.root.clone()
    }
    fn temp_bundle_path(&self, _agent_name: &str) -> PathBuf {
        self.bundle_path.clone()
    }
    fn remove_file(&self, path: &Path) -> Result<(), SkulkError> {
        self.removed.borrow_mut().push(path.to_path_buf());
        self.remove.clone()
    }
    fn current_dir(&self) -> Result<PathBuf, SkulkError> {
        Ok(self.cwd.clone())
    }
    fn path_exists(&self, path: &Path) -> bool {
        self.existing_paths.contains(path)
    }
    fn remove_dir_all(&self, path: &Path) -> Result<(), SkulkError> {
        self.removed.borrow_mut().push(path.to_path_buf());
        Ok(())
    }
    fn create_dir_all(&self, _path: &Path) -> Result<(), SkulkError> {
        Ok(())
    }
    fn create_local_worktree(&self, branch: &str, path: &Path) -> Result<(), SkulkError> {
        self.created_worktrees
            .borrow_mut()
            .push((branch.to_string(), path.to_path_buf()));
        self.worktree_result.borrow_mut().take().unwrap_or(Ok(()))
    }
    fn remove_local_worktree(&self, path: &Path) {
        self.removed_worktrees.borrow_mut().push(path.to_path_buf());
    }
}

static NEXT_PRIVATE_TMUX: AtomicU64 = AtomicU64::new(0);

/// A tmux server private to one test.
///
/// Every command run through [`PrivateTmux::sh`] gets `TMUX_TMPDIR` (and
/// `HOME`) pointed at a fresh temp dir and `TMUX` unset, so even a bare
/// `tmux` call inside it can never reach the default server, where every
/// agent on the host runs. Dropping it kills that private server only.
pub(crate) struct PrivateTmux {
    dir: PathBuf,
}

impl PrivateTmux {
    /// Start a private server whose new windows are numbered from
    /// `base_index`. Fails the test when tmux is not installed: a real-tmux
    /// test that skipped itself would pass without checking anything.
    pub(crate) fn start(base_index: u32) -> Self {
        let installed = std::process::Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(
            installed,
            "tmux is required for this test; install it to run the suite"
        );
        // Kept short: tmux socket paths are limited to about 100 bytes.
        let dir = PathBuf::from(format!(
            "/tmp/skulk-tmux-{}-{}",
            std::process::id(),
            NEXT_PRIVATE_TMUX.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create private tmux dir");
        // On macOS `/tmp` is a symlink to `/private/tmp` and tmux reports
        // the resolved path, so keep the canonical one for comparisons.
        let dir = std::fs::canonicalize(&dir).expect("resolve private tmux dir");
        let tmux = Self { dir };
        // A keeper session holds the server open; `-f /dev/null` ignores the
        // user's config so window numbering is predictable.
        tmux.sh(&format!(
            "tmux -f /dev/null new-session -d -s keeper cat && \
             tmux set-option -g base-index {base_index}"
        ));
        tmux
    }

    /// Run `script` with `sh -c` against this server and return stdout.
    /// Panics with stderr when the script fails.
    pub(crate) fn sh(&self, script: &str) -> String {
        let output = self.command(script).output().expect("run sh");
        assert!(
            output.status.success(),
            "script failed: {script}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Run `script` repeatedly for up to three seconds until its stdout
    /// contains `needle` (keystrokes reach a pane asynchronously). Returns
    /// the last stdout.
    pub(crate) fn sh_until(&self, script: &str, needle: &str) -> String {
        let mut stdout = String::new();
        for _ in 0..60 {
            stdout = self.sh(script);
            if stdout.contains(needle) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        stdout
    }

    /// The server's private directory; tests may keep scratch files here.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// `sh -c script` against this server, for tests that inspect a failure.
    pub(crate) fn command(&self, script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", script])
            .env("TMUX_TMPDIR", &self.dir)
            .env("HOME", &self.dir)
            .env_remove("TMUX");
        cmd
    }
}

impl Drop for PrivateTmux {
    fn drop(&mut self) {
        let _ = self.command("tmux kill-server").output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_tmux_never_talks_to_the_callers_tmux_server() {
        // `cargo test` usually runs inside an agent's tmux session, where
        // `$TMUX` names the shared server every agent runs in; tmux prefers
        // that socket over `TMUX_TMPDIR`, so `command` must drop it.
        let tmux = PrivateTmux::start(0);
        let socket = tmux.sh("tmux display-message -p -t keeper '#{socket_path}'");
        assert!(
            Path::new(socket.trim()).starts_with(tmux.dir()),
            "private tmux used socket {socket} outside {}",
            tmux.dir().display()
        );
        let env = tmux.command("env").output().expect("run env");
        let env = String::from_utf8_lossy(&env.stdout);
        assert!(
            !env.lines().any(|l| l.starts_with("TMUX=")),
            "TMUX leaked into the private tmux environment"
        );
    }

    #[test]
    fn mock_download_file_records_call() {
        let ssh = MockSsh::new(vec![]);
        ssh.download_file("~/.claude/projects/x/a.jsonl", Path::new("/local/a.jsonl"))
            .expect("default download should be Ok");
        let calls = ssh.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0],
            "DOWNLOAD ~/.claude/projects/x/a.jsonl:/local/a.jsonl"
        );
    }

    #[test]
    fn mock_download_file_default_ok() {
        // No responses queued — the mock returns Ok by default.
        let ssh = MockSsh::new(vec![]);
        let result = ssh.download_file("remote", Path::new("/local"));
        assert!(result.is_ok());
    }

    #[test]
    fn mock_download_file_honors_queued_responses() {
        let ssh = MockSsh::new(vec![])
            .with_download_responses(vec![Err(SkulkError::SshFailed("scp failed".into()))]);
        let result = ssh.download_file("remote", Path::new("/local"));
        assert!(matches!(result, Err(SkulkError::SshFailed(_))));
    }
}
