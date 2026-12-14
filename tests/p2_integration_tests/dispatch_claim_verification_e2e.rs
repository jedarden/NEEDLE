//! End-to-end claim-verification coverage through the real `needle` binary.
//!
//! These tests deliberately use two independent bead-rs workspaces.  The
//! colliding case copies the same issue into both stores, closes the home copy,
//! and leaves the remote copy claimable.  A dispatcher that accidentally
//! verifies against its home store therefore aborts before the marker agent is
//! spawned.  The fixture adapter is intentionally boring: it records one line
//! per agent spawn and closes the claimed issue.
//!
//! Every `needle` child gets a private HOME.  Explore is enabled so the remote
//! routing path is real, but its workspace list remains empty and its scan root
//! is pinned to that same private HOME.  This is the subprocess form of the
//! ADR-006 isolation rule.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const ADAPTER_NAME: &str = "claim-verification-probe";
const WORKER_NAME: &str = "claim-verification-worker";
// Timeout recovery cleans untracked workspace files, so keep the spawn marker
// in the fixture's Git metadata for post-run assertions.
const MARKER: &str = ".git/needle-agent-spawned.log";
const QUERY_LOG: &str = ".needle-claim-query.log";
#[cfg(feature = "otlp")]
const OTLP_HEADER_ENV: &str = "NEEDLE_TEST_OTLP_HEADER_PROBE_0FFB7802";
const FIXTURE_CLOSE_REASON: &str =
    r#"$'fixture agent completed\n\n```verified:\nmake test exit=0\n```'"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixtureMode {
    Success,
    IssueNotFound,
    WrongBackendIdentity,
    MalformedJson,
    Timeout,
    UnavailableCli,
    StatusMismatch,
    AssigneeMismatch,
    RevisionMismatch,
    EpochMismatch,
    /// The agent spawns, records its identity, then exits 1 without closing
    /// the bead: a handled work failure that must release the claim.
    AgentFail,
    /// The agent spawns, records its identity, then outlives the adapter
    /// timeout: a dispatch timeout that must release the claim.
    AgentHang,
}

