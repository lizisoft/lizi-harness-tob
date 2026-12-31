//! A project-scoped, expiring consent lease for the learning pilot.
use crate::{api_error, state::AppState};
use anyhow::{ensure, Result};
use axum::{extract::State, http::StatusCode, response::{IntoResponse, Response}, Json};
use lizi_learning::{
    discovery::{Batch, Candidate, Detector, Sheet},
    flow::{Pilot, Preview},
    model::{with_cancellation, with_provider},
    tables,
};
use lizi_llm::LlmProvider;
use lizi_protocol::ExecutionMode;
use lizi_store::HarnessConfig;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashSet, fs, io::Write, path::{Path, PathBuf}, sync::{Arc, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};

const LEASE: Duration = Duration::from_secs(90);
const JOB_TIMEOUT: Duration = Duration::from_secs(600);
const LOCAL_JOB_TIMEOUT: Duration = Duration::from_secs(1900);
const LOCAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(900);
const OUTPUT_DIR: &str = "栗子成品";
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
const UNSAFE_CSV_MESSAGE: &str = "试做成品存在可能被表格软件执行的公式标记，已停止交付。请核查源数据中的公式或文本标记。";

#[derive(Default)]
pub(crate) struct PilotState {
    session: Option<Session>,
    dismissed: HashSet<String>,
    inflight: Option<String>,
}

struct Session {
    project_id: String,
    root: PathBuf,
    token: String,
    expires: Instant,
    detector: Detector,
    scanned: usize,
    candidate: Option<Candidate>,
    batches: Vec<Batch>,
    processed: HashSet<String>,
    warnings: Vec<String>,
    work: Option<OwnedPilot>,
    job: Option<Arc<AtomicBool>>,
    job_started: Option<Instant>,
    job_timeout: Duration,
    binding: Option<String>,
    shown_binding: String,
    status: &'static str,
    message: String,
    preview: Option<ShownPreview>,
    pending: Option<Batch>,
    accepted: bool,
    receipts: Vec<Value>,
    diagnostics: Value,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.store(true, Ordering::Release);
        }
    }
}

struct OwnedPilot {
    pilot: Pilot,
    work: WorkDirectory,
}

struct WorkDirectory(PathBuf);

