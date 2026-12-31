//! Observe a single, explicitly selected directory. Suggestions use only local
//! evidence; neither learning nor any generated program runs in this module.
use crate::tables;
use anyhow::{ensure, Result};
use lizi_sandbox::{file_digest, has_multiple_links};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAX_ENTRIES: usize = 512;
const MAX_TABLES: usize = 64;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_NEW_READS: usize = 16;
const MAX_VALUES: usize = 4096;
const MAX_PAIRS: usize = 128;
const MAX_ROLES: usize = 8;

#[derive(Clone, Debug)]
pub struct Sheet {
    pub path: String,
    pub alias: String,
    pub sha256: String,
    pub table: Value,
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub id: String,
    pub files: Vec<Sheet>,
}

#[derive(Clone, Debug)]
pub struct Example {
    pub batch: Batch,
    pub output: Sheet,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub examples: Vec<Example>,
}

#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub scanned: usize,
    pub candidate: Option<Candidate>,
    pub batches: Vec<Batch>,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub struct Detector {
    root: Option<PathBuf>,
    observations: BTreeMap<PathBuf, Observation>,
    learned: Option<Learned>,
    tick: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    bytes: u64,
}

struct Observation {
    stamp: Stamp,
    stable: bool,
    record: Option<Record>,
    retry_at: u64,
}

struct Record {
    sheet: Sheet,
    key: String,
    modified: SystemTime,
    schema: BTreeSet<String>,
    values: HashSet<String>,
}

struct Role {
    schema: BTreeSet<String>,
    anchors: HashSet<String>,
    shared_schema: bool,
}

struct Learned {
    candidate: Candidate,
    output_schema: BTreeSet<String>,
    roles: Vec<Role>,
    cohesion: Vec<(usize, usize)>,
    known_values: HashSet<String>,
    historical_keys: HashSet<String>,
    last_output: SystemTime,
    max_batch_span: Duration,
}

impl Detector {
    /// Poll from a blocking thread. Two observations of the same metadata are
    /// required before reading; readings are independently checked by tables.
    pub fn poll(&mut self, root: &Path) -> Result<Discovery> {
        ensure!(safe_root(root), "directory is private or unsupported");
        let root = tables::checked_path(root, true)?;
        ensure!(safe_root(&root), "directory is private or unsupported");
        if self.root.as_ref() != Some(&root) {
            *self = Self { root: Some(root.clone()), ..Self::default() };
        }
        self.tick = self.tick.saturating_add(1);
        let mut result = Discovery {
            candidate: self.learned.as_ref().map(|learned| learned.candidate.clone()),
            ..Discovery::default()
        };
        let mut visible = BTreeMap::new();
        let mut total_bytes = 0_u64;
        for (index, entry) in fs::read_dir(&root)?.enumerate() {
            if index >= MAX_ENTRIES {
                result.warnings.push("目录第一层项目过多，暂停识别。".into());
                return Ok(result);
            }
            let entry = entry?;
            let path = entry.path();
            if !allowed_table(&path) { continue; }
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue; };
            if !safe_file(&metadata) || metadata.len() > MAX_FILE_BYTES { continue; }
            if !matches!(has_multiple_links(&path), Ok(false)) { continue; }
            let Ok(modified) = metadata.modified() else { continue; };
            total_bytes = total_bytes.saturating_add(metadata.len());
            visible.insert(path, Stamp { modified, bytes: metadata.len() });
            if visible.len() > MAX_TABLES || total_bytes > MAX_TOTAL_BYTES {
                result.scanned = visible.len();
                result.warnings.push("目录中的可读表格超过观察上限，暂停识别。".into());
                return Ok(result);
            }
        }
        result.scanned = visible.len();
        self.observations.retain(|path, _| visible.contains_key(path));
        let mut pending = false;
        let mut unreadable = false;
        let mut reads = 0;
        for (path, stamp) in visible {
            let observation = self.observations.entry(path.clone()).or_insert(Observation {
                stamp,
                stable: false,
                record: None,
                retry_at: 0,
            });
            if observation.stamp != stamp {
                *observation = Observation { stamp, stable: false, record: None, retry_at: 0 };
            }
            if !observation.stable {
                observation.stable = true;
                pending = true;
                continue;
            }
            if observation.record.is_some() { continue; }
            if observation.retry_at > self.tick {
                unreadable = true;
                continue;
            }
            if reads >= MAX_NEW_READS {
                pending = true;
                continue;
            }
            reads += 1;
            match read_record(&path, stamp, &root) {
                Ok(record) => observation.record = Some(record),
                Err(_) => {
                    // Retry locked or busy regular files after a short delay.
                    // Do not report contents or paths of rejected files.
                    unreadable = true;
                    observation.retry_at = self.tick.saturating_add(5);
                }
            }
        }
        if unreadable {
            result.warnings.push("部分表格暂未能安全读取，稍后重试。".into());
        }
        if pending { return Ok(result); }

