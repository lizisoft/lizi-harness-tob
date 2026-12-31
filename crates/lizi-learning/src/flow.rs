//! Commands for isolated learning, first attempts, scoring and verified reuse.
mod skill;
mod state;
mod recovery;
mod online;

pub use online::{Pilot, Preview};

use crate::{runner, tables};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use skill::{Attempt, Execution, Generation};
use state::{now, read_latest, Day, Produced, Run, Sample};
use std::fs;
use std::path::Path;
use uuid::Uuid;

const BLIND_DAYS: usize = 5;

const ANALYZE: &str = r#"
Analyze only the already sealed and scored current attempt against the now available
reference. The preceding samples are validated evidence. Review the exact differences
and the program that produced the first attempt.
Classify the root cause:
- implementation_error: the correct business rule is already established by validated
  evidence and the script failed to apply it. Explain the evidence and required change.
- question: exactly one actual business decision remains underdetermined by the examples.
  Ask a single concise, concrete question to the business owner in Chinese. Explain why
  its alternatives differ using the evidence and identify the affected actual output.
  Do not answer your own question or assume the owner's decision.
- unresolved: safe correction requires missing source data or several unresolved decisions.
Return only a JSON object with kind, reason, and (for question) question.
Never call an implementation defect a business question merely because output differs.
"#;

pub async fn probe(root: &Path) -> Result<Value> {
    let mut run = Run::create(root)?;
    run.begin("probe")?;
    let outcome = probe_inner(&mut run).await;
    run.finish(outcome)
}

async fn probe_inner(run: &mut Run) -> Result<Value> {
    let work = run.work("probe")?;
    let evidence = runner::probe(&work).await?;
    ensure!(
        evidence.get("status").and_then(Value::as_str) == Some("passed"),
        "Native sandbox probe returned no passing status"
    );
    run.state.probe = Some(json!({"work": work, "result": evidence}));
    Ok(json!({"status": "passed", "probe": run.state.probe}))
}

pub async fn train(root: &Path, history: &Path) -> Result<Value> {
    let mut run = Run::open(root)?;
    run.available()?;
    ensure!(run.state.probe.is_some(), "A successful native sandbox probe is required");
    ensure!(run.state.history.is_empty() && run.state.versions.is_empty(), "Training already started");
    let history = run.external_path(history, true)?;
    run.begin("train")?;
    let outcome = train_inner(&mut run, &history).await;
    run.finish(outcome)
}

async fn train_inner(run: &mut Run, history: &Path) -> Result<Value> {
    let mut samples = Vec::new();
    for label in ["H01", "H02"] {
        let day = history.join(label);
        let input_dir = run.external_path(&day.join("input"), true)?;
        let report_path = run.external_path(&day.join("report.csv"), false)?;
        ensure!(!report_path.starts_with(&input_dir), "History report must be separate from its inputs");
        let (input, input_manifest) = tables::load_inputs_with_manifest(&input_dir)?;
        let (report, report_manifest) = tables::load_report_with_manifest(&report_path)?;
        samples.push(Sample {
            label: label.to_owned(),
            input,
            manifest: json!({"input": input_manifest, "report": report_manifest}),
            report,
        });
    }
    ensure!(
        samples[0].report["columns"] == samples[1].report["columns"],
        "Historical target schemas differ; the task requires a stable output contract"
    );
    run.state.history = samples.clone();
    run.save()?;
    let context = json!({"initial_learning": "Infer rules using only H01 and H02"});
    let (skill, _) = skill::generate(
        run,
        Generation {
            purpose: "initial-learning",
            samples: &samples,
            previous: None,
            novel: None,
            change: &context,
        },
    ).await?;
    let version = skill.version;
    run.register_skill(skill)?;
    run.state.active = Some(version);
    Ok(json!({"status": "trained", "version": version, "approved": false, "historical_regressions": 2}))
}

pub async fn trial(root: &Path, label: &str, input_dir: &Path) -> Result<Value> {
    let mut run = Run::open(root)?;
    run.available()?;
    run.active_skill()?;
    let completed = run.state.days.len();
    ensure!(completed < BLIND_DAYS, "All five first trials already exist");
    let expected = format!("B{:02}", completed + 1);
    ensure!(label == expected, "Expected day {expected}; days must be evaluated sequentially");
    if let Some(previous) = run.state.days.last() {
        ensure!(previous.validated, "Previous day {} requires comparison or resolution", previous.label);
    }
    let input_dir = run.external_path(input_dir, true)?;
    run.begin(&format!("trial-{label}"))?;
    let outcome = trial_inner(&mut run, label, &input_dir).await;
    run.finish(outcome)
}

