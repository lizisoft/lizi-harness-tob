use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use lizi_sandbox::{file_digest, has_multiple_links, with_path_lock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

const MAX_TABLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_INPUT_FILES: usize = 256;
const MAX_COLUMNS: usize = 1024;
const MAX_ROWS: usize = 100_000;
const MAX_CELLS: usize = 1_000_000;
const RESULT_FILE: &str = "result.csv";
const SEAL_FILE: &str = "seal.json";
const COMPARISON_FILE: &str = "comparison.json";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn from_value(value: &Value) -> Result<Self> {
        let table: Self = serde_json::from_value(value.clone()).context("invalid table shape")?;
        table.validate()?;
        Ok(table)
    }

    fn validate(&self) -> Result<()> {
        validate_columns(&self.columns)?;
        ensure!(self.rows.len() <= MAX_ROWS, "table exceeds row limit");
        ensure!(self.rows.len() * self.columns.len() <= MAX_CELLS, "table exceeds cell limit");
        let mut text_bytes = self.columns.iter().map(String::len).sum::<usize>();
        for (index, row) in self.rows.iter().enumerate() {
            ensure!(row.len() == self.columns.len(), "row {} has {} cells, expected {}", index + 1, row.len(), self.columns.len());
            ensure!(row.iter().all(|cell| !cell.contains('\0')), "row {} contains a NUL character", index + 1);
            for cell in row {
                text_bytes = text_bytes.saturating_add(cell.len());
                ensure!(text_bytes <= MAX_TABLE_BYTES, "table exceeds text byte limit");
            }
        }
        Ok(())
    }
}

fn validate_columns(columns: &[String]) -> Result<()> {
    ensure!(!columns.is_empty(), "table has no columns");
    ensure!(columns.len() <= MAX_COLUMNS, "table exceeds column limit");
    ensure!(columns.iter().map(String::len).sum::<usize>() <= MAX_TABLE_BYTES, "table header exceeds byte limit");
    let mut seen = HashSet::new();
    for column in columns {
        ensure!(!column.trim().is_empty() && !column.contains('\0'), "invalid empty or NUL column name");
        ensure!(seen.insert(column), "duplicate column name: {column:?}");
    }
    Ok(())
}

pub fn validate_table(table: &Value) -> Result<()> {
    Table::from_value(table).map(|_| ())
}

fn format_for_name(name: &str) -> Result<&'static str> {
    ensure!(
        !name.is_empty() && !name.starts_with('.') && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '\0'])
            && Path::new(name).components().count() == 1,
        "illegal table file name: {name:?}"
    );
    match Path::new(name).extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("csv") => Ok("csv"),
        Some(extension) if extension.eq_ignore_ascii_case("tsv") => Ok("tsv"),
        _ => bail!("unsupported table file: {name:?}; expected .csv or .tsv"),
    }
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || metadata.file_type().is_symlink()
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn check_visible(path: &Path, metadata: &Metadata) -> Result<()> {
    let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| anyhow!("non-UTF-8 or missing file name: {}", path.display()))?;
    ensure!(!name.starts_with('.'), "hidden path rejected: {}", path.display());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        ensure!(metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN == 0, "hidden path rejected: {}", path.display());
    }
    #[cfg(not(windows))]
    let _ = metadata;
    Ok(())
}

/// Inspect the entire path without following links. The working directory/OS
/// ancestors may themselves be hidden, but the table or input root may not be.
pub(crate) fn checked_path(path: &Path, is_directory: bool) -> Result<PathBuf> {
    ensure!(path.components().all(|part| !matches!(part, Component::ParentDir)), "parent traversal rejected: {}", path.display());
    let absolute = if path.is_absolute() { path.to_owned() } else { std::env::current_dir()?.join(path) };
    for ancestor in absolute.ancestors().collect::<Vec<_>>().into_iter().rev() {
        // Windows drive prefix without a root is not an inspectable path.
        if ancestor.as_os_str().is_empty() || !ancestor.has_root() { continue; }
        let metadata = fs::symlink_metadata(ancestor).with_context(|| format!("cannot inspect {}", ancestor.display()))?;
        ensure!(!is_link(&metadata), "link or reparse point rejected: {}", ancestor.display());
    }
    let metadata = fs::symlink_metadata(&absolute)?;
    ensure!(if is_directory { metadata.is_dir() } else { metadata.is_file() }, "unexpected path type: {}", absolute.display());
    check_visible(&absolute, &metadata)?;
    if !is_directory {
        ensure!(!has_multiple_links(&absolute)?, "hard-linked file rejected: {}", absolute.display());
    }
    absolute.canonicalize().with_context(|| format!("cannot resolve {}", absolute.display()))
}

