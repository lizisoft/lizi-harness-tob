//! Recovery of an already evidenced pre-seal business decision.
use super::state::{now, sha256, Day, Run};
use crate::tables;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) fn is_validation_rejection(blocked: &Value) -> bool {
    let error = &blocked["cause"]["error"];
    blocked["cause"]["kind"] == "business-validation-rejected"
        && error["evidence"]["status"] == "failed"
        && error["evidence"]["stage"] == "script"
        && error["evidence"]["code"] == "validate_failed"
        && error["work"].as_str().is_some()
}

pub(super) fn ensure_unsealed(run: &Run, day: &Day) -> Result<()> {
    ensure!(
        day.first.is_none() && day.comparison.is_none()
            && day.reference.is_none() && day.reference_path.is_none()
            && day.repaired.is_none() && day.repaired_comparison.is_none()
            && !day.validated && !day.answered_before_seal,
        "Pre-seal workflow requires absence of any result or scored reference"
    );
    let directory = tables::checked_path(&run.day_dir(&day.label), true)?;
    ensure!(directory.read_dir()?.next().is_none(), "Day evidence directory already contains a result or artifact");
    Ok(())
}

pub(super) fn await_question(
    run: &mut Run,
    label: &str,
    answer: &Value,
    model: &Value,
    initial_block: Value,
    legacy: Option<Value>,
) -> Result<()> {
    ensure!(!run.state.question_used, "One business question has already been used");
    let day = run.current_day(label)?;
    ensure_unsealed(run, day)?;
    ensure!(
        day.question.is_none() && day.confirmation.is_none() && day.analysis.is_none(),
        "A business question or analysis already exists for this day"
    );
    let question = if let Some(legacy) = &legacy {
        legacy["operator_question"].as_str()
    } else {
        answer["question"].as_str()
    }.filter(|question| !question.trim().is_empty()).context("No business question available")?;
    let day = run.current_day_mut(label)?;
    day.initial_block = Some(initial_block);
    day.analysis = Some(json!({
        "answer": answer, "model": model,
        "phase": "pre-seal",
        "reference_seen": false,
        "legacy_recovery": legacy
    }));
    day.question = Some(question.to_owned());
    run.state.question_used = true;
    Ok(())
}