async fn trial_inner(run: &mut Run, label: &str, input_dir: &Path) -> Result<Value> {
    let (input, manifest) = tables::load_inputs_with_manifest(input_dir)?;
    let day_dir = run.day_dir(label);
    fs::create_dir(&day_dir)?;
    run.state.days.push(Day {
        label: label.to_owned(),
        input_dir: input_dir.to_owned(),
        input: input.clone(),
        manifest,
        first: None,
        initial_block: None,
        answered_before_seal: false,
        comparison: None,
        reference_path: None,
        reference: None,
        analysis: None,
        scored_analysis: None,
        question: None,
        confirmation: None,
        repaired: None,
        repaired_comparison: None,
        validated: false,
    });
    run.save()?;
    let previous = run.active_skill()?.clone();
    let attempt = match skill::check_contract(&previous, &input) {
        Ok(()) => match skill::execute(
            run, &previous.script, &input, &previous.output_schema, "first-trial",
        ).await? {
            Attempt::Passed(execution) => Ok((previous.version, execution, Value::Null)),
            Attempt::Rejected(error) => {
                adapt(run, &previous, &input, Some(label), json!({
                    "kind": "business-validation-rejected",
                    "error": error
                })).await
            }
        },
        Err(error) => {
            // Never run an existing program against an unrecognized input contract.
            adapt(run, &previous, &input, Some(label), json!({
                "kind": "contract-mismatch",
                "error": error.to_string()
            })).await
        }
    };
    let (version, execution, adaptation) = match attempt {
        Ok(result) => result,
        Err(error) if error.downcast_ref::<AwaitingPreSeal>().is_some() => {
            let day = run.current_day(label)?;
            return Ok(json!({
                "status": "awaiting-answer", "day": label, "question": day.question,
                "reason": day.analysis.as_ref().and_then(|a| a.get("answer"))
                    .and_then(|answer| answer.get("reason")),
                "initial_block": day.initial_block, "first_sealed": false,
                "reference_seen": false
            }));
        }
        Err(error) => return Err(error),
    };
    let seal = tables::seal(&day_dir, &execution.output)?;
    let produced = Produced {
        version,
        output: execution.output,
        seal: seal.clone(),
        evidence: json!({"execution": execution.evidence, "adaptation": adaptation}),
    };
    run.current_day_mut(label)?.first = Some(produced);
    run.save()?;
    Ok(json!({
        "status": "first-sealed", "day": label, "version": version,
        "approved": run.state.approved,
        "result": day_dir.join("result.csv"), "seal": seal,
        "adaptation": adaptation
    }))
}

async fn adapt(
    run: &mut Run,
    previous: &state::Skill,
    input: &Value,
    label: Option<&str>,
    cause: Value,
) -> Result<(usize, Execution, Value)> {
    let blocked = json!({"blocked_version": previous.version, "cause": cause, "at": now()});
    let blocked_path = run.record("reuse-blocked", &blocked)?;
    let initial_block = json!({"record": blocked_path, "blocked": blocked});
    if let Some(label) = label {
        run.current_day_mut(label)?.initial_block = Some(initial_block.clone());
        run.save()?;
    }
    let samples = run.verified_samples()?;
    let result = skill::generate(
        run,
        Generation {
            purpose: "reuse-adaptation",
            samples: &samples,
            previous: Some(previous),
            novel: Some(input),
            change: &blocked,
        },
    ).await;
    let (candidate, execution) = match result {
        Ok(result) => result,
        Err(error) => {
            if let (Some(label), Some(question)) = (label, error.downcast_ref::<skill::PreSealQuestion>()) {
                ensure!(
                    recovery::is_validation_rejection(&blocked),
                    "A pre-seal business question requires a positively identified validation rejection"
                );
                recovery::await_question(run, label, &question.answer, &question.model, initial_block, None)?;
                return Err(AwaitingPreSeal.into());
            }
            if label.is_none()
                && (blocked["cause"]["kind"] == "contract-mismatch"
                    || recovery::is_validation_rejection(&blocked))
            {
                if let Some(unresolved) = error.downcast_ref::<skill::UnresolvedBusiness>() {
                    if unresolved.model["call"]["evidence"]["status"] == "completed" {
                        return Err(ReuseRejected {
                            reason: error.to_string(),
                            details: json!({
                                "kind": "unresolved-business-rule",
                                "initial_block": initial_block,
                                "answer": unresolved.answer,
                                "model": unresolved.model
                            }),
                        }.into());
                    }
                }
            }
            return Err(error);
        }
    };
    let execution = execution.context("Adaptation has no execution for the new input")?;
    let version = candidate.version;
    let regressed = candidate.regressions.len();
    run.register_skill(candidate)?;
    Ok((version, execution, json!({
        "blocked": blocked_path, "from_version": previous.version,
        "candidate_version": version,
        "validated_regressions": regressed,
        "reference_seen": false
    })))
}