        // A duplicate is not new evidence, even when saved again, renamed,
        // reordered, or converted to another delimiter.
        let mut records: Vec<_> = self.observations.values().filter_map(|o| o.record.as_ref()).collect();
        records.sort_by(|left, right| left.modified.cmp(&right.modified).then_with(|| left.key.cmp(&right.key)));
        let mut seen = HashSet::new();
        records.retain(|record| seen.insert(record.key.as_str()));
        if self.learned.is_none() {
            self.learned = discover(&records);
        }
        if let Some(learned) = &self.learned {
            result.candidate = Some(learned.candidate.clone());
            result.batches = future_batches(learned, &records);
        }
        Ok(result)
    }
}

fn private_name(name: &str) -> bool {
    let name = name.to_lowercase();
    if name.starts_with(['.', '~']) || name.ends_with(['~', '.', ' ']) { return true; }
    if ["密码", "密钥", "凭据", "私密", "令牌", "登录态"].iter().any(|part| name.contains(part)) {
        return true;
    }
    let blocked = [
        "private", "credential", "credentials", "password", "passwords", "passwd",
        "secret", "secrets", "token", "tokens", "cookie", "cookies", "session", "sessions",
        "apikey", "apikeys", "keychain", "vault", "authorization", "jwt", "bearer",
    ];
    name.split(|c: char| !c.is_alphanumeric()).any(|part| blocked.contains(&part))
        || ["api-key", "api_key", "access-key", "access_key", "private-key", "private_key",
            "accesstoken", "refreshtoken", "clientsecret", "apikey", "credentials", "password"]
            .iter().any(|part| name.contains(part))
}

fn restricted_name(name: &str) -> bool {
    let lowered = name.to_lowercase();
    private_name(name) || lowered.split(|c: char| !c.is_alphanumeric()).any(|part| {
        matches!(part, "lock" | "locked" | "tmp" | "temp" | "temporary")
    })
}

fn safe_root(path: &Path) -> bool {
    path.components().all(|part| match part {
        Component::Normal(name) => name.to_str().is_some_and(|name| !private_name(name)),
        Component::ParentDir => false,
        _ => true,
    })
}

fn allowed_table(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(|name| !restricted_name(name))
        && path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
            ext.eq_ignore_ascii_case("csv") || ext.eq_ignore_ascii_case("tsv")
        })
}

fn safe_file(metadata: &Metadata) -> bool {
    if !metadata.is_file() || metadata.file_type().is_symlink() { return false; }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const SKIP_ATTRIBUTES: u32 = 0x2 | 0x4 | 0x100 | 0x400;
        if metadata.file_attributes() & SKIP_ATTRIBUTES != 0 { return false; }
    }
    true
}

