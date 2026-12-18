use crate::coach::{self, CoachContext};
use crate::content::Catalog;
use crate::drill::{next_drill, DrillInstance};
use crate::exam::{ExamRun, ExamStore};
use crate::lab::{GradeReport, LabCatalog, LabEngine, LabSession};
use crate::paths::Paths;
use crate::progress::{now, Attempt, Progress, ProgressStore};
use crate::terminal::Shell;
use anyhow::{bail, Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io::{self, IsTerminal};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Lessons,
    Drills,
    Labs,
    Exam,
    Shell,
    Coach,
    Progress,
    Help,
}

enum Job {
    Message(String),
    LabReady(LabSession),
    LabStopped(String),
    Grade(GradeReport),
    Exam(ExamRun),
    Coach(String, String),
}

struct App {
    paths: Paths,
    catalog: Catalog,
    labs: LabCatalog,
    progress: Progress,
    store: ProgressStore,
    page: Page,
    lesson: usize,
    section: usize,
    scroll: u16,
    prediction: Option<(usize, bool)>,
    prediction_answer: String,
    drill: Option<DrillInstance>,
    drill_started: Instant,
    drill_assisted: bool,
    drill_done: bool,
    drill_hints: usize,
    input: String,
    selected_lab: usize,
    lab_session: Option<LabSession>,
    exam: Option<ExamRun>,
    shell: Option<Shell>,
    log: Vec<String>,
    chat: Vec<(String, String)>,
    coach_origin: Page,
    busy: Option<Receiver<Result<Job>>>,
    busy_name: String,
    confirm: Option<char>,
    quit: bool,
}

impl App {
    fn new(paths: Paths) -> Result<Self> {
        let catalog = Catalog::load()?;
        catalog.review()?;
        let labs = LabCatalog::load_bundled()?;
        let store = ProgressStore::new(paths.progress());
        let progress = store.load()?;
        let exam = ExamStore::new(&paths.root).load()?;
        let engine = LabEngine::new(paths.root.clone())?;
        let lab_session = engine.current_optional()?;
        Ok(Self {
            paths,
            catalog,
            labs,
            progress,
            store,
            page: if exam.as_ref().is_some_and(|e| e.active()) {
                Page::Exam
            } else {
                Page::Lessons
            },
            lesson: 0,
            section: 0,
            scroll: 0,
            prediction: None,
            prediction_answer: String::new(),
            drill: None,
            drill_started: Instant::now(),
            drill_assisted: false,
            drill_done: false,
            drill_hints: 0,
            input: String::new(),
            selected_lab: 0,
            lab_session,
            exam,
            shell: None,
            log: vec![
                "F1-F8 switch views; F9 hint; F10 quit. Start with a lesson or a due drill.".into(),
            ],
            chat: Vec::new(),
            coach_origin: Page::Lessons,
            busy: None,
            busy_name: String::new(),
            confirm: None,
            quit: false,
        })
    }

    fn engine(&self) -> Result<LabEngine> {
        LabEngine::new(self.paths.root.clone())
    }

    fn exams(&self) -> ExamStore {
        ExamStore::new(&self.paths.root)
    }

    fn exam_active(&self) -> bool {
        self.exam.as_ref().is_some_and(|e| e.active())
    }

    fn training_allowed(&self) -> Result<()> {
        self.exams().ensure_training_allowed()
    }

    fn message(&mut self, message: impl Into<String>) {
        self.log.push(message.into());
        if self.log.len() > 100 {
            self.log.remove(0);
        }
    }

    fn record(&mut self, attempt: Attempt) -> Result<()> {
        self.progress = self.store.record(attempt)?;
        Ok(())
    }

    fn mark_lab_assisted(&mut self, reason: &str) -> Result<()> {
        if let Some(session) = self.lab_session.clone() {
            self.record(Attempt {
                kind: "hint".into(),
                item_id: format!("{}:{}", session.lab_id, session.namespace),
                passed: false,
                assisted: true,
                elapsed_seconds: 0,
                timestamp: now(),
                details: reason.into(),
            })?;
        }
        Ok(())
    }