#[derive(Debug)]
struct AwaitingPreSeal;

impl std::fmt::Display for AwaitingPreSeal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Awaiting business-owner confirmation before first seal")
    }
}

impl std::error::Error for AwaitingPreSeal {}

pub async fn compare(root: &Path, label: &str, reference: &Path) -> Result<Value> {
    let mut run = Run::open(root)?;
    run.available()?;
    let day = run.current_day(label)?;
    ensure!(day.first.is_some(), "First trial is not sealed");
    ensure!(day.comparison.is_none(), "First trial was already scored");
    // Verify the sealed first attempt before reading any reference data.
    verify_first(&run, day)?;
    let reference = run.external_path(reference, false)?;
    ensure!(!reference.starts_with(&day.input_dir), "Reference must be physically outside the input directory");
    run.begin(&format!("compare-{label}"))?;
    let outcome = compare_inner(&mut run, label, &reference).await;
    run.finish(outcome)
}

async fn compare_inner(run: &mut Run, label: &str, reference_path: &Path) -> Result<Value> {
    let result = tables::compare_sealed(&run.day_dir(label), reference_path)?;
    verify_first(run, run.current_day(label)?)?;
    let reference_sha = required_string(&result["reference"], "sha256")?;
    let reference = scored_reference(reference_path, reference_sha)?;
    let equal = result.get("equal").and_then(Value::as_bool).context("Scoring produced no equality result")?;
    {
        let day = run.current_day_mut(label)?;
        day.comparison = Some(result.clone());
        day.reference_path = Some(reference_path.to_owned());
        day.reference = Some(reference);
    }
    run.save()?;
    if equal {
        let version = run.current_day(label)?.first.as_ref().context("No sealed first result")?.version;
        validate_day(run, label, version)?;
        if run.current_day(label)?.answered_before_seal {
            run.state.approved = true;
        }
        return Ok(json!({"status": "validated", "day": label, "version": version, "comparison": result}));
    }
    analyze_difference(run, label).await
}

async fn analyze_difference(run: &mut Run, label: &str) -> Result<Value> {
    let day = run.current_day(label)?.clone();
    let first = day.first.as_ref().context("Missing first result")?;
    let version = run.skill(first.version)?;
    let examples: Vec<Value> = run.verified_samples()?.iter().map(|sample| json!({
        "label": sample.label, "input": sample.input, "target": sample.report
    })).collect();
    let prompt = json!({
        "instructions": ANALYZE,
        "validated_examples": examples,
        "current": {
            "label": day.label, "input": day.input, "sealed_actual": first.output,
            "reference": day.reference, "comparison": day.comparison
        },
        "program": {"version": version.version, "rules": version.rules, "script": version.script},
        "one_question_already_used": run.state.question_used
    });
    let (analysis, evidence) = skill::ask(run, "difference-analysis", &prompt).await?;
    let kind = required_string(&analysis, "kind")?.to_owned();
    required_string(&analysis, "reason")?;
    let recorded_analysis = json!({"answer": analysis, "model": evidence});
    let current = run.current_day_mut(label)?;
    if current.answered_before_seal {
        current.scored_analysis = Some(recorded_analysis);
    } else {
        current.analysis = Some(recorded_analysis);
    }
    run.save()?;
    match kind.as_str() {
        "question" => {
            ensure!(!run.state.question_used, "A second unresolved business decision requires manual review");
            let question = required_string(&analysis, "question")?.to_owned();
            run.state.question_used = true;
            run.current_day_mut(label)?.question = Some(question.clone());
            Ok(json!({
                "status": "awaiting-answer", "day": label, "question": question,
                "reason": analysis["reason"], "comparison": day.comparison
            }))
        }
        "implementation_error" => repair_scored_day(run, label).await,
        "unresolved" => bail!("Business rules cannot safely be confirmed: {}", analysis["reason"]),
        _ => bail!("Model returned unrecognized difference analysis kind {kind}"),
    }
}

