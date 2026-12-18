use crate::lab::{GradeReport, LabCatalog, LabEngine, LabSession};
use crate::progress::now;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExamTask {
    pub lab_id: String,
    pub session: LabSession,
    pub flagged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskScore {
    pub lab_id: String,
    pub domain: String,
    pub passed: usize,
    pub total: usize,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExamRun {
    pub version: u32,
    pub status: String,
    pub started_at: u64,
    pub deadline: u64,
    pub duration_seconds: u64,
    pub selected: usize,
    pub tasks: Vec<ExamTask>,
    pub scores: Vec<TaskScore>,
    pub submitted_at: Option<u64>,
}

impl ExamRun {
    pub fn active(&self) -> bool {
        self.status == "running" || self.status == "preparing" || self.status == "grading"
    }

    pub fn remaining(&self, at: u64) -> u64 {
        self.deadline.saturating_sub(at)
    }

    pub fn may_work(&self, at: u64) -> bool {
        self.status == "running" && at < self.deadline
    }

    pub fn score(&self) -> f64 {
        weighted_score(&self.scores)
    }
}

pub fn weighted_score(scores: &[TaskScore]) -> f64 {
    let weights = [
        ("design", 20.0),
        ("deployment", 20.0),
        ("observability", 15.0),
        ("configuration", 25.0),
        ("networking", 20.0),
    ];
    weights
        .iter()
        .map(|(domain, weight)| {
            let tasks: Vec<_> = scores.iter().filter(|s| s.domain == *domain).collect();
            if tasks.is_empty() {
                return 0.0;
            }
            let sum: f64 = tasks
                .iter()
                .map(|s| {
                    if s.total == 0 {
                        0.0
                    } else {
                        s.passed as f64 / s.total as f64
                    }
                })
                .sum();
            weight * sum / tasks.len() as f64
        })
        .sum()
}

#[derive(Clone)]
pub struct ExamStore {
    path: PathBuf,
}

impl ExamStore {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("exam.json"),
        }
    }

    pub fn load(&self) -> Result<Option<ExamRun>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let run: ExamRun =
            serde_json::from_slice(&std::fs::read(&self.path)?).context("Corrupt exam state")?;
        if run.version != 1 {
            bail!("Unsupported exam state format");
        }
        Ok(Some(run))
    }

    pub fn save(&self, run: &ExamRun) -> Result<()> {
        let parent = self.path.parent().context("Exam state has no directory")?;
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut file, run)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn ensure_training_allowed(&self) -> Result<()> {
        if self.load()?.is_some_and(|run| run.active()) {
            bail!("Exam mode is active: lessons, drills, hints, coaching, solutions, and training lab operations are disabled. Submit or abort the exam first.");
        }
        Ok(())
    }

    pub fn start(
        &self,
        engine: &LabEngine,
        catalog: &LabCatalog,
        minutes: u64,
        seed: u64,
    ) -> Result<ExamRun> {
        self.ensure_training_allowed()?;
        if !(1..=240).contains(&minutes) {
            bail!("Mock duration must be between 1 and 240 minutes");
        }
        if self.load()?.is_some_and(|run| run.status == "submitted") {
            bail!("Clean up the previous submitted mock with `kds exam abort --yes` before starting another");
        }
        if engine.current_optional()?.is_some() {
            bail!("Stop the current training lab with `kds lab stop` before starting a mock");
        }
        let mut domains: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for lab in &catalog.labs {
            domains.entry(&lab.domain).or_default().push(lab);
        }
        let mut selected = Vec::new();
        for domain in [
            "design",
            "deployment",
            "observability",
            "configuration",
            "networking",
        ] {
            let available = domains
                .get(domain)
                .with_context(|| format!("No exam tasks for {domain}"))?;
            if available.len() < 3 {
                bail!("Exam needs at least three tasks in domain {domain}");
            }
            let offset = (seed % available.len() as u64) as usize;
            for step in 0..3 {
                selected.push(available[(offset + step) % available.len()]);
            }
        }
        let mut run = ExamRun {
            version: 1,
            status: "preparing".into(),
            started_at: 0,
            deadline: 0,
            duration_seconds: minutes * 60,
            selected: 0,
            tasks: Vec::new(),
            scores: Vec::new(),
            submitted_at: None,
        };
        self.save(&run)?;
        for lab in selected {
            let session = engine.start(lab).with_context(|| {
                format!(
                    "Exam preparation failed at {}; completed namespaces are recorded. Use `kds exam abort` to clean up.",
                    lab.id
                )
            })?;
            run.tasks.push(ExamTask {
                lab_id: lab.id.clone(),
                session,
                flagged: false,
            });
            self.save(&run)?;
        }
        run.started_at = now();
        run.deadline = run.started_at + run.duration_seconds;
        run.status = "running".into();
        engine.activate(&run.tasks[0].session)?;
        self.save(&run)?;
        Ok(run)
    }

    pub fn select(&self, engine: &LabEngine, index: usize) -> Result<ExamRun> {
        let mut run = self.load()?.context("No mock exam has been started")?;
        if !run.may_work(now()) {
            bail!("Exam is not running or its time has expired; submit it for grading");
        }
        let task = run.tasks.get(index).context("Invalid exam task number")?;
        engine.activate(&task.session)?;
        run.selected = index;
        self.save(&run)?;
        Ok(run)
    }

    pub fn flag(&self, index: usize) -> Result<ExamRun> {
        let mut run = self.load()?.context("No mock exam has been started")?;
        if !run.may_work(now()) {
            bail!("Only a running exam can be flagged");
        }
        let task = run
            .tasks
            .get_mut(index)
            .context("Invalid exam task number")?;
        task.flagged = !task.flagged;
        self.save(&run)?;
        Ok(run)
    }

    pub fn submit(&self, engine: &LabEngine, catalog: &LabCatalog) -> Result<ExamRun> {
        let mut run = self.load()?.context("No mock exam has been started")?;
        if run.status == "submitted" {
            return Ok(run);
        }
        if run.status != "running" && run.status != "grading" {
            bail!("Only a prepared exam can be submitted");
        }
        run.status = "grading".into();
        run.submitted_at = Some(now());
        self.save(&run)?;
        let mut scores = Vec::new();
        for task in &run.tasks {
            let lab = catalog
                .labs
                .iter()
                .find(|l| l.id == task.lab_id)
                .context("Exam lab is missing from this curriculum revision")?;
            let GradeReport { checks, .. } = engine.check(lab, &task.session)?;
            scores.push(TaskScore {
                lab_id: lab.id.clone(),
                domain: lab.domain.clone(),
                passed: checks.iter().filter(|c| c.passed).count(),
                total: checks.len(),
                details: checks
                    .into_iter()
                    .map(|c| {
                        format!(
                            "{} {}: {}",
                            if c.passed { "PASS" } else { "FAIL" },
                            c.description,
                            c.detail
                        )
                    })
                    .collect(),
            });
        }
        run.scores = scores;
        run.status = "submitted".into();
        self.save(&run)?;
        Ok(run)
    }

    pub fn abort(&self, engine: &LabEngine) -> Result<()> {
        let mut run = self.load()?.context("No mock exam has been started")?;
        for task in &run.tasks {
            engine.stop(&task.session)?;
        }
        run.status = "aborted".into();
        self.save(&run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ExamRun {
        ExamRun {
            version: 1,
            status: "running".into(),
            started_at: 100,
            deadline: 200,
            duration_seconds: 100,
            selected: 0,
            tasks: vec![],
            scores: vec![],
            submitted_at: None,
        }
    }

    #[test]
    fn deadline_is_persistent_and_exclusive() {
        let run = sample();
        assert!(run.may_work(199));
        assert!(!run.may_work(200));
        assert_eq!(run.remaining(999), 0);
    }

    #[test]
    fn expired_exam_still_blocks_coaching_until_submitted() {
        let temp = tempfile::tempdir().unwrap();
        let store = ExamStore::new(temp.path());
        store.save(&sample()).unwrap();
        assert!(store.ensure_training_allowed().is_err());
        let mut submitted = sample();
        submitted.status = "submitted".into();
        store.save(&submitted).unwrap();
        assert!(store.ensure_training_allowed().is_ok());
    }

    #[test]
    fn score_uses_domain_weights_and_partial_checks() {
        let scores: Vec<_> = [
            "design",
            "deployment",
            "observability",
            "configuration",
            "networking",
        ]
        .into_iter()
        .map(|d| TaskScore {
            lab_id: d.into(),
            domain: d.into(),
            passed: if d == "configuration" { 0 } else { 1 },
            total: 1,
            details: vec![],
        })
        .collect();
        assert_eq!(weighted_score(&scores), 75.0);
        assert_eq!(weighted_score(&[]), 0.0);
    }
}