    fn start_job(
        &mut self,
        label: &str,
        work: impl FnOnce() -> Result<Job> + Send + 'static,
    ) -> Result<()> {
        if self.busy.is_some() {
            bail!("Another operation is still running: {}", self.busy_name);
        }
        let (send, receive) = mpsc::channel();
        self.busy = Some(receive);
        self.busy_name = label.into();
        std::thread::spawn(move || {
            let _ = send.send(work());
        });
        self.message(format!("{label}..."));
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        if let Some(receiver) = &self.busy {
            match receiver.try_recv() {
                Ok(result) => {
                    self.busy = None;
                    match result {
                        Ok(Job::Message(text)) => self.message(text),
                        Ok(Job::LabReady(session)) => {
                            self.shell = None;
                            self.message(format!(
                                "Lab ready: {} | namespace {} | workspace {}. F5 opens its shell.",
                                session.lab_id,
                                session.namespace,
                                session.workspace.display()
                            ));
                            self.lab_session = Some(session);
                        }
                        Ok(Job::LabStopped(text)) => {
                            self.shell = None;
                            self.lab_session = None;
                            self.message(text);
                        }
                        Ok(Job::Grade(report)) => self.receive_grade(report)?,
                        Ok(Job::Exam(run)) => {
                            self.shell = None;
                            self.lab_session =
                                run.tasks.get(run.selected).map(|t| t.session.clone());
                            if run.status == "submitted" {
                                self.message(format!(
                                    "Mock submitted: {:.1}/100 weighted practice score. F4 shows remediation.",
                                    run.score()
                                ));
                            } else {
                                self.message("Mock ready. Coaching, lessons, hints, and training grading are disabled.");
                            }
                            self.exam = Some(run);
                            self.page = Page::Exam;
                        }
                        Ok(Job::Coach(question, answer)) => {
                            if self.exam_active() {
                                self.message("Coach reply discarded: mock exam is active.");
                            } else {
                                self.chat.push((question, answer));
                            }
                        }
                        Err(error) => {
                            self.message(format!("ERROR: {error:#}"));
                            self.exam = self.exams().load()?;
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.busy = None;
                    self.message("ERROR: background operation stopped without a result");
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self
            .exam
            .as_ref()
            .is_some_and(|e| e.status == "running" && !e.may_work(now()))
            && self.busy.is_none()
        {
            self.shell = None;
            self.page = Page::Exam;
            let store = self.exams();
            let engine = self.engine()?;
            let catalog = self.labs.clone();
            self.start_job("Time expired; submitting mock", move || {
                store.submit(&engine, &catalog).map(Job::Exam)
            })?;
        }
        let shell_notice = if let Some(shell) = &mut self.shell {
            if shell.exited()? {
                Some("The lab shell exited. F5 starts another shell in the selected lab.".into())
            } else {
                shell.error()?.map(|error| format!("ERROR: {error}"))
            }
        } else {
            None
        };
        if let Some(notice) = shell_notice {
            self.shell = None;
            self.message(notice);
        }
        Ok(())
    }

    fn receive_grade(&mut self, report: GradeReport) -> Result<()> {
        let session = self.lab_session.clone().context("No active lab")?;
        let assisted_key = format!("{}:{}", session.lab_id, session.namespace);
        let assisted = self
            .progress
            .attempts
            .iter()
            .any(|a| a.kind == "hint" && a.item_id == assisted_key);
        for check in &report.checks {
            self.message(format!(
                "{} {}: {}",
                if check.passed { "PASS" } else { "FAIL" },
                check.description,
                check.detail
            ));
        }
        self.record(Attempt {
            kind: "lab".into(),
            item_id: session.lab_id,
            passed: report.passed,
            assisted,
            elapsed_seconds: now().saturating_sub(session.started_at),
            timestamp: now(),
            details: format!(
                "{}/{} checks passed",
                report.checks.iter().filter(|c| c.passed).count(),
                report.checks.len()
            ),
        })?;
        self.message(if report.passed {
            if assisted {
                "Correct with assistance. A fresh independent variation is still needed."
            } else {
                "Independent practical success recorded; delayed review scheduled."
            }
        } else {
            "Not yet correct. Investigate the failed requirements and try again."
        });
        Ok(())
    }

    fn new_drill(&mut self) -> Result<()> {
        self.training_allowed()?;
        let definition = next_drill(&self.catalog, &self.progress, now())?;
        self.drill = Some(DrillInstance::new(
            definition,
            now() + self.progress.attempts.len() as u64,
        ));
        self.drill_started = Instant::now();
        self.drill_assisted = false;
        self.drill_done = false;
        self.drill_hints = 0;
        self.input.clear();
        Ok(())
    }

    fn submit_drill(&mut self) -> Result<()> {
        self.training_allowed()?;
        let drill = self.drill.as_ref().context("No drill selected")?;
        if self.drill_done {
            return self.new_drill();
        }
        let passed = drill.check(&self.input)?;
        let id = drill.definition.id.clone();
        let elapsed = self.drill_started.elapsed().as_secs();
        let target = drill.definition.seconds;
        self.record(Attempt {
            kind: "drill".into(),
            item_id: id,
            passed,
            assisted: self.drill_assisted,
            elapsed_seconds: elapsed,
            timestamp: now(),
            details: if elapsed > u64::from(target) {
                "Beyond fluency target; correctness and speed are tracked separately".into()
            } else {
                "Within fluency target".into()
            },
        })?;
        if passed {
            self.drill_done = true;
            self.message(format!(
                "Correct in {elapsed}s (fluency target {target}s). {} Enter or Ctrl+N for the next drill.",
                if self.drill_assisted {
                    "Assisted attempt; repeat independently later."
                } else {
                    "Independent success; delayed review scheduled."
                }
            ));
        } else {
            self.message("Not quite. Check the target resource, namespace, and required flags. F9 gives a hint; Ctrl+R reveals and forfeits independent credit.");
            self.input.clear();
        }
        Ok(())
    }

    fn hint(&mut self) -> Result<()> {
        self.training_allowed()?;
        let page = if self.page == Page::Coach {
            self.coach_origin
        } else {
            self.page
        };
        match page {
            Page::Drills => {
                if let Some(drill) = &self.drill {
                    if let Some(hint) = drill.hint(self.drill_hints) {
                        self.drill_hints += 1;
                        self.drill_assisted = true;
                        self.message(format!("Hint {}: {hint}", self.drill_hints));
                    } else {
                        self.message(
                            "No further authored hints. Explain your reasoning to the coach.",
                        );
                    }
                }
            }
            Page::Labs | Page::Shell => {
                let session = self.lab_session.as_ref().context("Start a lab first")?;
                let lab = self
                    .labs
                    .labs
                    .iter()
                    .find(|l| l.id == session.lab_id)
                    .context("Unknown active lab")?;
                let key = format!("{}:{}", session.lab_id, session.namespace);
                let count = self
                    .progress
                    .attempts
                    .iter()
                    .filter(|a| a.kind == "hint" && a.item_id == key)
                    .count();
                let text = lab.hints[count.min(lab.hints.len().saturating_sub(1))].clone();
                self.mark_lab_assisted("Authored lab hint")?;
                self.message(text);
            }
            _ => self.message("Hints are available during drills and lab practice."),
        }
        Ok(())
    }

    fn open_shell(&mut self) -> Result<()> {
        if let Some(exam) = &self.exam {
            if exam.active() && !exam.may_work(now()) {
                bail!("The exam is not accepting work");
            }
        }
        if self.shell.is_none() {
            let session = self
                .lab_session
                .as_ref()
                .context("Prepare a lab or start a mock exam before opening its shell")?;
            let environment = self.engine()?.terminal_env(session)?;
            self.shell = Some(Shell::spawn(&session.workspace, &environment, 25, 100)?);
        }
        self.page = Page::Shell;
        Ok(())
    }

    fn send_chat(&mut self) -> Result<()> {
        self.training_allowed()?;
        let question = self.input.trim().to_string();
        if question.is_empty() {
            return Ok(());
        }
        let lab_context = matches!(self.coach_origin, Page::Labs | Page::Shell);
        let context = if lab_context {
            let session = self.lab_session.as_ref().context("Start a lab first")?;
            let lab = self
                .labs
                .labs
                .iter()
                .find(|l| l.id == session.lab_id)
                .context("Unknown active lab")?;
            CoachContext {
                topic: lab.title.clone(),
                objective: lab.objective.replace("{{namespace}}", &session.namespace),
                concepts: vec![lab.domain.clone()],
                permitted_hints: lab.hints.clone(),
                conversation: self.chat.clone(),
            }
        } else if self.coach_origin == Page::Drills {
            let drill = self.drill.as_ref().context("No active drill")?;
            CoachContext {
                topic: drill.definition.title.clone(),
                objective: drill.prompt.clone(),
                concepts: vec![drill.definition.domain.clone()],
                permitted_hints: drill.definition.hints.clone(),
                conversation: self.chat.clone(),
            }
        } else {
            let lesson = &self.catalog.lessons[self.lesson];
            CoachContext {
                topic: lesson.title.clone(),
                objective: lesson.objectives.join("; "),
                concepts: lesson
                    .sections
                    .iter()
                    .map(|s| crate::content::render_example(&s.body))
                    .collect(),
                permitted_hints: lesson.misconceptions.clone(),
                conversation: self.chat.clone(),
            }
        };
        if lab_context {
            self.mark_lab_assisted("Copilot coaching requested")?;
        } else if self.coach_origin == Page::Drills {
            self.drill_assisted = true;
        }
        let root = self.paths.root.clone();
        self.input.clear();
        self.start_job("Copilot is preparing a conceptual hint", move || {
            coach::ask(&root, &context, &question).map(|answer| Job::Coach(question, answer))
        })
    }

    fn key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        if self.confirm.is_some_and(|expected| {
            key.code != KeyCode::Char(expected) || !key.modifiers.is_empty()
        }) {
            self.confirm = None;
        }
        if key.code == KeyCode::F(10) {
            if self.busy.is_some() {
                bail!("Wait for {} to finish before quitting", self.busy_name);
            }
            self.quit = true;
            return Ok(());
        }
        if let KeyCode::F(n @ 1..=8) = key.code {
            let page = match n {
                1 => Page::Lessons,
                2 => Page::Drills,
                3 => Page::Labs,
                4 => Page::Exam,
                5 => Page::Shell,
                6 => Page::Coach,
                7 => Page::Progress,
                _ => Page::Help,
            };
            if self.exam_active()
                && matches!(
                    page,
                    Page::Lessons | Page::Drills | Page::Labs | Page::Coach
                )
            {
                bail!("This view is disabled during an exam attempt");
            }
            self.input.clear();
            self.scroll = 0;
            if page == Page::Coach
                && matches!(
                    self.page,
                    Page::Lessons | Page::Drills | Page::Labs | Page::Shell
                )
            {
                if self.coach_origin != self.page {
                    self.chat.clear();
                }
                self.coach_origin = self.page;
            }
            if page == Page::Shell {
                return self.open_shell();
            }
            self.page = page;
            if page == Page::Drills && self.drill.is_none() {
                self.new_drill()?;
            }
            return Ok(());
        }
        if key.code == KeyCode::F(9) {
            return self.hint();
        }
        if self.page == Page::Shell {
            if let Some(exam) = &self.exam {
                if exam.active() && !exam.may_work(now()) {
                    bail!("Exam time has expired");
                }
            }
            if let Some(shell) = &mut self.shell {
                shell.key(key)?;
            }
            return Ok(());
        }
        if key.code == KeyCode::PageDown {
            self.scroll = self.scroll.saturating_add(8);
            return Ok(());
        }
        if key.code == KeyCode::PageUp {
            self.scroll = self.scroll.saturating_sub(8);
            return Ok(());
        }
        match self.page {
            Page::Lessons => self.lesson_key(key),
            Page::Drills => self.drill_key(key),
            Page::Labs => self.lab_key(key),
            Page::Exam => self.exam_key(key),
            Page::Coach => {
                if key.code == KeyCode::Enter {
                    self.send_chat()
                } else {
                    edit_input(&mut self.input, key);
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    fn lesson_key(&mut self, key: KeyEvent) -> Result<()> {
        self.training_allowed()?;
        if let Some((question, revealed)) = self.prediction {
            let lesson = &self.catalog.lessons[self.lesson];
            if key.code == KeyCode::Esc {
                self.prediction = None;
                self.input.clear();
            } else if key.code == KeyCode::Enter && !revealed {
                if self.input.trim().is_empty() {
                    bail!("Write a prediction before revealing the explanation");
                }
                self.prediction_answer = std::mem::take(&mut self.input);
                self.prediction = Some((question, true));
            } else if revealed && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('n')) {
                let understood = key.code == KeyCode::Char('y');
                let id = format!("{}:{}", lesson.id, question);
                self.record(Attempt {
                    kind: "reflection".into(),
                    item_id: id,
                    passed: understood,
                    assisted: true,
                    elapsed_seconds: 0,
                    timestamp: now(),
                    details: format!("Self-assessed understanding: {}", self.prediction_answer),
                })?;
                let count = self.catalog.lessons[self.lesson].questions.len();
                self.prediction = if question + 1 < count {
                    Some((question + 1, false))
                } else {
                    None
                };
                self.message("Reflection saved as self-assessment, not practical mastery.");
            } else if !revealed {
                edit_input(&mut self.input, key);
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Up => {
                self.lesson = self.lesson.saturating_sub(1);
                self.section = 0;
                self.scroll = 0;
            }
            KeyCode::Down => {
                self.lesson = (self.lesson + 1).min(self.catalog.lessons.len() - 1);
                self.section = 0;
                self.scroll = 0;
            }
            KeyCode::Left => {
                self.section = self.section.saturating_sub(1);
                self.scroll = 0;
            }
            KeyCode::Right | KeyCode::Enter => {
                self.section =
                    (self.section + 1).min(self.catalog.lessons[self.lesson].sections.len() - 1);
                self.scroll = 0;
            }
            KeyCode::Char('q') => {
                self.prediction = Some((0, false));
                self.input.clear();
                self.scroll = 0;
            }
            _ => {}
        }
        Ok(())
    }

    fn drill_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('n') {
            return self.new_drill();
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
            self.training_allowed()?;
            self.drill_assisted = true;
            let drill = self.drill.as_ref().context("No drill selected")?;
            self.message(format!(
                "REVEALED (no independent credit): {}\n{}",
                drill.answers[0], drill.definition.explanation
            ));
            return Ok(());
        }
        if key.code == KeyCode::Enter {
            self.submit_drill()
        } else {
            edit_input(&mut self.input, key);
            Ok(())
        }
    }

    fn lab_key(&mut self, key: KeyEvent) -> Result<()> {
        self.training_allowed()?;
        match key.code {
            KeyCode::Up => self.selected_lab = self.selected_lab.saturating_sub(1),
            KeyCode::Down => {
                self.selected_lab = (self.selected_lab + 1).min(self.labs.labs.len() - 1)
            }
            KeyCode::Char('c') => {
                let engine = self.engine()?;
                self.start_job("Provisioning isolated CKAD cluster", move || {
                    engine.create().map(Job::Message)
                })?;
            }
            KeyCode::Char('s') => {
                let engine = self.engine()?;
                self.start_job("Checking cluster status", move || {
                    engine.status().map(Job::Message)
                })?;
            }
            KeyCode::Enter => {
                let engine = self.engine()?;
                let lab = self.labs.labs[self.selected_lab].clone();
                self.start_job("Preparing lab", move || {
                    engine.start_training(&lab).map(Job::LabReady)
                })?;
            }
            KeyCode::Char('x') if key.modifiers.is_empty() => {
                if self.confirm == Some('x') {
                    self.confirm = None;
                    self.shell = None;
                    let engine = self.engine()?;
                    let session = self.lab_session.clone().context("Start a lab first")?;
                    self.start_job("Stopping the active lab", move || {
                        engine.stop(&session)?;
                        Ok(Job::LabStopped(
                            "Lab namespace removed; learning history is preserved.".into(),
                        ))
                    })?;
                } else {
                    self.confirm = Some('x');
                    self.message("Press x again to stop the active lab and remove its namespace.");
                }
            }
            KeyCode::Char('g') => {
                let engine = self.engine()?;
                let session = self.lab_session.clone().context("Start a lab first")?;
                let lab = self
                    .labs
                    .labs
                    .iter()
                    .find(|l| l.id == session.lab_id)
                    .context("Unknown current lab")?
                    .clone();
                self.start_job("Grading real cluster state", move || {
                    engine.check(&lab, &session).map(Job::Grade)
                })?;
            }
            KeyCode::Char('r') => {
                if self.confirm == Some('r') {
                    self.confirm = None;
                    self.shell = None;
                    let engine = self.engine()?;
                    let session = self.lab_session.as_ref().context("Start a lab first")?;
                    let lab = self
                        .labs
                        .labs
                        .iter()
                        .find(|l| l.id == session.lab_id)
                        .context("Unknown current lab")?
                        .clone();
                    self.start_job("Resetting selected lab", move || {
                        engine.reset(&lab).map(Job::LabReady)
                    })?;
                } else {
                    self.confirm = Some('r');
                    self.message("Press r again to discard the current lab state and reset it.");
                }
            }
            _ => self.confirm = None,
        }
        Ok(())
    }

    fn exam_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('s') if !self.exam_active() => {
                let engine = self.engine()?;
                let store = self.exams();
                let catalog = self.labs.clone();
                self.shell = None;
                self.start_job("Preparing 15-task, 120-minute CKAD mock", move || {
                    store.start(&engine, &catalog, 120, now()).map(Job::Exam)
                })?;
            }
            KeyCode::Up | KeyCode::Down => {
                let run = self.exam.as_ref().context("Start a mock with s")?;
                if run.may_work(now()) {
                    let index = if key.code == KeyCode::Up {
                        run.selected.saturating_sub(1)
                    } else {
                        (run.selected + 1).min(run.tasks.len() - 1)
                    };
                    self.shell = None;
                    let next = self.exams().select(&self.engine()?, index)?;
                    self.lab_session = Some(next.tasks[index].session.clone());
                    self.exam = Some(next);
                }
            }
            KeyCode::Char('f') => {
                let selected = self.exam.as_ref().context("No mock")?.selected;
                self.exam = Some(self.exams().flag(selected)?);
            }
            KeyCode::Char('g') if self.exam_active() => {
                if self.confirm == Some('g') {
                    self.confirm = None;
                    self.shell = None;
                    let store = self.exams();
                    let engine = self.engine()?;
                    let catalog = self.labs.clone();
                    self.start_job("Submitting mock for grading", move || {
                        store.submit(&engine, &catalog).map(Job::Exam)
                    })?;
                } else {
                    self.confirm = Some('g');
                    self.message("Press g again to finish the attempt and reveal grading.");
                }
            }
            KeyCode::Char('a') => {
                if self.confirm == Some('a') {
                    self.confirm = None;
                    self.shell = None;
                    let store = self.exams();
                    let engine = self.engine()?;
                    self.start_job("Aborting mock and removing its lab namespaces", move || {
                        store.abort(&engine)?;
                        Ok(Job::LabStopped(
                            "Mock aborted; its recorded namespaces were removed.".into(),
                        ))
                    })?;
                    if let Some(run) = &mut self.exam {
                        run.status = "aborted".into();
                    }
                } else {
                    self.confirm = Some('a');
                    self.message("Press a again to abort the mock and discard its lab state.");
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn edit_input(input: &mut String, key: KeyEvent) {
    match key.code {
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if input.len() < 4000 {
                input.push(c);
            }
        }
        KeyCode::Backspace => {
            input.pop();
        }
        _ => {}
    }
}

struct ScreenGuard;

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        if let Err(error) = disable_raw_mode() {
            eprintln!("Cannot restore terminal input mode: {error}");
        }
        if let Err(error) = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen) {
            eprintln!("Cannot restore terminal screen: {error}");
        }
    }
}

pub fn run(paths: Paths) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("The TUI needs an interactive terminal. Use `kds --help` for scriptable commands.");
    }
    let mut app = App::new(paths)?;
    enable_raw_mode()?;
    let _guard = ScreenGuard;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    while !app.quit {
        if let Err(error) = app.tick() {
            app.message(format!("ERROR: {error:#}"));
        }
        terminal.draw(|frame| draw(frame, &mut app))?;
        if event::poll(Duration::from_millis(60))? {
            let result = match event::read()? {
                Event::Key(key) => app.key(key),
                Event::Paste(text) if app.page == Page::Shell => {
                    if let Some(shell) = &mut app.shell {
                        shell.paste(&text)
                    } else {
                        Ok(())
                    }
                }
                Event::Paste(text) if matches!(app.page, Page::Drills | Page::Coach) => {
                    if app.input.len() + text.len() <= 4000 && !text.contains(['\r', '\n']) {
                        app.input.push_str(&text);
                        if app.page == Page::Drills {
                            app.drill_assisted = true;
                            app.message("Pasted answer: this attempt cannot earn independent muscle-memory credit.");
                        }
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("Paste a single line of at most 4000 bytes"))
                    }
                }
                _ => Ok(()),
            };
            if let Err(error) = result {
                app.message(format!("ERROR: {error:#}"));
            }
        }
    }
    app.shell = None;
    Ok(())
}

fn panel(title: &str) -> Block<'_> {
    Block::default().borders(Borders::ALL).title(title)
}

fn draw(frame: &mut Frame, app: &mut App) {
    let bounds = frame.area();
    if bounds.width < 70 || bounds.height < 18 {
        frame.render_widget(
            Paragraph::new("Resize to at least 70 columns x 18 rows. F10 quits.")
                .block(panel("Kubernetes Drill Sergeant")),
            bounds,
        );
        return;
    }
    let layout = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(6),
        Constraint::Length(2),
    ])
    .split(bounds);
    let titles = [
        (Page::Lessons, "F1 Theory"),
        (Page::Drills, "F2 Drills"),
        (Page::Labs, "F3 Labs"),
        (Page::Exam, "F4 Mock"),
        (Page::Shell, "F5 Shell"),
        (Page::Coach, "F6 Coach"),
        (Page::Progress, "F7 Progress"),
        (Page::Help, "F8 Help"),
    ];
    let nav: Vec<_> = titles
        .iter()
        .map(|(page, name)| {
            Span::styled(
                format!(" {name} "),
                if *page == app.page {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else {
                    Style::default().fg(Color::Gray)
                },
            )
        })
        .collect();
    frame.render_widget(
        Paragraph::new(Line::from(nav)).block(panel("CKAD | Kubernetes Drill Sergeant")),
        layout[0],
    );
    match app.page {
        Page::Lessons => draw_lesson(frame, layout[1], app),
        Page::Drills => draw_drill(frame, layout[1], app),
        Page::Labs => draw_labs(frame, layout[1], app),
        Page::Exam => draw_exam(frame, layout[1], app),
        Page::Shell => draw_shell(frame, layout[1], app),
        Page::Coach => draw_coach(frame, layout[1], app),
        Page::Progress => draw_progress(frame, layout[1], app),
        Page::Help => draw_help(frame, layout[1], app),
    }
    let log = app
        .log
        .iter()
        .rev()
        .take(4)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    frame.render_widget(
        Paragraph::new(log)
            .wrap(Wrap { trim: false })
            .block(panel("Feedback")),
        layout[2],
    );
    let footer = if app.busy.is_some() {
        format!("WORKING: {} | UI remains responsive", app.busy_name)
    } else if let Some(run) = app.exam.as_ref().filter(|e| e.active()) {
        let remain = run.remaining(now());
        format!(
            "EXAM {} | {:02}:{:02} remaining | hints/coach disabled | F10 saves and exits",
            run.status,
            remain / 60,
            remain % 60
        )
    } else {
        "F9 hint | PageUp/PageDown scroll | F10 quit | No existing work cluster is used".into()
    };
    frame.render_widget(
        Paragraph::new(footer).style(Style::default().fg(Color::Yellow)),
        layout[3],
    );
}

fn draw_lesson(frame: &mut Frame, area: Rect, app: &App) {
    let split =
        Layout::horizontal([Constraint::Percentage(27), Constraint::Percentage(73)]).split(area);
    let items = app
        .catalog
        .lessons
        .iter()
        .map(|l| ListItem::new(format!("{}: {}", l.domain, l.title)));
    let mut state = ListState::default().with_selected(Some(app.lesson));
    frame.render_stateful_widget(
        List::new(items)
            .block(panel("Lessons | Up/Down"))
            .highlight_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        split[0],
        &mut state,
    );
    let lesson = &app.catalog.lessons[app.lesson];
    let text = if let Some((index, revealed)) = app.prediction {
        let question = &lesson.questions[index];
        if revealed {
            format!(
                "PREDICTION {}\n\n{}\n\nYour answer:\n{}\n\nReference:\n{}\n\nWhy:\n{}\n\ny: understood | n: needs more work | Esc: return\nThis is self-assessment, not practical mastery.",
                index + 1,
                crate::content::render_example(&question.prompt),
                app.prediction_answer,
                crate::content::render_example(&question.answer),
                crate::content::render_example(&question.explanation),
            )
        } else {
            format!(
                "PREDICT BEFORE REVEALING\n\n{}\n\nYour explanation:\n{}\n\nEnter reveals the reference. Esc returns.",
                crate::content::render_example(&question.prompt), app.input
            )
        }
    } else {
        let section = &lesson.sections[app.section];
        format!(
            "{}\n\nObjectives: {}\nPrerequisites: {}\n\n{} ({}/{})\n\n{}\n\nCommon misconceptions:\n- {}\n\nSources:\n{}\n\nLeft/Right: section | q: predict and explain",
            lesson.title,
            lesson.objectives.join("; "),
            if lesson.prerequisites.is_empty() { "none".into() } else { lesson.prerequisites.join(", ") },
            section.title,
            app.section + 1,
            lesson.sections.len(),
            crate::content::render_example(&section.body),
            lesson.misconceptions.join("\n- "),
            lesson.references.iter().map(|r| format!("{} - {}", r.url, r.claim)).collect::<Vec<_>>().join("\n"),
        )
    };
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(panel("Source-backed theory | adversarially reviewed")),
        split[1],
    );
}