impl FixtureMode {
    fn env_name(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::IssueNotFound => "issue-not-found",
            Self::WrongBackendIdentity => "wrong-backend-identity",
            Self::MalformedJson => "malformed-json",
            Self::Timeout => "timeout",
            Self::UnavailableCli => "unavailable-cli",
            Self::StatusMismatch => "status-mismatch",
            Self::AssigneeMismatch => "assignee-mismatch",
            Self::RevisionMismatch => "revision-mismatch",
            Self::EpochMismatch => "epoch-mismatch",
            Self::AgentFail => "agent-fail",
            Self::AgentHang => "agent-hang",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixtureLayout {
    CollidingRemote,
    NonCollidingRemote,
    Local,
}

struct Fixture {
    root: TempDir,
    home_workspace: PathBuf,
    remote_workspace: Option<PathBuf>,
    home_bead_id: String,
    remote_bead_id: Option<String>,
    bead_binary: PathBuf,
}

impl Fixture {
    fn new(layout: FixtureLayout) -> Self {
        let root = tempfile::tempdir().expect("create subprocess fixture root");
        let home_workspace = root.path().join("home-workspace");
        fs::create_dir_all(&home_workspace).expect("create home workspace");

        let bead_binary = native_bead_binary();
        init_workspace(&bead_binary, &home_workspace, root.path(), "home");
        let home_id = create_bead(&bead_binary, &home_workspace, "home fixture bead", "4");

        let (remote_workspace, remote_bead_id) = match layout {
            FixtureLayout::Local => None,
            FixtureLayout::CollidingRemote => {
                let remote = root.path().join("remote-workspace");
                fs::create_dir_all(&remote).expect("create remote workspace");
                init_git_workspace(&remote);
                copy_tree(&home_workspace.join(".beads"), &remote.join(".beads"));
                Some((remote, home_id.clone()))
            }
            FixtureLayout::NonCollidingRemote => {
                let remote = root.path().join("remote-workspace");
                fs::create_dir_all(&remote).expect("create remote workspace");
                init_workspace(&bead_binary, &remote, root.path(), "remote");
                let remote_id = create_bead(&bead_binary, &remote, "remote fixture bead", "0");
                Some((remote, remote_id))
            }
        }
        .map_or((None, None), |(workspace, bead_id)| {
            (Some(workspace), Some(bead_id))
        });

        match layout {
            FixtureLayout::Local => {}
            FixtureLayout::CollidingRemote | FixtureLayout::NonCollidingRemote => {
                close_bead(
                    &bead_binary,
                    &home_workspace,
                    &home_id,
                    "home fixture is not the selected target",
                );
            }
        }

        let adapter_dir = root.path().join("adapters");
        fs::create_dir_all(&adapter_dir).expect("create adapter directory");
        write_adapter(&adapter_dir, &bead_binary);
        write_global_config(root.path(), &adapter_dir);
        write_workspace_config(&home_workspace, &bead_binary);
        if let Some(remote) = &remote_workspace {
            write_workspace_config(remote, &bead_binary);
        }

        Self {
            root,
            home_workspace,
            remote_workspace,
            home_bead_id: home_id,
            remote_bead_id,
            bead_binary,
        }
    }

    fn run(&self, mode: FixtureMode) -> Output {
        self.command(mode)
            .output()
            .expect("spawn isolated needle subprocess")
    }

    #[cfg(feature = "otlp")]
    fn configure_otlp(&self, required: bool, endpoint: &str) {
        let path = self.root.path().join(".config/needle/config.yaml");
        let config = fs::read_to_string(&path).expect("read isolated worker config");
        let disabled = "  otlp_sink:\n    enabled: false\n";
        assert!(
            config.contains(disabled),
            "fixture must start with OTLP disabled"
        );
        let required_field = if required { "    required: true\n" } else { "" };
        let enabled = format!(
            "  otlp_sink:\n    enabled: true\n{required_field}    protocol: http\n    endpoint: {endpoint}\n    headers:\n      - 'Authorization: env:{OTLP_HEADER_ENV}'\n"
        );
        fs::write(path, config.replace(disabled, &enabled))
            .expect("enable OTLP in isolated worker config");
    }

    #[cfg(feature = "otlp")]
    fn worker_log(&self) -> String {
        let mut log = String::new();
        for entry in fs::read_dir(self.root.path().join("logs")).expect("read worker logs") {
            let path = entry.expect("read worker log entry").path();
            if path.extension().and_then(|extension| extension.to_str()) == Some("log") {
                log.push_str(&fs::read_to_string(path).expect("read worker log"));
            }
        }
        log
    }

    #[cfg(feature = "otlp")]
    fn assert_booted_and_claimed(&self) {
        let events = self.telemetry();
        assert_eq!(
            events.first().map(|event| &event["event_type"]),
            Some(&Value::String("worker.booting".to_string())),
            "worker.booting must be the first on-disk JSONL event: {events:?}"
        );
        assert!(
            events.iter().any(|event| {
                event["event_type"] == "bead.claim.succeeded"
                    && event["data"]["bead_id"].as_str() == Some(self.home_bead_id.as_str())
            }),
            "worker must claim the sandboxed bead: {events:?}"
        );
    }

    /// Build (and prepare the fixture for) one worker invocation. The
    /// preparation is idempotent, so several commands built from the same
    /// fixture race over the very same stores.
    fn command(&self, mode: FixtureMode) -> Command {
        let home_binary = self.root.path().join("home-fixture-bead");
        let remote_binary = self.root.path().join("remote-fixture-bead");
        // Remote fixtures keep the worker-home copy healthy so failures are
        // attributable only to the selected remote store. A local fixture has
        // no alternate target, so its home wrapper must honor the requested
        // failure mode as well.
        write_bead_wrapper(
            &home_binary,
            &self.bead_binary,
            self.home_workspace.join(QUERY_LOG).as_path(),
            self.remote_workspace.as_ref().map(|_| "success"),
        );
        write_workspace_config(&self.home_workspace, &home_binary);
        if let Some(remote) = self.remote_workspace.as_ref() {
            write_bead_wrapper(
                &remote_binary,
                &self.bead_binary,
                remote.join(QUERY_LOG).as_path(),
                None,
            );
            write_workspace_config(remote, &remote_binary);
        } else {
            write_bead_wrapper(
                &remote_binary,
                &self.bead_binary,
                self.home_workspace.join(QUERY_LOG).as_path(),
                None,
            );
        }

        // Cargo embeds an absolute path for direct test execution. Nextest
        // archive consumers relocate the compiled workspace, so prefer the
        // runtime path it publishes for the archived `needle` binary.
        let needle_binary = std::env::var_os("NEXTEST_BIN_EXE_needle")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_needle")));
        let mut command = Command::new(needle_binary);
        command
            .current_dir(&self.home_workspace)
            .env("HOME", self.root.path())
            .env("NEEDLE_INNER", "1")
            .env("NEEDLE_SKIP_LAUNCH_RESOURCE_CHECK", "1")
            .env("NEEDLE_STRANDS__EXPLORE__ENABLED", "true")
            .env("NEEDLE_STRANDS__EXPLORE__WORKSPACE_ROOT", self.root.path())
            .env("NEEDLE_FIXTURE_MODE", mode.env_name())
            .env("NEEDLE_FIXTURE_NATIVE_BEAD", &self.bead_binary)
            .env("NEEDLE_FIXTURE_WORKER", WORKER_NAME)
            .args([
                "run",
                "--workspace",
                self.home_workspace.to_str().expect("fixture path is UTF-8"),
                "--agent",
                ADAPTER_NAME,
                "--identifier",
                WORKER_NAME,
            ]);
        command
    }

    fn marker_lines(&self, workspace: &Path) -> usize {
        fs::read_to_string(workspace.join(MARKER))
            .map(|content| content.lines().count())
            .unwrap_or(0)
    }

    /// The attempt identity every spawned agent recorded from its own
    /// environment, in spawn order.
    fn marker_attempt_ids(&self, workspace: &Path) -> Vec<String> {
        fs::read_to_string(workspace.join(MARKER))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix("spawned ").map(str::to_string))
            .collect()
    }

    /// The prompt bytes the agent consumed on stdin.
    fn captured_prompt(&self, workspace: &Path) -> String {
        fs::read_to_string(workspace.join(".needle-attempt-prompt.txt")).unwrap_or_default()
    }

    /// Every `attempt.resolved` ledger row the runs emitted.
    fn resolved_rows(&self) -> Vec<Value> {
        self.telemetry()
            .into_iter()
            .filter(|event| event["event_type"] == "attempt.resolved")
            .collect()
    }

    fn show_counts(&self) -> String {
        let mut counts = vec![format!(
            "home={}",
            fs::read_to_string(self.home_workspace.join(".needle-claimed-show-count"))
                .unwrap_or_else(|_| "0".to_string())
                .trim()
        )];
        if let Some(remote) = &self.remote_workspace {
            counts.push(format!(
                "remote={}",
                fs::read_to_string(remote.join(".needle-claimed-show-count"))
                    .unwrap_or_else(|_| "0".to_string())
                    .trim()
            ));
        }
        counts.join(", ")
    }

    fn query_log(&self, workspace: &Path) -> Vec<String> {
        fs::read_to_string(workspace.join(QUERY_LOG))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn assert_remote_only_queried(&self, mode: FixtureMode) {
        let remote = self
            .remote_workspace
            .as_ref()
            .expect("remote fixture must have a selected target workspace");
        let home_queries = self.query_log(&self.home_workspace);
        let remote_queries = self.query_log(remote);
        assert!(
            home_queries.iter().all(|query| query == "--version"),
            "{mode:?}: worker home store must not perform a claim lookup; home={home_queries:?}, remote={remote_queries:?}"
        );
        assert!(
            remote_queries
                .iter()
                .any(|query| query == "--version" || query.starts_with("show ")),
            "{mode:?}: selected remote store must record the backend or claim lookup"
        );
    }

    fn raw_response(&self) -> String {
        self.remote_workspace
            .as_ref()
            .or(Some(&self.home_workspace))
            .and_then(|workspace| fs::read_to_string(workspace.join(".needle-claim-show-raw")).ok())
            .unwrap_or_else(|| "<no captured response>".to_string())
    }

    fn transformed_response(&self) -> String {
        self.remote_workspace
            .as_ref()
            .or(Some(&self.home_workspace))
            .and_then(|workspace| {
                fs::read_to_string(workspace.join(".needle-claim-show-transformed")).ok()
            })
            .unwrap_or_else(|| "<no captured response>".to_string())
    }

    fn telemetry(&self) -> Vec<Value> {
        let log_dir = self.root.path().join("logs");
        let mut events = Vec::new();
        let Ok(entries) = fs::read_dir(log_dir) else {
            return events;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(content) = fs::read_to_string(path) else {
                continue;
            };
            for line in content.lines().filter(|line| !line.trim().is_empty()) {
                events
                    .push(serde_json::from_str(line).expect("telemetry JSONL must be valid JSON"));
            }
        }
        events
    }

    fn has_event(&self, event_type: &str) -> bool {
        self.telemetry()
            .iter()
            .any(|event| event["event_type"] == event_type)
    }

    fn bead_record(&self, workspace: &Path, bead_id: &str) -> Value {
        let output = run_checked(
            bead_command(&self.bead_binary, workspace, self.root.path())
                .args(["show", bead_id, "--json"]),
            "read fixture bead state",
        );
        // The `show <id> --json` envelope changed shape across bead-rs
        // releases: the CI-pinned CLI (0.2.6, ci/Dockerfile.ci) wraps the
        // record in a top-level array, newer builds return the record object
        // directly. Production claim parsing accepts both
        // (src/bead_store/cli_store.rs); the fixture must too, or every
        // assertion behind this read is masked by a parse panic under CI
        // (needle-0fdbfdea enumeration, class D).
        let parsed: Value = serde_json::from_slice(&output.stdout)
            .expect("bead show --json must return valid JSON");
        let record = match parsed {
            Value::Array(items) => {
                assert_eq!(
                    items.len(),
                    1,
                    "bead show --json must return exactly the requested bead"
                );
                items
                    .into_iter()
                    .next()
                    .expect("the length assertion above guarantees one element")
            }
            record @ Value::Object(_) => record,
            other => panic!("bead show --json must return an array or object, got: {other}"),
        };
        assert_eq!(
            record["id"], bead_id,
            "bead show --json must return the requested bead"
        );
        record
    }

    fn assert_open_and_unassigned(&self, workspace: &Path, bead_id: &str) {
        let record = self.bead_record(workspace, bead_id);
        assert_eq!(record["status"], "open", "bead must be released for retry");
        assert_eq!(
            record["assignee"],
            Value::Null,
            "released bead must be unassigned"
        );
    }

    fn clear_retry_cooldown(&self) {
        let labels = self.bead_record(&self.home_workspace, &self.home_bead_id)["labels"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for label in labels.iter().filter_map(Value::as_str).filter(|label| {
            label.starts_with("quarantine-until:") || label.starts_with("retry-cooldown-until:")
        }) {
            run_checked(
                bead_command(&self.bead_binary, &self.home_workspace, self.root.path()).args([
                    "label",
                    "remove",
                    &self.home_bead_id,
                    "--label",
                    label,
                ]),
                "clear fixture retry cooldown",
            );
        }
    }

    fn assert_claim_verification_error(&self, workspace: &Path) {
        let events = self.telemetry();
        assert!(
            events
                .iter()
                .any(|event| event["event_type"] == "bead.claim.verify_error"),
            "failed claim verification must emit structured telemetry: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| event["event_type"] != "bead.claim.verify_success"),
            "failed claim verification must not emit verified-success telemetry: {events:?}"
        );
        let event = events
            .into_iter()
            .find(|event| event["event_type"] == "bead.claim.verify_error")
            .expect("the preceding assertion guarantees a verification error");
        assert_eq!(event["data"]["stage"], "dispatching");
        assert_eq!(
            event["data"]["target_workspace"],
            workspace.display().to_string(),
            "verification telemetry must identify the store that was queried"
        );
        assert_eq!(event["data"]["category"], "lookup");
        assert!(event["data"]["detail"].is_string());
    }

    fn assert_exactly_one_agent_spawn(&self, workspace: &Path) {
        assert_eq!(
            self.marker_lines(workspace),
            1,
            "successful dispatch must spawn exactly one child in {}",
            workspace.display()
        );
        let attempt_ids = self.marker_attempt_ids(workspace);
        assert_eq!(
            attempt_ids.len(),
            1,
            "successful dispatch must record exactly one child attempt identity"
        );
        assert_ne!(
            attempt_ids[0], "none",
            "the spawned child must receive the attempt identity"
        );
    }

    fn assert_verified_success(&self, workspace: &Path) {
        let events = self.telemetry();
        let successes: Vec<_> = events
            .iter()
            .filter(|event| event["event_type"] == "bead.claim.verify_success")
            .collect();
        assert_eq!(
            successes.len(),
            1,
            "successful dispatch must emit exactly one verified-success event: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| event["event_type"] != "bead.claim.verify_error"),
            "successful dispatch must not emit claim-verification failure telemetry: {events:?}"
        );

        let success = successes[0];
        let workspace = workspace.display().to_string();
        assert_eq!(success["data"]["workspace"], workspace);
        assert_eq!(success["data"]["target_workspace"], workspace);
        let claim_epoch = success["data"]["claim_epoch"]
            .as_u64()
            .expect("verified-success telemetry must contain the claim epoch");
        assert_eq!(
            success["data"]["verified_epoch"].as_u64(),
            Some(claim_epoch),
            "verified-success telemetry must preserve the epoch that authorized spawn"
        );
    }
}

fn native_bead_binary() -> PathBuf {
    // Every fixture command runs this binary with HOME pinned to a private
    // directory, so the bead-route router facade on PATH cannot find its
    // backend there. Discovery skips the router and falls back to
    // $HOME/.cargo/bin/bead. The explicit BEAD_RS_BIN override is honored
    // verbatim.
    if let Some(path) = std::env::var_os("BEAD_RS_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return path;
        }
    }
    needle::bead_store::discover_native_bead_binary()
        .expect("bead-rs CLI is required for this matrix")
}

fn bead_command(binary: &Path, workspace: &Path, home: &Path) -> Command {
    let mut command = Command::new(binary);
    command.current_dir(workspace).env("HOME", home);
    command
}

fn run_checked(command: &mut Command, description: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{description}: failed to spawn fixture command: {error}"));
    assert!(
        output.status.success(),
        "{description}: exit={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_workspace(binary: &Path, workspace: &Path, home: &Path, prefix: &str) {
    fs::create_dir_all(workspace).expect("create workspace");
    init_git_workspace(workspace);
    run_checked(
        bead_command(binary, workspace, home).args([
            "init",
            "--prefix",
            prefix,
            "--skip-foreign-workspace",
        ]),
        "initialize fixture bead store",
    );
}

fn init_git_workspace(workspace: &Path) {
    run_checked(
        Command::new("git")
            .current_dir(workspace)
            .args(["init", "-q"]),
        "initialize fixture git repository",
    );
    // The adapter only exercises claim routing; give close verification a
    // committed, reproducible command to run in the extracted fixture.
    fs::write(workspace.join("Makefile"), "test:\n\t@true\n")
        .expect("write fixture verification target");
    run_checked(
        Command::new("git")
            .current_dir(workspace)
            .args(["add", "Makefile"]),
        "stage fixture verification target",
    );
    run_checked(
        Command::new("git").current_dir(workspace).args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "initialize fixture",
        ]),
        "create fixture gate subject",
    );
}

fn create_bead(binary: &Path, workspace: &Path, title: &str, priority: &str) -> String {
    let output = run_checked(
        bead_command(binary, workspace, workspace).args([
            "create",
            "--title",
            title,
            "--priority",
            priority,
        ]),
        "create fixture bead",
    );
    String::from_utf8(output.stdout)
        .expect("fixture bead id is UTF-8")
        .trim()
        .to_string()
}

fn close_bead(binary: &Path, workspace: &Path, id: &str, reason: &str) {
    run_checked(
        bead_command(binary, workspace, workspace).args(["close", id, "--reason", reason]),
        "close home fixture bead",
    );
}

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied fixture directory");
    for entry in fs::read_dir(source).expect("read fixture tree") {
        let entry = entry.expect("read fixture tree entry");
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to)
                .unwrap_or_else(|error| panic!("copy fixture file {}: {error}", from.display()));
        }
    }
}

