//! User-confirmed learning in a single authorized product session. The blind
//! CLI remains separate; its five reference comparisons and approval gates are
//! never used as a shortcut for these unscored, human-reviewed previews.
use super::{runner, skill, state, tables};
use crate::discovery::{Batch, Candidate, Sheet};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use state::{Run, Sample};
use std::{fs, path::{Path, PathBuf}, sync::atomic::{AtomicBool, Ordering}};

#[derive(Clone, Debug, Serialize)]
pub struct Preview {
    pub output: Value,
    pub version: usize,
    pub mode: String,
    pub summary: String,
    pub historical_regressions: usize,
}

struct Pending {
    batch_id: String,
    sample: Sample,
    preview: Preview,
    directory: PathBuf,
    seal: Value,
}

pub struct Pilot {
    run: Run,
    candidate_id: Option<String>,
    accepted_batches: Vec<String>,
    pending: Option<Pending>,
    unusable: bool,
}

impl Pilot {
    /// The caller owns this empty temporary directory and its lifetime. All
    /// model and execution work lives in newly created subdirectories.
    pub fn new(work: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            run: Run::create(work.as_ref())?,
            candidate_id: None,
            accepted_batches: Vec::new(),
            pending: None,
            unusable: false,
        })
    }

    /// Return a sealed preview. No pending skill or sample becomes active
    /// until the business owner accepts this particular preview.
    pub async fn prepare(&mut self, candidate: &Candidate, batch: &Batch) -> Result<Preview> {
        let cancelled = AtomicBool::new(false);
        self.prepare_cancellable(candidate, batch, &cancelled).await
    }

    /// When the lease is revoked, set the flag and await this operation so
    /// the already-started native job can finish its own cleanup.
    pub async fn prepare_cancellable(
        &mut self, candidate: &Candidate, batch: &Batch, cancelled: &AtomicBool,
    ) -> Result<Preview> {
        check_authorization(cancelled)?;
        ensure!(!self.unusable, "本次学习会话的证据保存异常，请结束本次授权后重启学习");
        ensure!(self.pending.is_none(), "请先确认或拒绝当前预览");
        let (input, manifest) = input_snapshot(batch)?;
        ensure!(!batch.id.trim().is_empty(), "批次标识为空");
        self.bind(candidate)?;
        ensure!(!self.accepted_batches.contains(&batch.id), "此批次已作为历史样例确认");

        if self.run.state.probe.is_none() {
            let work = self.run.work("online-probe")?;
            let evidence = runner::probe(&work).await.context("原生隔离环境验证失败，已停止执行")?;
            ensure!(evidence["status"] == "passed", "原生隔离环境验证未通过");
            self.run.state.probe = Some(json!({"result": evidence}));
            self.run.save()?;
        }

        check_authorization(cancelled)?;
        let initial = self.run.state.active.is_none();
        let (previous, prior_attempts) = if initial {
            let (skill, _, attempts) = skill::generate_online(&self.run, skill::Generation {
                purpose: "initial-learning",
                samples: &self.run.state.history,
                previous: None,
                novel: None,
                change: &json!({"initial_learning": "Infer the general transformation only from the two completed historical examples."}),
            }, 2, cancelled).await.map_err(describe_generation_error)?;
            (skill, attempts)
        } else {
            (self.run.active_skill()?.clone(), 0)
        };

        check_authorization(cancelled)?;
        // The old script is never executed against an unknown structure. The
        // runner's validate/verify functions are also executed on every batch.
        let attempt = match skill::check_contract(&previous, &input) {
            Ok(()) => match skill::execute_online(&self.run, &previous.script, &input, &previous.output_schema, "online-preview").await? {
                skill::Attempt::Passed(execution) => Ok(execution),
                skill::Attempt::Rejected(error) => Err(script_change(&error)),
            },
            Err(error) => Err(json!({"kind": "contract-mismatch", "reason": error.to_string()})),
        };
        check_authorization(cancelled)?;
        let (selected, execution, repaired) = match attempt {
            Ok(execution) => (previous, execution, false),
            Err(change) => {
                // A positive contract or script rejection is the only reason
                // to invoke the model again. No native failure is repaired.
                self.run.record("online-reuse-blocked", &change)?;
                ensure!(prior_attempts < 2, "本次训练已使用一次修复机会，本批试做仍被拦截。{}", change);
                let (candidate, novel, _) = skill::generate_online(&self.run, skill::Generation {
                    purpose: "reuse-adaptation",
                    samples: &self.run.state.history,
                    previous: Some(&previous),
                    novel: Some(&input),
                    change: &change,
                }, 1, cancelled).await.map_err(describe_generation_error)?;
                (candidate, novel.context("修复程序没有产生本批次的合格结果")?, true)
            }
        };

        check_authorization(cancelled)?;
        let directory = self.run.work("online-sealed-preview")?;
        let seal = tables::seal(&directory, &execution.output)?;
        let version = selected.version;
        let historical_regressions = if initial || repaired { selected.regressions.len() } else { 0 };
        let mode = if initial { "trial" } else if repaired { "repair" } else { "reuse" };
        let summary = if repaired {
            format!("原有契约或业务校验拦截本批。已生成兼容程序，完整回放 {historical_regressions} 份已确认样例并试做本批，等待人工确认。")
        } else if initial {
            format!("已从两份完成样例学习程序，逐项核对 {historical_regressions} 份历史成品并通过本批隔离试做，等待人工确认。")
        } else {
            "已通过输入契约、脚本业务校验和输出验证，等待人工确认。".to_owned()
        };

        if initial || repaired {
            if let Err(error) = self.run.register_skill(selected) {
                self.unusable = true;
                return Err(error).context("候选技能留证失败");
            }
        }
        let preview = Preview { output: execution.output, version, mode: mode.to_owned(), summary, historical_regressions };
        let sample = Sample {
            label: format!("confirmed-{:02}", self.run.state.history.len() + 1),
            input,
            manifest: json!({"input": manifest, "confirmed_output_sha256": seal["sha256"], "skill_version": version}),
            report: preview.output.clone(),
        };
        self.run.record("online-preview", &json!({
            "batch": batch.id, "version": version,
            "mode": mode, "seal": seal, "execution": execution.evidence,
            "directory": directory, "awaiting_user": true,
        }))?;
        check_authorization(cancelled)?;
        self.pending = Some(Pending { batch_id: batch.id.clone(), sample, preview: preview.clone(), directory, seal });
        Ok(preview)
    }

    /// Confirm the exact prepared preview. All later repairs must reproduce
    /// the two historical examples and every user-confirmed preview.
    pub fn accept(&mut self) -> Result<()> {
        let pending = self.pending.as_ref().context("没有等待人工确认的预览")?;
        ensure!(!self.unusable, "本次学习会话的证据状态异常");
        ensure!(tables::verify_seal(&pending.directory)? == pending.seal, "预览成品或封印已变化，请重新试做");
        self.run.skill(pending.preview.version)?;
        if pending.preview.mode == "reuse" {
            ensure!(self.run.state.active == Some(pending.preview.version), "复用版本不再是已批准版本");
            // Authorized automatic delivery is useful execution evidence, but
            // it is not a new independent training target. Only initial and
            // repair previews reviewed by the user extend the ground truth.
            self.run.record("online-reuse-confirmed", &json!({
                "at": state::now(), "batch": pending.batch_id,
                "version": pending.preview.version, "seal": pending.seal,
            }))?;
            self.accepted_batches.push(pending.batch_id.clone());
            self.pending = None;
            return Ok(());
        }
        let mut sample = pending.sample.clone();
        sample.manifest["confirmed_at"] = json!(state::now());
        let old_active = self.run.state.active;
        let old_approved = self.run.state.approved;
        self.run.state.history.push(sample);
        self.run.state.active = Some(pending.preview.version);
        self.run.state.approved = true;
        if let Err(error) = self.run.save() {
            self.run.state.history.pop();
            self.run.state.active = old_active;
            self.run.state.approved = old_approved;
            return Err(error).context("人工确认的技能保存失败");
        }
        self.accepted_batches.push(pending.batch_id.clone());
        self.pending = None;
        Ok(())
    }

    pub fn reject(&mut self) -> Result<()> {
        let pending = self.pending.as_ref().context("没有等待人工确认的预览")?;
        self.run.record("online-rejected", &json!({
            "at": state::now(), "batch": pending.batch_id,
            "rejected_version": pending.preview.version,
            "active_version": self.run.state.active, "seal": pending.seal,
        }))?;
        self.pending = None;
        Ok(())
    }

    fn bind(&mut self, candidate: &Candidate) -> Result<()> {
        if let Some(id) = &self.candidate_id {
            ensure!(id == &candidate.id, "发现目标已变化，请重新授权学习目标");
            return Ok(());
        }
        ensure!(!candidate.id.trim().is_empty(), "发现目标标识为空");
        ensure!(candidate.examples.len() == 2, "需要两份已完成的多源历史样例");
        let mut samples = Vec::new();
        let mut ids = Vec::new();
        for (index, example) in candidate.examples.iter().enumerate() {
            let (input, manifest) = input_snapshot(&example.batch)?;
            verify_sheet(&example.output)?;
            ensure!(!example.batch.id.trim().is_empty() && !ids.contains(&example.batch.id), "历史样例的批次标识重复或为空");
            ensure!(example.batch.files.iter().all(|file| file.path != example.output.path), "历史成品不能同时作为输入");
            samples.push(Sample {
                label: format!("H{:02}", index + 1), input,
                manifest: json!({"input": manifest, "report_sha256": example.output.sha256}),
                report: example.output.table.clone(),
            });
            ids.push(example.batch.id.clone());
        }
        ensure!(samples[0].report["columns"] == samples[1].report["columns"], "两份历史成品输出列不一致");
        self.run.state.history = samples;
        if let Err(error) = self.run.save() {
            self.unusable = true;
            return Err(error).context("历史样例留证失败");
        }
        self.accepted_batches = ids;
        self.candidate_id = Some(candidate.id.clone());
        Ok(())
    }

    /// Non-content receipts only. The authorized temporary directory retains
    /// detailed evidence until the service ends this session.
    pub fn diagnostics(&self) -> Value {
        let mut model_receipts = Vec::new();
        let mut native_receipts = Vec::new();
        if let Ok(entries) = self.run.root.join("calls").read_dir() {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|kind| kind.is_dir() && !kind.is_symlink()) {
                    continue;
                }
                if let Some(receipt) = read_receipt(&entry.path().join("usage.json")) {
                    let mut diagnostic = fields(&receipt, &["provider", "model", "status", "usage", "cost_usd", "cost_source", "elapsed_ms", "attempts"]);
                    if let Some(code @ ("timeout" | "cancelled" | "authorization" | "rate_limit" | "network" | "request_failed")) = receipt["failure_code"].as_str() {
                        diagnostic["failure_code"] = json!(code);
                    }
                    model_receipts.push(diagnostic);
                }
                if let Some(receipt) = read_receipt(&entry.path().join("evidence.json")) {
                    native_receipts.push(fields(&receipt, &["kind", "status", "stage", "code", "elapsed_ms", "program_sha256", "input_sha256", "output_sha256", "isolation", "worker_token", "contract", "checks"]));
                }
            }
        }
        let model_calls: u64 = model_receipts.iter().filter_map(|receipt| receipt["attempts"].as_u64()).sum();
        let model_elapsed_ms: u64 = model_receipts.iter().filter_map(|receipt| receipt["elapsed_ms"].as_u64()).sum();
        let native_elapsed_ms: u64 = native_receipts.iter().filter_map(|receipt| receipt["elapsed_ms"].as_u64()).sum();
        json!({
            "model_calls": model_calls, "model_receipts": model_receipts, "model_elapsed_ms": model_elapsed_ms,
            "native_runs": native_receipts.len(), "native_receipts": native_receipts, "native_elapsed_ms": native_elapsed_ms,
            "sandbox_probe": self.run.state.probe.is_some(),
            "active_version": self.run.state.active,
            "pending_version": self.pending.as_ref().map(|pending| pending.preview.version),
        })
    }
}

