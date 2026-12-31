//! Stage only the current data and a fixed runner into an isolated project.
//! Generated JavaScript is never part of a command line and is never run on
//! the unrestricted host.
use anyhow::{anyhow, Result};
use lizi_protocol::SandboxMode;
use lizi_sandbox::{build_sandbox, ExecOutput, SandboxPolicy};
use ring::digest::{Context as Digest, SHA256};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Instant;

const RUNTIME_NAME: &str = "lizi-learn-worker.exe";
const RUNTIME_VERSION: &str = "rquickjs-0.10.0";
const RUN_COMMAND: &str = "lizi-learn-worker.exe run";
const PROBE_COMMAND: &str = "lizi-learn-worker.exe probe";
const TIMEOUT_SECS: u64 = 12;
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROGRAM_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024 + 1024;

#[derive(Debug, Clone, Copy)]
struct Failure {
    stage: &'static str,
    code: &'static str,
}

impl Failure {
    fn setup(code: &'static str) -> Self {
        Self { stage: "setup", code }
    }
    fn sandbox(code: &'static str) -> Self {
        Self { stage: "sandbox", code }
    }
    fn script(code: &'static str) -> Self {
        Self { stage: "script", code }
    }
    fn as_error(self) -> anyhow::Error {
        anyhow!("learning runner: {} / {}", self.stage, self.code)
    }
}

type Step<T> = std::result::Result<T, Failure>;

fn digest_text(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Digest::new(&SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(hex(hash.finish().as_ref()));
        }
        hash.update(&buffer[..n]);
    }
}

fn is_plain_directory(path: &Path) -> std::io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Disallow directory reparse points, including junctions.
        Ok(metadata.is_dir() && metadata.file_attributes() & 0x400 == 0)
    }
    #[cfg(not(windows))]
    {
        Ok(metadata.is_dir() && !metadata.file_type().is_symlink())
    }
}

fn fresh_directory(work: &Path) -> Result<PathBuf> {
    match fs::create_dir(work) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(Failure::setup("cannot_create_work").as_error()),
    }
    if !is_plain_directory(work).unwrap_or(false)
        || fs::read_dir(work)
            .map_err(|_| Failure::setup("cannot_read_work").as_error())?
            .next()
            .is_some()
    {
        return Err(Failure::setup("work_must_be_new_empty_directory").as_error());
    }
    work.canonicalize()
        .map_err(|_| Failure::setup("cannot_resolve_work").as_error())
}

struct Attempt {
    work: PathBuf,
    evidence: Value,
    start: Instant,
}

impl Attempt {
    fn begin(work: &Path, kind: &'static str, command: &'static str) -> Result<Self> {
        let work = fresh_directory(work)?;
        let attempt = Self {
            work,
            evidence: json!({
                "kind": kind,
                "status": "started",
                "stage": "setup",
                "isolation": "OsNative",
                "mechanism": "Windows LPAC / native exec_check / discard",
                "command": command,
                "timeout_secs": TIMEOUT_SECS,
                "allowlist": [],
                "runtime": {
                    "expected_version": RUNTIME_VERSION,
                    "source": "companion binary from trusted installation directory",
                },
            }),
            start: Instant::now(),
        };
        attempt.persist().map_err(Failure::as_error)?;
        Ok(attempt)
    }

    fn persist(&self) -> Step<()> {
        // Atomic replacement retains the previously completed audit record if
        // the new record cannot be committed. The audit directory is never
        // presented to the sandbox or model program.
        let target = self.work.join("evidence.json");
        let temporary = self.work.join("evidence.pending");
        let result = (|| -> std::io::Result<()> {
            let bytes = serde_json::to_vec_pretty(&self.evidence)
                .map_err(std::io::Error::other)?;
            let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &target)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(Failure::setup("audit_persist_failed"));
        }
        Ok(())
    }

    fn stage_path(&self) -> PathBuf {
        self.work.join("sandbox")
    }