fn yaml_path(path: &Path) -> String {
    path.to_str().expect("fixture path is UTF-8").to_string()
}

fn write_workspace_config(workspace: &Path, bead_binary: &Path) {
    let config = format!(
        "bead_cli:\n  backend: bead-rs\n  path: {}\n",
        yaml_path(bead_binary)
    );
    fs::write(workspace.join(".needle.yaml"), config).expect("write fixture workspace config");
}

fn write_global_config(home: &Path, adapter_dir: &Path) {
    let config_dir = home.join(".config/needle");
    fs::create_dir_all(&config_dir).expect("create isolated global config directory");
    let config = format!(
        "agent:\n  default: {}\n  adapters_dir: {}\n  routing: null\nworker:\n  idle_action: exit\n  allow_exit_without_supervisor: true\n  enforce_shipped_work: false\n  cpu_load_warn: 1.0\n  memory_free_warn_mb: 1\nworkspace:\n  home: {}\nstrands:\n  explore:\n    enabled: true\n    workspace_root: {}\n    workspaces: []\n    scan_interval_cycles: 1\n    max_scan_interval_cycles: 1\n  pluck:\n    circuit_breaker:\n      enabled: false\n  mend:\n    enabled: false\n  mitosis:\n    enabled: false\n  weave:\n    enabled: false\n  unravel:\n    enabled: false\n  pulse:\n    enabled: false\n  reflect:\n    enabled: false\n  splice:\n    enabled: false\n  knot:\n    enabled: false\ntelemetry:\n  file_sink:\n    enabled: true\n    log_dir: {}/logs\n  stdout_sink:\n    enabled: false\n  otlp_sink:\n    enabled: false\n",
        ADAPTER_NAME,
        yaml_path(adapter_dir),
        yaml_path(&home.join(".needle")),
        yaml_path(home),
        yaml_path(home),
    );
    let config = config.replace(
        "workspace:\n",
        "validation:\n  fallback_gate: false\nworkspace:\n",
    );
    fs::write(config_dir.join("config.yaml"), config).expect("write isolated global config");
}