/// Migrate only a legacy stopped trial for which the original immutable evidence
/// proves a rejected validation and one subsequently reviewed model decision.
pub(super) fn recover_question(root: &Path, label: &str, question: &str) -> Result<Value> {
    ensure!(!question.trim().is_empty(), "Supply the single question already presented by the operator");
    let mut run = Run::open(root)?;
    let expected_pending = format!("trial-{label}");
    ensure!(
        run.state.pending.as_deref() == Some(expected_pending.as_str()),
        "Recovery requires a legacy pending trial for this exact day"
    );
    let original_error = run.state.blocked.clone().context("No blocked trial to recover")?;
    ensure!(
        original_error.starts_with("Model could not safely determine business rules: "),
        "The legacy failure is not an unresolved model decision"
    );
    ensure!(!run.state.question_used, "A business question was already used");
    let day = run.current_day(label)?.clone();
    ensure_unsealed(&run, &day)?;
    ensure!(
        day.initial_block.is_none() && day.analysis.is_none() && day.scored_analysis.is_none()
            && day.question.is_none() && day.confirmation.is_none(),
        "Legacy recovery requires the original unanswered state"
    );
    let expected_label = format!("B{:02}", run.state.days.len());
    ensure!(label == expected_label, "Recovery day is out of sequence");

    let input_dir = run.external_path(&day.input_dir, true)?;
    let (input, manifest) = tables::load_inputs_with_manifest(&input_dir)?;
    ensure!(input == day.input && manifest == day.manifest, "Original trial input manifest no longer matches");
    let active = run.active_skill()?;
    let input_sha = sha256(&serde_json::to_vec(&input)?);
    let calls = tables::checked_path(&run.root.join("calls"), true)?;
    let (block_path, blocked) = unique_record(&calls, "reuse-blocked-", |value| {
        value["blocked_version"].as_u64() == Some(active.version as u64)
            && is_validation_rejection(value)
            && value["cause"]["error"]["evidence"]["input_sha256"] == input_sha
            && value["cause"]["error"]["evidence"]["program_sha256"] == active.script_sha256
    })?;
    let validation = &blocked["cause"]["error"];
    let validation_dir = tables::checked_path(
        Path::new(validation["work"].as_str().context("Missing rejected execution work directory")?), true,
    )?;
    ensure!(
        validation_dir.parent() == Some(calls.as_path())
            && validation_dir.file_name().and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("first-trial-")),
        "Rejected execution is not an original first-trial work directory"
    );
    let runner_evidence_path = validation_dir.join("evidence.json");
    ensure!(
        read_json(&runner_evidence_path)? == validation["evidence"],
        "Rejected execution evidence was modified"
    );

    let examples: Vec<Value> = run.verified_samples()?.iter().map(|sample| json!({
        "label": sample.label, "input": sample.input, "target": sample.report
    })).collect();
    let previous = json!({
        "version": active.version, "rules": active.rules,
        "script": active.script, "contracts": active.contracts
    });
    let (request_path, _) = unique_record(&calls, "reuse-adaptation-request-", |value| {
        value["task"] == "reuse-adaptation"
            && value["change"] == blocked
            && value["previous"] == previous
            && value["examples"] == json!(examples)
            && value["novel_input_without_target"] == input
            && value["output_columns"] == active.output_schema["columns"]
            && value["feedback_from_previous_attempt"].is_null()
    })?;
    let (response_path, response) = unique_record(&calls, "reuse-adaptation-response-", |value| {
        let answer = &value["answer"];
        answer["kind"] == "unresolved"
            && answer["reason"].as_str().is_some_and(|reason| !reason.trim().is_empty())
            && answer["question"].is_null()
            && answer["decision_count"].is_null()
            && format!("Model could not safely determine business rules: {}", answer["reason"]) == original_error
            && real_model_usage(&value["evidence"])
    })?;
    let (model_work, usage_path) = unique_usage(&calls, &response["evidence"])?;
    ensure!(
        modified(&runner_evidence_path)? <= modified(&block_path)?
            && modified(&block_path)? <= modified(&request_path)?
            && modified(&request_path)? <= modified(&usage_path)?
            && modified(&usage_path)? <= modified(&response_path)?,
        "Original rejection, request, real model usage, and response are not in causal order"
    );
    let model = json!({
        "request": request_path, "response": response_path,
        "call": {"work": model_work, "evidence": response["evidence"]}
    });
    let initial_block = json!({"record": block_path, "blocked": blocked});
    let transition = json!({
        "at": now(),
        "from_pending": run.state.pending,
        "from_blocked": original_error,
        "day": label,
        "operator_question": question.trim(),
        "model_reason": response["answer"]["reason"],
        "operator_single_decision_review": true,
        "reference_seen": false,
        "input_manifest_verified": true,
        "script_hash_verified": true,
        "previous_model_request": request_path,
        "previous_model_response": response_path,
        "previous_model_usage": usage_path,
        "previous_runner_evidence": runner_evidence_path
    });
    let recovery_record = run.record("recover-question", &transition)?;
    let legacy = json!({
        "record": recovery_record, "operator_question": question.trim(),
        "original_model_reason": response["answer"]["reason"]
    });
    await_question(&mut run, label, &response["answer"], &model, initial_block, Some(legacy))?;
    run.state.pending = None;
    run.state.blocked = None;
    run.save()?;
    Ok(json!({
        "status": "awaiting-answer", "day": label, "question": question.trim(),
        "reason": response["answer"]["reason"], "recovered": true,
        "first_sealed": false, "reference_seen": false,
        "recovery_record": recovery_record
    }))
}

fn real_model_usage(evidence: &Value) -> bool {
    evidence["status"] == "completed"
        && evidence["purpose"] == "reuse-adaptation"
        && ["provider", "model", "session_id"].iter().all(|key| {
            evidence[*key].as_str().is_some_and(|text| !text.trim().is_empty())
        })
        && evidence["elapsed_ms"].as_u64().is_some_and(|value| value > 0)
        && evidence["usage"]["output_tokens"].as_u64().is_some_and(|value| value > 0)
        && evidence["usage"]["input_tokens"].as_u64().is_some_and(|value| value > 0)
}

fn unique_record(
    calls: &Path,
    prefix: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Result<(PathBuf, Value)> {
    let mut matching = Vec::new();
    for entry in calls.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) && name.ends_with(".json") {
            let value = read_json(&entry.path())?;
            if predicate(&value) {
                matching.push((entry.path(), value));
            }
        }
    }
    ensure!(matching.len() == 1, "Expected exactly one provably matching {prefix} record");
    Ok(matching.pop().expect("one matching record"))
}

fn unique_usage(calls: &Path, expected: &Value) -> Result<(PathBuf, PathBuf)> {
    let mut matching = Vec::new();
    for entry in calls.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !entry.file_type()?.is_dir() || !name.starts_with("reuse-adaptation-") {
            continue;
        }
        let dir = tables::checked_path(&entry.path(), true)?;
        let usage = dir.join("usage.json");
        if usage.exists() && read_json(&usage)? == *expected {
            matching.push((dir, usage));
        }
    }
    ensure!(matching.len() == 1, "Expected exactly one matching authentic model usage record");
    Ok(matching.pop().expect("one matching usage record"))
}

fn read_json(path: &Path) -> Result<Value> {
    let path = tables::checked_path(path, false)?;
    ensure!(path.metadata()?.len() <= 16 * 1024 * 1024, "Recovery evidence exceeds byte limit");
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn modified(path: &Path) -> Result<SystemTime> {
    Ok(path.metadata()?.modified()?)
}