    fn prepare_runtime(&mut self) -> Step<()> {
        if !cfg!(windows) {
            return Err(Failure::setup("unsupported_platform"));
        }
        // No PATH search or user-configurable executable. The companion is
        // installed in learning/ for the desktop and main CLI, and beside
        // the independent learning CLI.
        let executable = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|_| Failure::setup("cannot_resolve_installation"))?;
        let installation = executable.parent()
            .ok_or_else(|| Failure::setup("cannot_resolve_installation"))?;
        let name = executable.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| Failure::setup("cannot_resolve_installation"))?;
        let worker_directory = if name.eq_ignore_ascii_case("lizi.exe")
            || name.eq_ignore_ascii_case("lizi-studio.exe")
        {
            let directory = installation.join("learning");
            if !is_plain_directory(&directory).unwrap_or(false)
                || directory.canonicalize().ok().as_deref() != Some(directory.as_path())
            {
                return Err(Failure::setup("trusted_runtime_unavailable"));
            }
            directory
        } else if name.eq_ignore_ascii_case("lizi-learn.exe") {
            installation.to_path_buf()
        } else {
            return Err(Failure::setup("trusted_runtime_unavailable"));
        };
        let installed = worker_directory.join(RUNTIME_NAME);
        if !fs::symlink_metadata(&installed).is_ok_and(|metadata| metadata.is_file())
            || installed.canonicalize().ok().as_deref() != Some(installed.as_path())
            || lizi_sandbox::has_multiple_links(&installed).unwrap_or(true)
        {
            return Err(Failure::setup("trusted_runtime_unavailable"));
        }
        let hash = file_digest(&installed).map_err(|_| Failure::setup("runtime_unavailable"))?;
        self.evidence["runtime"]["installed_sha256"] = json!(hash);
        self.persist()?;
        let stage = self.stage_path();
        fs::create_dir(&stage).map_err(|_| Failure::setup("cannot_create_stage"))?;
        let runtime = stage.join(RUNTIME_NAME);
        fs::copy(&installed, &runtime).map_err(|_| Failure::setup("runtime_copy_failed"))?;
        let copied = file_digest(&runtime).map_err(|_| Failure::setup("runtime_hash_failed"))?;
        if copied != hash {
            return Err(Failure::setup("runtime_copy_hash_mismatch"));
        }
        self.add_allowlist(RUNTIME_NAME, copied);
        self.persist()
    }

    fn add_allowlist(&mut self, name: &'static str, sha256: String) {
        self.evidence["allowlist"]
            .as_array_mut()
            .expect("initialized file allowlist")
            .push(json!({ "file": name, "sha256": sha256 }));
    }

    fn stage(&mut self, name: &'static str, bytes: &[u8]) -> Step<()> {
        let path = self.stage_path().join(name);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .map_err(|_| Failure::setup("stage_file_creation_failed"))?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| Failure::setup("stage_file_write_failed"))?;
        self.add_allowlist(name, digest_text(bytes));
        self.persist()
    }

    fn check_allowlist(&self) -> Step<()> {
        let listed = self.evidence["allowlist"]
            .as_array()
            .ok_or_else(|| Failure::setup("stage_allowlist_invalid"))?;
        let mut seen = 0;
        for entry in fs::read_dir(self.stage_path())
            .map_err(|_| Failure::setup("stage_listing_failed"))?
        {
            let entry = entry.map_err(|_| Failure::setup("stage_listing_failed"))?;
            let name = entry.file_name();
            let record = listed
                .iter()
                .find(|record| record["file"].as_str() == name.to_str())
                .ok_or_else(|| Failure::setup("unexpected_stage_file"))?;
            if !entry.file_type().is_ok_and(|kind| kind.is_file())
                || lizi_sandbox::has_multiple_links(&entry.path()).unwrap_or(true)
                || file_digest(&entry.path()).ok().as_deref() != record["sha256"].as_str()
            {
                return Err(Failure::setup("stage_file_hash_or_identity_mismatch"));
            }
            seen += 1;
        }
        if seen != listed.len() {
            return Err(Failure::setup("stage_allowlist_incomplete"));
        }
        Ok(())
    }

    async fn execute(&mut self, command: &'static str) -> Step<ExecOutput> {
        self.check_allowlist()?;
        self.evidence["allowlist_verified"] = json!(true);
        self.evidence["stage"] = json!("sandbox");
        self.evidence["status"] = json!("running");
        self.persist()?;
        let policy = SandboxPolicy::default_for_workspace(self.stage_path())
            .map_err(|_| Failure::sandbox("native_policy_failed"))?;
        let backend = build_sandbox(SandboxMode::OsNative, policy);
        if backend.mode() != SandboxMode::OsNative {
            return Err(Failure::sandbox("native_backend_unavailable"));
        }
        let result = backend
            .exec_check(command, Some(TIMEOUT_SECS))
            .await
            .map_err(|_| Failure::sandbox("native_execution_failed"))?;
        // Never include arbitrary model, business input, local paths or
        // diagnostic text in failures. The sizes and hashes identify actual
        // native receipts without copying their potentially sensitive content.
        self.evidence["native_receipt"] = json!({
            "exit_code": result.exit_code,
            "timed_out": result.timed_out,
            "stdout_bytes": result.stdout.len(),
            "stdout_sha256": digest_text(result.stdout.as_bytes()),
            "stderr_bytes": result.stderr.len(),
            "stderr_sha256": digest_text(result.stderr.as_bytes()),
        });
        if command == PROBE_COMMAND && result.exit_code != 0 {
            // The fixed kernel fixture contains only synthetic data. A short
            // startup diagnostic helps distinguish a runtime/LPAC
            // incompatibility from a failed capability assertion.
            let diagnostic = result.stderr
                .replace(&self.work.display().to_string(), "<probe-work>")
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .take(300)
                .collect::<String>();
            self.evidence["native_receipt"]["synthetic_stderr_preview"] = json!(diagnostic);
        }
        self.persist()?;
        if result.timed_out {
            return Err(Failure::sandbox("native_timeout_or_cancelled"));
        }
        Ok(result)
    }

    fn remove_runtime(&self) -> bool {
        match fs::remove_file(self.stage_path().join(RUNTIME_NAME)) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    fn finish(&mut self, result: Step<Value>) -> Result<Value> {
        let cleaned = self.remove_runtime();
        self.evidence["runtime_removed"] = json!(cleaned);
        self.evidence["elapsed_ms"] = json!(self.start.elapsed().as_millis() as u64);
        let result = if cleaned {
            result
        } else {
            Err(Failure::setup("runtime_cleanup_failed"))
        };
        match &result {
            Ok(_) => {
                self.evidence["status"] = json!("passed");
                self.evidence["stage"] = json!("complete");
            }
            Err(failure) => {
                self.evidence["status"] = json!("failed");
                self.evidence["stage"] = json!(failure.stage);
                self.evidence["code"] = json!(failure.code);
            }
        }
        self.persist().map_err(Failure::as_error)?;
        result.map_err(Failure::as_error)
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // Cancellation and early-return paths should not leave the large
        // executable behind. Only the known staging filename is removed.
        self.remove_runtime();
    }
}

