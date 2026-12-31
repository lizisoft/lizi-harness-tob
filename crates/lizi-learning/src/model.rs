//! Scoped learning inference. Only the coordinator-provided JSON is passed to the model.
mod transport;

use anyhow::{anyhow, bail, Context, Result};
use lizi_llm::LlmProvider;
use lizi_protocol::{EventKind, ExecutionMode, ReasoningEffort, SandboxMode, SessionKind, TurnStatus};
use lizi_runtime::{AutonomyConfig, BudgetConfig, LiziRuntime, RunControl, TurnOptions};
use lizi_sandbox::{build_sandbox, SandboxPolicy};
use lizi_store::EventStore;
use lizi_tools::ToolRegistry;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use transport::{CallReceipt, ScopedProvider};
pub use transport::with_provider;

const SYSTEM_PROMPT: &str = "Return exactly one valid JSON object, without Markdown or commentary. Do not call tools, browse, delegate, or access any external resources.";
const MAX_TURN_TIME: Duration = Duration::from_secs(300);
const MAX_CONTEXT_TOKENS: usize = 64_000;
const MAX_COST_ESTIMATE_USD: f64 = 2.0;

tokio::task_local! {
    static CANCELLATION: Arc<AtomicBool>;
}

/// Bind the online job's cancellation signal to its own inference future.
pub async fn with_cancellation<F: std::future::Future>(cancelled: Arc<AtomicBool>, f: F) -> F::Output {
    CANCELLATION.scope(cancelled, f).await
}

fn cancelled() -> bool {
    CANCELLATION.try_with(|cancelled| cancelled.load(Ordering::Acquire)).unwrap_or(false)
}

async fn wait_for_cancellation() {
    if CANCELLATION.try_with(|_| ()).is_err() {
        std::future::pending::<()>().await;
    }
    while !cancelled() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn set_control_failure(telemetry: &Mutex<CallReceipt>, code: &'static str, reason: &'static str) -> Result<()> {
    let mut receipt = telemetry.lock().map_err(|_| anyhow!("inference receipt lock poisoned"))?;
    if !receipt.details.is_object() {
        receipt.details = json!({"route": "api", "model_dispatches": receipt.attempts});
    }
    receipt.details["status"] = json!(code);
    receipt.details["failure_code"] = json!(code);
    receipt.details["failure_reason"] = json!(reason);
    Ok(())
}

/// Run a single real inference through an isolated Lizi Internal session. This directory
/// is owned exclusively by this invocation; reuse of an existing receipt is rejected.
pub async fn ask(work: &Path, purpose: &str, request: &Value) -> Result<Value> {
    let work = prepare_work(work)?;
    let started = Instant::now();
    let telemetry = Arc::new(Mutex::new(CallReceipt::default()));
    let mut evidence = json!({
        "purpose": purpose.chars().take(64).collect::<String>(),
        "status": "started",
        "provider": null,
        "model": null,
        "route": "api",
        "session_id": null,
        "session_kind": "internal",
        "sandbox_mode": "os_native",
        "tool_registry": "empty",
        "memory_enabled": false,
        "repo_map_enabled": false,
        "delegation_enabled": false,
        "cost_usd": null,
        "cost_source": "No provider billing receipt was available",
        "budget": {"max_steps": 1, "max_context_tokens": MAX_CONTEXT_TOKENS,
            "max_cost_estimate_usd": MAX_COST_ESTIMATE_USD, "timeout_seconds": MAX_TURN_TIME.as_secs()},
        "usage": null,
        "attempts": 0,
        "elapsed_ms": 0
    });
    save_receipt(&work, &evidence)?;

    let mut result = run_inference(&work, request, telemetry.clone(), &mut evidence).await;

    // EventStore requires transient traces to coordinate a turn. Keep only a
    // non-content receipt, and remove the private session store after it closes.
    let store_path = work.join("runtime-store");
    if store_path.exists() {
        if let Err(error) = remove_owned_store(&work, &store_path) {
            evidence["trace_cleanup"] = json!("failed");
            result = Err(error);
        } else {
            evidence["trace_cleanup"] = json!("removed");
        }
    }

    let receipt = telemetry.lock().map_err(|_| anyhow!("inference receipt lock poisoned"))?;
    evidence["attempts"] = json!(receipt.attempts);
    evidence["usage"] = receipt.usage.clone().unwrap_or(Value::Null);
    evidence["transport"] = json!(receipt.details);
    evidence["failure_code"] = receipt.details["failure_code"].clone();
    evidence["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
    evidence["status"] = json!(if result.is_ok() { "completed" } else { "failed" });
    if let Err(error) = &result {
        // All errors crossing run_inference/the transport boundary are generated
        // locally from known error classes, never raw provider bodies or prompts.
        evidence["failure_reason"] = json!(error.to_string());
    }
    save_receipt(&work, &evidence)?;
    drop(receipt);
    let answer = result?;
    Ok(json!({"answer": answer, "evidence": evidence}))
}

fn prepare_work(work: &Path) -> Result<PathBuf> {
    if !work.exists() {
        fs::create_dir_all(work).context("could not create inference evidence directory")?;
    }
    let metadata = fs::symlink_metadata(work).context("could not inspect inference evidence directory")?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        bail!("inference evidence directory must be an independent directory");
    }
    if fs::read_dir(work)?.next().is_some() {
        bail!("inference evidence directory must be new and empty");
    }
    work.canonicalize().context("could not resolve inference evidence directory")
}

fn save_receipt(work: &Path, receipt: &Value) -> Result<()> {
    let temporary = work.join("usage.json.tmp");
    let mut file = File::create(&temporary).context("could not create usage receipt")?;
    serde_json::to_writer_pretty(&mut file, receipt).context("could not serialize usage receipt")?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, work.join("usage.json")).context("could not publish usage receipt")
}

