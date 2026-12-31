use anyhow::{bail, ensure, Context, Result};
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use crate::tables;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Sample {
    pub label: String,
    pub input: Value,
    pub manifest: Value,
    pub report: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Skill {
    pub version: usize,
    pub source: String,
    pub created_at: String,
    pub script: String,
    pub script_sha256: String,
    pub rules: Value,
    pub contracts: Vec<Value>,
    pub output_schema: Value,
    pub generated_by: Value,
    pub regressions: Vec<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Produced {
    pub version: usize,
    pub output: Value,
    pub seal: Value,
    pub evidence: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Day {
    pub label: String,
    pub input_dir: PathBuf,
    pub input: Value,
    pub manifest: Value,
    pub first: Option<Produced>,
    #[serde(default)]
    pub initial_block: Option<Value>,
    #[serde(default)]
    pub answered_before_seal: bool,
    pub comparison: Option<Value>,
    pub reference_path: Option<PathBuf>,
    pub reference: Option<Value>,
    pub analysis: Option<Value>,
    #[serde(default)]
    pub scored_analysis: Option<Value>,
    pub question: Option<String>,
    pub confirmation: Option<String>,
    pub repaired: Option<Produced>,
    pub repaired_comparison: Option<Value>,
    pub validated: bool,
}

impl Day {
    pub fn sample(&self) -> Result<Sample> {
        ensure!(self.validated, "Day {} has not been validated", self.label);
        Ok(Sample {
            label: self.label.clone(),
            input: self.input.clone(),
            manifest: json!({
                "input": self.manifest,
                "report": self.comparison.as_ref().and_then(|result| result.get("reference"))
            }),
            report: self.reference.clone().context("Missing validated reference")?,
        })
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub(super) struct State {
    pub probe: Option<Value>,
    pub history: Vec<Sample>,
    pub versions: Vec<Skill>,
    pub active: Option<usize>,
    pub approved: bool,
    pub question_used: bool,
    pub days: Vec<Day>,
    #[serde(default)]
    pub reuses: Vec<Value>,
    pub pending: Option<String>,
    pub blocked: Option<String>,
}

pub(super) struct Run {
    pub root: PathBuf,
    pub state: State,
    generation: usize,
    lock_path: PathBuf,
    _lock: Option<File>,
}

impl Drop for Run {
    fn drop(&mut self) {
        drop(self._lock.take());
        let _ = fs::remove_file(&self.lock_path);
    }
}

impl Run {
    pub fn create(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let root = tables::checked_path(root, true)?;
        ensure!(
            root.read_dir()?.next().is_none(),
            "A new run requires an empty directory"
        );
        let mut run = Self::locked(root, State::default(), 0)?;
        fs::create_dir(run.root.join("calls"))?;
        fs::create_dir(run.root.join("days"))?;
        fs::create_dir(run.root.join("skills"))?;
        fs::create_dir(run.root.join("reuses"))?;
        run.save()?;
        Ok(run)
    }

    pub fn open(root: &Path) -> Result<Self> {
        let root = tables::checked_path(root, true)?;
        // Read the latest snapshot only after acquiring the command lock.
        let mut run = Self::locked(root, State::default(), 0)?;
        let (state, generation) = read_latest(&run.root)?;
        run.state = state;
        run.generation = generation;
        Ok(run)
    }

    fn locked(root: PathBuf, state: State, generation: usize) -> Result<Self> {
        let lock_path = root.join("command.lock");
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .context("Run is already locked; check whether a command was interrupted")?;
        Ok(Self {
            root,
            state,
            generation,
            lock_path,
            _lock: Some(lock),
        })
    }

    pub fn save(&mut self) -> Result<()> {
        let generation = self.generation + 1;
        write_new_json(
            &self.root.join(format!("state-{generation:06}.json")),
            &serde_json::to_value(&self.state)?,
        )?;
        self.generation = generation;
        Ok(())
    }

    pub fn available(&self) -> Result<()> {
        if let Some(blocked) = &self.state.blocked {
            bail!("Run is blocked: {blocked}");
        }
        if let Some(pending) = &self.state.pending {
            bail!("Run interrupted during {pending}; inspect the preserved evidence");
        }
        Ok(())
    }

    pub fn begin(&mut self, operation: &str) -> Result<()> {
        self.available()?;
        self.state.pending = Some(operation.to_owned());
        self.save()
    }

    pub fn finish(&mut self, outcome: Result<Value>) -> Result<Value> {
        match outcome {
            Ok(value) => {
                self.state.pending = None;
                self.save()?;
                Ok(value)
            }
            Err(error) => {
                self.state.blocked = Some(error.to_string());
                self.save()?;
                Err(error)
            }
        }
    }

    /// Publish a terminal, output-free reuse rejection before making the run
    /// available for another input. Unknown execution or write failures continue
    /// through the ordinary blocking path.
    pub fn finish_rejected_reuse(
        &mut self,
        directory: &Path,
        input_dir: &Path,
        active_version: usize,
        version_count: usize,
        reason: &str,
        details: &Value,
    ) -> Result<()> {
        ensure!(
            self.state.approved && self.state.pending.as_deref() == Some("reuse")
                && self.state.blocked.is_none()
                && self.state.active == Some(active_version)
                && self.state.versions.len() == version_count,
            "Reuse rejection cannot release an unrelated or changed run"
        );
        ensure!(
            matches!(details["kind"].as_str(), Some("unresolved-business-rule" | "input-read-rejected")),
            "Reuse failure is not a terminal business or input rejection"
        );
        let directory = tables::checked_path(directory, true)?;
        ensure!(directory.parent() == Some(self.root.join("reuses").as_path()), "Invalid reuse evidence directory");
        for entry in directory.read_dir()? {
            let entry = entry?;
            ensure!(
                entry.file_name() == "input.json" && entry.file_type()?.is_file(),
                "Reuse directory contains a potentially published or uncertain artifact"
            );
            tables::checked_path(&entry.path(), false)?;
        }
        let record_path = directory.join("reuse-failure.json");
        let record = json!({
            "status": "rejected",
            "at": now(),
            "input_directory": input_dir,
            "reason": reason,
            "details": details,
            "active_version": active_version,
            "candidate_promoted": false,
            "result": Value::Null,
            "evidence": record_path
        });
        write_new_json(&record_path, &record)?;
        self.state.reuses.push(record);
        self.state.pending = None;
        // If this save fails the last committed snapshot still has pending=reuse.
        self.save()
    }

    pub fn work(&self, purpose: &str) -> Result<PathBuf> {
        let dir = self.root.join("calls").join(format!("{purpose}-{}", Uuid::new_v4()));
        fs::create_dir(&dir)?;
        Ok(dir)
    }

    pub fn record(&self, label: &str, value: &Value) -> Result<PathBuf> {
        let path = self.root.join("calls").join(format!("{label}-{}.json", Uuid::new_v4()));
        write_new_json(&path, value)?;
        Ok(path)
    }

    pub fn day_dir(&self, label: &str) -> PathBuf {
        self.root.join("days").join(label)
    }

    pub fn active_skill(&self) -> Result<&Skill> {
        let active = self.state.active.context("No active learned program")?;
        self.skill(active)
    }

    pub fn skill(&self, version: usize) -> Result<&Skill> {
        let skill = self.state.versions.iter().find(|skill| skill.version == version)
            .context("Program version is missing")?;
        let path = self.root.join("skills").join(format!("v{version:04}"));
        let metadata: Value = serde_json::from_slice(&fs::read(path.join("skill.json"))?)?;
        let program = fs::read(path.join("program.js"))?;
        ensure!(metadata == serde_json::to_value(skill)?, "Saved skill metadata has changed");
        ensure!(
            skill.script_sha256 == sha256(&program) && program == skill.script.as_bytes(),
            "Saved program hash or contents do not match version {version}"
        );
        Ok(skill)
    }

    pub fn register_skill(&mut self, skill: Skill) -> Result<()> {
        let path = self.root.join("skills").join(format!("v{:04}", skill.version));
        fs::create_dir(&path)?;
        write_new_json(&path.join("skill.json"), &serde_json::to_value(&skill)?)?;
        write_new(&path.join("program.js"), skill.script.as_bytes())?;
        self.state.versions.push(skill);
        self.save()
    }

    pub fn verified_samples(&self) -> Result<Vec<Sample>> {
        let mut samples = self.state.history.clone();
        for day in self.state.days.iter().filter(|day| day.validated) {
            let first = day.first.as_ref().context("Missing first-trial evidence")?;
            let day_dir = self.day_dir(&day.label);
            ensure!(
                tables::verify_seal(&day_dir)? == first.seal,
                "Validated day's first trial no longer matches its seal"
            );
            self.skill(first.version)?;
            if let Some(repaired) = &day.repaired {
                ensure!(
                    tables::verify_seal(&day_dir.join("repaired"))? == repaired.seal,
                    "Validated day's repaired trial no longer matches its seal"
                );
                self.skill(repaired.version)?;
            }
            samples.push(day.sample()?);
        }
        Ok(samples)
    }

    pub fn external_path(&self, path: &Path, is_directory: bool) -> Result<PathBuf> {
        let path = tables::checked_path(path, is_directory)?;
        ensure!(!path.starts_with(&self.root), "Input or reference must be outside the run directory");
        ensure!(!self.root.starts_with(&path), "Input or reference cannot contain the run directory");
        Ok(path)
    }

    pub fn current_day(&self, label: &str) -> Result<&Day> {
        let day = self.state.days.last().context("No trial has been created")?;
        ensure!(day.label == label, "Expected current day {}", day.label);
        Ok(day)
    }

    pub fn current_day_mut(&mut self, label: &str) -> Result<&mut Day> {
        let day = self.state.days.last_mut().context("No trial has been created")?;
        ensure!(day.label == label, "Expected current day {}", day.label);
        Ok(day)
    }
}

pub(super) fn read_latest(root: &Path) -> Result<(State, usize)> {
    let mut latest = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Some(number) = name.strip_prefix("state-").and_then(|s| s.strip_suffix(".json")) else {
            continue;
        };
        let generation: usize = number.parse().context("Invalid snapshot number")?;
        if latest.as_ref().is_none_or(|(n, _)| generation > *n) {
            latest = Some((generation, entry.path()));
        }
    }
    let (generation, path) = latest.context("Run has no saved state")?;
    Ok((serde_json::from_slice(&fs::read(path)?)?, generation))
}

pub(super) fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub(super) fn sha256(data: &[u8]) -> String {
    digest(&SHA256, data).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn write_new_json(path: &Path, value: &Value) -> Result<()> {
    write_new(path, &serde_json::to_vec_pretty(value)?)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure!(!path.exists(), "Evidence already exists at {}", path.display());
    let parent = path.parent().context("Evidence path has no parent")?;
    let temporary = parent.join(format!(".writing-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new().create_new(true).write(true).open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    ensure!(!path.exists(), "Evidence already exists at {}", path.display());
    fs::rename(&temporary, path)?;
    Ok(())
}

pub(super) fn call_evidence(work: &Path, response: &Value) -> Value {
    json!({
        "work": work,
        "evidence": response.get("evidence").cloned().unwrap_or(Value::Null)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn approved_reuse() -> (Scratch, Run, PathBuf) {
        let scratch = Scratch(std::env::temp_dir().join(format!("lizi-reuse-test-{}", Uuid::new_v4())));
        let mut run = Run::create(&scratch.0).unwrap();
        let script = "function validate() { return true; }".to_owned();
        run.register_skill(Skill {
            version: 1,
            source: "unit-test".into(),
            created_at: now(),
            script_sha256: sha256(script.as_bytes()),
            script,
            rules: json!(["fixture"]),
            contracts: vec![],
            output_schema: json!({"columns": ["x"]}),
            generated_by: Value::Null,
            regressions: vec![],
        }).unwrap();
        run.state.active = Some(1);
        run.state.approved = true;
        run.begin("reuse").unwrap();
        let batch = run.root.join("reuses").join("rejected-test");
        fs::create_dir(&batch).unwrap();
        (scratch, run, batch)
    }

    #[test]
    fn terminal_reuse_rejection_preserves_approval_and_allows_next_batch() {
        let (scratch, mut run, batch) = approved_reuse();
        let details = json!({"kind": "unresolved-business-rule", "answer": {"kind": "unresolved"}});
        run.finish_rejected_reuse(&batch, &scratch.0, 1, 1, "required column missing", &details).unwrap();
        assert!(!batch.join("result.csv").exists());
        assert!(batch.join("reuse-failure.json").is_file());
        drop(run);

        let mut reopened = Run::open(&scratch.0).unwrap();
        assert!(reopened.state.approved);
        assert_eq!(reopened.state.active, Some(1));
        assert_eq!(reopened.state.versions.len(), 1);
        assert_eq!(reopened.state.reuses.len(), 1);
        assert_eq!(reopened.state.reuses[0]["status"], "rejected");
        reopened.begin("reuse").unwrap();
        drop(reopened);
    }

    #[test]
    fn possible_output_keeps_reuse_pending() {
        let (scratch, mut run, batch) = approved_reuse();
        fs::write(batch.join("result.csv"), b"uncertain").unwrap();
        let details = json!({"kind": "input-read-rejected"});
        assert!(run.finish_rejected_reuse(&batch, &scratch.0, 1, 1, "failure", &details).is_err());
        assert_eq!(run.state.pending.as_deref(), Some("reuse"));
        assert!(run.available().is_err());
        assert!(!batch.join("reuse-failure.json").exists());
        assert!(run.state.reuses.is_empty());
        drop(run);
    }
}