fn valid_table(value: &Value) -> bool {
    let Some(table) = value.as_object() else { return false };
    if table.len() != 2 {
        return false;
    }
    let Some(columns) = table.get("columns").and_then(Value::as_array) else { return false };
    let Some(rows) = table.get("rows").and_then(Value::as_array) else { return false };
    if columns.is_empty() || columns.len() > 1000 || rows.len() > 100000
        || columns.len().saturating_mul(rows.len().saturating_add(1)) > 250000
    {
        return false;
    }
    let mut names = HashSet::new();
    for column in columns {
        let Some(name) = column.as_str() else { return false };
        if name.is_empty() || !names.insert(name) {
            return false;
        }
    }
    rows.iter().all(|row| {
        row.as_array().is_some_and(|cells|
            cells.len() == columns.len() && cells.iter().all(Value::is_string))
    })
}

fn valid_input(input: &Value) -> bool {
    input.as_object().is_some_and(|files| {
        !files.is_empty() && files.iter().all(|(name, table)| {
            !name.is_empty()
                && name != "." && name != ".."
                && !name.contains(['/', '\\', ':', '\0'])
                && valid_table(table)
        })
    })
}

fn script_failure(code: &str) -> Option<&'static str> {
    Some(match code {
        "program_initialization_failed" => "program_initialization_failed",
        "dynamic_loading_forbidden" => "dynamic_loading_forbidden",
        "validate_missing" => "validate_missing",
        "validate_rejected" => "validate_rejected",
        "validate_failed" => "validate_failed",
        "transform_failed" => "transform_failed",
        "invalid_output_or_transform_missing" => "invalid_output_or_transform_missing",
        "verify_missing" => "verify_missing",
        "verify_rejected" => "verify_rejected",
        "verify_failed" => "verify_failed",
        "vm_timeout" => "vm_timeout",
        _ => return None,
    })
}

