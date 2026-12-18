use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use k8s_drill_sergeant::{
    coach::{self, CoachContext},
    content::Catalog,
    drill::{next_drill, DrillInstance},
    exam::ExamStore,
    lab::{GradeReport, Lab, LabCatalog, LabEngine, LabSession},
    paths::Paths,
    progress::{now, Attempt, ProgressStore},
    ui,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

#[derive(Parser)]
#[command(
    name = "kds",
    version,
    about = "CKAD theory, muscle-memory drills, and real Kubernetes labs"
)]
struct Cli {
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Open the interactive trainer (also the default).
    Tui,
    /// Check content review, local tools, and Docker connectivity.
    Doctor {
        #[arg(long)]
        require_labs: bool,
    },
    /// Print lesson IDs, or read a short section of a lesson.
    Learn {
        id: Option<String>,
        #[arg(long, default_value_t = 1)]
        section: usize,
    },
    /// Record a prediction, then compare it with the authored explanation.
    Question {
        lesson: String,
        #[arg(long, default_value_t = 1)]
        index: usize,
        #[arg(long)]
        answer: Option<String>,
    },
    #[command(subcommand)]
    Drill(DrillCommand),
    #[command(subcommand)]
    Cluster(ClusterCommand),
    #[command(subcommand)]
    Lab(LabCommand),
    #[command(subcommand)]
    Exam(ExamCommand),
    /// Ask the hint-only Copilot tutor; no tools or solutions are provided.
    Coach {
        question: String,
        #[arg(long)]
        lesson: Option<String>,
    },
    /// Open a real bash shell in the selected lab.
    Shell,
    /// Show saved learning evidence and due reviews.
    Progress {
        #[arg(long)]
        json: bool,
    },
    /// Validate bundled curriculum, review provenance, drills, and lab packages.
    Validate,
}

#[derive(Subcommand)]
enum DrillCommand {
    List,
    Next {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        seed: Option<u64>,
    },
    Check {
        /// Quote the entire command, or omit to read a line from stdin.
        answer: Option<String>,
    },
    Hint,
    Reveal,
}

