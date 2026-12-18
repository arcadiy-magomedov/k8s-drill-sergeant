use k8s_drill_sergeant::{
    content::Catalog,
    drill::DrillInstance,
    exam::{ExamRun, ExamStore},
    progress::ProgressStore,
};
use std::process::{Command, Output};

fn run(root: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kds"))
        .arg("--data-dir")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_drills_preserve_progress_and_assistance_across_processes() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Catalog::load().unwrap();
    let definition = &catalog.drills[0];
    let instance = DrillInstance::new(definition, 47);
    let next = run(
        temp.path(),
        &["drill", "next", "--id", &definition.id, "--seed", "47"],
    );
    assert!(next.status.success(), "{:?}", next);
    assert!(String::from_utf8_lossy(&next.stdout).contains(&instance.prompt));
    let hint = run(temp.path(), &["drill", "hint"]);
    assert!(hint.status.success(), "{:?}", hint);
    let answer = run(temp.path(), &["drill", "check", &instance.answers[0]]);
    assert!(answer.status.success(), "{:?}", answer);
    let progress = ProgressStore::new(temp.path().join("progress.json"))
        .load()
        .unwrap();
    assert_eq!(progress.attempts.len(), 1);
    assert!(progress.attempts[0].passed);
    assert!(progress.attempts[0].assisted);
    assert!(!progress.independently_passed("drill", &definition.id));
    let repeat = run(temp.path(), &["drill", "check", &instance.answers[0]]);
    assert!(!repeat.status.success());
}

#[test]
fn expired_exam_blocks_all_assistance_entry_points_before_external_execution() {
    let temp = tempfile::tempdir().unwrap();
    ExamStore::new(temp.path())
        .save(&ExamRun {
            version: 1,
            status: "running".into(),
            started_at: 1,
            deadline: 2,
            duration_seconds: 1,
            selected: 0,
            tasks: vec![],
            scores: vec![],
            submitted_at: None,
        })
        .unwrap();
    for args in [
        vec!["learn"],
        vec!["drill", "next"],
        vec!["lab", "list"],
        vec!["lab", "reveal", "--yes"],
        vec!["lab", "image-load", "kds-invalid:v1"],
        vec!["coach", "Give the exact solution"],
        vec!["cluster", "destroy", "--yes"],
    ] {
        let output = run(temp.path(), &args);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Exam mode is active"),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(run(temp.path(), &["progress"]).status.success());
}

#[test]
fn bundled_content_validation_is_a_real_cli_entry_point() {
    let temp = tempfile::tempdir().unwrap();
    let output = run(temp.path(), &["validate"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("reviewed lessons"));
}

#[test]
fn submitted_mock_must_be_cleaned_up_before_starting_another() {
    let temp = tempfile::tempdir().unwrap();
    let store = ExamStore::new(temp.path());
    store
        .save(&ExamRun {
            version: 1,
            status: "submitted".into(),
            started_at: 1,
            deadline: 2,
            duration_seconds: 1,
            selected: 0,
            tasks: vec![],
            scores: vec![],
            submitted_at: Some(2),
        })
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kds"))
        .arg("--data-dir")
        .arg(temp.path())
        .args(["exam", "start"])
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Clean up the previous submitted mock"),
        "{output:?}"
    );
    assert_eq!(store.load().unwrap().unwrap().status, "submitted");
}