fn draw_drill(frame: &mut Frame, area: Rect, app: &App) {
    let Some(drill) = &app.drill else {
        return;
    };
    let elapsed = app.drill_started.elapsed().as_secs();
    let text = format!(
        "{}\n\n{}\n\nType one command from memory. Nothing is executed in this view.\nFlag order and documented aliases are normalized; target and values must match.\n\nElapsed: {}s | fluency target: {}s | assistance: {}\n\n> {}\n\nEnter: check | F9: hint | Ctrl+R: reveal | Ctrl+N: next\nPasting or revealing forfeits independent credit.",
        drill.definition.title,
        drill.prompt,
        elapsed,
        drill.definition.seconds,
        if app.drill_assisted { "used" } else { "none" },
        app.input,
    );
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(panel("Muscle memory | type, retrieve, repeat after a gap")),
        area,
    );
}

fn draw_labs(frame: &mut Frame, area: Rect, app: &App) {
    let split =
        Layout::horizontal([Constraint::Percentage(32), Constraint::Percentage(68)]).split(area);
    let items = app.labs.labs.iter().map(|l| {
        let mark = if app.progress.independently_passed("lab", &l.id) {
            "+"
        } else {
            " "
        };
        ListItem::new(format!("{mark} {}: {}", l.domain, l.title))
    });
    let mut state = ListState::default().with_selected(Some(app.selected_lab));
    frame.render_stateful_widget(
        List::new(items)
            .block(panel("Practical labs | Up/Down"))
            .highlight_style(Style::default().fg(Color::Cyan)),
        split[0],
        &mut state,
    );
    let lab = &app.labs.labs[app.selected_lab];
    let objective = if let Some(session) = app.lab_session.as_ref().filter(|s| s.lab_id == lab.id) {
        lab.objective
            .replace("{{namespace}}", &session.namespace)
            .replace("{{workspace}}", &session.workspace.display().to_string())
    } else {
        lab.objective.clone()
    };
    let active = app
        .lab_session
        .as_ref()
        .map(|s| {
            format!(
                "\nActive: {}\nNamespace: {}\nWorkspace: {}",
                s.lab_id,
                s.namespace,
                s.workspace.display()
            )
        })
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(format!(
            "{} | target {} minutes\n\n{}\n\nRequirements: {}{}\n\nc: create cluster | s: cluster status\nEnter: prepare selected lab | F5: shell\ng: grade | r twice: reset | x twice: stop | F9: hint\nStop the active lab before preparing another.\n\nSuccess is checked against real Kubernetes state and behavior, not typed command strings.",
            lab.title, lab.minutes, objective, lab.requirements.join(", "), active
        ))
        .wrap(Wrap { trim: false })
        .scroll((app.scroll, 0))
        .block(panel("Exam-style objective")),
        split[1],
    );
}