fn write_adapter(adapter_dir: &Path, bead_binary: &Path) {
    // The fixture agent records the attempt identity it was dispatched with
    // (`NEEDLE_ATTEMPT_ID` comes in through the child environment), captures
    // the prompt it was handed on stdin, and then either fails, hangs past
    // the adapter timeout, or delivers the external close — mode-dependent.
    //
    // timeout_secs must absorb CI contention, not just the calm-box happy
    // path: on a 91-99%-memory-reserved CI node the full worker boot+claim
    // was measured at 65.93s (needle-6c3c83b2 diagnosis), so a 10s adapter
    // timeout misclassified slow-but-successful fixture agents as timeouts,
    // released the claim, and re-dispatched — the observed over-dispatch
    // ("exactly one agent spawn - left: 3, right: 1"). 120s gives a slow
    // agent 12x the measured CI budget while the agent-hang sleep (301s)
    // still exceeds it deterministically.
    let adapter = format!(
        "name: {ADAPTER_NAME}\nagent_cli: /bin/sh\ninvoke_template: >\n  cd {{workspace}} && echo \"spawned ${{NEEDLE_ATTEMPT_ID:-none}}\" >> {MARKER} && cat > .needle-attempt-prompt.txt && if [ \"${{NEEDLE_FIXTURE_MODE:-}}\" = \"agent-hang\" ]; then sleep 301; elif [ \"${{NEEDLE_FIXTURE_MODE:-}}\" = \"agent-fail\" ]; then exit 1; fi && {} close {{bead_id}} --reason 'fixture agent completed' --fencing-token $NEEDLE_BEAD_FENCING_TOKEN\ntimeout_secs: 120\nprovider: local\nmodel: fixture\n",
        yaml_path(bead_binary)
    );
    let adapter = adapter.replace("'fixture agent completed'", FIXTURE_CLOSE_REASON);
    fs::write(adapter_dir.join("claim-verification-probe.yaml"), adapter)
        .expect("write fixture adapter");
}

fn write_bead_wrapper(
    wrapper: &Path,
    native: &Path,
    query_log: &Path,
    mode_override: Option<&str>,
) {
    let script = r##"#!/bin/sh
set -eu

native="${NEEDLE_FIXTURE_NATIVE_BEAD}"
mode="__NEEDLE_FIXTURE_MODE__"
query_log="__NEEDLE_FIXTURE_QUERY_LOG__"

if [ "$mode" != "success" ] || [ "${1:-}" = "show" ]; then
  printf '%s\n' "$*" >> "$query_log"
fi

# Opt-in call trace for diagnosing the claim race (needle-8a617ae2): one line
# per phase with wall-clock milliseconds, pid, participant, and argv.
trace() {
  if [ -n "${NEEDLE_FIXTURE_TRACE:-}" ]; then
    printf '%s %s %s %s | %s\n' "$(date +%s%3N)" "$$" \
      "${NEEDLE_FIXTURE_READY_PARTICIPANT:--}" "$1" "$2" >> "$NEEDLE_FIXTURE_TRACE"
  fi
}
trace start "$*"
trap 'trace "exit=$?" "$*"' EXIT

# The claim-race fixture makes both workers hold the same ready candidate
# before either claims it. The rendezvous is each worker's first `show` of the
# candidate, which NEEDLE issues after `list --ready` returns and before the
# claim. It must not sit inside `list --ready`: NEEDLE runs `ready` (like
# `claim`) under the workspace-exclusive .beads/needle-sync.lock, so a worker
# parked there blocks its peer from ever reaching the barrier, and the race
# was decided by 30s timeouts instead (needle-8a617ae2). `show` is not
# lock-guarded.
#
# Each candidate show offers a fresh 12s rendezvous window while the peer is
# still missing (needle-e310b1ba): the old code bet the WHOLE synchronization
# on one 25s window inside a single call, whose budget only made sense as
# "just under NEEDLE's 30s CLI timeout" — under CI boot contention the window
# expired, the call itself was already slow, and the 30s CLI timeout killed
# the claim attempt (both workers exit 0 with an empty claim list). A window
# that never approaches the CLI timeout cannot lose that race, and re-arming
# on every candidate show lets the cumulative wait span boot skews far beyond
# one call's budget. Two expired windows stop the waiting permanently for
# this participant, so a peer that died before marking cannot stretch the
# test; the test already tolerates the unsynchronized outcome (only one
# worker then enters the claim path).
if [ -n "${NEEDLE_FIXTURE_CANDIDATE_BARRIER:-}" ] && [ "${1:-}" = "show" ]; then
  : > "$NEEDLE_FIXTURE_CANDIDATE_BARRIER/$NEEDLE_FIXTURE_READY_PARTICIPANT"
  if [ "$NEEDLE_FIXTURE_READY_PARTICIPANT" = "first" ]; then
    peer=second
  else
    peer=first
  fi
  if [ ! -f "$NEEDLE_FIXTURE_CANDIDATE_BARRIER/$peer" ] &&
     [ ! -f "$NEEDLE_FIXTURE_CANDIDATE_BARRIER/$NEEDLE_FIXTURE_READY_PARTICIPANT-done" ]; then
    remaining=120
    while [ ! -f "$NEEDLE_FIXTURE_CANDIDATE_BARRIER/$peer" ]; do
      if [ "$remaining" -le 0 ]; then
        trace barrier-expired "$*"
        : > "$NEEDLE_FIXTURE_CANDIDATE_BARRIER/$NEEDLE_FIXTURE_READY_PARTICIPANT-done"
        break
      fi
      remaining=$((remaining - 1))
      sleep 0.1
    done
    trace barrier-released "$*"
  fi
fi

if [ "$mode" = "unavailable-cli" ]; then
  printf '%s\n' 'fixture bead CLI unavailable' >&2
  exit 127
fi

if [ "${1:-}" = "--version" ] && [ "$mode" = "wrong-backend-identity" ]; then
  printf '%s\n' 'not-a-bead-cli 9.9.9'
  exit 0
fi

if [ "${1:-}" = "show" ] && [ "$mode" != "success" ] && [ "$mode" != "wrong-backend-identity" ] && [ "$mode" != "unavailable-cli" ] && [ "$mode" != "agent-fail" ] && [ "$mode" != "agent-hang" ]; then
  # Phase-marker-keyed failure injection (needle-e310b1ba). The previous
  # injection keyed on the TOTAL show-call count (>= 8), which assumed a
  # bounded claim-establishment sequence; under CI contention NEEDLE issues a
  # different number of reads before the dispatch gates, so the injected
  # failure could land inside claim establishment (worker fails before the
  # verification stage the matrix targets) or after it (gates read valid
  # data and spawn a dispatch the matrix must never see). The stable phase
  # marker is the bead's own claimed state: reads of an open record are
  # establishment (selection, pre-claim status, retries) and never advance
  # the phase. The claimed-phase sequence is structural, not a call budget:
  # claim confirmation (post-update show), the fencing-token cache fetch,
  # and the ClaimHandle fetch are the three establishment reads; the FOURTH
  # claimed read is the pre-spawn dispatch verification, and injection
  # starts there (needle-e310b1ba). Load varies how many open-state reads
  # precede the claim — never how many claimed reads the establishment
  # path makes.
  raw=$("$native" "$@") || raw=""
  printf '%s\n' "$raw" > "$PWD/.needle-claim-show-raw"
  claimed=0
  if printf '%s' "$raw" | grep -Eq '"claim_epoch"[[:space:]]*:[[:space:]]*[0-9]'; then
    claimed=1
  fi
  count_file="$PWD/.needle-claimed-show-count"
  count=0
  if [ -f "$count_file" ]; then
    count=$(cat "$count_file")
  fi
  if [ "$claimed" = "1" ]; then
    count=$((count + 1))
    printf '%s\n' "$count" > "$count_file"
  fi
  trace "claimed=$count raw_len=${#raw}" "$*"

  if [ "$count" -ge 4 ]; then
    case "$mode" in
      issue-not-found)
        printf '%s\n' 'issue not found' >&2
        exit 3
        ;;
      malformed-json)
        printf '%s\n' '{not-json'
        exit 0
        ;;
      timeout)
        sleep 31
        exit 0
        ;;
      status-mismatch)
        transformed=$(printf '%s\n' "$raw" | sed -E 's/"status"[[:space:]]*:[[:space:]]*"in_progress"/"status":"open"/')
        printf '%s\n' "$transformed" > "$PWD/.needle-claim-show-transformed"
        printf '%s\n' "$transformed"
        exit 0
        ;;
      assignee-mismatch)
        printf '%s\n' "$raw" | sed -E 's/"assignee"[[:space:]]*:[[:space:]]*"[^"]*"/"assignee":"foreign-worker"/'
        exit 0
        ;;
      revision-mismatch)
        printf '%s\n' "$raw" | sed -E 's/"revision"[[:space:]]*:[[:space:]]*[0-9]+/"revision":999999/'
        exit 0
        ;;
      epoch-mismatch)
        printf '%s\n' "$raw" | sed -E 's/"claim_epoch"[[:space:]]*:[[:space:]]*[0-9]+/"claim_epoch":999999/'
        exit 0
        ;;
      *)
        ;;
    esac
  fi
  printf '%s\n' "$raw"
  exit 0