fn read_regular(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let path = checked_path(path, false)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut file = options.open(&path)?;
    let before = file.metadata()?;
    ensure!(before.is_file() && !is_link(&before), "file changed before read: {}", path.display());
    ensure!(before.len() <= max_bytes as u64, "file exceeds byte limit: {}", path.display());
    let mut bytes = Vec::new();
    Read::by_ref(&mut file).take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max_bytes && bytes.len() as u64 == before.len(), "file changed during read: {}", path.display());
    let after = file.metadata()?;
    ensure!(after.len() == before.len() && after.modified()? == before.modified()?, "file changed during read: {}", path.display());
    drop(file);
    ensure!(checked_path(&path, false)? == path, "file changed during read: {}", path.display());
    Ok(bytes)
}

/// Read a pure, flat input directory and bind each parsed table to a manifest
/// of the exact bytes read. Individual files are not discovered recursively.
pub fn load_inputs_with_manifest(dir: &Path) -> Result<(Value, Value)> {
    let dir = checked_path(dir, true)?;
    let mut inputs = Map::new();
    let mut manifest = BTreeMap::new();
    let mut seen_names = HashSet::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        ensure!(inputs.len() < MAX_INPUT_FILES, "input directory exceeds file limit");
        let name = entry.file_name().into_string().map_err(|_| anyhow!("input name is not UTF-8"))?;
        let format = format_for_name(&name)?;
        ensure!(seen_names.insert(name.to_lowercase()), "ambiguous input file name: {name:?}");
        let path = checked_path(&entry.path(), false)?;
        ensure!(path.parent() == Some(dir.as_path()), "input file escapes input directory");
        let bytes = read_regular(&path, MAX_TABLE_BYTES)?;
        let table = parse_table(&bytes, format).with_context(|| format!("invalid input {name:?}"))?;
        manifest.insert(name.clone(), json!({"format":format,"sha256":file_digest(&bytes),"bytes":bytes.len()}));
        inputs.insert(name, serde_json::to_value(table)?);
    }
    ensure!(!inputs.is_empty(), "input directory contains no tables");
    // Reject changed entry sets instead of returning an incomplete directory snapshot.
    let current_names: HashSet<_> = fs::read_dir(&dir)?.map(|entry| entry.map(|entry| entry.file_name())).collect::<std::io::Result<_>>()?;
    ensure!(current_names.len() == inputs.len() && inputs.keys().all(|name| current_names.contains(std::ffi::OsStr::new(name))), "input directory changed during read");
    Ok((Value::Object(inputs), serde_json::to_value(manifest)?))
}

pub fn load_inputs(dir: &Path) -> Result<Value> {
    Ok(load_inputs_with_manifest(dir)?.0)
}

pub fn load_report(path: &Path) -> Result<Value> {
    Ok(load_report_with_manifest(path)?.0)
}

pub fn load_report_with_manifest(path: &Path) -> Result<(Value, Value)> {
    let path = checked_path(path, false)?;
    let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| anyhow!("report file name is not UTF-8"))?;
    let format = format_for_name(name)?;
    let bytes = read_regular(&path, MAX_TABLE_BYTES)?;
    let report = serde_json::to_value(parse_table(&bytes, format)?)?;
    let manifest = json!({"path":path,"format":format,"sha256":file_digest(&bytes),"bytes":bytes.len()});
    Ok((report, manifest))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldState { Start, Unquoted, Quoted, ClosedQuote }