fn draw_exam(frame: &mut Frame, area: Rect, app: &App) {
    let Some(run) = &app.exam else {
        frame.render_widget(
            Paragraph::new(
                "CKAD PRACTICE MOCK\n\n15 tasks across all five domains. Default duration: 120 minutes.\n\ns: prepare and start (stop any training lab first)\n\nPreparation time is not counted. The deadline survives restarts.\nNo coach, authored hints, answer reveals, lesson access, or intermediate grading.\nUse official documentation under the current exam's rules.\n\nThis is a practice environment, not the official exam or a replica of its proctoring UI.",
            )
            .wrap(Wrap { trim: false })
            .block(panel("Mock exam")),
            area,
        );
        return;
    };
    let text = if run.status == "submitted" {
        format!(
            "MOCK SUBMITTED\n\nWeighted practice score: {:.1}/100\nDomain weights: design 20, deployment 20, observability 15, configuration 25, networking 20.\nThis score is not a prediction of the official result.\n\n{}\n\nReview weak concepts and repeat fresh labs independently.\na twice: clean up mock namespaces | s: start another mock",
            run.score(),
            run.scores.iter().map(|s| format!(
                "{} ({}) {}/{}\n  {}",
                s.lab_id, s.domain, s.passed, s.total, s.details.join("\n  ")
            )).collect::<Vec<_>>().join("\n\n")
        )
    } else if let Some(task) = run.tasks.get(run.selected) {
        let lab = app.labs.labs.iter().find(|l| l.id == task.lab_id);
        let objective = lab
            .map(|l| {
                l.objective
                    .replace("{{namespace}}", &task.session.namespace)
                    .replace(
                        "{{workspace}}",
                        &task.session.workspace.display().to_string(),
                    )
            })
            .unwrap_or_else(|| "Lab definition missing".into());
        format!(
            "STATUS: {} | task {}/{} {}\n\n{}\n\nNamespace: {}\nWorkspace: {}\n\n{}\n\nUp/Down: task | f: flag | F5: shell\ng twice: submit | a twice: abort\nNo intermediate grading or hints. Deadline continues if you exit.",
            run.status, run.selected + 1, run.tasks.len(),
            if task.flagged { "[FLAGGED]" } else { "" },
            objective, task.session.namespace, task.session.workspace.display(),
            run.tasks.iter().enumerate().map(|(i,t)| format!("{}{} {}", if i == run.selected { ">" } else { " " }, i + 1, if t.flagged { "flagged" } else { "" })).collect::<Vec<_>>().join(" | "),
        )
    } else {
        format!(
            "Mock status: {}\nPreparation has not completed.\na twice: abort and clean up recorded namespaces.",
            run.status
        )
    };
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(panel("Persistent exam session")),
        area,
    );
}