impl OwnedPilot {
    fn new() -> Result<Self> {
        let work = std::env::temp_dir().join(format!("lizi-pilot-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&work)?;
        match Pilot::new(&work) {
            Ok(pilot) => Ok(Self { pilot, work: WorkDirectory(work) }),
            Err(error) => {
                let _ = fs::remove_dir_all(&work);
                Err(error)
            }
        }
    }
}

impl Drop for WorkDirectory {
    fn drop(&mut self) {
        // OwnedPilot drops the native run (and closes its lock handle) before
        // this privately created directory. No user path or link is traversed.
        if no_links(&self.0,true).is_ok() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

struct ShownPreview {
    id: String,
    preview: Preview,
    inputs: Vec<String>,
}

impl ShownPreview {
    fn mode(&self) -> &str {
        if self.preview.mode == "trial" { "initial" } else { &self.preview.mode }
    }

    fn payload(&self) -> Value {
        json!({"id":self.id,"mode":self.mode(),"version":self.preview.version,
            "inputs":self.inputs,"output":self.preview.output,"summary":self.preview.summary})
    }
}

struct CurrentModel {
    name: String,
    binding: String,
    provider: Option<Arc<dyn LlmProvider>>,
}

fn current_model(cfg: &HarnessConfig) -> CurrentModel {
    let profile = cfg.active_profile();
    let binding = super::policy::binding(cfg, &profile);
    let provider = if profile.id == cfg.active_profile_id
        && !profile.model.trim().is_empty()
        && !profile.provider.eq_ignore_ascii_case("mock")
        && !profile.model.eq_ignore_ascii_case("demo-mock")
    {
        // Exact saved model. Never route through the CLI or pick an alternative model.
        super::config::configured_provider(cfg, &profile, Some(&profile.model)).ok()
    } else {
        None
    };
    let name = provider.as_ref().map_or_else(String::new, |provider| provider.model_name().to_owned());
    CurrentModel { name, binding, provider }
}

#[derive(Deserialize)]
pub(super) struct PilotRequest {
    action: String,
    project_id: String,
    token: Option<String>,
    id: Option<String>,
    model_binding: Option<String>,
    #[serde(default)]
    consent: bool,
    #[serde(default)]
    confirm: bool,
}

fn name(sheet: &Sheet) -> String {
    Path::new(&sheet.path).file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn batch_names(batch: &Batch) -> Vec<String> {
    batch.files.iter().map(name).collect()
}

fn inactive(model: &CurrentModel, message: &str) -> Value {
    json!({"active":false,"token":null,"scanned":0,"status":"paused","message":message,
        "model_ready":model.provider.is_some(),"model":model.name,"candidate":null,
        "preview":null,"receipts":[],"warnings":[],"diagnostics":{}})
}

impl Session {
    fn new(project_id: String, root: PathBuf, model: &CurrentModel) -> Self {
        Self { project_id, root, token: uuid::Uuid::new_v4().to_string(), expires: Instant::now()+LEASE,
            detector: Detector::default(), scanned:0, candidate:None, batches:Vec::new(),
            processed:HashSet::new(), warnings:Vec::new(), work:None, job:None, job_started:None, job_timeout:JOB_TIMEOUT, binding:None,
            shown_binding:model.binding.clone(),
            status:"observing", message:"正在观察当前文件夹内的 CSV、TSV 文件。".into(),
            preview:None,pending:None,accepted:false,receipts:Vec::new(),diagnostics:json!({}) }
    }

    fn payload(&self, model: &CurrentModel) -> Value {
        let candidate = self.candidate.as_ref().map(|candidate| {
            let examples: Vec<_> = candidate.examples.iter().map(|example| json!({
                "inputs":batch_names(&example.batch),"output":name(&example.output)
            })).collect();
            json!({"id":candidate.id,"title":candidate.title,"examples":examples,
                "ready":self.next_batch().is_some()})
        });
        json!({"active":true,"token":self.token,"scanned":self.scanned,"status":self.status,
            "message":self.message,"model_ready":model.provider.is_some(),"model":model.name,"model_binding":model.binding,
            "candidate":candidate,"preview":self.preview.as_ref().map(ShownPreview::payload),
            "receipts":self.receipts,"warnings":self.warnings,"diagnostics":self.diagnostics})
    }

    fn next_batch(&self) -> Option<Batch> {
        self.batches.iter().find(|batch| !self.processed.contains(&batch.id)).cloned()
    }

    fn fail(&mut self, message: &str) {
        self.status = "error";
        self.message = message.into();
    }

    fn fail_classified(&mut self, code: &str, message: &str) {
        self.fail(message);
        self.diagnostics["failure_code"] = json!(code);
    }

    fn job_expired(&self) -> bool {
        self.job_started.is_some_and(|started| started.elapsed() >= self.job_timeout)
    }

    fn expire_job(&mut self) {
        if self.job_expired() {
            if let Some(cancelled) = &self.job {
                cancelled.store(true, Ordering::Release);
            }
            self.fail_classified("timeout", "本次学习任务已达到总执行时间上限，已停止处理。未生成成品，请检查模型性能后重新开启试做。");
        }
    }

    fn poll(&mut self) {
        match self.detector.poll(&self.root) {
            Ok(discovery) => {
                self.scanned = discovery.scanned;
                self.warnings = discovery.warnings;
                self.batches = discovery.batches;
                if !self.accepted {
                    self.candidate = discovery.candidate;
                    if self.candidate.is_some() {
                        self.status = "found";
                        self.message = if self.next_batch().is_some() {
                            "已发现同类历史任务和一组尚未制作的输入，确认后可试做。"
                        } else {
                            "已发现两组相似的人工成品，正在等待下一组同类输入。"
                        }.into();
                    } else {
                        self.status = "observing";
                        self.message = "正在观察当前文件夹内的 CSV、TSV 文件。".into();
                    }
                }
            }
            Err(_) => self.fail("无法安全观察当前文件夹，请检查文件和目录权限后重新开启。"),
        }
    }
}

/// Project selectors call this while holding the exclusive project lease.
pub(crate) fn stop_for_project_change(state: &AppState, target: Option<&str>) {
    if let Ok(mut registry) = state.pilot.lock() {
        if registry.session.as_ref().is_some_and(|session| Some(session.project_id.as_str()) != target) {
            registry.session.take();
        }
    }
}

/// Serialize a settings change with pilot authorization and final publication.
/// No async work or network request is performed while holding this mutex.
pub(crate) fn save_config_bound(state: &AppState, cfg: &HarnessConfig) -> Result<()> {
    let mut registry = state.pilot.lock().map_err(|_| anyhow::anyhow!("学习状态不可用"))?;
    state.root_store.save_config(cfg)?;
    let model = current_model(cfg);
    if registry.session.as_ref().is_some_and(|session|
        cfg.execution_mode == ExecutionMode::Plan || session.binding.as_ref().is_some_and(|binding|
            binding != &model.binding || model.provider.is_none())) {
        registry.session.take();
    }
    Ok(())
}

fn session_valid(state: &AppState, session: &Session, cfg: &HarnessConfig, model: &CurrentModel) -> bool {
    session.expires > Instant::now()
        && cfg.execution_mode != ExecutionMode::Plan
        && cfg.active_project_id.as_deref() == Some(session.project_id.as_str())
        && state.current_project_workspace().is_some_and(|root| root == session.root)
        && session.binding.as_ref().is_none_or(|binding| binding == &model.binding && model.provider.is_some())
}

fn watchdog(state: AppState, token: String) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _scope = state.project_lease.read().await;
            let Ok(mut registry) = state.pilot.lock() else { return; };
            let cfg = state.root_store.load_config();
            let model = current_model(&cfg);
            let Some(session) = registry.session.as_mut().filter(|session| session.token == token) else { return; };
            if !session_valid(&state, session, &cfg, &model) {
                registry.session.take();
                return;
            }
            session.expire_job();
        }
    });
}

fn no_links(path: &Path, directory: bool) -> Result<()> {
    for ancestor in path.ancestors().filter(|part| part.has_root()) {
        let meta = fs::symlink_metadata(ancestor)?;
        ensure!(!meta.is_symlink(), "link rejected");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(meta.file_attributes() & 0x400 == 0, "reparse point rejected");
        }
    }
    let meta = fs::symlink_metadata(path)?;
    ensure!(if directory { meta.is_dir() } else { meta.is_file() }, "unexpected path kind");
    Ok(())
}

