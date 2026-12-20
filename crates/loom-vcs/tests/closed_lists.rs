//! Every closed list a reader branches on is the same in the code, the JSON Schema and CONTRACT.md, in both
//! directions, so a value added in one place and not the others fails here.

use std::path::Path;

use loom_vcs::facts::changes::{BackupWhy, ConflictKind};
use loom_vcs_core::records::BranchState;
use loom_vcs_core::rule::{Rule, WarningKind};
use serde_json::Value;

/// A checked-in file as text, without the carriage returns a Windows checkout adds to each line.
fn read(path: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).expect(path).replace('\r', "")
}

fn schema_enum(pointer: &str) -> Vec<String> {
    let envelope: Value = serde_json::from_str(&read("schemas/envelope.json")).expect("JSON");
    let values =
        envelope.pointer(&format!("{pointer}/enum")).and_then(Value::as_array).unwrap_or_else(|| panic!("{pointer}"));
    values.iter().map(|v| v.as_str().expect("string").to_owned()).collect()
}

/// The backticked names in the CONTRACT.md sentence that starts with `lead`, after its colon if it has one.
fn contract_list(lead: &str) -> Vec<String> {
    let contract = read("../../CONTRACT.md").replace('\n', " ");
    let start = contract.find(lead).unwrap_or_else(|| panic!("CONTRACT.md has {lead}"));
    let sentence = contract[start..].split(". ").next().expect("sentence");
    let list = sentence.split_once(':').map_or(sentence, |(_, list)| list);
    list.split('`').enumerate().filter(|(i, _)| i % 2 == 1).map(|(_, part)| part.to_owned()).collect()
}

fn names<T: Copy>(all: &[T], name: impl Fn(T) -> &'static str) -> Vec<String> {
    all.iter().map(|v| name(*v).to_owned()).collect()
}

#[test]
fn rules_match_the_schema() {
    assert_eq!(schema_enum("/$defs/error/properties/rule"), names(Rule::ALL, Rule::name));
}

#[test]
fn warnings_match_the_schema_and_the_contract() {
    let code = names(WarningKind::ALL, WarningKind::name);
    assert_eq!(schema_enum("/properties/warnings/items/properties/warning"), code);
    assert_eq!(contract_list("**Warnings**"), code);
}

#[test]
fn branch_states_match_the_schema_and_the_contract() {
    let code = names(BranchState::ALL, BranchState::name);
    assert_eq!(schema_enum("/properties/stack/oneOf/1/items/properties/state"), code);
    assert_eq!(contract_list("**Branch states**"), code);
}

#[test]
fn conflict_kinds_and_backup_reasons_match_the_schema_and_the_contract() {
    let kinds = names(ConflictKind::ALL, ConflictKind::name);
    assert_eq!(schema_enum("/$defs/conflict/properties/kind"), kinds);
    assert_eq!(contract_list("A conflict's kind is one of"), kinds);
    let whys = names(BackupWhy::ALL, BackupWhy::name);
    assert_eq!(schema_enum("/$defs/backup/properties/why"), whys);
    assert_eq!(contract_list("A backup's why is one of"), whys);
    for kept in ["rewritten-immutable", "foreign-divergent"] {
        assert!(whys.contains(&kept.to_owned()), "{kept}");
    }
    assert!(!whys.contains(&"change-divergent".to_owned()));
}