fi

exec "$native" "$@"
"##;
    fs::write(
        wrapper,
        script
            .replace(
                "${NEEDLE_FIXTURE_NATIVE_BEAD}",
                &native.display().to_string(),
            )
            .replace(
                "__NEEDLE_FIXTURE_MODE__",
                mode_override.unwrap_or("${NEEDLE_FIXTURE_MODE:-success}"),
            )
            .replace(
                "__NEEDLE_FIXTURE_QUERY_LOG__",
                &query_log.display().to_string(),
            ),
    )
    .expect("write fixture bead wrapper");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(wrapper)
            .expect("stat fixture bead wrapper")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(wrapper, permissions).expect("make fixture bead wrapper executable");
    }
}

fn assert_no_agent_spawn(fixture: &Fixture) {
    assert_eq!(
        fixture.marker_lines(&fixture.home_workspace),
        0,
        "home workspace must not spawn an agent"
    );
    if let Some(remote) = &fixture.remote_workspace {
        assert_eq!(
            fixture.marker_lines(remote),
            0,
            "remote workspace must not spawn an agent"
        );
    }
}

#[test]
fn subprocess_claim_verification_routes_remote_collisions_and_local_work() {
    let colliding = Fixture::new(FixtureLayout::CollidingRemote);
    let output = colliding.run(FixtureMode::Success);
    assert!(
        output.status.success(),
        "colliding remote dispatch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let remote = colliding.remote_workspace.as_ref().expect("remote fixture");
    assert_eq!(
        colliding.remote_bead_id.as_deref(),
        Some(colliding.home_bead_id.as_str()),
        "the colliding fixture must expose the same bead ID in both stores"
    );
    assert_eq!(colliding.marker_lines(&colliding.home_workspace), 0);
    colliding.assert_remote_only_queried(FixtureMode::Success);
    colliding.assert_exactly_one_agent_spawn(remote);
    colliding.assert_verified_success(remote);

    let noncolliding = Fixture::new(FixtureLayout::NonCollidingRemote);
    let output = noncolliding.run(FixtureMode::Success);
    assert!(
        output.status.success(),
        "non-colliding remote dispatch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let remote = noncolliding
        .remote_workspace
        .as_ref()
        .expect("remote fixture");
    assert_ne!(
        noncolliding.remote_bead_id.as_deref(),
        Some(noncolliding.home_bead_id.as_str()),
        "the non-colliding fixture must use distinct bead IDs"
    );
    assert_eq!(noncolliding.marker_lines(&noncolliding.home_workspace), 0);
    noncolliding.assert_remote_only_queried(FixtureMode::Success);
    noncolliding.assert_exactly_one_agent_spawn(remote);
    noncolliding.assert_verified_success(remote);

    let local = Fixture::new(FixtureLayout::Local);
    let output = local.run(FixtureMode::Success);
    assert!(
        output.status.success(),
        "local dispatch regression failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    local.assert_exactly_one_agent_spawn(&local.home_workspace);
    local.assert_verified_success(&local.home_workspace);
}

#[test]
fn subprocess_unverifiable_cleanup_uses_held_target_store_for_local_and_remote() {
    let local = Fixture::new(FixtureLayout::Local);
    let output = local.run(FixtureMode::IssueNotFound);
    assert!(
        !output.status.success(),
        "local unverifiable claim must abort"
    );
    assert_no_agent_spawn(&local);
    local.assert_open_and_unassigned(&local.home_workspace, &local.home_bead_id);
    local.assert_claim_verification_error(&local.home_workspace);

    let remote = Fixture::new(FixtureLayout::CollidingRemote);
    let output = remote.run(FixtureMode::IssueNotFound);
    assert!(
        !output.status.success(),
        "remote unverifiable claim must abort"
    );
    assert_no_agent_spawn(&remote);
    remote.assert_remote_only_queried(FixtureMode::IssueNotFound);
    let remote_workspace = remote
        .remote_workspace
        .as_ref()
        .expect("colliding fixture must have a remote workspace");
    let remote_bead_id = remote
        .remote_bead_id
        .as_ref()
        .expect("colliding fixture must have a remote bead");
    remote.assert_open_and_unassigned(remote_workspace, remote_bead_id);

    // The same ID exists in the worker's home store, but cleanup must use the
    // held target-store handle and credential instead of touching that copy.
    let home_record = remote.bead_record(&remote.home_workspace, &remote.home_bead_id);
    assert_eq!(home_record["status"], "closed");
    assert_eq!(home_record["assignee"], Value::Null);
    remote.assert_claim_verification_error(remote_workspace);
}

#[test]
fn subprocess_claim_verification_failure_matrix_spawns_zero_agents() {
    assert_failure_matrix_spawns_zero_agents();
}

/// Run the failure fixtures from another p2 module as well.  Keeping the
/// fixture runner here makes the subprocess setup single-sourced while the
/// fail-closed acceptance filter can exercise the same real-binary matrix.
pub(super) fn assert_failure_matrix_spawns_zero_agents() {
    for layout in [
        FixtureLayout::CollidingRemote,
        FixtureLayout::NonCollidingRemote,
    ] {
        for mode in [
            FixtureMode::IssueNotFound,
            FixtureMode::WrongBackendIdentity,
            FixtureMode::MalformedJson,
            FixtureMode::Timeout,
            FixtureMode::UnavailableCli,
        ] {
            let fixture = Fixture::new(layout);
            let output = fixture.run(mode);
            if mode != FixtureMode::WrongBackendIdentity && mode != FixtureMode::UnavailableCli {
                assert!(
                    !output.status.success(),
                    "{layout:?}/{mode:?}: failure mode must fail the worker subprocess\nstdout={}\nstderr={}\nevents={:?}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                    fixture.telemetry()
                );
            }
            assert_no_agent_spawn(&fixture);
            fixture.assert_remote_only_queried(mode);
            if mode != FixtureMode::WrongBackendIdentity && mode != FixtureMode::UnavailableCli {
                assert!(
                    fixture.has_event("bead.claim.verify_error"),
                    "{layout:?}/{mode:?}: verification failure must emit bead.claim.verify_error\nstdout={}\nstderr={}\nevents={:?}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                    fixture.telemetry()
                );
            }
        }
    }
}

#[test]
fn subprocess_claim_verification_identity_mismatches_abort_before_spawn() {
    for mode in [
        FixtureMode::StatusMismatch,
        FixtureMode::AssigneeMismatch,
        FixtureMode::RevisionMismatch,
        FixtureMode::EpochMismatch,
    ] {
        let fixture = Fixture::new(FixtureLayout::CollidingRemote);
        let output = fixture.run(mode);
        assert!(
            !output.status.success(),
            "{mode:?}: identity mismatch must fail the worker subprocess\nshow_counts={}\nraw_response={}\ntransformed_response={}\nstdout={}\nstderr={}",
            fixture.show_counts(),
            fixture.raw_response(),
            fixture.transformed_response(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_no_agent_spawn(&fixture);
        let diagnostics = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            diagnostics.contains("claim verification failed"),
            "{mode:?}: stderr must identify a claim-verification failure, got:\n{}",
            diagnostics
        );
        assert!(
            fixture.has_event("bead.claim.recheck_failed"),
            "{mode:?}: identity mismatch must emit recheck failure telemetry"
        );
    }
}

#[test]
fn subprocess_attempt_identity_flows_from_claim_to_adapter_and_resolution() {
    let fixture = Fixture::new(FixtureLayout::Local);
    let output = fixture.run(FixtureMode::Success);
    assert!(
        output.status.success(),
        "identity-flow dispatch failed:\nstdout={}\nstderr={}\nevents={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        fixture.telemetry()
    );

    // The adapter child saw exactly one attempt identity in its environment,
    // minted before the claim it dispatched under.
    let ids = fixture.marker_attempt_ids(&fixture.home_workspace);
    assert_eq!(ids.len(), 1, "exactly one agent spawn must be recorded");
    let attempt_id = &ids[0];
    let parsed = uuid::Uuid::parse_str(attempt_id)
        .unwrap_or_else(|error| panic!("marker attempt id {attempt_id} must be a UUID: {error}"));
    assert_eq!(parsed.get_version_num(), 7, "attempt ids are UUIDv7");

    // The prompt the adapter consumed carries the same identity tag.
    let prompt = fixture.captured_prompt(&fixture.home_workspace);
    assert!(
        prompt.contains(&format!("[needle-attempt:{attempt_id}]")),
        "prompt must carry the dispatch attempt tag; got:\n{}",
        prompt
    );

    // Every telemetry event stamped inside the dispatch cycle carries that
    // one identity — no second id may appear anywhere in the run.
    let events = fixture.telemetry();
    let stamped: Vec<&str> = events
        .iter()
        .filter_map(|event| event["attempt_id"].as_str())
        .collect();
    assert!(
        !stamped.is_empty(),
        "dispatch-cycle events must be stamped with the attempt id"
    );
    assert!(
        stamped.iter().all(|stamped| stamped == attempt_id),
        "one attempt, one id: stamped ids {stamped:?} != marker id {attempt_id}"
    );

    // The resolved ledger row joins the external deliverable (the agent's
    // own close) to the same identity, with the claim's provenance facts.
    let resolved: Vec<&Value> = events
        .iter()
        .filter(|event| event["event_type"] == "attempt.resolved")
        .collect();
    assert_eq!(resolved.len(), 1, "exactly one resolved ledger row");
    let row = &resolved[0]["data"];
    assert_eq!(row["attempt_id"], attempt_id.as_str());
    assert_eq!(row["bead_id"], fixture.home_bead_id);
    assert_eq!(row["adapter"], ADAPTER_NAME);
    assert_eq!(row["model"], "fixture");
    assert!(
        row["assignee"]
            .as_str()
            .unwrap_or_default()
            .contains(WORKER_NAME),
        "resolved row must name the claimant assignee: {row}"
    );
    assert!(
        row["claim_revision"].as_u64().is_some(),
        "starting bead revision must be captured: {row}"
    );
    assert!(
        row["claim_epoch"].as_u64().is_some(),
        "lease/fencing epoch must be captured: {row}"
    );
    assert!(
        row["context_manifest_hash"]
            .as_str()
            .unwrap_or_default()
            .starts_with("sha256:"),
        "context manifest hash must be captured: {row}"
    );
    assert_eq!(
        row["outcome"], "verified_success",
        "the agent's external close must be credited to this attempt: {row}"
    );
}

#[test]
fn subprocess_failed_attempt_releases_and_retry_mints_a_fresh_identity() {
    let fixture = Fixture::new(FixtureLayout::Local);

    // needle-ebe67029's retry cooldown is soft: a failed attempt no longer
    // hands the bead a hard hold, so a lone failing bead is redispatchable
    // within the SAME worker run rather than only after a separate worker
    // invocation. One `run` call therefore climbs the bead through every
    // attempt up to the quarantine ceiling
    // (`outcome.quarantine_after_failures`, default 5 — this fixture leaves it
    // unset) before the worker finds no more work and exits. A prior version
    // of this test tried to bound the climb with `--count 1`, which is the
    // number of WORKERS `needle run` launches, not a dispatch limit, so it
    // had no effect and the test still failed with 5 attempts where 1 was
    // expected (found live on needle-ci, 2026-09-29).
    const QUARANTINE_CEILING: usize = 5;

    let first = fixture.run(FixtureMode::AgentFail);
    assert!(
        first.status.success(),
        "a failed agent attempt is a handled outcome, not a worker crash:\nstdout={}\nstderr={}\nevents={:?}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr),
        fixture.telemetry()
    );
    let first_ids = fixture.marker_attempt_ids(&fixture.home_workspace);
    assert_eq!(
        first_ids.len(),
        QUARANTINE_CEILING,
        "one worker run must climb the lone failing bead to the quarantine ceiling: {first_ids:?}"
    );
    let unique_first_ids: std::collections::HashSet<&String> = first_ids.iter().collect();
    assert_eq!(
        unique_first_ids.len(),
        first_ids.len(),
        "every attempt in the climb must mint its own fresh identity: {first_ids:?}"
    );
    // Reaching the ceiling releases the bead for retry — quarantined, but
    // still open and unassigned, not stranded in_progress.
    fixture.assert_open_and_unassigned(&fixture.home_workspace, &fixture.home_bead_id);
    fixture.clear_retry_cooldown();
    let first_rows = fixture.resolved_rows();
    assert_eq!(
        first_rows.len(),
        first_ids.len(),
        "every attempt in the climb still resolves exactly once: {first_rows:?}"
    );
    for (attempt_id, row) in first_ids.iter().zip(first_rows.iter()) {
        assert_eq!(row["data"]["attempt_id"], attempt_id.as_str());
        assert_ne!(
            row["data"]["outcome"], "verified_success",
            "an agent that shipped nothing must not be credited: {row:?}"
        );
    }

    // The retry over the released bead mints a NEW identity end to end.
    let second = fixture.run(FixtureMode::Success);
    assert!(
        second.status.success(),
        "retry dispatch failed:\nstdout={}\nstderr={}\nevents={:?}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr),
        fixture.telemetry()
    );
    let ids = fixture.marker_attempt_ids(&fixture.home_workspace);
    assert_eq!(
        ids.len(),
        first_ids.len() + 1,
        "the retry spawned exactly one more agent"
    );
    let retry_id = ids.last().expect("the retry attempt has an id");
    assert!(
        !first_ids.contains(retry_id),
        "a retry must not reuse a failed attempt's identity: {ids:?}"
    );
    let rows = fixture.resolved_rows();
    assert_eq!(
        rows.len(),
        ids.len(),
        "each attempt, climb and retry alike, owns exactly one ledger row"
    );
    let retry_row = rows
        .iter()
        .find(|row| row["data"]["attempt_id"] == retry_id.as_str())
        .expect("retry attempt must resolve under its own fresh identity");
    // After the five failed attempts, the retry uses the automatic split
    // prompt. Its successful close is intentionally classified as a
    // decomposition rather than verified delivery.
    assert_eq!(retry_row["data"]["outcome"], "decomposed");
    assert_eq!(
        retry_row["data"]["terminal_reason"],
        "decomposed:split_template"
    );
}

#[test]
fn subprocess_agent_timeout_carries_the_attempt_identity_and_releases() {
    let fixture = Fixture::new(FixtureLayout::Local);
    let output = fixture.run(FixtureMode::AgentHang);
    assert!(
        output.status.success(),
        "an agent timeout is a handled outcome, not a worker crash:\nstdout={}\nstderr={}\nevents={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        fixture.telemetry()
    );

    // The timed-out agent still spawned under a recorded identity.
    let ids = fixture.marker_attempt_ids(&fixture.home_workspace);
    assert_eq!(ids.len(), 1);
    let attempt_id = &ids[0];
    assert_ne!(
        attempt_id, "none",
        "the timed-out agent must still receive NEEDLE_ATTEMPT_ID"
    );

    // The timeout releases the claim — no stranded bead — and the resolved
    // row joins the timeout to the same identity without crediting it.
    fixture.assert_open_and_unassigned(&fixture.home_workspace, &fixture.home_bead_id);
    let rows = fixture.resolved_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["data"]["attempt_id"], attempt_id.as_str());
    assert_ne!(
        rows[0]["data"]["outcome"], "verified_success",
        "a timed-out attempt must not be credited: {:?}",
        rows[0]
    );
}

/// Everything needed to explain a claim-race outcome after the fact: each
/// worker's exit status and output tail, every telemetry event in order
/// (type and the few fields that locate it), and the fixture CLI query log.
fn race_diagnostics(fixture: &Fixture, outputs: [(&str, &std::process::Output); 2]) -> String {
    fn tail(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    }
    let mut out = String::from("--- race diagnostics ---\n");
    for (name, output) in outputs {
        out.push_str(&format!(
            "[{name}] status={}\n[{name}] stderr tail:\n{}\n[{name}] stdout tail:\n{}\n",
            output.status,
            tail(&output.stderr),
            tail(&output.stdout)
        ));
    }
    out.push_str("telemetry (session seq type bead data):\n");
    for event in fixture.telemetry() {
        let mut data = event["data"].to_string();
        data.truncate(200);
        out.push_str(&format!(
            "  {} {} {} {} {}\n",
            event["session_id"].as_str().unwrap_or("-"),
            event["sequence"],
            event["event_type"].as_str().unwrap_or("-"),
            event["bead_id"].as_str().unwrap_or("-"),
            data
        ));
    }
    out.push_str("fixture CLI trace (ms pid participant phase | argv):\n");
    out.push_str(
        &fs::read_to_string(fixture.root.path().join("fixture-cli-trace.log")).unwrap_or_default(),
    );
    out.push_str("fixture query log:\n");
    for line in fixture.query_log(&fixture.home_workspace) {
        out.push_str(&format!("  {line}\n"));
    }
    out
}

#[test]
fn subprocess_concurrent_workers_dispatch_once_with_distinct_claim_identities() {
    let fixture = Fixture::new(FixtureLayout::Local);

    // Each worker reads the same ready bead. The fixture CLI holds each
    // worker's first `show` of that candidate until both have reached it,
    // outside NEEDLE's workspace sync lock, then the production claim path
    // races without a test-owned lock or timing window. A worker may still
    // recheck the bead after its peer claims it and skip claim_one.
    let barrier = fixture.root.path().join("candidate-barrier");
    fs::create_dir(&barrier).expect("create candidate barrier");

    let mut first_command = fixture.command(FixtureMode::Success);
    let mut second_command = fixture.command(FixtureMode::Success);
    first_command
        .env("NEEDLE_FIXTURE_CANDIDATE_BARRIER", &barrier)
        .env("NEEDLE_FIXTURE_READY_PARTICIPANT", "first");
    second_command
        .env("NEEDLE_FIXTURE_CANDIDATE_BARRIER", &barrier)
        .env("NEEDLE_FIXTURE_READY_PARTICIPANT", "second");
    let trace = fixture.root.path().join("fixture-cli-trace.log");
    first_command.env("NEEDLE_FIXTURE_TRACE", &trace);
    second_command.env("NEEDLE_FIXTURE_TRACE", &trace);
    let first = first_command.spawn().expect("spawn first racing worker");
    let second = second_command.spawn().expect("spawn second racing worker");

    let out_a = first.wait_with_output().expect("wait first racing worker");
    let out_b = second
        .wait_with_output()
        .expect("wait second racing worker");
    let claim_events: Vec<Value> = fixture
        .telemetry()
        .into_iter()
        .filter(|event| {
            event["event_type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("bead.claim."))
        })
        .collect();
    for (name, output) in [("first", &out_a), ("second", &out_b)] {
        assert!(
            output.status.success(),
            "{name} racing worker failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let attempted: Vec<&str> = claim_events
        .iter()
        .filter(|event| {
            event["event_type"] == "bead.claim.attempted" && event["data"]["attempt"] == 1
        })
        .map(|event| {
            event["attempt_id"]
                .as_str()
                .expect("a claim attempt must carry its identity")
        })
        .collect();
    // A failure here has been intermittent in CI with an empty claim list and
    // both workers exiting 0 (needle-8a617ae2); the dump carries what the
    // filtered claim events cannot.
    let diagnostics = race_diagnostics(&fixture, [("first", &out_a), ("second", &out_b)]);
    assert!(
        (1..=2).contains(&attempted.len()),
        "one or both workers must enter the claim path: {claim_events:?}\n{diagnostics}"
    );
    let unique_attempts: std::collections::HashSet<&str> = attempted.iter().copied().collect();
    assert_eq!(
        unique_attempts.len(),
        attempted.len(),
        "workers that enter the claim path must mint distinct identities: {claim_events:?}\n{diagnostics}"
    );

    // The atomic backend claim let exactly one worker dispatch an agent.
    let ids = fixture.marker_attempt_ids(&fixture.home_workspace);
    assert_eq!(
        ids.len(),
        1,
        "a claim race must yield exactly one dispatch; first stdout={} stderr={}; second stdout={} stderr={}; claim events={claim_events:?}",
        String::from_utf8_lossy(&out_a.stdout),
        String::from_utf8_lossy(&out_a.stderr),
        String::from_utf8_lossy(&out_b.stdout),
        String::from_utf8_lossy(&out_b.stderr),
    );

    // The winning claim's identity reached the agent. If both workers
    // entered claim_one, the assertions above also prove they minted
    // separate identities before the atomic claim.
    let stamped: std::collections::HashSet<String> = fixture
        .telemetry()
        .into_iter()
        .filter_map(|event| event["attempt_id"].as_str().map(ToOwned::to_owned))
        .collect();
    assert!(
        stamped.contains(ids[0].as_str()),
        "the winner's identity must be stamped on its events: {stamped:?}"
    );
    assert!(
        unique_attempts.contains(ids[0].as_str()),
        "the winner must have entered the claim path: {claim_events:?}"
    );

    // The winner's external deliverable closed the bead under its identity.
    let record = fixture.bead_record(&fixture.home_workspace, &fixture.home_bead_id);
    assert_eq!(record["status"], "closed");
}

#[cfg(feature = "otlp")]
struct OtlpProbeServer {
    endpoint: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "otlp")]
impl OtlpProbeServer {
    fn start() -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::Ordering;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind isolated OTLP collector");
        let endpoint = format!(
            "http://{}",
            listener.local_addr().expect("read OTLP collector address")
        );
        listener
            .set_nonblocking(true)
            .expect("make OTLP collector stoppable");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let response = (|| -> std::io::Result<()> {
                            let mut reader = BufReader::new(&mut stream);
                            let mut content_length = 0_u64;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line)? == 0 {
                                    return Ok(());
                                }
                                if line == "\r\n" || line == "\n" {
                                    break;
                                }
                                if let Some((name, value)) = line.split_once(':') {
                                    if name.eq_ignore_ascii_case("content-length") {
                                        content_length = value.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            std::io::copy(&mut reader.take(content_length), &mut std::io::sink())?;
                            stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                        })();
                        assert!(
                            response.is_ok(),
                            "serve isolated OTLP request: {response:?}"
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept isolated OTLP request: {error}"),
                }
            }
        });
        Self {
            endpoint,
            stop,
            thread: Some(thread),
        }
    }
}

#[cfg(feature = "otlp")]
impl Drop for OtlpProbeServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("join isolated OTLP collector");
        }
    }
}