pub async fn answer(root: &Path, label: &str, answer: &str) -> Result<Value> {
    let mut run = Run::open(root)?;
    run.available()?;
    ensure!(!answer.trim().is_empty(), "Business owner confirmation cannot be empty");
    let day = run.current_day(label)?;
    ensure!(day.question.is_some() && day.confirmation.is_none(), "No unanswered business question for this day");
    ensure!(!day.validated, "Day already validated");
    run.begin(&format!("answer-{label}"))?;
    run.current_day_mut(label)?.confirmation = Some(answer.trim().to_owned());
    run.save()?;
    let outcome = if run.current_day(label)?.first.is_none() {
        repair_unsealed_day(&mut run, label).await
    } else {
        repair_scored_day(&mut run, label).await
    };
    run.finish(outcome)
}

pub fn recover_question(root: &Path, label: &str, question: &str) -> Result<Value> {
    recovery::recover_question(root, label, question)
}

async fn repair_unsealed_day(run: &mut Run, label: &str) -> Result<Value> {
    let day = run.current_day(label)?.clone();
    recovery::ensure_unsealed(run, &day)?;
    ensure!(day.initial_block.is_some() && day.question.is_some(), "Missing pre-seal question evidence");
    let owner_confirmation = day.confirmation.as_ref().context("Missing business-owner confirmation")?;
    let previous = run.active_skill()?.clone();
    let (actual_input, actual_manifest) = tables::load_inputs_with_manifest(&day.input_dir)?;
    ensure!(
        actual_input == day.input && actual_manifest == day.manifest,
        "Original trial input or manifest changed before answer"
    );
    let samples = run.verified_samples()?;
    let change = json!({
        "initial_validation_rejection": day.initial_block,
        "model_analysis": day.analysis,
        "question_to_owner": day.question,
        "owner_confirmation": owner_confirmation,
        "requirement": "Resolve only the confirmed rule, keep all prior examples and never invent a target for the novel input."
    });
    let (candidate, execution) = skill::generate(
        run,
        Generation {
            purpose: "pre-seal-confirmation",
            samples: &samples,
            previous: Some(&previous),
            novel: Some(&day.input),
            change: &change,
        },
    ).await?;
    let version = candidate.version;
    let execution = execution.context("Confirmed program did not execute novel input")?;
    let regressed = candidate.regressions.len();
    run.register_skill(candidate)?;
    let day_dir = run.day_dir(label);
    let seal = tables::seal(&day_dir, &execution.output)?;
    let day = run.current_day_mut(label)?;
    day.answered_before_seal = true;
    day.first = Some(Produced {
        version,
        output: execution.output,
        seal: seal.clone(),
        evidence: json!({
            "execution": execution.evidence, "after_answer": true,
            "initial_block": day.initial_block, "historical_regressions": regressed,
            "reference_seen": false
        }),
    });
    Ok(json!({
        "status": "first-sealed-after-answer", "day": label, "version": version,
        "first_execution_success": false,
        "result": day_dir.join("result.csv"), "seal": seal, "reference_seen": false
    }))
}