fn parse_table(bytes: &[u8], format: &str) -> Result<Table> {
    let text = std::str::from_utf8(bytes).context("table must be valid UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let delimiter = if format == "tsv" { '\t' } else { ',' };
    let mut chars = text.chars().peekable();
    let mut state = FieldState::Start;
    let mut field = String::new();
    let mut row = Vec::new();
    let mut records = Vec::new();
    let mut cells = 0usize;
    let mut ended_record = true;
    while let Some(ch) = chars.next() {
        if state == FieldState::Quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    state = FieldState::ClosedQuote;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        if ch == delimiter {
            row.push(std::mem::take(&mut field));
            ensure!(row.len() < MAX_COLUMNS, "table exceeds column limit");
            cells += 1;
            ensure!(cells <= MAX_CELLS + MAX_COLUMNS, "table exceeds cell limit");
            state = FieldState::Start;
            ended_record = false;
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') { chars.next(); }
            row.push(std::mem::take(&mut field));
            cells += 1;
            ensure!(cells <= MAX_CELLS + MAX_COLUMNS, "table exceeds cell limit");
            records.push(std::mem::take(&mut row));
            ensure!(records.len() <= MAX_ROWS + 1, "table exceeds row limit");
            state = FieldState::Start;
            ended_record = true;
        } else if ch == '"' {
            ensure!(state == FieldState::Start, "unexpected quote in record {}", records.len() + 1);
            state = FieldState::Quoted;
            ended_record = false;
        } else {
            ensure!(state != FieldState::ClosedQuote, "unexpected data after closing quote in record {}", records.len() + 1);
            field.push(ch);
            state = FieldState::Unquoted;
            ended_record = false;
        }
    }
    ensure!(state != FieldState::Quoted, "unterminated quoted field");
    if !ended_record {
        row.push(field);
        ensure!(cells < MAX_CELLS + MAX_COLUMNS, "table exceeds cell limit");
        records.push(row);
    }
    ensure!(!records.is_empty(), "table has no header row");
    let mut records = records.into_iter();
    let table = Table { columns: records.next().expect("checked header"), rows: records.collect() };
    table.validate()?;
    Ok(table)
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileContract { format: String, columns: Vec<String> }

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct InputContract { version: u32, files: BTreeMap<String, FileContract> }

fn derive_contract(inputs: &Value) -> Result<InputContract> {
    let object = inputs.as_object().ok_or_else(|| anyhow!("inputs must be an object keyed by file name"))?;
    ensure!(!object.is_empty() && object.len() <= MAX_INPUT_FILES, "invalid input table count");
    let mut files = BTreeMap::new();
    let mut seen_names = HashSet::new();
    for (name, value) in object {
        let format = format_for_name(name)?.to_owned();
        ensure!(seen_names.insert(name.to_lowercase()), "ambiguous input name: {name:?}");
        let table = Table::from_value(value).with_context(|| format!("invalid input {name:?}"))?;
        files.insert(name.clone(), FileContract { format, columns: table.columns });
    }
    Ok(InputContract { version: 1, files })
}

pub fn contract(inputs: &Value) -> Result<Value> {
    Ok(serde_json::to_value(derive_contract(inputs)?)?)
}

pub fn check_contract(inputs: &Value, expected: &Value) -> Result<()> {
    let actual = derive_contract(inputs)?;
    let expected: InputContract = serde_json::from_value(expected.clone()).context("invalid input contract")?;
    ensure!(expected.version == 1 && !expected.files.is_empty() && expected.files.len() <= MAX_INPUT_FILES, "unsupported or empty input contract");
    let mut seen_names = HashSet::new();
    for (name, file) in &expected.files {
        ensure!(format_for_name(name)? == file.format && seen_names.insert(name.to_lowercase()), "invalid contract file name or format: {name:?}");
        validate_columns(&file.columns)?;
    }
    let mut differences = Vec::new();
    for (name, wanted) in &expected.files {
        if let Some(found) = actual.files.get(name) {
            if wanted != found {
                differences.push(format!("changed structure in {name:?}: expected {} {:?}, got {} {:?}", wanted.format, wanted.columns, found.format, found.columns));
            }
        } else {
            differences.push(format!("missing input file {name:?}"));
        }
    }
    for name in actual.files.keys() {
        if !expected.files.contains_key(name) { differences.push(format!("unknown input file {name:?}")); }
    }
    ensure!(differences.is_empty(), "input contract mismatch: {}", differences.join("; "));
    Ok(())
}

pub fn validate_output(output: &Value, expected_table: &Value) -> Result<()> {
    let actual = Table::from_value(output)?;
    let columns = if expected_table.get("rows").is_some() {
        Table::from_value(expected_table)?.columns
    } else {
        let object = expected_table.as_object().ok_or_else(|| anyhow!("output contract must include columns"))?;
        ensure!(object.keys().all(|key| key == "columns" || key == "format"), "unknown output contract field");
        if let Some(format) = object.get("format") { ensure!(format.as_str() == Some("csv"), "unsupported output format"); }
        let columns: Vec<String> = serde_json::from_value(object.get("columns").cloned().ok_or_else(|| anyhow!("missing output columns"))?)?;
        validate_columns(&columns)?;
        columns
    };
    ensure!(actual.columns == columns, "output columns mismatch: expected {:?}, got {:?}", columns, actual.columns);
    Ok(())
}

fn encode_csv(table: &Table) -> Result<Vec<u8>> {
    let mut csv = String::new();
    for row in std::iter::once(&table.columns).chain(&table.rows) {
        for (index, cell) in row.iter().enumerate() {
            if index != 0 { csv.push(','); }
            csv.push('"');
            for ch in cell.chars() {
                if ch == '"' { csv.push('"'); }
                csv.push(ch);
                ensure!(csv.len() <= MAX_TABLE_BYTES, "output CSV exceeds byte limit");
            }
            csv.push('"');
        }
        csv.push_str("\r\n");
        ensure!(csv.len() <= MAX_TABLE_BYTES, "output CSV exceeds byte limit");
    }
    Ok(csv.into_bytes())
}

fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!("refusing to replace existing evidence: {}", path.display()),
        Err(error) => Err(error.into()),
    }
}