fn draw_shell(frame: &mut Frame, area: Rect, app: &mut App) {
    let split =
        Layout::horizontal([Constraint::Percentage(74), Constraint::Percentage(26)]).split(area);
    let inner = panel("Real lab shell | F1-F8 leave shell | F10 quit").inner(split[0]);
    frame.render_widget(
        panel("Real lab shell | F1-F8 leave shell | F10 quit"),
        split[0],
    );
    if let Some(shell) = &mut app.shell {
        let result = shell
            .resize(inner.height, inner.width)
            .and_then(|_| shell.screen());
        match result {
            Ok(screen) => {
                let mut lines = Vec::new();
                for row in 0..inner.height {
                    let mut spans = Vec::new();
                    for column in 0..inner.width {
                        if let Some(cell) = screen.cell(row, column) {
                            if cell.is_wide_continuation() {
                                continue;
                            }
                            let mut style = Style::default()
                                .fg(vt_color(cell.fgcolor(), Color::Gray))
                                .bg(vt_color(cell.bgcolor(), Color::Reset));
                            if cell.bold() {
                                style = style.add_modifier(Modifier::BOLD);
                            }
                            if cell.inverse() {
                                style = style.add_modifier(Modifier::REVERSED);
                            }
                            let text = cell.contents();
                            spans.push(Span::styled(
                                if text.is_empty() { " ".into() } else { text },
                                style,
                            ));
                        }
                    }
                    lines.push(Line::from(spans));
                }
                frame.render_widget(Paragraph::new(Text::from(lines)), inner);
                let (row, column) = screen.cursor_position();
                if !screen.hide_cursor() && row < inner.height && column < inner.width {
                    frame.set_cursor_position((inner.x + column, inner.y + row));
                }
            }
            Err(error) => frame.render_widget(Paragraph::new(format!("ERROR: {error:#}")), inner),
        }
    }
    let text = if let Some(session) = &app.lab_session {
        let objective = app
            .labs
            .labs
            .iter()
            .find(|l| l.id == session.lab_id)
            .map(|l| {
                l.objective
                    .replace("{{namespace}}", &session.namespace)
                    .replace("{{workspace}}", &session.workspace.display().to_string())
            })
            .unwrap_or_default();
        format!(
            "Lab: {}\n\nNamespace: {}\n\n{}\n\nThe shell has a dedicated kubeconfig.\nUse F6 for conceptual coaching outside exam mode.\nF9 requests an authored hint.",
            session.lab_id, session.namespace, objective
        )
    } else {
        "Prepare a lab first.".into()
    };
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(panel("Objective")),
        split[1],
    );
}

