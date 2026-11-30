use std::{fs, process::Output};

use zess_platform::ProcessSpec;

use crate::{
    Execution,
    tests::{Execute, Repository},
};

#[test]
fn live_document_stages_selected_text_into_the_index_only() {
    let repo = Repository::new();
    fs::write(repo.0.join(".gitattributes"), "file text eol=crlf\n").unwrap();
    repo.commit("first\nsecond\nthird\n");
    repo.git(&["update-index", "--chmod=+x", "file"]);
    let oid = repo.git(&["rev-parse", ":file"]);
    let mut command = ProcessSpec::new("git");
    command
        .args(["update-index", "--index-info"])
        .current_dir(&repo.0);
    let stages = format!(
        "100644 {oid} 1\tother\n100644 {oid} 2\tother\n100755 {oid} 3\tother\n",
        oid = oid.trim()
    );
    let output = Execute
        .output_with_input(&command, stages.as_bytes())
        .unwrap();
    assert!(output.status.success());
    repo.git(&["update-index", "--split-index"]);
    let unrelated_index = repo.git(&["ls-files", "--stage", "other"]);
    assert_eq!(unrelated_index.lines().count(), 3);
    let path = repo.0.join("file");
    let disk = "first\r\nsecond\r\nthird\r\n";
    fs::write(&path, disk).unwrap();

    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = repository.index_snapshot(&path, &Execute).unwrap();
    assert_eq!(original.text, disk);
    let staged = repository
        .stage_document_lines(
            &path,
            "FIRST\r\nSECOND\r\nthird\r\n",
            original.index,
            std::slice::from_ref(&(0..=0)),
            &Execute,
        )
        .unwrap();

    assert_eq!(repo.git(&["show", ":file"]), "FIRST\nsecond\nthird\n");
    assert_eq!(staged.text, "FIRST\r\nsecond\r\nthird\r\n");
    assert!(
        repo.git(&["ls-files", "--stage", "file"])
            .starts_with("100755 ")
    );
    assert_eq!(repo.git(&["ls-files", "--stage", "other"]), unrelated_index);
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}

#[test]
fn unequal_replacement_can_only_be_staged_as_a_whole() {
    let repo = Repository::new();
    let disk = "old_a\nold_b\n";
    repo.commit(disk);
    let path = repo.0.join("file");
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = repository.index_snapshot(&path, &Execute).unwrap();
    let edited = "new_a\nnew_b\nnew_c\n";

    let result = repository.stage_document_lines(
        &path,
        edited,
        original.index.clone(),
        std::slice::from_ref(&(1..=1)),
        &Execute,
    );

    assert_eq!(repo.git(&["show", ":file"]), disk);
    assert_eq!(fs::read_to_string(&path).unwrap(), disk);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Cannot stage part of a replacement that changes the line count. Select the whole hunk."
    );

    repository
        .stage_document_lines(&path, edited, original.index, &[0..=0, 1..=2], &Execute)
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), edited);
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}

struct StageDuringHash<'a>(&'a Repository);

impl Execution for StageDuringHash<'_> {
    fn check(&self) -> anyhow::Result<()> {
        Execute.check()
    }

    fn output(&self, command: &ProcessSpec) -> anyhow::Result<Output> {
        Execute.output(command)
    }

    fn output_with_input(&self, command: &ProcessSpec, input: &[u8]) -> anyhow::Result<Output> {
        let output = Execute.output_with_input(command, input)?;
        if command.args.iter().any(|arg| arg == "hash-object") {
            self.0.git(&["add", "file"]);
        }
        Ok(output)
    }
}

#[test]
fn live_document_stage_rejects_an_index_change_during_preparation() {
    let repo = Repository::new();
    repo.commit("base\n");
    let path = repo.0.join("file");
    fs::write(&path, "external stage\n").unwrap();
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = repository.index_snapshot(&path, &Execute).unwrap();

    let error = repository
        .stage_document_lines(
            &path,
            "editor stage\n",
            original.index,
            std::slice::from_ref(&(0..=0)),
            &StageDuringHash(&repo),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Git index changed; refresh the comparison and select again"
    );
    assert_eq!(repo.git(&["show", ":file"]), "external stage\n");
    assert!(!repo.0.join(".git/index.lock").exists());
}

#[test]
fn staging_a_deletion_at_end_of_file_requires_selecting_the_trailing_row() {
    let repo = Repository::new();
    let disk = "first\nremoved\n";
    repo.commit(disk);
    let path = repo.0.join("file");
    let repository = crate::Repository::open(&repo.0).unwrap();
    let original = repository.index_snapshot(&path, &Execute).unwrap();
    let edited = "first\n";

    let result = repository.stage_document_lines(
        &path,
        edited,
        original.index.clone(),
        std::slice::from_ref(&(0..=0)),
        &Execute,
    );

    assert_eq!(result.unwrap_err().to_string(), "No Git changes selected");
    assert_eq!(repo.git(&["show", ":file"]), disk);

    repository
        .stage_document_lines(
            &path,
            edited,
            original.index,
            std::slice::from_ref(&(1..=1)),
            &Execute,
        )
        .unwrap();
    assert_eq!(repo.git(&["show", ":file"]), edited);
    assert_eq!(fs::read_to_string(path).unwrap(), disk);
}
