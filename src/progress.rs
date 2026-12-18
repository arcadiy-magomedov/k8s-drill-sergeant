use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("The system clock must be after the Unix epoch")
        .as_secs()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub kind: String,
    pub item_id: String,
    pub passed: bool,
    pub assisted: bool,
    pub elapsed_seconds: u64,
    pub timestamp: u64,
    pub details: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Schedule {
    pub streak: u32,
    pub due_at: u64,
    pub interval_days: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub version: u32,
    pub attempts: Vec<Attempt>,
    pub schedules: BTreeMap<String, Schedule>,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            version: 1,
            attempts: Vec::new(),
            schedules: BTreeMap::new(),
        }
    }
}

impl Progress {
    pub fn record(&mut self, attempt: Attempt) {
        if attempt.kind == "drill" || attempt.kind == "lab" {
            let key = format!("{}:{}", attempt.kind, attempt.item_id);
            let schedule = self.schedules.entry(key).or_default();
            if attempt.passed && !attempt.assisted {
                if schedule.streak > 0 && attempt.timestamp < schedule.due_at {
                    self.attempts.push(attempt);
                    return;
                }
                schedule.streak = schedule.streak.saturating_add(1);
                schedule.interval_days = match schedule.streak {
                    1 => 1,
                    2 => 3,
                    3 => 7,
                    4 => 14,
                    _ => 30,
                };
                schedule.due_at = attempt
                    .timestamp
                    .saturating_add(u64::from(schedule.interval_days) * 86_400);
            } else {
                schedule.streak = 0;
                schedule.interval_days = 0;
                schedule.due_at = attempt.timestamp.saturating_add(300);
            }
        }
        self.attempts.push(attempt);
    }

    pub fn independently_passed(&self, kind: &str, id: &str) -> bool {
        self.attempts
            .iter()
            .any(|a| a.kind == kind && a.item_id == id && a.passed && !a.assisted)
    }

    pub fn summary(&self) -> String {
        let current = now();
        let unique: std::collections::BTreeSet<_> = self
            .attempts
            .iter()
            .filter(|a| a.passed && !a.assisted && (a.kind == "lab" || a.kind == "drill"))
            .map(|a| format!("{}:{}", a.kind, a.item_id))
            .collect();
        let retained = self.schedules.values().filter(|s| s.streak >= 2).count();
        let due = self
            .schedules
            .values()
            .filter(|s| s.due_at <= current)
            .count();
        format!(
            "{} attempts | {} independently completed skills | {} repeated independent successes | {} reviews due",
            self.attempts.len(),
            unique.len(),
            retained,
            due
        )
    }
}

#[derive(Clone)]
pub struct ProgressStore {
    path: PathBuf,
}

impl ProgressStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn lock(&self) -> Result<File> {
        let parent = self.path.parent().context("Progress path has no parent")?;
        std::fs::create_dir_all(parent)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path.with_extension("lock"))?;
        lock.lock_exclusive()
            .context("Cannot acquire progress lock")?;
        Ok(lock)
    }

    fn read_unlocked(&self) -> Result<Progress> {
        if !self.path.exists() {
            return Ok(Progress::default());
        }
        let state: Progress =
            serde_json::from_reader(File::open(&self.path).context("Cannot read saved progress")?)
                .context(
                    "Saved progress is corrupt; preserve the file and repair it before continuing",
                )?;
        if state.version != 1 {
            bail!("Unsupported progress format {}", state.version);
        }
        Ok(state)
    }

    pub fn load(&self) -> Result<Progress> {
        let _lock = self.lock()?;
        self.read_unlocked()
    }

    pub fn record(&self, attempt: Attempt) -> Result<Progress> {
        let _lock = self.lock()?;
        let mut state = self.read_unlocked()?;
        state.record(attempt);
        let parent = self.path.parent().context("Progress path has no parent")?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut tmp, &state)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)
            .map_err(|e| e.error)
            .context("Cannot atomically save progress")?;
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(passed: bool, assisted: bool, at: u64) -> Attempt {
        Attempt {
            kind: "drill".into(),
            item_id: "get-pods".into(),
            passed,
            assisted,
            elapsed_seconds: 10,
            timestamp: at,
            details: String::new(),
        }
    }

    #[test]
    fn assisted_success_does_not_count_as_mastery() {
        let mut p = Progress::default();
        p.record(attempt(true, true, 1000));
        assert!(!p.independently_passed("drill", "get-pods"));
        assert_eq!(p.schedules["drill:get-pods"].due_at, 1300);
    }

    #[test]
    fn independent_success_is_spaced_and_failure_resets_streak() {
        let mut p = Progress::default();
        p.record(attempt(true, false, 1000));
        assert_eq!(p.schedules["drill:get-pods"].interval_days, 1);
        p.record(attempt(true, false, 100_000));
        assert_eq!(p.schedules["drill:get-pods"].interval_days, 3);
        p.record(attempt(false, false, 200_000));
        assert_eq!(p.schedules["drill:get-pods"].streak, 0);
    }

    #[test]
    fn immediate_repetition_cannot_manufacture_delayed_retention() {
        let mut p = Progress::default();
        p.record(attempt(true, false, 1000));
        p.record(attempt(true, false, 1010));
        assert_eq!(p.attempts.len(), 2);
        assert_eq!(p.schedules["drill:get-pods"].streak, 1);
        assert_eq!(p.schedules["drill:get-pods"].due_at, 87_400);
    }

    #[test]
    fn attempts_survive_reopening_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        ProgressStore::new(path.clone())
            .record(attempt(true, false, 1000))
            .unwrap();
        let loaded = ProgressStore::new(path).load().unwrap();
        assert_eq!(loaded.attempts.len(), 1);
    }

    #[test]
    fn corrupt_state_is_not_silently_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        std::fs::write(&path, "broken").unwrap();
        let store = ProgressStore::new(path.clone());
        assert!(store.record(attempt(true, false, 1000)).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "broken");
    }

    #[test]
    fn concurrent_cli_and_tui_updates_do_not_lose_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        let workers: Vec<_> = (0..6)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for turn in 0..5 {
                        ProgressStore::new(path.clone())
                            .record(attempt(true, false, 1000 + worker * 5 + turn))
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(ProgressStore::new(path).load().unwrap().attempts.len(), 30);
    }
}