fn check_authorization(cancelled: &AtomicBool) -> Result<()> {
    ensure!(!cancelled.load(Ordering::Acquire), "学习授权已暂停或到期");
    Ok(())
}

fn verify_sheet(sheet: &Sheet) -> Result<()> {
    ensure!(sheet.sha256.len() == 64 && sheet.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()), "表格缺少有效的原始文件哈希");
    tables::validate_table(&sheet.table)
}

fn input_snapshot(batch: &Batch) -> Result<(Value, Value)> {
    ensure!(batch.files.len() >= 2, "批次缺少多源输入文件");
    let mut files = Map::new();
    let mut manifest = Vec::new();
    for sheet in &batch.files {
        verify_sheet(sheet)?;
        ensure!(files.insert(sheet.alias.clone(), sheet.table.clone()).is_none(), "输入别名重复");
        manifest.push(json!({"alias": sheet.alias, "sha256": sheet.sha256}));
    }
    let input = Value::Object(files);
    tables::contract(&input)?;
    Ok((input, json!(manifest)))
}

fn script_change(error: &Value) -> Value {
    // Internal evidence contains staging paths, hashes, and native receipts.
    // The model needs only the verified script failure and a concise reason.
    json!({
        "kind": "business-validation-rejected",
        "code": error["evidence"]["code"],
        "diagnostic": error["evidence"]["script_diagnostic"],
        "reason": error["reason"],
        "requirement": "Inspect the novel input against the validated examples. Correct the actual script logic or explicitly identify unresolved business rules."
    })
}

fn describe_generation_error(error: anyhow::Error) -> anyhow::Error {
    if let Some(question) = error.downcast_ref::<skill::PreSealQuestion>() {
        return anyhow::anyhow!("需要业务确认，已停止试做。{}。{}", question.answer["reason"], question.answer["question"]);
    }
    if let Some(unresolved) = error.downcast_ref::<skill::UnresolvedBusiness>() {
        return anyhow::anyhow!("业务规则证据不足，已停止试做。{}", unresolved.answer["reason"]);
    }
    error
}

fn read_receipt(path: &Path) -> Option<Value> {
    let path = tables::checked_path(path, false).ok()?;
    let metadata = path.metadata().ok()?;
    if metadata.len() > 256 * 1024 { return None; }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn fields(value: &Value, names: &[&str]) -> Value {
    Value::Object(names.iter().filter_map(|name| value.get(name).map(|value| ((*name).to_owned(), value.clone()))).collect())
}
