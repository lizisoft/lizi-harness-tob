use super::*;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("lizi-tables-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn directory(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).unwrap();
        path
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn table() -> Value {
    json!({"columns":["Key","Description"],"rows":[["001","  literal, \"quoted\"\r\ntext\t "]]})
}

#[test]
fn load_csv_tsv_and_manifest_preserve_all_cells() {
    let temp = TestDirectory::new();
    let input = temp.directory("input");
    let csv = b"\xef\xbb\xbfKey,Description\r\n001,\"  literal, \"\"quoted\"\"\r\ntext\t \"\r\n";
    fs::write(input.join("combined.csv"), csv).unwrap();
    let tsv = b"Key\tDescription\r\n001\t\"  literal, \"\"quoted\"\"\r\ntext\t \"\r\n";
    fs::write(input.join("combined.tsv"), tsv).unwrap();
    let (parsed, manifest) = load_inputs_with_manifest(&input).unwrap();
    assert_eq!(parsed["combined.csv"], table());
    assert_eq!(parsed["combined.tsv"], table());
    assert_eq!(manifest["combined.csv"]["sha256"], file_digest(csv));
    assert_eq!(manifest["combined.tsv"]["sha256"], file_digest(tsv));
    assert_eq!(load_inputs(&input).unwrap(), parsed);
    assert_eq!(load_report(&input.join("combined.csv")).unwrap(), table());
    assert_eq!(parse_table(b"A,B\n,\n", "csv").unwrap().rows, vec![vec!["", ""]]);
    assert!(parse_table(b"A,B\nx,\"unterminated", "csv").is_err());
    assert!(parse_table(b"A,B\nx,\"closed\"extra", "csv").is_err());
    assert!(parse_table(b"A,B\nx,z\"invalid", "csv").is_err());
    assert!(parse_table(b"A,A\n1,2", "csv").is_err());
    assert!(parse_table(b"A,B\n1", "csv").is_err());
}

#[test]
fn reject_hidden_nested_and_linked_inputs_and_parent_traversal() {
    let temp = TestDirectory::new();
    let input = temp.directory("input");
    let csv = input.join("data.csv");
    fs::write(&csv, "Key\n01\n").unwrap();
    fs::write(input.join(".hidden.csv"), "Key\n02\n").unwrap();
    assert!(load_inputs(&input).is_err());
    fs::remove_file(input.join(".hidden.csv")).unwrap();
    let child = input.join("new.csv");
    fs::create_dir(&child).unwrap();
    assert!(load_inputs(&input).is_err());
    fs::remove_dir(&child).unwrap();
    let linked = input.join("alias.csv");
    fs::hard_link(&csv, &linked).unwrap();
    assert!(load_inputs(&input).is_err());
    fs::remove_file(&linked).unwrap();
    assert!(load_inputs(&input.join("..").join("input")).is_err());
    fs::write(input.join("notes.txt"), "not a table").unwrap();
    assert!(load_inputs(&input).is_err());
}

#[test]
fn structure_contract_rejects_every_change_and_malformed_row() {
    let inputs = json!({"data.csv":table()});
    let expected = contract(&inputs).unwrap();
    assert!(check_contract(&inputs, &expected).is_ok());
    let drift = json!({"data.csv":{"columns":["Key","Description","Extra"],"rows":[]}});
    assert!(check_contract(&drift, &expected).is_err());
    let missing = json!({"data.csv":{"columns":["Key"],"rows":[]}});
    assert!(check_contract(&missing, &expected).is_err());
    let reordered = json!({"data.csv":{"columns":["Description","Key"],"rows":[]}});
    assert!(check_contract(&reordered, &expected).is_err());
    let unknown_file = json!({"data.tsv":table()});
    let mismatch = check_contract(&unknown_file, &expected).unwrap_err().to_string();
    assert!(mismatch.contains("missing input file") && mismatch.contains("unknown input file"));
    assert!(validate_table(&json!({"columns":["Key"],"rows":[[123]]})).is_err());
    assert!(validate_table(&json!({"columns":["Key"],"rows":[],"unknown":true})).is_err());
    assert!(validate_output(&drift["data.csv"], &table()).is_err());
    assert!(validate_output(&table(), &json!({"columns":["Key","Description"]})).is_ok());
}

#[test]
fn reference_is_blocked_before_sealing_and_after_tampering() {
    let temp = TestDirectory::new();
    let day = temp.directory("day");
    let absent_reference = temp.0.join("absent.csv");
    let error = compare_sealed(&day, &absent_reference).unwrap_err();
    assert!(error.to_string().contains("sealed output is required before comparison"));
    assert!(!day.join(COMPARISON_FILE).exists());
    let sealed = seal(&day, &table()).unwrap();
    assert_eq!(verify_seal(&day).unwrap(), sealed);
    assert!(seal(&day, &table()).is_err());
    fs::write(day.join(RESULT_FILE), "Key,Description\nchanged,changed\n").unwrap();
    assert!(verify_seal(&day).is_err());
    let error = compare_sealed(&day, &absent_reference).unwrap_err();
    assert!(error.to_string().contains("sealed result hash or byte count mismatch"));
    assert!(!day.join(COMPARISON_FILE).exists());
}

#[test]
fn comparison_preserves_actual_cell_and_structural_diff_without_overwriting_first() {
    let temp = TestDirectory::new();
    let day = temp.directory("day");
    let reference = temp.file("reference.csv", b"Key,Description,New\n001,wanted,extra\n002,another,last\n");
    let initial = seal(&day, &table()).unwrap();
    let inside_reference = day.join("fake.csv");
    fs::write(&inside_reference, b"Key\n1\n").unwrap();
    assert!(compare_sealed(&day, &inside_reference).is_err());
    assert!(!day.join(COMPARISON_FILE).exists());
    let malformed = temp.file("malformed.csv", b"Key,Description\n1\n");
    assert!(compare_sealed(&day, &malformed).is_err());
    assert!(!day.join(COMPARISON_FILE).exists());
    let result = compare_sealed(&day, &reference).unwrap();
    assert_eq!(result["equal"], false);
    assert_eq!(result["first_success_rate"], 0.0);
    assert_eq!(result["matching_cells"], 1);
    assert_eq!(result["total_cells"], 6);
    assert_eq!(result["row_count_delta"], -1);
    assert_eq!(result["column_count_delta"], -1);
    assert_eq!(result["header_diffs"][0], json!({"column":3,"expected":"New","actual":null}));
    assert_eq!(result["cell_diffs"][0]["expected"], "wanted");
    assert_eq!(result["cell_diffs"][0]["actual"], table()["rows"][0][1]);
    assert_eq!(result["cell_diffs"][1], json!({"row":1,"column":3,"expected":"extra","actual":null}));
    assert_eq!(result["reference"]["sha256"], file_digest(&fs::read(&reference).unwrap()));
    assert_eq!(result["sealed"], initial);
    let first_record = fs::read(day.join(COMPARISON_FILE)).unwrap();
    assert!(compare_sealed(&day, &reference).is_err());
    assert_eq!(fs::read(day.join(COMPARISON_FILE)).unwrap(), first_record);
}

#[test]
fn equal_reference_scores_one_and_persisted_csv_round_trips() {
    let temp = TestDirectory::new();
    let day = temp.directory("day");
    let reference = temp.file("reference.csv", &encode_csv(&Table::from_value(&table()).unwrap()).unwrap());
    seal(&day, &table()).unwrap();
    assert_eq!(load_report(&day.join(RESULT_FILE)).unwrap(), table());
    let result = compare_sealed(&day, &reference).unwrap();
    assert_eq!(result["equal"], true);
    assert_eq!(result["first_success_rate"], 1.0);
    assert_eq!(result["cell_match_rate"], 1.0);
    assert_eq!(result["cell_diffs"], json!([]));
}