fn read_record(path: &Path, stamp: Stamp, root: &Path) -> Result<Record> {
    let checked = tables::checked_path(path, false)?;
    ensure!(checked.parent() == Some(root), "table is outside observation directory");
    ensure!(matches_stamp(path, stamp), "table changed before read");
    let (table, manifest) = tables::load_report_with_manifest(path)?;
    ensure!(matches_stamp(path, stamp), "table changed during read");
    let sha256 = manifest["sha256"].as_str().ok_or_else(|| anyhow::anyhow!("missing table digest"))?.to_owned();
    let columns = table["columns"].as_array().ok_or_else(|| anyhow::anyhow!("missing table columns"))?;
    let rows = table["rows"].as_array().ok_or_else(|| anyhow::anyhow!("missing table rows"))?;
    ensure!(!columns.iter().any(|column| column.as_str().is_some_and(private_name)),
        "table contains a private field");
    let mut layout: Vec<_> = columns.iter().enumerate().map(|(index, col)| {
        (col.as_str().unwrap_or_default().trim().to_lowercase(), index)
    }).collect();
    layout.sort_unstable();
    let schema: BTreeSet<_> = layout.iter().map(|(name, _)| name.clone()).collect();
    ensure!(schema.len() == columns.len(), "ambiguous normalized columns");
    let mut canonical_rows = Vec::with_capacity(rows.len());
    let mut values = HashSet::new();
    for row in rows {
        let cells = row.as_array().ok_or_else(|| anyhow::anyhow!("invalid table row"))?;
        let canonical: Vec<_> = layout.iter().map(|(_, index)| cells[*index].as_str().unwrap_or_default().trim()).collect();
        for value in &canonical {
            if values.len() < MAX_VALUES && meaningful(value) {
                values.insert(value.to_lowercase());
            }
        }
        canonical_rows.push(canonical);
    }
    canonical_rows.sort_unstable();
    let key = digest(&(schema.iter().collect::<Vec<_>>(), canonical_rows));
    Ok(Record {
        sheet: Sheet { path: checked.to_string_lossy().into_owned(), alias: String::new(), sha256, table },
        key,
        modified: stamp.modified,
        schema,
        values,
    })
}

fn matches_stamp(path: &Path, stamp: Stamp) -> bool {
    fs::symlink_metadata(path).ok().is_some_and(|meta| {
        safe_file(&meta) && meta.len() == stamp.bytes && meta.modified().ok() == Some(stamp.modified)
    })
}

fn meaningful(value: &str) -> bool {
    let length = value.chars().count();
    if !(2..=256).contains(&length) { return false; }
    // Small numeric measures and booleans are too common to establish a join.
    if value.parse::<f64>().is_ok() && length < 5 { return false; }
    !matches!(value.to_lowercase().as_str(), "na" | "n/a" | "null" | "none" | "true" | "false" | "yes" | "no")
}

fn digest(value: &impl serde::Serialize) -> String {
    file_digest(&serde_json::to_vec(value).expect("local table fingerprint is serializable"))
}

fn extension(record: &Record) -> &str {
    Path::new(&record.sheet.path).extension().and_then(|ext| ext.to_str()).unwrap_or("csv")
}

fn sheet(record: &Record, alias: &str) -> Sheet {
    let mut sheet = record.sheet.clone();
    sheet.alias = format!("{alias}.{}", extension(record));
    sheet
}

fn batch(records: &[&Record]) -> Batch {
    let keys: Vec<_> = records.iter().map(|record| &record.key).collect();
    let files = records.iter().enumerate().map(|(index, record)| sheet(record, &format!("source_{}", index + 1))).collect();
    Batch { id: digest(&keys), files }
}

fn distinguishing(source: &Record, output: &Record, other_output: &Record) -> usize {
    source.values.intersection(&output.values).filter(|value| !other_output.values.contains(*value)).count()
}

fn contributes(source: &Record, group: &[&Record], output: &Record, other_output: &Record) -> bool {
    source.values.intersection(&output.values).any(|value| {
        !other_output.values.contains(value) && group.iter().all(|other| {
            other.key == source.key || !other.values.contains(value)
        })
    })
}

fn discover(records: &[&Record]) -> Option<Learned> {
    let mut pairs = 0;
    let mut proposed: Option<Learned> = None;
    for (index, first) in records.iter().enumerate() {
        for second in records.iter().skip(index + 1) {
            if first.schema != second.schema || first.modified >= second.modified { continue; }
            pairs += 1;
            if pairs > MAX_PAIRS { return None; }
            let Some(found) = identify_pair(records, first, second) else { continue; };
            if let Some(previous) = &proposed {
                // Two incompatible repeated tasks in the same directory cannot
                // be safely reduced to a single suggestion.
                if !same_roles(previous, &found) { return None; }
                if previous.last_output >= found.last_output { continue; }
            }
            proposed = Some(found);
        }
    }
    proposed
}

fn same_roles(first: &Learned, second: &Learned) -> bool {
    first.output_schema == second.output_schema && first.roles.len() == second.roles.len()
        && first.roles.iter().all(|role| {
            second.roles.iter().filter(|other| {
                role.schema == other.schema && (!role.shared_schema || !role.anchors.is_disjoint(&other.anchors))
            }).count() == 1
        })
}