fn verify_sheet(root: &Path, sheet: &Sheet) -> Result<()> {
    let path = Path::new(&sheet.path);
    ensure!(path.parent() == Some(root), "file is outside the project root");
    no_links(path, false)?;
    // The phase-one reader checks hard links and stable source metadata as well.
    let (_, manifest) = tables::load_report_with_manifest(path)?;
    ensure!(manifest.get("sha256").and_then(Value::as_str) == Some(sheet.sha256.as_str()), "input changed");
    Ok(())
}

fn verify_batch(root: &Path, batch: &Batch) -> Result<()> {
    for sheet in &batch.files { verify_sheet(root, sheet)?; }
    Ok(())
}

fn verify_examples(root: &Path, candidate: &Candidate) -> Result<()> {
    for example in &candidate.examples {
        verify_batch(root, &example.batch)?;
        verify_sheet(root, &example.output)?;
    }
    Ok(())
}

fn output_filename(batch: &Batch) -> String {
    // Stable name based on the source batch prevents a restarted pilot publishing twice.
    let digest = lizi_sandbox::file_digest(batch.id.as_bytes());
    format!("日报-{}.csv", &digest[..24])
}

fn verify_pending(detector: &mut Detector, root: &Path, batch: &Batch) -> Result<()> {
    // A newly written human result may not have existed at the last UI poll.
    // Ask discovery again before learning or publication. Its first observation
    // of a changed file withholds all batches, so a second stable observation
    // is permitted; unresolved or conflicting batches are rejected.
    for _ in 0..2 {
        let discovery = detector.poll(root)?;
        if discovery.batches.iter().any(|current| current.id == batch.id) {
            return Ok(());
        }
    }
    anyhow::bail!("batch no longer awaiting a result")
}