#[cfg(feature = "otlp")]
struct OtlpProbeChild(Option<std::process::Child>);

#[cfg(feature = "otlp")]
impl Drop for OtlpProbeChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(feature = "otlp")]
fn run_otlp_probe(fixture: &Fixture, command: &mut Command) -> Output {
    use std::time::{Duration, Instant};

    let stdout_path = fixture.root.path().join("otlp-probe.stdout");
    let stderr_path = fixture.root.path().join("otlp-probe.stderr");
    command
        .stdout(fs::File::create(&stdout_path).expect("create isolated stdout capture"))
        .stderr(fs::File::create(&stderr_path).expect("create isolated stderr capture"));
    let mut child = OtlpProbeChild(Some(command.spawn().expect("spawn isolated OTLP worker")));
    // Boot budget must track CI resources, not the calm box: the CI
    // measurement of this contract's worker (boot + claim + OTLP probe) was
    // 65.93s on a 91-99%-memory-reserved node, so the calm-box 60s deadline
    // expired first and misreported a slow-but-correct boot as a contract
    // violation. 300s keeps the assertion meaningful (a genuinely hung
    // worker still fails) while absorbing ~4.5x the measured CI boot time
    // (needle-6c3c83b2 diagnosis, Class B).
    let deadline = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child
            .0
            .as_mut()
            .expect("child guard owns worker")
            .try_wait()
            .expect("poll isolated OTLP worker")
        {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "isolated OTLP worker timed out: stdout={} stderr={}",
            fs::read_to_string(&stdout_path).unwrap_or_default(),
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    child
        .0
        .take()
        .expect("reap exited OTLP worker")
        .wait()
        .expect("reap isolated OTLP worker");
    Output {
        status,
        stdout: fs::read(stdout_path).expect("read isolated stdout capture"),
        stderr: fs::read(stderr_path).expect("read isolated stderr capture"),
    }
}

#[cfg(feature = "otlp")]
#[test]
fn otlp_header_degrade_contract_survives_worker_boot_and_claim() {
    let optional = Fixture::new(FixtureLayout::Local);
    optional.configure_otlp(false, "http://127.0.0.1:9");
    let output = run_otlp_probe(
        &optional,
        optional
            .command(FixtureMode::Success)
            .env_remove(OTLP_HEADER_ENV),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "optional OTLP worker failed: {stderr}"
    );
    assert!(
        stderr.contains("WARN OTLP export disabled") && stderr.contains(OTLP_HEADER_ENV),
        "stderr must warn and name the missing header variable: {stderr}"
    );
    optional.assert_booted_and_claimed();

    let required = Fixture::new(FixtureLayout::Local);
    required.configure_otlp(true, "http://127.0.0.1:9");
    let output = run_otlp_probe(
        &required,
        required
            .command(FixtureMode::Success)
            .env_remove(OTLP_HEADER_ENV),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "required OTLP unexpectedly booted: {stderr}"
    );
    assert!(
        stderr.contains("references unset environment variable")
            && stderr.contains(OTLP_HEADER_ENV),
        "stderr must report the fatal missing-header error: {stderr}"
    );
    assert!(
        !required.has_event("worker.booting"),
        "required OTLP must fail before the boot event"
    );
    required.assert_open_and_unassigned(&required.home_workspace, &required.home_bead_id);

    let present = Fixture::new(FixtureLayout::Local);
    let collector = OtlpProbeServer::start();
    present.configure_otlp(false, &collector.endpoint);
    let output = run_otlp_probe(
        &present,
        present
            .command(FixtureMode::Success)
            .env(OTLP_HEADER_ENV, "fixture-probe"),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "OTLP worker failed: {stderr}");
    assert!(
        !stderr.contains("OTLP export disabled"),
        "present header must not degrade OTLP: {stderr}"
    );
    present.assert_booted_and_claimed();
    let worker_log = present.worker_log();
    assert!(
        worker_log.contains("OTLP sink initialized"),
        "normal exporter must initialize: {worker_log}"
    );
    assert!(
        !worker_log.contains("failed to create OTLP sink"),
        "normal exporter must not fail construction: {worker_log}"
    );
}