fn identify_pair(records: &[&Record], first: &Record, second: &Record) -> Option<Learned> {
    let mut before: BTreeMap<&BTreeSet<String>, Vec<&Record>> = BTreeMap::new();
    let mut after: BTreeMap<&BTreeSet<String>, Vec<&Record>> = BTreeMap::new();
    for &record in records {
        if record.modified < first.modified && distinguishing(record, first, second) >= 2 {
            before.entry(&record.schema).or_default().push(record);
        } else if record.modified > first.modified && record.modified < second.modified
            && distinguishing(record, second, first) >= 2 {
            after.entry(&record.schema).or_default().push(record);
        }
    }
    let mut old = Vec::new();
    let mut new = Vec::new();
    let mut roles = Vec::new();
    for (schema, sources) in before {
        let Some(next) = after.get(schema) else { continue; };
        if sources.len() != next.len() { return None; }
        for source in &sources {
            let (matching, anchors) = match_source(source, &sources, next)?;
            old.push(*source);
            new.push(matching);
            roles.push(Role { schema: schema.clone(), anchors, shared_schema: sources.len() > 1 });
        }
    }
    if !(2..=MAX_ROLES).contains(&roles.len()) { return None; }
    let unique: HashSet<_> = new.iter().map(|source| &source.key).collect();
    if unique.len() != new.len() { return None; }
    if old.iter().any(|source| !contributes(source, &old, first, second))
        || new.iter().any(|source| !contributes(source, &new, second, first)) { return None; }

    // Keep observed same-batch content joins only when supported by both
    // independent examples. Independent exports can instead rely on ordering.
    let mut cohesion = Vec::new();
    for i in 0..roles.len() {
        for j in i + 1..roles.len() {
            if joint_value(old[i], old[j], new[i], new[j]) && joint_value(new[i], new[j], old[i], old[j]) {
                cohesion.push((i, j));
            }
        }
    }
    let known_values = old.iter().chain(&new).flat_map(|source| source.values.iter().cloned()).collect();
    let historical_keys = old.iter().chain(&new).map(|source| source.key.clone())
        .chain([first.key.clone(), second.key.clone()]).collect();
    let span = time_span(&old).max(time_span(&new));
    let gap = second.modified.duration_since(first.modified).ok()?;
    let max_batch_span = span.saturating_mul(3).max(Duration::from_secs(30)).min(gap.max(span));
    let examples = vec![
        Example { batch: batch(&old), output: sheet(first, "output_1") },
        Example { batch: batch(&new), output: sheet(second, "output_1") },
    ];
    let candidate = Candidate {
        id: digest(&(&examples[0].batch.id, &first.key, &examples[1].batch.id, &second.key)),
        title: "重复的多来源表格汇总".into(),
        examples,
    };
    Some(Learned { candidate, output_schema: second.schema.clone(), roles, cohesion,
        known_values, historical_keys, last_output: second.modified, max_batch_span })
}

fn match_source<'a>(source: &Record, before: &[&Record], after: &[&'a Record]) -> Option<(&'a Record, HashSet<String>)> {
    if before.len() == 1 {
        let matched = after[0];
        return Some((matched, source.values.intersection(&matched.values).cloned().collect()));
    }
    let matches: Vec<_> = after.iter().filter_map(|&possible| {
        let anchors: HashSet<_> = source.values.intersection(&possible.values).filter(|value| {
            before.iter().all(|other| other.key == source.key || !other.values.contains(*value))
                && after.iter().all(|other| other.key == possible.key || !other.values.contains(*value))
        }).cloned().collect();
        (!anchors.is_empty()).then_some((possible, anchors))
    }).collect();
    if matches.len() == 1 { matches.into_iter().next() } else { None }
}

fn joint_value(a: &Record, b: &Record, other_a: &Record, other_b: &Record) -> bool {
    a.values.intersection(&b.values).any(|value| !other_a.values.contains(value) && !other_b.values.contains(value))
}

fn time_span(records: &[&Record]) -> Duration {
    let earliest = records.iter().map(|record| record.modified).min().unwrap_or(SystemTime::UNIX_EPOCH);
    let latest = records.iter().map(|record| record.modified).max().unwrap_or(earliest);
    latest.duration_since(earliest).unwrap_or_default()
}

enum RoleMatch { Exact(usize), Unrelated, Ambiguous }