fn literal_signed_number(text: &str) -> bool {
    let number = text.trim_end().strip_suffix('%').unwrap_or(text.trim_end());
    if number.parse::<f64>().is_ok_and(f64::is_finite) {
        return true;
    }
    // Allow ordinary grouped thousands, e.g. -1,234.50, without allowing
    // commas as expression syntax or arbitrary spreadsheet functions.
    let Some(unsigned) = number.strip_prefix(['+', '-']) else { return false; };
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if !whole.contains(',') || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let mut groups = whole.split(',');
    let first = groups.next().unwrap_or_default();
    !first.is_empty() && first.len() <= 3 && first.bytes().all(|byte| byte.is_ascii_digit())
        && groups.all(|group| group.len() == 3 && group.bytes().all(|byte| byte.is_ascii_digit()))
}

fn unsafe_csv_cell(cell: &str) -> bool {
    let start = cell.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let leading = &cell[..cell.len() - start.len()];
    if leading.contains(['\t', '\r', '\n']) { return true; }
    match start.chars().next() {
        Some('=' | '@' | '＝' | '＠' | '＋' | '－') => true,
        Some('+' | '-') => !literal_signed_number(start),
        _ => false,
    }
}

fn safe_spreadsheet_output(output: &Value) -> bool {
    let safe_row = |row: &Value| row.as_array().is_some_and(|cells| {
        cells.iter().all(|cell| cell.as_str().is_some_and(|text| !unsafe_csv_cell(text)))
    });
    safe_row(&output["columns"]) && output["rows"].as_array().is_some_and(|rows| rows.iter().all(safe_row))
}