/// Publish a complete, synced file with no replace semantics. The temporary
/// file belongs to this operation; an existing target is never removed.
fn publish_new(target: &Path, bytes: &[u8]) -> Result<()> {
    let directory = target.parent().ok_or_else(|| anyhow!("evidence has no parent directory"))?;
    let temporary = directory.join(format!("evidence-{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let write_result: Result<()> = (|| { file.write_all(bytes)?; file.sync_all()?; Ok(()) })();
    drop(file);
    if let Err(error) = write_result {
        fs::remove_file(&temporary)?;
        return Err(error);
    }
    let publish_result = fs::hard_link(&temporary, target);
    fs::remove_file(&temporary)?;
    publish_result.with_context(|| format!("could not publish new evidence {}", target.display()))?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Seal {
    version: u32,
    file: String,
    sha256: String,
    bytes: usize,
    sealed_at: DateTime<Utc>,
    columns: Vec<String>,
    rows: usize,
}

pub fn seal(day_dir: &Path, output: &Value) -> Result<Value> {
    let day_dir = checked_path(day_dir, true)?;
    let marker = day_dir.join(SEAL_FILE);
    with_path_lock(&marker, || {
        let result = day_dir.join(RESULT_FILE);
        require_absent(&result)?;
        require_absent(&marker)?;
        require_absent(&day_dir.join(COMPARISON_FILE))?;
        let table = Table::from_value(output)?;
        let bytes = encode_csv(&table)?;
        publish_new(&result, &bytes)?;
        let persisted = read_regular(&result, MAX_TABLE_BYTES)?;
        ensure!(persisted == bytes && parse_table(&persisted, "csv")? == table, "sealed CSV readback differs from submitted table");
        let seal = Seal { version: 1, file: RESULT_FILE.to_owned(), sha256: file_digest(&persisted), bytes: persisted.len(), sealed_at: Utc::now(), columns: table.columns, rows: table.rows.len() };
        publish_new(&marker, &serde_json::to_vec_pretty(&seal)?)?;
        let (verified, _) = load_verified(&day_dir)?;
        ensure!(verified == seal, "seal readback differs from submitted evidence");
        Ok(serde_json::to_value(verified)?)
    })
}

fn load_verified(day_dir: &Path) -> Result<(Seal, Table)> {
    let bytes = read_regular(&day_dir.join(SEAL_FILE), MAX_TABLE_BYTES).context("sealed output is required before comparison")?;
    let seal: Seal = serde_json::from_slice(&bytes).context("invalid seal record")?;
    ensure!(seal.version == 1 && seal.file == RESULT_FILE && seal.sealed_at <= Utc::now(), "invalid seal identity or timestamp");
    let bytes = read_regular(&day_dir.join(RESULT_FILE), MAX_TABLE_BYTES)?;
    ensure!(bytes.len() == seal.bytes && file_digest(&bytes) == seal.sha256, "sealed result hash or byte count mismatch");
    let table = parse_table(&bytes, "csv")?;
    ensure!(table.columns == seal.columns && table.rows.len() == seal.rows, "sealed result structure mismatch");
    Ok((seal, table))
}

pub fn verify_seal(day_dir: &Path) -> Result<Value> {
    let day_dir = checked_path(day_dir, true)?;
    Ok(serde_json::to_value(load_verified(&day_dir)?.0)?)
}

fn compare_tables(actual: &Table, expected: &Table) -> Value {
    let mut header_diffs = Vec::new();
    for index in 0..actual.columns.len().max(expected.columns.len()) {
        let found = actual.columns.get(index);
        let wanted = expected.columns.get(index);
        if found != wanted { header_diffs.push(json!({"column":index+1,"expected":wanted,"actual":found})); }
    }
    let mut matching_cells = 0usize;
    let mut total_cells = 0usize;
    let mut cell_diffs = Vec::new();
    for row_index in 0..actual.rows.len().max(expected.rows.len()) {
        let found_row = actual.rows.get(row_index);
        let wanted_row = expected.rows.get(row_index);
        let width = found_row.map_or(0, Vec::len).max(wanted_row.map_or(0, Vec::len));
        for column_index in 0..width {
            let found = found_row.and_then(|row| row.get(column_index));
            let wanted = wanted_row.and_then(|row| row.get(column_index));
            total_cells += 1;
            if found == wanted { matching_cells += 1; }
            else { cell_diffs.push(json!({"row":row_index+1,"column":column_index+1,"expected":wanted,"actual":found})); }
        }
    }
    let equal = header_diffs.is_empty() && cell_diffs.is_empty();
    let cell_match_rate = if total_cells > 0 { matching_cells as f64 / total_cells as f64 } else if header_diffs.is_empty() { 1.0 } else { 0.0 };
    json!({"equal":equal,"first_success_rate":if equal {1.0} else {0.0},"cell_match_rate":cell_match_rate,"matching_cells":matching_cells,"total_cells":total_cells,"expected_rows":expected.rows.len(),"actual_rows":actual.rows.len(),"expected_columns":expected.columns,"actual_columns":actual.columns,"row_count_delta":actual.rows.len() as i64-expected.rows.len() as i64,"column_count_delta":actual.columns.len() as i64-expected.columns.len() as i64,"header_diffs":header_diffs,"cell_diffs":cell_diffs})
}

/// Only this evidence-side operation accepts an external reference for a blind
/// day. It must verify the previously published seal before inspecting the
/// reference path, and it never publishes reference data into the runner work.
pub fn compare_sealed(day_dir: &Path, reference: &Path) -> Result<Value> {
    let day_dir = checked_path(day_dir, true)?;
    let comparison = day_dir.join(COMPARISON_FILE);
    with_path_lock(&day_dir.join(SEAL_FILE), || {
        let (seal, actual) = load_verified(&day_dir)?;
        require_absent(&comparison)?;
        let reference = checked_path(reference, false)?;
        ensure!(!reference.starts_with(&day_dir), "reference must be physically separate from the day evidence directory");
        let name = reference.file_name().and_then(|name| name.to_str()).ok_or_else(|| anyhow!("reference name is not UTF-8"))?;
        let format = format_for_name(name)?;
        let bytes = read_regular(&reference, MAX_TABLE_BYTES)?;
        let imported_at = Utc::now();
        let expected = parse_table(&bytes, format).context("invalid independent reference table")?;
        let mut result = compare_tables(&actual, &expected);
        let object = result.as_object_mut().expect("comparison is an object");
        object.insert("version".to_owned(), json!(1));
        object.insert("compared_at".to_owned(), json!(Utc::now()));
        object.insert("reference".to_owned(), json!({"path":reference,"sha256":file_digest(&bytes),"bytes":bytes.len(),"imported_at":imported_at}));
        object.insert("sealed".to_owned(), serde_json::to_value(&seal)?);
        ensure!(load_verified(&day_dir)?.0 == seal, "sealed output changed during comparison");
        let evidence = serde_json::to_vec_pretty(&result)?;
        publish_new(&comparison, &evidence)?;
        ensure!(read_regular(&comparison, evidence.len())? == evidence, "comparison evidence changed during readback");
        Ok(result)
    })
}

#[cfg(test)]
mod tests;