fn remove_owned_store(work: &Path, store: &Path) -> Result<()> {
    let canonical = store.canonicalize().context("could not resolve transient inference store")?;
    if canonical.parent() != Some(work) || canonical.file_name().and_then(|name| name.to_str()) != Some("runtime-store") {
        bail!("refused to remove inference store outside its owned directory");
    }
    fs::remove_dir_all(canonical).context("could not remove transient inference store")
}

async fn run_inference(
    work: &Path,
    request: &Value,
    telemetry: Arc<Mutex<CallReceipt>>,
    evidence: &mut Value,
) -> Result<Value> {
    if cancelled() {
        set_control_failure(&telemetry, "cancelled", "learning inference cancelled")?;
        bail!("learning inference cancelled");
    }
    if !request.is_object() {
        bail!("learning inference input must be a JSON object");
    }
    let workspace = work.join("inference");
    fs::create_dir(&workspace).map_err(|_| anyhow!("could not create isolated inference workspace"))?;
    let provider = Arc::new(ScopedProvider::new(request.to_string(), telemetry.clone())?);
    evidence["provider"] = json!(provider.provider_name());
    evidence["model"] = json!(provider.model_name());
    let request_timeout = provider.request_timeout();
    // Leave a small window for the Runtime to emit its terminal receipt after
    // the single model request ends. Its request deadline remains 900s.
    let turn_time = MAX_TURN_TIME.max(request_timeout + Duration::from_secs(10));
    evidence["budget"]["timeout_seconds"] = json!(turn_time.as_secs());
    evidence["budget"]["model_request_timeout_seconds"] = json!(request_timeout.as_secs());
    let store = EventStore::new(work.join("runtime-store"))
        .map_err(|_| anyhow!("could not create transient inference event store"))?;
    let mut policy = SandboxPolicy::default_for_workspace(&workspace)
        .map_err(|_| anyhow!("could not construct OsNative inference sandbox policy"))?;
    policy.allow_shell = false;
    let sandbox = build_sandbox(SandboxMode::OsNative, policy);
    if sandbox.mode() != SandboxMode::OsNative {
        bail!("OsNative inference sandbox unavailable");
    }
    let budget = BudgetConfig {
        max_steps: 1,
        max_cost_usd: MAX_COST_ESTIMATE_USD,
        max_context_tokens: MAX_CONTEXT_TOKENS,
        ..BudgetConfig::default()
    };
    let mut runtime = LiziRuntime::start_new_with_kind(
        workspace.clone(),
        store.clone(),
        provider,
        Arc::new(ToolRegistry::new()),
        sandbox,
        budget,
        Some(SYSTEM_PROMPT.into()),
        SessionKind::Internal,
    )
    .map_err(|_| anyhow!("could not start Internal inference session"))?
    .without_memory()
    .without_delegation()
    .with_repo_map(false)
    .with_autonomy(AutonomyConfig {
        planning_enabled: false,
        semantic_compaction: false,
        ..AutonomyConfig::direct()
    });
    evidence["session_id"] = json!(runtime.session_id);
    if !runtime.effective_tool_specs(ExecutionMode::Ask).is_empty() {
        bail!("inference Runtime unexpectedly exposed tools");
    }
    let control = RunControl::new();
    let result = {
        let turn = tokio::time::timeout(turn_time, runtime.run_turn_with_control(
            request.to_string(),
            TurnOptions {
                execution_mode: ExecutionMode::Ask,
                reasoning_effort: ReasoningEffort::Medium,
                ..TurnOptions::default()
            },
            control.clone(),
        ));
        tokio::pin!(turn);
        tokio::select! {
            biased;
            _ = wait_for_cancellation() => {
                control.abort();
                turn.await
            }
            result = &mut turn => result,
        }
    };
    if result.is_err() {
        control.abort();
    }

    let events = store.load_events(&runtime.session_id)
        .map_err(|_| anyhow!("could not read inference Runtime receipts"))?;
    let mut requests = 0;
    let mut responses = 0;
    let mut tool_events = 0;
    let mut ended = 0;
    for event in events {
        match &event.kind {
            EventKind::LlmRequestStarted { .. } => requests += 1,
            EventKind::LlmResponse { tool_calls, .. } => {
                responses += 1;
                tool_events += tool_calls.len();
            }
            EventKind::ToolCallStarted { .. } | EventKind::ToolCallCompleted { .. }
            | EventKind::ToolApprovalRequested { .. } | EventKind::SubagentStarted { .. } => tool_events += 1,
            EventKind::TurnCompleted { .. } => ended += 1,
            _ => {}
        }
    }
    evidence["runtime_trace"] = json!({
        "request_started": requests,
        "llm_response": responses,
        "tool_or_delegation_events": tool_events,
        "turn_completed": ended
    });
    if cancelled() {
        set_control_failure(&telemetry, "cancelled", "learning inference cancelled")?;
        bail!("learning inference cancelled");
    }
    if result.is_err() {
        set_control_failure(&telemetry, "timeout", "inference Runtime exceeded its timeout")?;
        bail!("inference Runtime exceeded its timeout");
    }
    if tool_events != 0 {
        bail!("unexpected Runtime tool or delegation event in inference session");
    }
    if fs::read_dir(&workspace).map_err(|_| anyhow!("could not inspect inference workspace after turn"))?.next().is_some() {
        bail!("isolated inference workspace was modified during the turn");
    }
    let outcome = result
        .map_err(|_| anyhow!("inference Runtime exceeded its timeout"))?
        .map_err(|_| {
            let reason = telemetry.lock().ok().and_then(|receipt| {
                receipt.details["failure_reason"].as_str().map(str::to_owned)
            });
            anyhow!(reason.unwrap_or_else(|| "inference Runtime failed to complete its turn".into()))
        })?;
    evidence["runtime_status"] = json!(outcome.status);
    evidence["runtime_steps"] = json!(outcome.steps);
    if outcome.status != TurnStatus::Unverified && outcome.status != TurnStatus::Verified {
        // The Runtime embeds provider error text in final_answer on failure.
        // Transport returns only safe categorical reasons here.
        let reason = telemetry.lock().ok().and_then(|receipt| {
            receipt.details["failure_reason"].as_str().map(str::to_owned)
        });
        if let Some(reason) = reason {
            bail!(reason);
        }
        bail!("inference Runtime ended in status {:?}", outcome.status);
    }
    if requests != 1 || responses != 1 || ended != 1 || outcome.steps != 1 || outcome.aborted || outcome.budget_stopped {
        bail!("inference Runtime did not complete exactly one controlled model request");
    }
    let (answer, format) = parse_answer(&outcome.final_answer)?;
    evidence["answer_format"] = json!(format);
    if !answer.is_object() {
        bail!("model final_answer was not a JSON object");
    }
    Ok(answer)
}

/// Some chat models return a Markdown JSON fence despite the system prompt.
/// Remove only a complete outer fence, never attempt to guess missing data or
/// dispatch another model request.
fn parse_answer(content: &str) -> Result<(Value, &'static str)> {
    let content = content.trim().trim_start_matches('\u{feff}').trim();
    if let Ok(value) = serde_json::from_str(content) {
        return Ok((value, "json"));
    }
    if let Some((opening, body)) = content.split_once('\n') {
        if matches!(opening.trim().to_ascii_lowercase().as_str(), "```json" | "```") {
            if let Some(body) = body.trim_end().strip_suffix("```") {
                if let Ok(value) = serde_json::from_str(body.trim()) {
                    return Ok((value, "json_fence_removed"));
                }
            }
        }
    }
    bail!("model final_answer was not valid JSON")
}