fn publish(work: &OwnedPilot, detector: &mut Detector, root: &Path, batch: &Batch, preview: &ShownPreview) -> Result<Value> {
    ensure!(safe_spreadsheet_output(&preview.preview.output), UNSAFE_CSV_MESSAGE);
    let filename = output_filename(batch);
    let export = work.work.0.join(format!("release-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&export)?;
    tables::seal(&export, &preview.preview.output)?;
    let mut bytes = fs::read(export.join("result.csv"))?;
    // Preserve the phase-one seal. Only the published, Excel-facing CSV gets
    // the UTF-8 signature, and its receipt hashes the complete published bytes.
    if !bytes.starts_with(UTF8_BOM) {
        drop(bytes.splice(0..0, UTF8_BOM.iter().copied()));
    }
    let expected_sha256 = lizi_sandbox::file_digest(&bytes);
    no_links(root, true)?;
    verify_batch(root, batch)?;
    verify_pending(detector,root,batch)?;
    let dir = root.join(OUTPUT_DIR);
    match fs::create_dir(&dir) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    no_links(&dir, true)?;
    ensure!(dir.canonicalize()? == dir, "output directory changed");
    let path = dir.join(&filename);
    // Save completely to a new sibling first. Hard-linking into the final name
    // publishes atomically and fails if an existing user or pilot file is there.
    let staging = dir.join(format!("pilot-{}.part", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&staging)?;
    let result = (|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        no_links(&dir, true)?;
        ensure!(dir.canonicalize()? == dir, "output directory changed");
        verify_batch(root, batch)?;
        verify_pending(detector,root,batch)?;
        fs::hard_link(&staging, &path)?;
        Ok(())
    })();
    // The only file removed is the stage created specifically for this write.
    if no_links(&dir, true).is_ok() && dir.canonicalize().is_ok_and(|resolved| resolved == dir) {
        let _ = fs::remove_file(&staging);
    }
    result?;
    let (actual, manifest) = tables::load_report_with_manifest(&path)?;
    ensure!(actual == preview.preview.output && manifest.get("sha256").and_then(Value::as_str) == Some(expected_sha256.as_str()), "output readback mismatch");
    Ok(json!({"path":format!("{OUTPUT_DIR}/{filename}"),"version":preview.preview.version,
        "mode":preview.mode(),"sha256":manifest.get("sha256")}))
}

fn approve(session: &mut Session, batch: &Batch) -> Result<()> {
    let preview = session.preview.as_ref().ok_or_else(|| anyhow::anyhow!("missing preview"))?;
    let work = session.work.as_mut().ok_or_else(|| anyhow::anyhow!("missing pilot"))?;
    let receipt = publish(work, &mut session.detector, &session.root, batch, preview)?;
    session.receipts.push(receipt);
    work.pilot.accept()?;
    session.diagnostics = work.pilot.diagnostics();
    session.diagnostics["job_timeout_seconds"] = json!(session.job_timeout.as_secs());
    session.accepted = true;
    session.pending = None;
    session.status = "active";
    session.message = "成品已新建并回读校验。后续同结构的新输入将自动处理，格式变化需复核。".into();
    Ok(())
}

enum StartFailure {
    ModelMissing,
    DataRejected,
    OutputUnavailable,
    IsolationUnavailable,
}

impl StartFailure {
    fn report(self, session: &mut Session) {
        let (code, message) = match self {
            Self::ModelMissing => ("model_not_configured", "请先在模型管理中选定并配置真实模型，再开启试做。"),
            Self::DataRejected => ("data_rejected", "当前批次或历史样本已变化、无法安全读取，或已有人工成品，已停止处理。"),
            Self::OutputUnavailable => ("output_unavailable", "目标成品已存在或成品目录无法通过安全校验，已停止处理。"),
            Self::IsolationUnavailable => ("isolation_unavailable", "无法建立学习所需的隔离目录，已停止处理。"),
        };
        session.fail_classified(code, message);
    }
}

fn report_prepare_failure(session: &mut Session, error: &anyhow::Error) {
    let model_code = session.diagnostics["model_receipts"].as_array().and_then(|receipts| {
        receipts.iter().find_map(|receipt| receipt["failure_code"].as_str())
    });
    let (code, message) = match model_code {
        Some("timeout") => ("timeout", "当前模型在规定时间内未返回推理结果，已停止学习。未生成成品，请检查模型性能或服务状态后重新试做。"),
        Some("authorization") => ("authorization", "当前模型接口拒绝了授权，请检查模型管理中的接口和凭据。未生成成品。"),
        Some("rate_limit") => ("rate_limit", "当前模型接口限制了请求，未生成成品。请检查调用频率或模型额度后重新试做。"),
        Some("network") => ("network", "当前模型接口连接失败，未生成成品。请检查模型服务后重新试做。"),
        Some("cancelled") => ("cancelled", "学习请求已停止，未生成成品。"),
        Some("request_failed") => ("request_failed", "当前模型接口未返回可用响应，未生成成品。请检查模型服务后重试。"),
        _ if error.chain().any(|cause| {
            let reason = cause.to_string();
            reason.starts_with("需要业务确认") || reason.starts_with("业务规则证据不足")
                || reason == "批次缺少多源输入文件" || reason == "输入别名重复"
                || reason == "表格缺少有效的原始文件哈希"
        }) => ("data_rejected", "本批输入或历史样本提供的业务规则不足，无法安全确定处理方式。请补齐明确样例并重新试做。"),
        _ => ("program_validation_failed", "学习程序未通过隔离执行、输入输出校验或历史样例回归，未生成成品。请核查样例是否一致后重新试做。"),
    };
    session.fail_classified(code, message);
}

fn start_job(state: &AppState, session: &mut Session, model: &CurrentModel, batch: Batch) -> std::result::Result<(), StartFailure> {
    let provider = model.provider.clone().ok_or(StartFailure::ModelMissing)?;
    let candidate = session.candidate.clone().ok_or(StartFailure::DataRejected)?;
    verify_batch(&session.root, &batch).map_err(|_| StartFailure::DataRejected)?;
    verify_pending(&mut session.detector,&session.root,&batch).map_err(|_| StartFailure::DataRejected)?;
    if !session.accepted { verify_examples(&session.root, &candidate).map_err(|_| StartFailure::DataRejected)?; }
    let output_dir = session.root.join(OUTPUT_DIR);
    match fs::symlink_metadata(&output_dir) {
        Ok(_) => {
            no_links(&output_dir, true).map_err(|_| StartFailure::OutputUnavailable)?;
            if !matches!(fs::symlink_metadata(output_dir.join(output_filename(&batch))), Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
                return Err(StartFailure::OutputUnavailable);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => return Err(StartFailure::OutputUnavailable),
    }
    let mut work = match session.work.take() { Some(work) => work, None => OwnedPilot::new().map_err(|_| StartFailure::IsolationUnavailable)? };
    session.job_timeout = if provider.learning_request_timeout() == LOCAL_REQUEST_TIMEOUT { LOCAL_JOB_TIMEOUT } else { JOB_TIMEOUT };
    session.diagnostics["job_timeout_seconds"] = json!(session.job_timeout.as_secs());
    session.binding = Some(model.binding.clone());
    session.processed.insert(batch.id.clone());
    session.status = "working";
    session.message = "正在隔离环境验证学习程序和这一批输入。".into();
    let token = session.token.clone();
    let state = state.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let job_cancel = cancel.clone();
    tokio::spawn(async move {
        // Keep the private work directory alive until native execution has actually
        // wound down. A revoked lease can never publish or initiate another call.
        let result = with_cancellation(job_cancel.clone(), with_provider(provider, work.pilot.prepare_cancellable(&candidate, &batch, &job_cancel))).await;
        let _scope = state.project_lease.read().await;
        let Ok(mut registry) = state.pilot.lock() else { return; };
        let cfg = state.root_store.load_config();
        let model = current_model(&cfg);
        if registry.inflight.as_deref() == Some(token.as_str()) { registry.inflight = None; }
        let Some(session) = registry.session.as_mut().filter(|session| session.token == token) else { return; };
        if !session_valid(&state, session, &cfg, &model) {
            registry.session.take();
            return;
        }
        let expired = session.job_expired();
        session.job = None;
        session.job_started = None;
        session.diagnostics = work.pilot.diagnostics();
        session.diagnostics["job_timeout_seconds"] = json!(session.job_timeout.as_secs());
        session.work = Some(work);
        if expired || job_cancel.load(Ordering::Acquire) {
            session.fail_classified("timeout", "本次学习任务已达到总执行时间上限，已停止处理。未生成成品，请检查模型性能后重新开启试做。");
            return;
        }
        let preview = match result {
            Ok(preview) => preview,
            Err(error) => { report_prepare_failure(session, &error); return; }
        };
        if !safe_spreadsheet_output(&preview.output) {
            session.fail_classified("data_rejected", UNSAFE_CSV_MESSAGE);
            return;
        }
        if verify_batch(&session.root, &batch).is_err() || (!session.accepted && verify_examples(&session.root, &candidate).is_err()) {
            session.fail_classified("data_rejected", "处理期间源文件已更改，结果已停止交付。");
            return;
        }
        session.preview = Some(ShownPreview { id:uuid::Uuid::new_v4().to_string(),preview,inputs:batch_names(&batch) });
        session.pending = Some(batch.clone());
        let reuse = session.preview.as_ref().is_some_and(|shown| shown.mode() == "reuse");
        if session.accepted && reuse {
            if approve(session, &batch).is_err() {
                session.fail("成品未能完成安全发布或回读，处理已停止。请核查栗子成品文件夹。");
            }
        } else {
            session.status = if session.accepted { "repair" } else { "preview" };
            session.message = if session.accepted {
                "输入结构发生变化，修订程序通过历史回归后生成了预览。请确认再交付。"
            } else {
                "试做结果已通过程序验证，请核对预览，确认后才会创建成品。"
            }.into();
        }
    });
    session.job = Some(cancel);
    session.job_started = Some(Instant::now());
    Ok(())
}

pub(super) async fn pilot(State(state): State<AppState>, Json(req): Json<PilotRequest>) -> Response {
    let _scope = state.project_lease.read().await;
    let Ok(mut registry) = state.pilot.lock() else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR,"学习状态不可用，请稍后重试。");
    };
    let cfg = state.root_store.load_config();
    let model = current_model(&cfg);
    if registry.session.as_ref().is_some_and(|session| !session_valid(&state,session,&cfg,&model)) {
        registry.session.take();
    }
    if req.project_id.is_empty() || !state.project_id_matches(Some(&req.project_id)) || cfg.execution_mode == ExecutionMode::Plan {
        return Json(inactive(&model,"当前项目不可用或处于只读模式，学习已暂停。")).into_response();
    }
    if req.action == "start" {
        if !req.consent { return api_error(StatusCode::BAD_REQUEST,"请先授权观察当前项目的 CSV、TSV。"); }
        if registry.dismissed.contains(&req.project_id) {
            return Json(inactive(&model,"已关闭此项目的学习提醒。")).into_response();
        }
        if registry.session.is_some() || registry.inflight.is_some() {
            return api_error(StatusCode::CONFLICT,"已有观察授权，请先暂停或等待原授权失效。");
        }
        let Some(root) = state.current_project_workspace() else {
            return Json(inactive(&model,"请先进入本地项目文件夹。")).into_response();
        };
        if no_links(&root,true).is_err() {
            return Json(inactive(&model,"当前文件夹无法通过路径安全校验。")).into_response();
        }
        let mut session = Session::new(req.project_id,root,&model);
        session.poll();
        watchdog(state.clone(),session.token.clone());
        let payload = session.payload(&model);
        registry.session = Some(session);
        return Json(payload).into_response();
    }
    let Some(session) = registry.session.as_mut().filter(|session|
        session.project_id == req.project_id && req.token.as_deref() == Some(session.token.as_str())) else {
        return Json(inactive(&model,"学习已暂停，请重新授权。")).into_response();
    };
    session.expire_job();
    match req.action.as_str() {
        "pause" | "dismiss" => {
            if req.action == "dismiss" { registry.dismissed.insert(req.project_id); }
            registry.session.take();
            return Json(inactive(&model,"已停止观察和学习。")).into_response();
        }
        "status" => {
            session.expires = Instant::now()+LEASE;
            session.shown_binding = model.binding.clone();
            if session.job.is_none() && session.pending.is_none() && session.status != "error" {
                session.poll();
                if session.accepted {
                    if let Some(batch) = session.next_batch() {
                        if let Err(error) = start_job(&state,session,&model,batch) { error.report(session); }
                    }
                }
            }
        }
        "try" => {
            if !req.confirm { return api_error(StatusCode::BAD_REQUEST,"请先确认向当前选中的模型发送必要样本。"); }
            if session.status != "found" || session.job.is_some() || session.pending.is_some() || session.accepted
                || session.candidate.as_ref().map(|candidate| candidate.id.as_str()) != req.id.as_deref() {
                return api_error(StatusCode::CONFLICT,"候选已失效或正在处理。");
            }
            if model.provider.is_none() { return api_error(StatusCode::BAD_REQUEST,"请先在模型管理中选中并配置真实模型。"); }
            if session.shown_binding != model.binding || req.model_binding.as_ref().is_some_and(|binding| binding != &model.binding) {
                return api_error(StatusCode::CONFLICT,"所选模型已变化，请刷新预览并重新确认发送样本。");
            }
            let Some(batch) = session.next_batch() else { return api_error(StatusCode::CONFLICT,"请等待同类新输入。"); };
            session.expires = Instant::now()+LEASE;
            if let Err(error) = start_job(&state,session,&model,batch) { error.report(session); }
        }
        "accept" => {
            if !req.confirm { return api_error(StatusCode::BAD_REQUEST,"请先确认接手并允许新建成品。"); }
            if !matches!(session.status,"preview"|"repair") || session.job.is_some()
                || session.preview.as_ref().map(|shown| shown.id.as_str()) != req.id.as_deref() {
                return api_error(StatusCode::CONFLICT,"此预览已失效或已确认。");
            }
            let Some(batch) = session.pending.clone() else { return api_error(StatusCode::CONFLICT,"没有待确认的成品。"); };
            session.expires = Instant::now()+LEASE;
            if (!session.accepted && session.candidate.as_ref().is_none_or(|candidate| verify_examples(&session.root,candidate).is_err()))
                || approve(session,&batch).is_err() {
                session.fail("源文件已改变或未通过成品发布回读，处理已停止。请核查栗子成品文件夹。");
            }
        }
        _ => return api_error(StatusCode::BAD_REQUEST,"未知的学习操作。"),
    }
    let active_job = session.job.is_some().then(|| session.token.clone());
    let payload = session.payload(&model);
    if let Some(token) = active_job { registry.inflight = Some(token); }
    Json(payload).into_response()
}