fn matching_role(roles: &[Role], record: &Record) -> RoleMatch {
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    let mut unanchored_exact = false;
    for (index, role) in roles.iter().enumerate() {
        let anchored = !role.anchors.is_disjoint(&record.values);
        if role.shared_schema && !anchored {
            unanchored_exact |= role.schema == record.schema;
            continue;
        }
        if role.schema == record.schema {
            exact.push(index);
            continue;
        }
        let shared = role.schema.intersection(&record.schema).count();
        let width = role.schema.len().max(record.schema.len());
        if (shared >= 2 && shared * 3 >= width * 2) || (anchored && shared >= 1 && shared * 2 >= width) {
            partial.push(index);
        }
    }
    if exact.len() == 1 { return RoleMatch::Exact(exact[0]); }
    if exact.is_empty() && partial.len() == 1 && !unanchored_exact { return RoleMatch::Exact(partial[0]); }
    if exact.len() > 1 || partial.len() > 1 || unanchored_exact { return RoleMatch::Ambiguous; }
    RoleMatch::Unrelated
}

fn matches_output(group: &[&Record], output: &Record) -> bool {
    group.iter().all(|record| record.values.intersection(&output.values).count() >= 2)
}

fn future_batches(learned: &Learned, records: &[&Record]) -> Vec<Batch> {
    let mut open = vec![None; learned.roles.len()];
    let mut complete: Vec<Vec<&Record>> = Vec::new();
    for &record in records {
        if record.modified <= learned.last_output || learned.historical_keys.contains(&record.key) { continue; }
        if record.schema == learned.output_schema {
            let corresponding: Vec<_> = complete.iter().enumerate().filter_map(|(index, group)| {
                (record.modified > group.iter().map(|source| source.modified).max()? && matches_output(group, record)).then_some(index)
            }).collect();
            if corresponding.len() > 1 { return Vec::new(); }
            if let Some(&index) = corresponding.first() {
                complete.remove(index);
                continue;
            }
            if !learned.roles.iter().any(|role| role.schema == record.schema) {
                if complete.is_empty() { continue; }
                return Vec::new();
            }
        }
        let index = match matching_role(&learned.roles, record) {
            RoleMatch::Exact(index) => index,
            RoleMatch::Unrelated => continue,
            RoleMatch::Ambiguous => return Vec::new(),
        };
        // More than one possible file for a missing role makes the entire
        // unfinished group ambiguous. Never borrow across that boundary.
        if open[index].is_some() { return Vec::new(); }
        open[index] = Some(record);
        if open.iter().all(Option::is_some) {
            let group: Vec<&Record> = open.iter().copied().flatten().collect();
            if time_span(&group) > learned.max_batch_span || learned.cohesion.iter().any(|&(i, j)| {
                !group[i].values.intersection(&group[j].values).any(|value| !learned.known_values.contains(value))
            }) { return Vec::new(); }
            complete.push(group);
            open.fill(None);
        }
    }
    // Candidate is already fixed. Keep complete earlier groups available even
    // if the next group is still awaiting a source.
    complete.iter().map(|group| batch(group)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};
    use std::io::Write;
    use uuid::Uuid;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("lizi-discovery-{}", Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, timestamp: u64, data: &str) {
            let mut file = File::create(self.0.join(name)).unwrap();
            file.write_all(data.as_bytes()).unwrap();
            file.sync_all().unwrap();
            let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + timestamp);
            file.set_times(FileTimes::new().set_modified(modified)).unwrap();
        }

        fn poll(&self, detector: &mut Detector) -> Discovery {
            detector.poll(&self.0).unwrap();
            detector.poll(&self.0).unwrap()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    fn inputs(dir: &TestDir, names: [&str; 2], offset: u64, suffix: &str, reverse: bool) {
        let a = if reverse {
            format!("material,batch,alpha\nmatter-{suffix},link-{suffix},item-{suffix}\n")
        } else {
            format!("alpha,batch,material\nitem-{suffix},link-{suffix},matter-{suffix}\n")
        };
        let b = if reverse {
            format!("descriptor,batch,subject\nabout-{suffix},link-{suffix},record-{suffix}\n")
        } else {
            format!("subject,batch,descriptor\nrecord-{suffix},link-{suffix},about-{suffix}\n")
        };
        dir.write(names[0], offset, &a);
        dir.write(names[1], offset + 1, &b);
    }

    fn output(dir: &TestDir, name: &str, offset: u64, suffix: &str, reverse: bool) {
        let data = if reverse {
            format!("context,detail,code\nlink-{suffix},matter-{suffix},item-{suffix}\nlink-{suffix},about-{suffix},record-{suffix}\n")
        } else {
            format!("code,detail,context\nitem-{suffix},matter-{suffix},link-{suffix}\nrecord-{suffix},about-{suffix},link-{suffix}\n")
        };
        dir.write(name, offset + 2, &data);
    }

    fn episode(dir: &TestDir, names: [&str; 3], offset: u64, suffix: &str, reverse: bool) {
        inputs(dir, [names[0], names[1]], offset, suffix, reverse);
        output(dir, names[2], offset, suffix, reverse);
    }

    fn history(dir: &TestDir) {
        episode(dir, ["mango.csv", "f27.csv", "random.csv"], 100, "old-a", false);
        episode(dir, ["confetti.csv", "z9.csv", "rain.csv"], 200, "old-b", true);
    }

    #[test]
    fn unrelated_files_and_arbitrary_names_still_find_a_single_candidate() {
        let dir = TestDir::new();
        history(&dir);
        dir.write("irrelevant.csv", 101, "lamp,shade\nblue,large\n");
        dir.write("another.csv", 201, "lamp,shade\ngreen,small\n");
        dir.write("secret.csv", 300, "bad,thing\nignored,ignored\n");
        dir.write("~$stage.csv", 301, "bad,thing\nignored,ignored\n");
        dir.write(".invisible.tsv", 302, "other\tignored\nhello\tignored\n");
        dir.write("notes.txt", 300, "stray text");
        let mut detector = Detector::default();
        assert!(detector.poll(&dir.0).unwrap().candidate.is_none());
        let result = detector.poll(&dir.0).unwrap();
        assert_eq!(result.scanned, 8);
        let candidate = result.candidate.unwrap();
        assert_eq!(candidate.examples.len(), 2);
        assert!(result.batches.is_empty());
        for example in &candidate.examples {
            assert_eq!(example.batch.files.len(), 2);
            assert_eq!(example.batch.files[0].alias, "source_1.csv");
            assert_eq!(example.batch.files[1].alias, "source_2.csv");
        }
        assert_eq!(detector.poll(&dir.0).unwrap().candidate.unwrap().id, candidate.id);
    }

    #[test]
    fn observes_live_episodes_and_waits_for_a_complete_drifted_batch() {
        let dir = TestDir::new();
        let mut detector = Detector::default();
        episode(&dir, ["x.csv", "y.csv", "z.csv"], 100, "old-a", false);
        assert!(dir.poll(&mut detector).candidate.is_none());
        inputs(&dir, ["q.csv", "r.csv"], 200, "old-b", true);
        assert!(dir.poll(&mut detector).candidate.is_none());
        output(&dir, "s.csv", 200, "old-b", true);
        let initial = dir.poll(&mut detector).candidate.unwrap();
        dir.write("new-layout.tsv", 300, "new-name\tmaterial\tbatch\nitem-final\tmatter-final\tlink-final\n");
        assert!(dir.poll(&mut detector).batches.is_empty());
        dir.write("different.csv", 301, "descriptor,batch,subject\nabout-final,link-final,record-final\n");
        let result = dir.poll(&mut detector);
        assert_eq!(result.candidate.unwrap().id, initial.id);
        assert_eq!(result.batches.len(), 1);
        let observed = &result.batches[0];
        assert_eq!(observed.files[0].alias, "source_1.tsv");
        assert_eq!(observed.files[0].table["columns"], serde_json::json!(["new-name", "material", "batch"]));
        assert_eq!(observed.files[1].alias, "source_2.csv");
        let repeated = detector.poll(&dir.0).unwrap();
        assert_eq!(repeated.batches[0].id, observed.id);
    }

    #[test]
    fn shared_column_layout_requires_a_unique_content_anchor() {
        let dir = TestDir::new();
        for (index, (offset, suffix)) in [(100, "earlier"), (200, "later")].iter().enumerate() {
            dir.write(&format!("a{index}.csv"), *offset, &format!("track,site,object\nmark-{suffix}-one,station-north,obj-{suffix}-one\n"));
            dir.write(&format!("b{index}.csv"), *offset + 1, &format!("site,object,track\nstation-south,obj-{suffix}-two,mark-{suffix}-two\n"));
            dir.write(&format!("c{index}.csv"), *offset + 2, &format!("record,thing\nmark-{suffix}-one,obj-{suffix}-one\nmark-{suffix}-two,obj-{suffix}-two\n"));
        }
        let mut detector = Detector::default();
        let initial = dir.poll(&mut detector).candidate.unwrap();
        let historical = &initial.examples[0].batch.files;
        dir.write("first-today.csv", 300, "track,site,object\nmark-final-two,station-south,obj-final-two\n");
        dir.write("second-today.tsv", 301, "object\ttrack\tsite\nobj-final-one\tmark-final-one\tstation-north\n");
        let result = dir.poll(&mut detector);
        assert_eq!(result.batches.len(), 1);
        for (old, new) in historical.iter().zip(&result.batches[0].files) {
            let old_values = old.table["rows"][0].as_array().unwrap();
            let new_values = new.table["rows"][0].as_array().unwrap();
            let anchor = old_values.iter().find(|value| value.as_str().unwrap().starts_with("station-")).unwrap();
            assert!(new_values.contains(anchor));
        }
    }

    #[test]
    fn identical_copy_and_human_output_do_not_submit_an_extra_batch() {
        let dir = TestDir::new();
        history(&dir);
        let mut detector = Detector::default();
        let candidate = dir.poll(&mut detector).candidate.unwrap();
        inputs(&dir, ["today-one.csv", "today-two.csv"], 300, "today", false);
        let discovered = dir.poll(&mut detector);
        assert_eq!(discovered.batches.len(), 1);
        dir.write("renamed.tsv", 303, "material\talpha\tbatch\nmatter-today\titem-today\tlink-today\n");
        let copied = dir.poll(&mut detector);
        assert_eq!(copied.batches[0].id, discovered.batches[0].id);
        output(&dir, "manual-result.csv", 310, "today", false);
        let completed = dir.poll(&mut detector);
        assert!(completed.batches.is_empty());
        assert_eq!(completed.candidate.unwrap().id, candidate.id);
    }

    #[test]
    fn duplicate_content_does_not_count_as_independent_history() {
        let dir = TestDir::new();
        episode(&dir, ["a.csv", "b.csv", "c.csv"], 100, "same", false);
        episode(&dir, ["red.csv", "green.csv", "yellow.csv"], 200, "same", true);
        let mut detector = Detector::default();
        assert!(dir.poll(&mut detector).candidate.is_none());
    }

    #[test]
    fn repeating_schema_and_modification_order_without_content_evidence_are_noise() {
        let dir = TestDir::new();
        inputs(&dir, ["a.csv", "b.csv"], 100, "old-a", false);
        output(&dir, "c.csv", 100, "unrelated-a", false);
        inputs(&dir, ["d.csv", "e.csv"], 200, "old-b", false);
        output(&dir, "f.csv", 200, "unrelated-b", false);
        let nested = dir.0.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("nested.csv"), "test,value\nnested,no\n").unwrap();
        let mut detector = Detector::default();
        let result = dir.poll(&mut detector);
        assert!(result.candidate.is_none());
        assert_eq!(result.scanned, 6);
    }

    #[test]
    fn overlapping_complete_workflows_and_mixed_future_roles_are_ambiguous() {
        let dir = TestDir::new();
        history(&dir);
        let mut detector = Detector::default();
        assert!(dir.poll(&mut detector).candidate.is_some());
        dir.write("one.csv", 300, "alpha,batch,material\nitem-one,link-one,matter-one\n");
        dir.write("two.csv", 301, "alpha,batch,material\nitem-two,link-two,matter-two\n");
        dir.write("three.csv", 302, "subject,batch,descriptor\nrecord-two,link-two,about-two\n");
        assert!(dir.poll(&mut detector).batches.is_empty());
        for (index, offset) in [400, 500].iter().enumerate() {
            dir.write(&format!("other-a{index}.csv"), *offset, &format!("m,n\nred-{index},blue-{index}\n"));
            dir.write(&format!("other-b{index}.csv"), *offset + 1, &format!("p,q\nblack-{index},white-{index}\n"));
            dir.write(&format!("other-c{index}.csv"), *offset + 2, &format!("x,y\nred-{index},blue-{index}\nblack-{index},white-{index}\n"));
        }
        let mut fresh = Detector::default();
        assert!(dir.poll(&mut fresh).candidate.is_none());
    }
}