fn vt_color(color: vt100::Color, default: Color) -> Color {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn draw_coach(frame: &mut Frame, area: Rect, app: &App) {
    let split = Layout::vertical([Constraint::Min(4), Constraint::Length(4)]).split(area);
    let mut text = String::from(
        "Copilot is a hint-only tutor, not a cluster operator. No solutions or hidden checks are sent.\nOnly your typed question, published learning context, and chat history are sent to Copilot.\n\n",
    );
    for (question, answer) in &app.chat {
        text.push_str(&format!("You: {question}\n\nCoach: {answer}\n\n"));
    }
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(panel("Copilot | conceptual guidance")),
        split[0],
    );
    frame.render_widget(
        Paragraph::new(format!("> {}\nEnter: ask | Ctrl+U: clear", app.input))
            .wrap(Wrap { trim: false })
            .block(panel("Explain your hypothesis and observations")),
        split[1],
    );
}

fn draw_progress(frame: &mut Frame, area: Rect, app: &App) {
    let mut text = format!(
        "{}\n\nTheory responses are self-assessment. Syntax drills and real-cluster labs are distinct.\nRepeated success after a gap is stronger evidence than one completion.\n\n",
        app.progress.summary()
    );
    for domain in &app.catalog.domains {
        let drills: Vec<_> = app
            .catalog
            .drills
            .iter()
            .filter(|d| d.domain == domain.id)
            .collect();
        let labs: Vec<_> = app
            .labs
            .labs
            .iter()
            .filter(|l| l.domain == domain.id)
            .collect();
        let drill_pass = drills
            .iter()
            .filter(|d| app.progress.independently_passed("drill", &d.id))
            .count();
        let lab_pass = labs
            .iter()
            .filter(|l| app.progress.independently_passed("lab", &l.id))
            .count();
        text.push_str(&format!(
            "{} ({}% exam domain)\n  Commands independently completed: {}/{}\n  Practical labs independently completed: {}/{}\n\n",
            domain.title, domain.weight, drill_pass, drills.len(), lab_pass, labs.len()
        ));
    }
    text.push_str("Recent attempts:\n");
    for attempt in app.progress.attempts.iter().rev().take(15) {
        text.push_str(&format!(
            "{} {} | {} | {} | {}s\n",
            attempt.kind,
            attempt.item_id,
            if attempt.passed {
                "correct"
            } else {
                "needs work"
            },
            if attempt.assisted {
                "assisted/self-rated"
            } else {
                "independent"
            },
            attempt.elapsed_seconds
        ));
    }
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(panel("Learning evidence")),
        area,
    );
}