async fn repair_scored_day(run: &mut Run, label: &str) -> Result<Value> {
    let day = run.current_day(label)?.clone();
    let original = day.first.as_ref().context("Missing sealed first trial")?;
    let comparison = day.comparison.as_ref().context("First trial has not been scored")?;
    let reference = day.reference.clone().context("Missing scored reference")?;
    let reference_path = day.reference_path.as_ref().context("Missing reference provenance")?;
    let reference_sha = required_string(&comparison["reference"], "sha256")?;
    ensure!(
        scored_reference(reference_path, reference_sha)? == reference,
        "Scored reference changed after comparison"
    );
    verify_first(run, &day)?;
    let previous = run.skill(original.version)?.clone();
    let mut samples = run.verified_samples()?;
    samples.push(Sample {
        label: label.to_owned(),
        input: day.input.clone(),
        manifest: day.manifest.clone(),
        report: reference.clone(),
    });
    let change = json!({
        "analysis": day.analysis,
        "scored_analysis": day.scored_analysis,
        "question_to_owner": day.question,
        "owner_confirmation": day.confirmation,
        "first_trial_comparison": comparison,
        "first_trial_output": original.output
    });
    let (candidate, _) = skill::generate(
        run,
        Generation {
            purpose: "scored-day-correction",
            samples: &samples,
            previous: Some(&previous),
            novel: None,
            change: &change,
        },
    ).await?;
    let version = candidate.version;
    let execution = match skill::execute(
        run, &candidate.script, &day.input, &reference, "corrected-trial",
    ).await? {
        Attempt::Passed(execution) => execution,
        Attempt::Rejected(error) => {
            run.record("corrected-trial-rejected", &error)?;
            bail!("Corrected program was rejected on re-execution");
        }
    };
    run.register_skill(candidate)?;
    let repaired_dir = run.day_dir(label).join("repaired");
    fs::create_dir(&repaired_dir)?;
    let seal = tables::seal(&repaired_dir, &execution.output)?;
    run.current_day_mut(label)?.repaired = Some(Produced {
        version, output: execution.output, seal,
        evidence: execution.evidence,
    });
    run.save()?;
    let repaired_comparison = tables::compare_sealed(&repaired_dir, reference_path)?;
    verify_first(run, run.current_day(label)?)?;
    ensure!(
        required_string(&repaired_comparison["reference"], "sha256")? == reference_sha,
        "Reference changed before corrected-trial scoring"
    );
    run.current_day_mut(label)?.repaired_comparison = Some(repaired_comparison.clone());
    run.save()?;
    ensure!(
        repaired_comparison.get("equal").and_then(Value::as_bool) == Some(true),
        "Corrected trial failed independent scoring"
    );
    validate_day(run, label, version)?;
    if day.confirmation.is_some() {
        run.state.approved = true;
    }
    Ok(json!({
        "status": "validated-after-repair", "day": label, "version": version,
        "approved": run.state.approved, "first_comparison": comparison,
        "repaired_comparison": repaired_comparison,
        "repaired_result": repaired_dir.join("result.csv")
    }))
}

fn validate_day(run: &mut Run, label: &str, version: usize) -> Result<()> {
    run.skill(version)?;
    run.current_day_mut(label)?.validated = true;
    run.state.active = Some(version);
    run.save()
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value.get(key).and_then(Value::as_str).filter(|text| !text.trim().is_empty())
        .with_context(|| format!("Missing required string {key}"))
}

fn scored_reference(path: &Path, expected_hash: &str) -> Result<Value> {
    let (table, manifest) = tables::load_report_with_manifest(path)?;
    ensure!(required_string(&manifest, "sha256")? == expected_hash, "Scored reference was modified");
    Ok(table)
}

fn verify_first(run: &Run, day: &Day) -> Result<()> {
    let first = day.first.as_ref().context("Missing first-trial evidence")?;
    let actual = tables::verify_seal(&run.day_dir(&day.label))?;
    ensure!(actual == first.seal, "First trial no longer matches its recorded seal");
    run.skill(first.version)?;
    Ok(())
}

pub fn approve(root: &Path) -> Result<Value> {
    let mut run = Run::open(root)?;
    run.available()?;
    ensure!(!run.state.approved, "Learned skill is already approved");
    ensure!(
        run.state.days.last().is_some_and(|day| day.validated),
        "Approval requires a validated trial and any outstanding business question resolved"
    );
    run.state.approved = true;
    let version = run.active_skill()?.version;
    run.record("approval", &json!({"at": now(), "version": version, "source": "explicit operator command"}))?;
    run.save()?;
    Ok(json!({"status": "approved", "version": version}))
}

/// Apply a previously approved skill to new input without reading a target file.
/// An adapted candidate is isolated and retained pending further independent scoring.
pub async fn reuse(root: &Path, input_dir: &Path) -> Result<Value> {
    let mut run = Run::open(root)?;
    run.available()?;
    ensure!(
        run.state.approved && run.state.days.len() == BLIND_DAYS
            && run.state.days.iter().all(|day| day.validated),
        "Reuse requires an approved skill and five completed blind evaluations"
    );
    let approved_version = run.active_skill()?.version;
    let version_count = run.state.versions.len();
    let input_dir = run.external_path(input_dir, true)?;
    run.begin("reuse")?;
    let reuse_dir = run.root.join("reuses").join(Uuid::new_v4().to_string());
    if let Err(error) = fs::create_dir(&reuse_dir) {
        return run.finish(Err(error.into()));
    }
    let outcome = reuse_inner(&mut run, &input_dir, &reuse_dir).await;
    match outcome {
        Err(error) if error.downcast_ref::<ReuseRejected>().is_some() => {
            let rejection = error.downcast_ref::<ReuseRejected>().expect("checked type");
            run.finish_rejected_reuse(
                &reuse_dir, &input_dir, approved_version, version_count,
                &rejection.reason, &rejection.details,
            )?;
            Err(error)
        }
        outcome => run.finish(outcome),
    }
}