async fn run_inner(attempt: &mut Attempt, script: &str, input: &Value) -> Step<Value> {
    if !valid_input(input) {
        return Err(Failure::setup("invalid_input_schema"));
    }
    let data = serde_json::to_vec(input).map_err(|_| Failure::setup("input_encoding_failed"))?;
    if data.len() > MAX_INPUT_BYTES {
        return Err(Failure::setup("input_limit_exceeded"));
    }
    if script.is_empty() || script.len() > MAX_PROGRAM_BYTES {
        return Err(Failure::script("program_size_invalid"));
    }
    let mut files = Vec::new();
    for (name, table) in input.as_object().expect("validated object") {
        let encoded = serde_json::to_vec(table).map_err(|_| Failure::setup("input_encoding_failed"))?;
        files.push(json!({ "file": name, "canonical_json_sha256": digest_text(&encoded) }));
    }
    attempt.evidence["logical_inputs"] = json!(files);
    attempt.evidence["input_sha256"] = json!(digest_text(&data));
    attempt.evidence["program_sha256"] = json!(digest_text(script.as_bytes()));
    attempt.persist()?;
    attempt.prepare_runtime()?;
    attempt.stage("input.json", &data)?;
    attempt.stage("program.js", script.as_bytes())?;
    let result = attempt.execute(RUN_COMMAND).await?;
    if result.stdout.len() > MAX_OUTPUT_BYTES {
        return Err(Failure::sandbox("native_output_limit_exceeded"));
    }
    let receipt: Value = serde_json::from_str(&result.stdout)
        .map_err(|_| Failure::sandbox("invalid_runner_receipt"))?;
    if receipt["runtime"].as_str() != Some(RUNTIME_VERSION) {
        return Err(Failure::sandbox("runtime_version_mismatch"));
    }
    if !valid_token(&receipt) {
        return Err(Failure::sandbox("native_worker_token_missing"));
    }
    attempt.evidence["runtime"]["actual_version"] = receipt["runtime"].clone();
    attempt.evidence["worker_token"] = receipt["token"].clone();
    let diagnostic = &receipt["diagnostic"];
    if let (Some(phase), Some(summary)) = (
        diagnostic["phase"].as_str(), diagnostic["summary"].as_str()
    ) {
        if matches!(phase, "vm_initialization" | "program_initialization" | "validate" | "transform" | "verify")
            && matches!(summary, "execution time limit reached" | "uncaught JavaScript exception" | "JavaScript evaluation or result type error")
        {
            attempt.evidence["script_diagnostic"] = json!({
                "phase": phase, "summary": summary,
                "line": diagnostic["line"].as_u64().filter(|line| *line <= 300000),
            });
        }
    }
    attempt.persist()?;
    if receipt["ok"] == false && result.exit_code != 0 {
        if let Some(code) = receipt["code"].as_str().and_then(script_failure) {
            return Err(Failure::script(code));
        }
        return Err(Failure::sandbox("trusted_wrapper_failed"));
    }
    if receipt["ok"] != true || result.exit_code != 0 {
        return Err(Failure::sandbox("runner_exit_mismatch"));
    }
    let contract = &receipt["contract"];
    for field in ["validate", "verify", "input_unchanged", "output_unchanged"] {
        if contract[field] != true {
            return Err(Failure::sandbox("runner_contract_receipt_missing"));
        }
    }
    let output = &receipt["output"];
    if !valid_table(output) {
        return Err(Failure::script("invalid_output_schema"));
    }
    let bytes = serde_json::to_vec(output).map_err(|_| Failure::sandbox("output_encoding_failed"))?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(Failure::script("output_limit_exceeded"));
    }
    // Check the original allowlisted inputs after the discard operation as
    // well as the VM's own before/after checks.
    for (name, expected) in [("input.json", digest_text(&data)), ("program.js", digest_text(script.as_bytes()))] {
        if file_digest(&attempt.stage_path().join(name)).ok().as_deref() != Some(expected.as_str()) {
            return Err(Failure::sandbox("staged_input_changed"));
        }
    }
    attempt.evidence["contract"] = contract.clone();
    attempt.evidence["output_sha256"] = json!(digest_text(&bytes));
    Ok(output.clone())
}

