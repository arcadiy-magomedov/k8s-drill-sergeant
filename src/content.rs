use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const CURRICULUM_JSON: &str = include_str!("../content/ckad.json");
pub const REVIEW_JSON: &str = include_str!("../content/review.json");

pub fn render_example(text: &str) -> String {
    text.replace("{{image}}", "nginx:1.27-alpine")
        .replace("{{namespace}}", "practice")
        .replace("{{name}}", "web")
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Catalog {
    pub version: u32,
    pub exam: String,
    pub domains: Vec<Domain>,
    pub lessons: Vec<Lesson>,
    pub drills: Vec<Drill>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Domain {
    pub id: String,
    pub title: String,
    pub weight: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Lesson {
    pub id: String,
    pub title: String,
    pub domain: String,
    pub prerequisites: Vec<String>,
    pub objectives: Vec<String>,
    pub sections: Vec<Section>,
    pub misconceptions: Vec<String>,
    pub questions: Vec<Question>,
    pub references: Vec<Reference>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Section {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Question {
    pub prompt: String,
    pub answer: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Reference {
    pub url: String,
    pub claim: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Drill {
    pub id: String,
    pub title: String,
    pub domain: String,
    pub lesson: String,
    pub prompt: String,
    pub command: String,
    #[serde(default)]
    pub alternatives: Vec<String>,
    pub hints: Vec<String>,
    pub explanation: String,
    pub seconds: u32,
}

#[derive(Debug, Deserialize)]
pub struct ContentReview {
    pub status: String,
    pub content_sha256: String,
    pub reviewed_at: String,
    pub method: String,
    pub lessons: Vec<LessonReview>,
}

#[derive(Debug, Deserialize)]
pub struct LessonReview {
    pub id: String,
    pub verdict: String,
    pub sources_checked: Vec<String>,
}

fn official_source(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if matches!(
        host,
        "kubernetes.io"
            | "helm.sh"
            | "docs.helm.sh"
            | "kustomize.io"
            | "docs.docker.com"
            | "docs.linuxfoundation.org"
            | "training.linuxfoundation.org"
    ) {
        return true;
    }
    if let Some(version) = host
        .strip_prefix('v')
        .and_then(|host| host.strip_suffix(".docs.kubernetes.io"))
    {
        if let Some((major, minor)) = version.split_once('-') {
            return !major.is_empty()
                && !minor.is_empty()
                && major.bytes().all(|c| c.is_ascii_digit())
                && minor.bytes().all(|c| c.is_ascii_digit());
        }
    }
    matches!(host, "github.com" | "raw.githubusercontent.com")
        && matches!(
            path.split('/').next(),
            Some("kubernetes" | "kubernetes-sigs" | "helm")
        )
}

impl Catalog {
    pub fn load() -> Result<Self> {
        let catalog: Self =
            serde_json::from_str(CURRICULUM_JSON).context("Bundled CKAD content is invalid")?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn lesson(&self, id: &str) -> Result<&Lesson> {
        self.lessons
            .iter()
            .find(|l| l.id == id)
            .with_context(|| format!("Unknown lesson: {id}"))
    }

    pub fn drill(&self, id: &str) -> Result<&Drill> {
        self.drills
            .iter()
            .find(|d| d.id == id)
            .with_context(|| format!("Unknown drill: {id}"))
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 || self.exam != "CKAD" {
            bail!("Unsupported curriculum format or exam");
        }
        let domains: BTreeSet<_> = self.domains.iter().map(|d| d.id.as_str()).collect();
        if domains.len() != 5
            || self
                .domains
                .iter()
                .map(|d| u32::from(d.weight))
                .sum::<u32>()
                != 100
        {
            bail!("CKAD curriculum must contain five domains weighted to 100");
        }
        let lesson_ids: BTreeSet<_> = self.lessons.iter().map(|l| l.id.as_str()).collect();
        if lesson_ids.len() != self.lessons.len() {
            bail!("Duplicate lesson identifiers");
        }
        let mut completed = BTreeSet::new();
        for lesson in &self.lessons {
            if !domains.contains(lesson.domain.as_str())
                || lesson.objectives.is_empty()
                || lesson.sections.len() < 3
                || lesson.questions.len() < 2
                || lesson.references.is_empty()
            {
                bail!(
                    "Lesson {} is incomplete or has an invalid domain",
                    lesson.id
                );
            }
            for prerequisite in &lesson.prerequisites {
                if !completed.contains(prerequisite.as_str()) {
                    bail!(
                        "Lesson {} has an unknown, cyclic, or later prerequisite {}",
                        lesson.id,
                        prerequisite
                    );
                }
            }
            if let Some(reference) = lesson
                .references
                .iter()
                .find(|r| !official_source(&r.url) || r.claim.trim().is_empty())
            {
                bail!(
                    "Lesson {} requires specific official sources; rejected reference: {}",
                    lesson.id,
                    reference.url
                );
            }
            completed.insert(lesson.id.as_str());
        }
        let mut drill_ids = BTreeSet::new();
        let mut covered = BTreeMap::<&str, usize>::new();
        for drill in &self.drills {
            if !drill_ids.insert(drill.id.as_str())
                || !lesson_ids.contains(drill.lesson.as_str())
                || !domains.contains(drill.domain.as_str())
                || drill.command.trim().is_empty()
                || drill.hints.is_empty()
                || drill.seconds == 0
            {
                bail!("Invalid or duplicate drill {}", drill.id);
            }
            *covered.entry(drill.domain.as_str()).or_default() += 1;
        }
        if domains.iter().any(|d| !covered.contains_key(d)) {
            bail!("Every CKAD domain must have command drills");
        }
        Ok(())
    }

    pub fn review(&self) -> Result<ContentReview> {
        let review: ContentReview =
            serde_json::from_str(REVIEW_JSON).context("Content review ledger is invalid")?;
        let digest = format!("{:x}", Sha256::digest(CURRICULUM_JSON.as_bytes()));
        if review.status != "approved" || review.content_sha256 != digest {
            bail!("Theory has not passed adversarial review for this exact content revision");
        }
        if review.method.trim().is_empty() || review.reviewed_at.trim().is_empty() {
            bail!("Review ledger has no review provenance");
        }
        let reviewed: BTreeMap<_, _> = review.lessons.iter().map(|r| (&r.id, r)).collect();
        for lesson in &self.lessons {
            let entry = reviewed
                .get(&lesson.id)
                .with_context(|| format!("No adversarial review for {}", lesson.id))?;
            if entry.verdict != "approved" || entry.sources_checked.is_empty() {
                bail!("Lesson {} did not pass source-backed review", lesson.id);
            }
        }
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_curriculum_covers_ckad_and_valid_prerequisites() {
        let catalog = Catalog::load().unwrap();
        assert!(catalog.lessons.len() >= 18);
        assert!(catalog.drills.len() >= 40);
    }

    #[test]
    fn shipped_theory_matches_adversarial_review() {
        Catalog::load().unwrap().review().unwrap();
    }

    #[test]
    fn official_source_hosts_do_not_accept_lookalike_domains_or_owners() {
        assert!(official_source(
            "https://v1-37.docs.kubernetes.io/docs/concepts/"
        ));
        assert!(official_source(
            "https://raw.githubusercontent.com/kubernetes/kubernetes/v1.37.0/README.md"
        ));
        assert!(!official_source("https://kubernetes.io.example.com/docs"));
        assert!(!official_source(
            "https://github.com/kubernetes-impostor/project"
        ));
    }

    #[test]
    fn published_examples_render_concrete_commands_instead_of_template_tokens() {
        let catalog = Catalog::load().unwrap();
        for lesson in &catalog.lessons {
            for section in &lesson.sections {
                assert!(
                    !render_example(&section.body).contains("{{"),
                    "Unresolved example in {}",
                    lesson.id
                );
            }
        }
    }
}