#[derive(Debug)]
struct ReuseRejected {
    reason: String,
    details: Value,
}

impl std::fmt::Display for ReuseRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for ReuseRejected {}

async fn reuse_inner(run: &mut Run, input_dir: &Path, reuse_dir: &Path) -> Result<Value> {
    // No artifact or program operation has started during this read-only stage.
    let (input, manifest) = tables::load_inputs_with_manifest(input_dir).map_err(|error| ReuseRejected {
        reason: format!("Invalid reuse input: {error}"),
        details: json!({"kind": "input-read-rejected", "error": error.to_string()}),
    })?;
    state::write_new_json(&reuse_dir.join("input.json"), &json!({
        "input": input, "manifest": manifest
    }))?;
    let previous = run.active_skill()?.clone();
    let (version, execution, adaptation) = match skill::check_contract(&previous, &input) {
        Ok(()) => match skill::execute(
            run, &previous.script, &input, &previous.output_schema, "approved-reuse",
        ).await? {
            Attempt::Passed(execution) => (previous.version, execution, Value::Null),
            Attempt::Rejected(error) => {
                adapt(run, &previous, &input, None, json!({
                    "kind": "business-validation-rejected",
                    "error": error
                })).await?
            }
        },
        Err(error) => adapt(run, &previous, &input, None, json!({
            "kind": "contract-mismatch", "error": error.to_string()
        })).await?
    };
    let seal = tables::seal(reuse_dir, &execution.output)?;
    let status = if adaptation.is_null() {"reused-approved"} else {"candidate-needs-scoring"};
    let result = json!({
        "status": status, "version": version, "active_version": previous.version,
        "result": reuse_dir.join("result.csv"), "seal": seal,
        "execution": execution.evidence, "adaptation": adaptation,
        "independent_reference_scoring": false
    });
    state::write_new_json(&reuse_dir.join("reuse.json"), &result)?;
    run.state.reuses.push(result.clone());
    Ok(result)
}

pub fn status(root: &Path) -> Result<Value> {
    let (state, generation) = read_latest(root)?;
    let days: Vec<Value> = state.days.iter().map(|day| json!({
        "day": day.label,
        "first_sealed": day.first.is_some(),
        "initial_blocked": day.initial_block.is_some(),
        "answered_before_seal": day.answered_before_seal,
        "first_version": day.first.as_ref().map(|first| first.version),
        "first_equal": day.comparison.as_ref().and_then(|value| value.get("equal")),
        "repaired_version": day.repaired.as_ref().map(|repaired| repaired.version),
        "repaired_equal": day.repaired_comparison.as_ref().and_then(|value| value.get("equal")),
        "question": day.question,
        "confirmed": day.confirmation.is_some(),
        "awaiting_answer": day.question.is_some() && day.confirmation.is_none(),
        "validated": day.validated
    })).collect();
    let first_output_successes = state.days.iter().filter(|day| day.comparison.as_ref()
        .and_then(|value| value.get("equal")).and_then(Value::as_bool) == Some(true)).count();
    let first_successes = state.days.iter().filter(|day| day.initial_block.is_none()
        && day.comparison.as_ref().and_then(|value| value.get("equal")).and_then(Value::as_bool) == Some(true)).count();
    let compared_days = state.days.iter().filter(|day| day.comparison.is_some()).count();
    let validated_days = state.days.iter().filter(|day| day.validated).count();
    let first_success_rate = (compared_days > 0).then(|| first_successes as f64 / compared_days as f64);
    Ok(json!({
        "generation": generation, "probe": state.probe,
        "historical_samples": state.history.len(), "versions": state.versions.len(),
        "active_version": state.active, "approved": state.approved,
        "question_used": state.question_used, "days": days,
        "reuse_attempts": state.reuses.len(),
        "reuse_failed": state.reuses.iter().filter(|reuse| reuse["status"] == "rejected").count(),
        "first_successes": first_successes, "compared_days": compared_days,
        "first_output_successes": first_output_successes,
        "first_output_success_rate": (compared_days > 0).then(|| first_output_successes as f64 / compared_days as f64),
        "initially_blocked_days": state.days.iter().filter(|day| day.initial_block.is_some()).count(),
        "first_success_rate": first_success_rate, "validated_days": validated_days,
        "complete": validated_days == BLIND_DAYS && state.approved,
        "pending": state.pending, "blocked": state.blocked
    }))
}