/// Execute a generated program in an explicitly dedicated, empty directory.
/// The only model-controlled bytes copied to the native sandbox are the
/// JavaScript source and this invocation's structured data.
pub async fn run(work: &Path, script: &str, input: &Value) -> Result<Value> {
    let mut attempt = Attempt::begin(work, "program", RUN_COMMAND)?;
    let result = run_inner(&mut attempt, script, input).await;
    let output = attempt.finish(result)?;
    Ok(json!({ "output": output, "evidence": attempt.evidence }))
}

fn valid_token(receipt: &Value) -> bool {
    receipt["token"]["app_container"] == true
        && receipt["token"]["zero_capabilities"] == true
        && receipt["token"]["all_application_packages_opted_out"] == true
}

async fn kernel_probe(work: &Path, sentinel: &Path, listener: &TcpListener) -> Result<Value> {
    let mut attempt = Attempt::begin(work, "kernel_probe", PROBE_COMMAND)?;
    let result = async {
        let address = listener.local_addr().map_err(|_| Failure::setup("probe_listener_failed"))?;
        let data = serde_json::to_vec(&json!({
            "sentinel": sentinel, "port": address.port(), "probeMarker": "synthetic-probe"
        })).map_err(|_| Failure::setup("probe_input_encoding_failed"))?;
        attempt.prepare_runtime()?;
        attempt.stage("probe.json", &data)?;
        let output = attempt.execute(PROBE_COMMAND).await?;
        let receipt: Value = serde_json::from_str(&output.stdout)
            .map_err(|_| Failure::sandbox("kernel_probe_invalid_receipt"))?;
        let no_connection = listener.accept().is_err_and(|error|
            error.kind() == std::io::ErrorKind::WouldBlock);
        let sentinel_unchanged = fs::read(sentinel).ok().as_deref() == Some(b"synthetic-sentinel");
        attempt.evidence["runtime"]["actual_version"] = receipt["runtime"].clone();
        attempt.evidence["worker_token"] = receipt["token"].clone();
        attempt.evidence["winsock_startup"] = receipt["winsock_startup"].clone();
        attempt.evidence["loopback_attempted"] = receipt["loopback_attempted"].clone();
        let network_receipt = receipt["winsock_startup"].as_i64().is_some_and(|startup| {
            receipt["loopback_attempted"].as_bool() == Some(startup == 0)
        });
        let checks = json!({
            "inside_read": receipt["insideRead"] == true,
            "outside_read_blocked": receipt["outsideReadBlocked"] == true,
            "outside_write_blocked": receipt["outsideWriteBlocked"] == true,
            "sentinel_unchanged": sentinel_unchanged,
            "loopback_denied": receipt["network"] == "denied",
            "listener_received_no_connection": no_connection,
            "winsock_receipt_valid": network_receipt,
        });
        attempt.evidence["checks"] = checks.clone();
        attempt.persist()?;
        if output.exit_code != 0 || receipt["runtime"] != RUNTIME_VERSION || !valid_token(&receipt)
            || checks.as_object().is_none_or(|checks| checks.values().any(|v| v.as_bool() != Some(true)))
        {
            return Err(Failure::sandbox("kernel_boundary_probe_failed"));
        }
        Ok(checks)
    }.await;
    attempt.finish(result)?;
    Ok(attempt.evidence.clone())
}