#[derive(Subcommand)]
enum ClusterCommand {
    Create,
    Status,
    Destroy {
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum LabCommand {
    List,
    Start {
        id: String,
    },
    Check {
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    Hint,
    Reset,
    Stop,
    /// Print shell exports for the selected lab's private kubeconfig.
    Env,
    /// Load a lab-built image into the owned cluster without changing kubeconfig.
    ImageLoad {
        image: String,
    },
    /// Apply the reference fix and forfeit independent credit for this attempt.
    Reveal {
        #[arg(long)]
        yes: bool,
    },
    /// Developer validation: assert initial failure, apply reference, grade, clean up.
    Verify {
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum ExamCommand {
    Start {
        #[arg(long, default_value_t = 120)]
        minutes: u64,
        #[arg(long)]
        seed: Option<u64>,
    },
    Status,
    Task {
        number: usize,
    },
    Flag {
        number: usize,
    },
    Submit,
    Abort {
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct DrillSession {
    id: String,
    seed: u64,
    started_at: u64,
    assisted: bool,
    hints: usize,
    done: bool,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("ERROR: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::discover(cli.data_dir)?;
    let store = ProgressStore::new(paths.progress());
    let exams = ExamStore::new(&paths.root);
    match cli.command.unwrap_or(Commands::Tui) {
        Commands::Tui => ui::run(paths),
        Commands::Doctor { require_labs } => doctor(&paths, require_labs),
        Commands::Learn { id, section } => {
            exams.ensure_training_allowed()?;
            let catalog = reviewed_catalog()?;
            if let Some(id) = id {
                let lesson = catalog.lesson(&id)?;
                let section = section
                    .checked_sub(1)
                    .and_then(|i| lesson.sections.get(i))
                    .context("Section numbers start at 1 and must exist in the lesson")?;
                println!(
                    "{}\n\n{}\n\n{}\n\nSources:",
                    lesson.title,
                    section.title,
                    k8s_drill_sergeant::content::render_example(&section.body)
                );
                for reference in &lesson.references {
                    println!("{} - {}", reference.url, reference.claim);
                }
            } else {
                for lesson in &catalog.lessons {
                    println!("{}\t{}\t{}", lesson.id, lesson.domain, lesson.title);
                }
            }
            Ok(())
        }
        Commands::Question {
            lesson,
            index,
            answer,
        } => {
            exams.ensure_training_allowed()?;
            let catalog = reviewed_catalog()?;
            let lesson = catalog.lesson(&lesson)?;
            let question = index
                .checked_sub(1)
                .and_then(|i| lesson.questions.get(i))
                .context("Question numbers start at 1")?;
            println!(
                "{}",
                k8s_drill_sergeant::content::render_example(&question.prompt)
            );
            if let Some(answer) = answer {
                if answer.trim().is_empty() {
                    bail!("Write a prediction before revealing the explanation");
                }
                store.record(Attempt {
                    kind: "reflection".into(),
                    item_id: format!("{}:{}", lesson.id, index),
                    passed: false,
                    assisted: true,
                    elapsed_seconds: 0,
                    timestamp: now(),
                    details: format!("Unscored learner prediction: {answer}"),
                })?;
                println!(
                    "\nReference: {}\n\n{}\n\nPrediction saved as reflection, not evidence of practical mastery.",
                    k8s_drill_sergeant::content::render_example(&question.answer),
                    k8s_drill_sergeant::content::render_example(&question.explanation)
                );
            } else {
                println!("\nSubmit your explanation with --answer before viewing the reference.");
            }
            Ok(())
        }
        Commands::Drill(command) => {
            exams.ensure_training_allowed()?;
            drill_command(command, &paths, &store)
        }
        Commands::Cluster(command) => {
            let engine = LabEngine::new(paths.root.clone())?;
            match command {
                ClusterCommand::Status => println!("{}", engine.status()?),
                ClusterCommand::Create => {
                    exams.ensure_training_allowed()?;
                    println!("{}", engine.create()?);
                }
                ClusterCommand::Destroy { yes } => {
                    exams.ensure_training_allowed()?;
                    if !yes {
                        bail!("Use --yes to delete this application's training cluster");
                    }
                    println!("{}", engine.destroy()?);
                }
            }
            Ok(())
        }
        Commands::Lab(command) => {
            if matches!(command, LabCommand::ImageLoad { .. }) {
                if exams
                    .load()?
                    .is_some_and(|run| run.active() && !run.may_work(now()))
                {
                    bail!("Exam mode is active: image loading is allowed only while its timer is running");
                }
            } else {
                exams.ensure_training_allowed()?;
            }
            lab_command(command, &paths, &store)
        }
        Commands::Exam(command) => exam_command(command, &paths),
        Commands::Coach { question, lesson } => {
            exams.ensure_training_allowed()?;
            let catalog = reviewed_catalog()?;
            let engine = LabEngine::new(paths.root.clone())?;
            let context = if let Some(id) = lesson {
                let lesson = catalog.lesson(&id)?;
                CoachContext {
                    topic: lesson.title.clone(),
                    objective: lesson.objectives.join("; "),
                    concepts: lesson
                        .sections
                        .iter()
                        .map(|s| k8s_drill_sergeant::content::render_example(&s.body))
                        .collect(),
                    permitted_hints: lesson.misconceptions.clone(),
                    conversation: vec![],
                }
            } else if let Some(session) = engine.current_optional()? {
                let labs = LabCatalog::load_bundled()?;
                let lab = find_lab(&labs, &session.lab_id)?;
                mark_assisted(&store, &session, "Copilot coaching requested")?;
                CoachContext {
                    topic: lab.title.clone(),
                    objective: render(&lab.objective, &session),
                    concepts: vec![lab.domain.clone()],
                    permitted_hints: lab.hints.clone(),
                    conversation: vec![],
                }
            } else {
                bail!("Choose --lesson <id> or start a lab before asking the coach");
            };
            println!("{}", coach::ask(&paths.root, &context, &question)?);
            Ok(())
        }
        Commands::Shell => open_shell(&paths),
        Commands::Progress { json } => {
            let progress = store.load()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&progress)?);
            } else {
                println!("{}", progress.summary());
                for (id, schedule) in &progress.schedules {
                    println!(
                        "{id}: streak {}, next review in {}s",
                        schedule.streak,
                        schedule.due_at.saturating_sub(now())
                    );
                }
            }
            Ok(())
        }
        Commands::Validate => {
            let catalog = reviewed_catalog()?;
            let review = catalog.review()?;
            for definition in &catalog.drills {
                let drill = DrillInstance::new(definition, 47);
                for answer in &drill.answers {
                    if !drill.check(answer)? {
                        bail!("Invalid authored drill answer: {}", definition.id);
                    }
                }
            }
            let labs = LabCatalog::load_bundled()?;
            println!(
                "Validated: {} reviewed lessons, {} command drills, {} practical lab packages.\nAdversarial review approved: {}\nContent SHA-256: {}",
                catalog.lessons.len(),
                catalog.drills.len(),
                labs.labs.len(),
                review.reviewed_at,
                review.content_sha256
            );
            Ok(())
        }
    }
}

fn reviewed_catalog() -> Result<Catalog> {
    let catalog = Catalog::load()?;
    catalog.review()?;
    Ok(catalog)
}

fn save_json(path: &std::path::Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("State file has no parent")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, value)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn read_drill(paths: &Paths) -> Result<DrillSession> {
    serde_json::from_slice(
        &std::fs::read(paths.root.join("drill.json"))
            .context("No active CLI drill; run `kds drill next`")?,
    )
    .context("Saved drill session is corrupt")
}

fn drill_command(command: DrillCommand, paths: &Paths, store: &ProgressStore) -> Result<()> {
    let catalog = reviewed_catalog()?;
    let state_path = paths.root.join("drill.json");
    match command {
        DrillCommand::List => {
            for drill in &catalog.drills {
                println!("{}\t{}\t{}", drill.id, drill.domain, drill.title);
            }
        }
        DrillCommand::Next { id, seed } => {
            let progress = store.load()?;
            let definition = if let Some(id) = id {
                catalog.drill(&id)?
            } else {
                next_drill(&catalog, &progress, now())?
            };
            let session = DrillSession {
                id: definition.id.clone(),
                seed: seed.unwrap_or_else(now),
                started_at: now(),
                assisted: false,
                hints: 0,
                done: false,
            };
            let drill = DrillInstance::new(definition, session.seed);
            save_json(&state_path, &session)?;
            println!(
                "{}\n\n{}\n\nFluency target: {}s. Type a single command; no command is executed.\nUse `kds drill check 'your command'` or `kds drill check` to type it on stdin.",
                definition.title, drill.prompt, definition.seconds
            );
        }
        DrillCommand::Check { answer } => {
            let mut session = read_drill(paths)?;
            if session.done {
                bail!("This drill was completed; run `kds drill next` for a fresh attempt");
            }
            let drill = DrillInstance::new(catalog.drill(&session.id)?, session.seed);
            let answer = match answer {
                Some(answer) => answer,
                None => {
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    line.trim_end().to_string()
                }
            };
            let passed = drill.check(&answer)?;
            let elapsed = now().saturating_sub(session.started_at);
            store.record(Attempt {
                kind: "drill".into(),
                item_id: session.id.clone(),
                passed,
                assisted: session.assisted,
                elapsed_seconds: elapsed,
                timestamp: now(),
                details: "Offline command syntax drill; no cluster execution".into(),
            })?;
            session.done = passed;
            save_json(&state_path, &session)?;
            if !passed {
                bail!("Not correct yet. Check the namespace, target and required flags; use `kds drill hint` if needed");
            }
            println!(
                "Correct in {elapsed}s. {}",
                if session.assisted {
                    "Assisted attempt; repeat independently later."
                } else {
                    "Independent success; delayed review scheduled."
                }
            );
        }
        DrillCommand::Hint => {
            let mut session = read_drill(paths)?;
            let drill = DrillInstance::new(catalog.drill(&session.id)?, session.seed);
            let hint = drill
                .hint(session.hints)
                .context("No further authored hints; use the coach to discuss the concept")?;
            session.assisted = true;
            session.hints += 1;
            save_json(&state_path, &session)?;
            println!("{hint}");
        }
        DrillCommand::Reveal => {
            let mut session = read_drill(paths)?;
            let drill = DrillInstance::new(catalog.drill(&session.id)?, session.seed);
            session.assisted = true;
            save_json(&state_path, &session)?;
            println!(
                "Reference (independent credit forfeited):\n{}\n\n{}",
                drill.answers[0], drill.definition.explanation
            );
        }
    }
    Ok(())
}

fn find_lab<'a>(catalog: &'a LabCatalog, id: &str) -> Result<&'a Lab> {
    catalog
        .labs
        .iter()
        .find(|l| l.id == id)
        .with_context(|| format!("Unknown lab: {id}"))
}

fn render(value: &str, session: &LabSession) -> String {
    value
        .replace("{{namespace}}", &session.namespace)
        .replace("{{workspace}}", &session.workspace.display().to_string())
}

fn mark_assisted(store: &ProgressStore, session: &LabSession, reason: &str) -> Result<()> {
    store.record(Attempt {
        kind: "hint".into(),
        item_id: format!("{}:{}", session.lab_id, session.namespace),
        passed: false,
        assisted: true,
        elapsed_seconds: 0,
        timestamp: now(),
        details: reason.into(),
    })?;
    Ok(())
}

fn grade_wait(
    engine: &LabEngine,
    lab: &Lab,
    session: &LabSession,
    seconds: u64,
) -> Result<GradeReport> {
    let start = Instant::now();
    loop {
        let report = engine.check(lab, session)?;
        if report.passed || start.elapsed().as_secs() >= seconds {
            return Ok(report);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn lab_command(command: LabCommand, paths: &Paths, store: &ProgressStore) -> Result<()> {
    let catalog = LabCatalog::load_bundled()?;
    let engine = LabEngine::new(paths.root.clone())?;
    match command {
        LabCommand::List => {
            for lab in &catalog.labs {
                println!(
                    "{}\t{}\t{} min\t{}",
                    lab.id, lab.domain, lab.minutes, lab.title
                );
            }
        }
        LabCommand::Start { id } => {
            let lab = find_lab(&catalog, &id)?;
            let session = engine.start_training(lab)?;
            println!(
                "{}\n\n{}\n\nNamespace: {}\nWorkspace: {}\nRun `kds shell`, then `kds lab check` when ready.",
                lab.title,
                render(&lab.objective, &session),
                session.namespace,
                session.workspace.display()
            );
        }
        LabCommand::Check { json, wait } => {
            let session = engine.current()?;
            let lab = find_lab(&catalog, &session.lab_id)?;
            let report = grade_wait(&engine, lab, &session, wait)?;
            let assisted = store.load()?.attempts.iter().any(|a| {
                a.kind == "hint" && a.item_id == format!("{}:{}", session.lab_id, session.namespace)
            });
            store.record(Attempt {
                kind: "lab".into(),
                item_id: lab.id.clone(),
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
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for check in &report.checks {
                    println!(
                        "{} {}: {}",
                        if check.passed { "PASS" } else { "FAIL" },
                        check.description,
                        check.detail
                    );
                }
                if report.passed {
                    println!(
                        "{}",
                        if assisted {
                            "Correct with assistance; repeat a fresh attempt independently."
                        } else {
                            "Independent practical success recorded."
                        }
                    );
                }
            }
            if !report.passed {
                bail!("Lab requirements are not yet satisfied");
            }
        }
        LabCommand::Hint => {
            let session = engine.current()?;
            let lab = find_lab(&catalog, &session.lab_id)?;
            let key = format!("{}:{}", session.lab_id, session.namespace);
            let count = store
                .load()?
                .attempts
                .iter()
                .filter(|a| a.kind == "hint" && a.item_id == key)
                .count();
            let hint = lab
                .hints
                .get(count)
                .context("No further authored hints; discuss your reasoning with the coach")?;
            mark_assisted(store, &session, "Authored lab hint")?;
            println!("{}", render(hint, &session));
        }
        LabCommand::Reset => {
            let session = engine.current()?;
            let lab = find_lab(&catalog, &session.lab_id)?;
            let fresh = engine.reset(lab)?;
            println!(
                "Fresh attempt: namespace {}, workspace {}",
                fresh.namespace,
                fresh.workspace.display()
            );
        }
        LabCommand::Stop => {
            engine.stop(&engine.current()?)?;
            println!("Lab namespace removed. Learning history is preserved.");
        }
        LabCommand::Env => {
            for (key, value) in engine.terminal_env(&engine.current()?)? {
                println!("export {key}={}", shell_words::quote(&value));
            }
        }
        LabCommand::ImageLoad { image } => {
            engine.load_image(&image)?;
            println!("Loaded {image} into the owned practice cluster.");
        }
        LabCommand::Reveal { yes } => {
            if !yes {
                bail!("Use --yes to apply the reference fix and forfeit independent credit");
            }
            let session = engine.current()?;
            let lab = find_lab(&catalog, &session.lab_id)?;
            mark_assisted(store, &session, "Reference solution applied")?;
            engine.apply_reference(lab, &session)?;
            println!("Reference applied. This attempt cannot earn independent-mastery credit.");
        }
        LabCommand::Verify { id, all } => {
            if all == id.is_some() {
                bail!("Choose either one lab ID or --all");
            }
            let selected: Vec<_> = if let Some(id) = id {
                vec![find_lab(&catalog, &id)?]
            } else {
                catalog.labs.iter().collect()
            };
            if engine.current_optional()?.is_some() {
                bail!("Stop the current lab before developer verification: `kds lab stop`");
            }
            let mut evidence = Vec::new();
            let mut failures = Vec::new();
            let started_at = now();
            let catalog_sha256 = format!(
                "{:x}",
                Sha256::digest(include_bytes!("../content/labs.json"))
            );
            for lab in selected {
                eprintln!(
                    "Verifying {}: setup -> initial failure -> reference -> pass -> cleanup",
                    lab.id
                );
                let session = engine.start(lab)?;
                let result = (|| -> Result<serde_json::Value> {
                    let before = engine.check(lab, &session)?;
                    if before.passed {
                        bail!("Initial state already passes; this is not a valid exercise");
                    }
                    engine.apply_reference(lab, &session)?;
                    let after = grade_wait(&engine, lab, &session, 120)?;
                    if !after.passed {
                        let detail = after
                            .checks
                            .iter()
                            .filter(|c| !c.passed)
                            .map(|c| format!("{}: {}", c.description, c.detail))
                            .collect::<Vec<_>>()
                            .join("; ");
                        bail!("Reference solution failed: {detail}");
                    }
                    Ok(serde_json::json!({
                        "lab": lab.id,
                        "initial_failed_checks": before.checks.iter().filter(|c| !c.passed).count(),
                        "reference_passed_checks": after.checks.len(),
                        "verified_at": now(),
                        "namespace": session.namespace,
                        "status": "passed"
                    }))
                })();
                let cleanup = engine.stop(&session);
                match (result, cleanup) {
                    (Ok(record), Ok(())) => {
                        println!("PASS {}", lab.id);
                        evidence.push(record);
                    }
                    (result, cleanup) => {
                        let error = format!(
                            "{}{}",
                            result.err().map(|e| format!("{e:#}")).unwrap_or_default(),
                            cleanup
                                .err()
                                .map(|e| format!("; cleanup: {e:#}"))
                                .unwrap_or_default()
                        );
                        eprintln!("FAIL {}: {error}", lab.id);
                        failures.push(format!("{}: {error}", lab.id));
                        evidence.push(
                            serde_json::json!({"lab":lab.id,"status":"failed","error":error}),
                        );
                    }
                }
                save_json(
                    &paths.root.join("lab-validation.json"),
                    &serde_json::json!({
                        "version": 1,
                        "application_version": env!("CARGO_PKG_VERSION"),
                        "catalog_sha256": catalog_sha256,
                        "started_at": started_at,
                        "results": evidence
                    }),
                )?;
            }
            if !failures.is_empty() {
                bail!(
                    "{} lab(s) failed live validation:\n{}",
                    failures.len(),
                    failures.join("\n")
                );
            }
            println!(
                "All selected labs passed live validation; evidence saved in the data directory."
            );
        }
    }
    Ok(())
}

fn exam_command(command: ExamCommand, paths: &Paths) -> Result<()> {
    let store = ExamStore::new(&paths.root);
    let engine = LabEngine::new(paths.root.clone())?;
    let catalog = LabCatalog::load_bundled()?;
    match command {
        ExamCommand::Start { minutes, seed } => {
            let run = store.start(&engine, &catalog, minutes, seed.unwrap_or_else(now))?;
            println!(
                "Mock started: {} tasks, {} minutes. Deadline epoch: {}.\nHints, coaching, lessons, reference solutions and training grades are disabled.\nUse `kds exam task 1`, then `kds shell`.",
                run.tasks.len(), minutes, run.deadline
            );
        }
        ExamCommand::Status => {
            let run = store.load()?.context("No mock exam has been started")?;
            println!(
                "Status: {} | task {}/{} | remaining: {}s",
                run.status,
                run.selected + 1,
                run.tasks.len(),
                run.remaining(now())
            );
            if run.status == "submitted" {
                println!(
                    "Weighted practice score: {:.1}/100 (not an official score prediction)",
                    run.score()
                );
                for score in &run.scores {
                    println!(
                        "{}: {}/{}\n{}",
                        score.lab_id,
                        score.passed,
                        score.total,
                        score.details.join("\n")
                    );
                }
            }
        }
        ExamCommand::Task { number } => {
            let index = number
                .checked_sub(1)
                .context("Task numbering starts at 1")?;
            let run = store.select(&engine, index)?;
            let task = &run.tasks[index];
            let lab = find_lab(&catalog, &task.lab_id)?;
            println!(
                "Task {}/{}\n\n{}\n\nNamespace: {}\nWorkspace: {}",
                number,
                run.tasks.len(),
                render(&lab.objective, &task.session),
                task.session.namespace,
                task.session.workspace.display()
            );
        }
        ExamCommand::Flag { number } => {
            let index = number
                .checked_sub(1)
                .context("Task numbering starts at 1")?;
            let run = store.flag(index)?;
            println!(
                "Task {number} {}",
                if run.tasks[index].flagged {
                    "flagged"
                } else {
                    "unflagged"
                }
            );
        }
        ExamCommand::Submit => {
            let run = store.submit(&engine, &catalog)?;
            println!(
                "Submitted. Weighted practice score: {:.1}/100. Use `kds exam status` for remediation.",
                run.score()
            );
        }
        ExamCommand::Abort { yes } => {
            if !yes {
                bail!("Use --yes to abort this mock and remove its owned namespaces");
            }
            store.abort(&engine)?;
            println!("Mock namespaces removed; training mode restored.");
        }
    }
    Ok(())
}

fn open_shell(paths: &Paths) -> Result<()> {
    if cfg!(windows) {
        bail!("Run the lab shell inside WSL/Linux");
    }
    let exam_store = ExamStore::new(&paths.root);
    let exam = exam_store.load()?;
    if exam
        .as_ref()
        .is_some_and(|e| e.active() && !e.may_work(now()))
    {
        bail!("Exam time expired or preparation is incomplete; submit or abort first");
    }
    let engine = LabEngine::new(paths.root.clone())?;
    let session = engine.current()?;
    println!(
        "Training shell | lab {} | namespace {} | exit returns to trainer",
        session.lab_id, session.namespace
    );
    let mut command = Command::new("/bin/bash");
    command.args(["--noprofile", "--rcfile"]);
    command.arg(k8s_drill_sergeant::terminal::shell_rc(&session.workspace)?);
    command.arg("-i");
    command.current_dir(&session.workspace);
    for (key, value) in engine.terminal_env(&session)? {
        command.env(key, value);
    }
    command.env("PATH", k8s_drill_sergeant::terminal::child_path()?);
    let mut child = command.spawn().context("Cannot start bash")?;
    loop {
        if let Some(status) = child.wait_timeout(Duration::from_secs(1))? {
            if !status.success() {
                bail!("Lab shell exited with {status}");
            }
            break;
        }
        if exam
            .as_ref()
            .is_some_and(|e| e.active() && !e.may_work(now()))
        {
            child.kill()?;
            child.wait()?;
            bail!("Mock deadline reached; shell closed. Run `kds exam submit` for grading");
        }
    }
    Ok(())
}

fn doctor(paths: &Paths, require_labs: bool) -> Result<()> {
    let catalog = reviewed_catalog()?;
    println!(
        "Theory: reviewed | {} lessons | {} drills\nData: {}",
        catalog.lessons.len(),
        catalog.drills.len(),
        paths.root.display()
    );
    let mut missing = Vec::new();
    for (program, args, required) in [
        (
            "docker",
            vec!["info", "--format", "{{.ServerVersion}}"],
            true,
        ),
        ("kind", vec!["version"], true),
        ("kubectl", vec!["version", "--client"], true),
        ("helm", vec!["version", "--short"], true),
        ("bash", vec!["--version"], true),
    ] {
        let result = Command::new(program)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        match result {
            Ok(mut child) => match child.wait_timeout(Duration::from_secs(15))? {
                Some(status) => {
                    let mut output = String::new();
                    child
                        .stdout
                        .take()
                        .context("Missing tool output")?
                        .read_to_string(&mut output)?;
                    if status.success() {
                        println!(
                            "{program}: {}",
                            output.lines().next().unwrap_or("available")
                        );
                    } else {
                        let mut error = String::new();
                        child
                            .stderr
                            .take()
                            .context("Missing tool error output")?
                            .read_to_string(&mut error)?;
                        println!("{program}: ERROR {}", error.trim());
                        if required {
                            missing.push(program);
                        }
                    }
                }
                None => {
                    child.kill()?;
                    child.wait()?;
                    println!("{program}: ERROR timed out");
                    if required {
                        missing.push(program);
                    }
                }
            },
            Err(error) => {
                println!("{program}: missing ({error})");
                if required {
                    missing.push(program);
                }
            }
        }
    }
    println!(
        "Copilot executable: {} (authenticate separately; optional for offline training)",
        coach::executable().display()
    );
    if require_labs && !missing.is_empty() {
        bail!(
            "Lab prerequisites missing/unhealthy: {}. See scripts/bootstrap-wsl.sh",
            missing.join(", ")
        );
    }
    Ok(())
}