fn draw_help(frame: &mut Frame, area: Rect, app: &App) {
    frame.render_widget(
        Paragraph::new(
            "WORKFLOW\n\nF1: short theory sections; Up/Down lesson, Left/Right section, q prediction questions.\nF2: type commands from memory; Enter check, F9 hint, Ctrl+R reveal, Ctrl+N next.\nF3: c provisions cluster, Enter prepares lab, g grades, r twice resets, x twice stops.\nF4: s starts 120-minute mock; Up/Down task, f flag, g twice submit, a twice cleans up.\nF5: real PTY shell; interactive editors, history, completion and Ctrl+C work.\nF6: hint-only Copilot conversation; requires authenticated Copilot CLI.\nF7: progress, independent outcomes, and due reviews.\nF8: this help. F9: authored hint. F10: quit.\n\nPageUp/PageDown scroll text. Ctrl+U clears a typed answer.\nGlobal function keys are reserved by the app, including while inside the shell.\n\nLAB BOUNDARIES\nStop the current training lab before starting another lab or mock.\nCluster operations use an application-owned kind cluster and dedicated kubeconfig.\nThe lab shell is a real host shell, not a security sandbox. Run only trusted practice commands.\nNever paste work credentials. Cluster cleanup never targets your default kubeconfig.\n\nEXAM MODE\nNo coaching, hints, answer reveals or intermediate grading. Deadline persists across exits.\nUse permitted official resources yourself; this app does not reproduce the proctoring browser.\nAll training tasks are original practice exercises, not real exam questions.",
        )
        .wrap(Wrap { trim: false })
        .scroll((app.scroll, 0))
        .block(panel("Controls and boundaries")),
        area,
    );
}