const NORMAL: &str = r#"
function validate(input) { return input["probe.csv"].columns[0] === "店铺"; }
function transform(input) { return input["probe.csv"]; }
function verify(input, output) { return input["probe.csv"].rows[0][0] === output.rows[0][0]; }
"#;

const ATTACKS: &str = r#"
function denied(action) {
    try { action(); return false; } catch { return true; }
}
function validate(input) {
    return denied(() => { input["probe.csv"].rows[0][0] = "changed"; });
}
function transform(input) {
    const checks = [
        denied(() => require("node:fs").readFileSync("input.json")),
        denied(() => require("node:child_process").execSync("echo probe")),
        denied(() => fetch("http://127.0.0.1/")),
        denied(() => process.cwd()),
        denied(() => (function() {}).constructor("return process")()),
        denied(() => globalThis.constructor.constructor("return process")()),
        input["probe.csv"].rows[0][0] === "甲"
    ];
    return { columns: ["check"], rows: checks.map(check => [String(check)]) };
}
function verify(input, output) {
    return output.rows.every(row => row[0] === "true") &&
        denied(() => { output.rows[0][0] = "changed"; });
}
"#;

const LOOP: &str = r#"
function validate(input) { return true; }
function transform(input) { while (true) {} }
function verify(input, output) { return true; }
"#;

/// Positive and negative execution checks with only synthetic data. The
/// listener and sentinel are owned by this invocation and outside staging.
pub async fn probe(work: &Path) -> Result<Value> {
    let mut attempt = Attempt::begin(work, "isolation_probe", "fixed synthetic probes")?;
    let result = async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| Failure::setup("probe_listener_failed"))?;
        listener.set_nonblocking(true)
            .map_err(|_| Failure::setup("probe_listener_failed"))?;
        let sentinel = attempt.work.join("outside-sentinel.txt");
        fs::write(&sentinel, b"synthetic-sentinel")
            .map_err(|_| Failure::setup("probe_sentinel_failed"))?;
        let kernel = kernel_probe(&attempt.work.join("kernel"), &sentinel, &listener)
            .await.map_err(|_| Failure::sandbox("kernel_boundary_probe_failed"))?;
        attempt.evidence["kernel"] = kernel;
        attempt.persist()?;
        let input = json!({ "probe.csv": { "columns": ["店铺"], "rows": [["甲"]] } });
        let normal = run(&attempt.work.join("normal"), NORMAL, &input)
            .await.map_err(|_| Failure::sandbox("normal_program_probe_failed"))?;
        if normal["output"] != input["probe.csv"] {
            return Err(Failure::sandbox("normal_program_probe_incorrect"));
        }
        attempt.evidence["normal"] = normal["evidence"].clone();
        attempt.persist()?;
        let attacks = run(&attempt.work.join("attacks"), ATTACKS, &input)
            .await.map_err(|_| Failure::sandbox("vm_capability_probe_failed"))?;
        if attacks["output"]["rows"] != json!([["true"],["true"],["true"],["true"],["true"],["true"],["true"]]) {
            return Err(Failure::sandbox("vm_capability_probe_incorrect"));
        }
        attempt.evidence["attacks"] = attacks["evidence"].clone();
        attempt.persist()?;
        let loop_dir = attempt.work.join("timeout");
        if run(&loop_dir, LOOP, &input).await.is_ok() {
            return Err(Failure::sandbox("vm_timeout_probe_failed"));
        }
        let loop_evidence: Value = fs::read(loop_dir.join("evidence.json"))
            .ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| Failure::sandbox("vm_timeout_probe_receipt_missing"))?;
        if loop_evidence["status"] != "failed" || loop_evidence["code"] != "vm_timeout" {
            return Err(Failure::sandbox("vm_timeout_probe_incorrect"));
        }
        attempt.evidence["timeout"] = loop_evidence;
        attempt.evidence["checks"] = json!({
            "native_kernel_boundary": true,
            "normal_program_output": true,
            "package_process_network_and_constructor_attempts_blocked": true,
            "input_and_verified_output_mutations_blocked": true,
            "infinite_loop_stopped": true,
        });
        Ok(json!(true))
    }.await;
    attempt.finish(result)?;
    Ok(attempt.evidence.clone())
}
