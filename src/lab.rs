use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wait_timeout::ChildExt;

const OWNER_LABEL: &str = "kds.drill-sergeant.io/owner";
const LAB_LABEL: &str = "kds.drill-sergeant.io/lab";
const OWNER_MOUNT: &str = "/etc/kds-owner.json";
const NODE_IMAGE: &str =
    "kindest/node:v1.37.0@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5";
const CALICO_URL: &str =
    "https://raw.githubusercontent.com/projectcalico/calico/v3.33.1/manifests/calico.yaml";
const CALICO_SHA256: &str = "3368e62807b949438842e31f46c9b6df741731b4c755d0a622dd062b2cb20495";
const KIND_TEMPLATE: &str = include_str!("../assets/cluster/kind.yaml");
const TRAEFIK: &str = include_str!("../assets/cluster/traefik.yaml");
const STORAGE: &str = include_str!("../assets/cluster/storage.yaml");
const CERT_MANAGER_VERSION: &str = "v1.22.0";
const CERT_MANAGER_URL: &str = "https://charts.jetstack.io/charts/cert-manager-v1.22.0.tgz";
const CERT_MANAGER_SHA256: &str =
    "32282a777ad6a5719960dc9792877520bfa209dd5344e27f642860f28bd19301";
const CERT_MANAGER_VALUES: &str = include_str!("../assets/cluster/cert-manager-values.yaml");
const METRICS_SERVER_URL: &str =
    "https://github.com/kubernetes-sigs/metrics-server/releases/download/v0.9.1/components.yaml";
const METRICS_SERVER_SHA256: &str =
    "3c7f57cdbee0f57fb0259a150e8f6d6cb4f29d72d1aa5dce8803151dd6d4c2a1";
const METRICS_SERVER_PATCH: &str = include_str!("../assets/cluster/metrics-server-kind-patch.json");
const QUICK: Duration = Duration::from_secs(45);
const LONG: Duration = Duration::from_secs(600);
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const IMAGES: [&str; 3] = [
    "nginx:1.27-alpine",
    "busybox:1.37.0",
    "curlimages/curl:8.12.1",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabCatalog {
    pub version: u32,
    pub labs: Vec<Lab>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lab {
    pub id: String,
    pub title: String,
    pub domain: String,
    pub objective: String,
    pub minutes: u16,
    pub requirements: Vec<String>,
    pub setup: String,
    pub assets: BTreeMap<String, String>,
    pub hints: Vec<String>,
    pub solution: String,
    pub solution_commands: Vec<Vec<String>>,
    pub checks: Vec<Check>,
    pub references: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    Resource {
        description: String,
        resource: String,
        name: String,
        assertions: Vec<Assertion>,
    },
    Http {
        description: String,
        service: String,
        port: u16,
        path: String,
        host: Option<String>,
        status: u16,
    },
    Exec {
        description: String,
        pod: String,
        command: Vec<String>,
        success: bool,
        contains: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    pub path: String,
    pub op: String,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabSession {
    pub lab_id: String,
    pub namespace: String,
    pub workspace: PathBuf,
    pub started_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GradeReport {
    pub passed: bool,
    pub checks: Vec<CheckResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub description: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ownership {
    version: u32,
    owner: String,
    cluster: String,
    root: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Baseline {
    blueprint: String,
    fingerprint: String,
    #[serde(default)]
    inventory: Option<SnapshotInventory>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotInventory {
    version: u32,
    resources: BTreeSet<String>,
    objects: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct ClusterSnapshot {
    fingerprint: String,
    inventory: SnapshotInventory,
}

impl ClusterSnapshot {
    fn new(resources: BTreeSet<String>, objects: BTreeMap<String, Value>) -> Result<Self> {
        let fingerprint = digest(&serde_json::to_vec(&(&resources, &objects))?);
        let objects = objects
            .into_iter()
            .map(|(key, value)| Ok((key, digest(&serde_json::to_vec(&value)?))))
            .collect::<Result<_>>()?;
        Ok(Self {
            fingerprint,
            inventory: SnapshotInventory {
                version: 1,
                resources,
                objects,
            },
        })
    }
}

#[derive(Default, Serialize)]
struct SnapshotDiff {
    added_resources: Vec<String>,
    removed_resources: Vec<String>,
    added_objects: Vec<String>,
    removed_objects: Vec<String>,
    changed_objects: Vec<String>,
}

impl SnapshotDiff {
    fn between(expected: &SnapshotInventory, observed: &SnapshotInventory) -> Self {
        Self {
            added_resources: observed
                .resources
                .difference(&expected.resources)
                .cloned()
                .collect(),
            removed_resources: expected
                .resources
                .difference(&observed.resources)
                .cloned()
                .collect(),
            added_objects: observed
                .objects
                .keys()
                .filter(|key| !expected.objects.contains_key(*key))
                .cloned()
                .collect(),
            removed_objects: expected
                .objects
                .keys()
                .filter(|key| !observed.objects.contains_key(*key))
                .cloned()
                .collect(),
            changed_objects: observed
                .objects
                .iter()
                .filter(|(key, hash)| {
                    expected
                        .objects
                        .get(*key)
                        .is_some_and(|previous| previous != *hash)
                })
                .map(|(key, _)| key.clone())
                .collect(),
        }
    }

    fn summary(&self) -> String {
        let summaries = [
            ("API resources added", &self.added_resources),
            ("API resources removed", &self.removed_resources),
            ("objects added", &self.added_objects),
            ("objects removed", &self.removed_objects),
            ("objects changed", &self.changed_objects),
        ]
        .into_iter()
        .filter(|(_, keys)| !keys.is_empty())
        .map(|(label, keys)| {
            let names = keys.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
            let rest = if keys.len() > 6 {
                format!(", ... ({} more)", keys.len() - 6)
            } else {
                String::new()
            };
            format!("{label} ({}): {names}{rest}", keys.len())
        })
        .collect::<Vec<_>>();
        if summaries.is_empty() {
            "fingerprint mismatch with identical object inventory".into()
        } else {
            summaries.join("; ")
        }
    }
}

fn compare_baseline(
    expected: &Baseline,
    observed: &ClusterSnapshot,
) -> Result<Option<SnapshotDiff>> {
    if let Some(inventory) = &expected.inventory {
        ensure!(
            inventory.version == observed.inventory.version,
            "Baseline inventory version changed; recreate the owned cluster"
        );
    }
    if expected.fingerprint == observed.fingerprint {
        return Ok(None);
    }
    let inventory = expected.inventory.as_ref().context(
        "Unverifiable legacy baseline has no object inventory; lifecycle normalization or real configuration drift changed its fingerprint. Recreate the owned cluster once; refusing to silently rebaseline",
    )?;
    Ok(Some(SnapshotDiff::between(inventory, &observed.inventory)))
}

pub struct LabEngine {
    root: PathBuf,
    ownership: Ownership,
    image: String,
    docker_config: PathBuf,
}

impl LabCatalog {
    pub fn load_bundled() -> Result<Self> {
        let catalog: Self = serde_json::from_str(include_str!("../content/labs.json"))
            .context("Invalid bundled lab catalog")?;
        ensure!(catalog.version == 1, "Unsupported lab catalog version");
        let mut ids = BTreeSet::new();
        for lab in &catalog.labs {
            validate_lab(lab).with_context(|| format!("Invalid lab {}", lab.id))?;
            ensure!(ids.insert(&lab.id), "Duplicate lab ID: {}", lab.id);
        }
        ensure!(!catalog.labs.is_empty(), "Lab catalog is empty");
        Ok(catalog)
    }
}

impl LabEngine {
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        ensure!(!data_dir.as_os_str().is_empty(), "Data directory is empty");
        fs::create_dir_all(&data_dir).context("Create app data directory")?;
        let root = data_dir
            .canonicalize()
            .context("Resolve app data directory")?;
        secure_dir(&root)?;
        for directory in ["tmp", "sessions", "kubectl-cache", "helm"] {
            let path = root.join(directory);
            fs::create_dir_all(&path)?;
            reject_symlink(&path)?;
            secure_dir(&path)?;
        }
        let marker = root.join("owner.json");
        let cluster = format!("kds-{}", &digest(root.to_string_lossy().as_bytes())[..12]);
        let ownership: Ownership = if marker.exists() {
            reject_symlink(&marker)?;
            let existing: Ownership = read_json(&marker)?;
            ensure!(
                existing.version == 1
                    && existing.root == root
                    && existing.cluster == cluster
                    && is_hex(&existing.owner, 32),
                "Invalid ownership marker {}; refusing to adopt cluster",
                marker.display()
            );
            existing
        } else {
            let owner = digest(
                format!(
                    "{}:{}:{}",
                    root.display(),
                    std::process::id(),
                    SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
                )
                .as_bytes(),
            )[..32]
                .to_owned();
            let ownership = Ownership {
                version: 1,
                owner,
                cluster,
                root: root.clone(),
            };
            let mut file = private_create_new(&marker)?;
            file.write_all(&serde_json::to_vec_pretty(&ownership)?)?;
            file.sync_all()?;
            ownership
        };
        let image = std::env::var("KDS_NODE_IMAGE").unwrap_or_else(|_| NODE_IMAGE.to_owned());
        validate_image(&image)?;
        let docker_config = prepare_docker_config(
            &root,
            std::env::var_os("KDS_DOCKER_CONFIG").map(PathBuf::from),
        )?;
        Ok(Self {
            root,
            ownership,
            image,
            docker_config,
        })
    }

    pub fn create(&self) -> Result<String> {
        let _lock = self.lock()?;
        self.create_inner()
    }

    pub fn status(&self) -> Result<String> {
        self.require_linux()?;
        let _lock = self.lock()?;
        if !self.cluster_exists()? {
            return Ok(format!("Cluster {} is not created", self.ownership.cluster));
        }
        self.verify_cluster_owner()?;
        match self.reuse_health() {
            Ok(()) => Ok(format!(
                "Cluster {} healthy: owned context {}, Calico NetworkPolicy, default storage, Traefik",
                self.ownership.cluster,
                self.context()
            )),
            Err(error) => match self.ensure_no_sessions_for_recreation() {
                Ok(()) => Ok(format!(
                    "Cluster {} requires recreation: {error:#}. Starting a lab will recreate only this owned cluster.",
                    self.ownership.cluster
                )),
                Err(protection) => Ok(format!(
                    "Cluster {} requires recovery: {error:#}. {protection:#}",
                    self.ownership.cluster
                )),
            },
        }
    }

    pub fn destroy(&self) -> Result<String> {
        let _lock = self.lock()?;
        self.destroy_inner()?;
        Ok(format!("Owned cluster {} deleted", self.ownership.cluster))
    }

    pub fn start(&self, lab: &Lab) -> Result<LabSession> {
        let _lock = self.lock()?;
        self.start_inner(lab)
    }

    pub fn start_training(&self, lab: &Lab) -> Result<LabSession> {
        let _lock = self.lock()?;
        if let Some(current) = self.current_optional()? {
            bail!(
                "Lab {} is already active in {}; stop/reset the current lab before starting another training lab",
                current.lab_id, current.namespace
            );
        }
        self.start_inner(lab)
    }

    pub fn current(&self) -> Result<LabSession> {
        let session: LabSession = read_json(&self.root.join("session.json"))
            .context("No active lab; start a lab first")?;
        self.verify_saved_session(&session)?;
        Ok(session)
    }

    pub fn current_optional(&self) -> Result<Option<LabSession>> {
        match fs::symlink_metadata(self.root.join("session.json")) {
            Ok(_) => self.current().map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("Inspect current session"),
        }
    }

    pub fn activate(&self, session: &LabSession) -> Result<()> {
        let _lock = self.lock()?;
        self.verify_session_owner(session)?;
        self.kubectl(
            None,
            &[
                "config",
                "set-context",
                &self.context(),
                &format!("--namespace={}", session.namespace),
            ],
            None,
            QUICK,
        )?;
        write_json(&self.root.join("session.json"), session)
    }

    pub fn check(&self, lab: &Lab, session: &LabSession) -> Result<GradeReport> {
        let _lock = self.lock()?;
        validate_lab(lab)?;
        self.verify_session(lab, session)?;
        let rendered: Lab =
            serde_json::from_value(substitute_json(serde_json::to_value(lab)?, session)?)?;
        let lab = &rendered;
        let mut checks = Vec::new();
        for check in &lab.checks {
            let result = match check {
                Check::Resource {
                    description,
                    resource,
                    name,
                    assertions,
                } => {
                    let output = self.kubectl(
                        Some(&session.namespace),
                        &["get", resource, name, "--ignore-not-found", "-o", "json"],
                        None,
                        QUICK,
                    )?;
                    if output.trim().is_empty() {
                        CheckResult {
                            description: description.clone(),
                            passed: false,
                            detail: format!("{resource}/{name} does not exist"),
                        }
                    } else {
                        let object: Value = serde_json::from_str(&output)?;
                        let mut failures = Vec::new();
                        for assertion in assertions {
                            if !evaluate_assertion(&object, assertion)? {
                                failures.push(format!(
                                    "{} {} {} (observed {})",
                                    assertion.path,
                                    assertion.op,
                                    assertion.value,
                                    Value::Array(
                                        select_pointer(&object, &assertion.path)?
                                            .into_iter()
                                            .cloned()
                                            .collect()
                                    )
                                ));
                            }
                        }
                        CheckResult {
                            description: description.clone(),
                            passed: failures.is_empty(),
                            detail: if failures.is_empty() {
                                format!("{resource}/{name}: all assertions passed")
                            } else {
                                failures.join("; ")
                            },
                        }
                    }
                }
                Check::Http {
                    description,
                    service,
                    port,
                    path,
                    host,
                    status,
                } => {
                    let mut command = vec![
                        "curl".to_owned(),
                        "--silent".into(),
                        "--show-error".into(),
                        "--noproxy".into(),
                        "*".into(),
                        "--connect-timeout".into(),
                        "4".into(),
                        "--max-time".into(),
                        "12".into(),
                        "--output".into(),
                        "/dev/null".into(),
                        "--write-out".into(),
                        "%{http_code}".into(),
                    ];
                    if let Some(host) = host {
                        command.extend(["--header".into(), format!("Host: {host}")]);
                    }
                    command.extend(["--url".into(), format!("http://{service}:{port}{path}")]);
                    let outcome = self.exec_for_check(&session.namespace, "kds-probe", &command)?;
                    grade_http_probe(description, *status, outcome)
                }
                Check::Exec {
                    description,
                    pod,
                    command,
                    success,
                    contains,
                } => {
                    let command = command
                        .iter()
                        .map(|arg| substitute(arg, session))
                        .collect::<Result<Vec<_>>>()?;
                    let outcome = self.exec_for_check(&session.namespace, pod, &command)?;
                    grade_exec_probe(description, *success, contains.as_deref(), outcome)
                }
            };
            checks.push(result);
        }
        Ok(GradeReport {
            passed: checks.iter().all(|check| check.passed),
            checks,
        })
    }

    pub fn reset(&self, lab: &Lab) -> Result<LabSession> {
        let _lock = self.lock()?;
        validate_lab(lab)?;
        if self.cluster_exists()? {
            self.verify_container_ownership(false)?;
            if let Err(error) = self
                .verify_cluster_owner()
                .and_then(|_| self.reuse_health())
            {
                self.ensure_no_sessions_for_recreation().with_context(|| {
                    format!("Owned cluster baseline verification failed during reset: {error:#}")
                })?;
                eprintln!("Recreating owned lab cluster during reset: {error:#}");
                self.destroy_inner()?;
                self.create_inner()?;
            }
        }
        if self.root.join("session.json").exists() {
            let session = self.current()?;
            if session.lab_id == lab.id {
                self.stop_inner(&session)?;
            }
        }
        self.start_inner(lab)
    }

    pub fn stop(&self, session: &LabSession) -> Result<()> {
        let _lock = self.lock()?;
        self.stop_inner(session)
    }

    pub fn apply_reference(&self, lab: &Lab, session: &LabSession) -> Result<()> {
        let _lock = self.lock()?;
        validate_lab(lab)?;
        self.verify_session(lab, session)?;
        if !lab.solution.trim().is_empty() {
            self.apply_fixture(&substitute(&lab.solution, session)?, &session.namespace)?;
        }
        for command in &lab.solution_commands {
            let command = command
                .iter()
                .map(|arg| substitute(arg, session))
                .collect::<Result<Vec<_>>>()?;
            validate_reference_command(&command)?;
            let (program, args) = command.split_first().context("Empty reference command")?;
            if program == "docker" {
                ensure!(
                    args[2] == format!("kds-{}:v1", session.namespace),
                    "Build image tag must belong to this session"
                );
                let context = validate_build_context(&session.workspace, &args[3])?;
                let build_args = vec![
                    "build".into(),
                    "--platform".into(),
                    self.daemon_platform()?.into(),
                    "--tag".into(),
                    args[2].clone(),
                    path_string(&context)?,
                ];
                self.run("docker", &build_args, None, Some(&session.workspace), LONG)?
                    .checked("Build session-owned lab image")?;
                continue;
            }
            if program == "kind" {
                ensure!(
                    args[2] == format!("kds-{}:v1", session.namespace),
                    "Loaded image must belong to this session"
                );
                self.load_image_inner(&args[2], session)?;
                continue;
            }
            self.validate_reference_scope(program, args, session)?;
            let mut scoped = Vec::new();
            if program == "kubectl" {
                scoped.extend(self.kube_args(Some(&session.namespace)));
            } else {
                scoped.extend([
                    "--kubeconfig".into(),
                    path_string(&self.kubeconfig())?,
                    "--kube-context".into(),
                    self.context(),
                    "--namespace".into(),
                    session.namespace.clone(),
                ]);
            }
            scoped.extend(args.iter().cloned());
            self.run(program, &scoped, None, Some(&session.workspace), LONG)?
                .checked(program)?;
        }
        Ok(())
    }

    pub fn load_image(&self, image: &str) -> Result<()> {
        let _lock = self.lock()?;
        let session = self.current()?;
        ensure!(
            image == format!("kds-{}:v1", session.namespace),
            "Image must be exactly kds-{}:v1 for the current owned namespace",
            session.namespace
        );
        self.load_image_inner(image, &session)
    }

    fn load_image_inner(&self, image: &str, session: &LabSession) -> Result<()> {
        let namespace = app_image_namespace(image)?;
        ensure!(
            session.namespace == namespace,
            "Image/session namespace mismatch"
        );
        self.verify_session_owner(session)?;
        let platform = self.daemon_platform()?;
        load_image_archive(
            &self.root.join("tmp"),
            &self.ownership.cluster,
            image,
            platform,
            |program, args| {
                self.run(program, args, None, None, LONG)?
                    .checked(&format!("Load locally built image {image}: {program}"))?;
                Ok(())
            },
        )
    }

    pub fn terminal_env(&self, session: &LabSession) -> Result<Vec<(String, String)>> {
        let _lock = self.lock()?;
        self.verify_session_owner(session)?;
        let mut config: Value = serde_json::from_str(&self.kubectl(
            None,
            &["config", "view", "--raw", "-o", "json"],
            None,
            QUICK,
        )?)?;
        validate_kubeconfig(&config, &self.context())?;
        config["contexts"][0]["context"]["namespace"] = json!(session.namespace);
        let kubeconfig = self
            .root
            .join("sessions")
            .join(format!("{}.kubeconfig", session.namespace));
        private_write(&kubeconfig, &serde_json::to_vec_pretty(&config)?)?;
        Ok(vec![
            ("KUBECONFIG".into(), path_string(&kubeconfig)?),
            ("DOCKER_CONFIG".into(), path_string(&self.docker_config)?),
            ("KDS_CONTEXT".into(), self.context()),
            ("KDS_NAMESPACE".into(), session.namespace.clone()),
            ("KDS_WORKSPACE".into(), path_string(&session.workspace)?),
            ("KDS_DATA_DIR".into(), path_string(&self.root)?),
            ("KDS_LAB_ID".into(), session.lab_id.clone()),
            ("HELM_KUBECONTEXT".into(), self.context()),
            ("HELM_NAMESPACE".into(), session.namespace.clone()),
            (
                "HELM_CACHE_HOME".into(),
                path_string(&self.root.join("helm/cache"))?,
            ),
            (
                "HELM_CONFIG_HOME".into(),
                path_string(&self.root.join("helm/config"))?,
            ),
            (
                "HELM_DATA_HOME".into(),
                path_string(&self.root.join("helm/data"))?,
            ),
            ("HELM_KUBEAPISERVER".into(), String::new()),
            ("HELM_KUBETOKEN".into(), String::new()),
            ("HELM_KUBEASUSER".into(), String::new()),
            ("HELM_KUBEASGROUPS".into(), String::new()),
            ("HELM_KUBECAFILE".into(), String::new()),
            ("HELM_KUBEINSECURE_SKIP_TLS_VERIFY".into(), "false".into()),
            ("HELM_KUBETLS_SERVER_NAME".into(), String::new()),
        ])
    }

    fn ensure_no_sessions_for_recreation(&self) -> Result<()> {
        let mut records = BTreeSet::new();
        match fs::symlink_metadata(self.root.join("session.json")) {
            Ok(_) => {
                records.insert("session.json".to_owned());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Inspect current session before recreation"),
        }
        let sessions = self.root.join("sessions");
        reject_symlink(&sessions)?;
        // Even corrupt records, orphaned kubeconfigs, or an absent current pointer must block data loss.
        for entry in
            fs::read_dir(sessions).context("Inspect recorded sessions before recreation")?
        {
            let entry = entry?;
            records.insert(format!("sessions: {}", entry.file_name().to_string_lossy()));
        }
        ensure!(
            records.is_empty(),
            "Refusing automatic cluster recreation while recorded active sessions exist ({}: {}); existing lab tasks and records were preserved. Stop the recorded labs first, or explicitly run `kds cluster destroy` to discard them",
            records.len(),
            records.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
        );
        Ok(())
    }

    fn create_inner(&self) -> Result<String> {
        self.require_linux()?;
        if self.cluster_exists()? {
            self.verify_container_ownership(false)?;
            if self.root.join("baseline.json").exists() {
                let baseline: Baseline = read_json(&self.root.join("baseline.json"))?;
                if baseline.blueprint == self.blueprint_id() {
                    self.verify_cluster_owner().and_then(|_| self.reuse_health()).context(
                        "Existing owned cluster is not at baseline; run `kds cluster destroy`, then `kds cluster create`",
                    )?;
                    return Ok(format!(
                        "Reusing healthy cluster {}",
                        self.ownership.cluster
                    ));
                }
                eprintln!(
                    "Cluster capability profile changed; owned cluster {} requires recreation",
                    self.ownership.cluster
                );
            } else {
                eprintln!(
                    "Previously interrupted owned cluster {} requires recreation",
                    self.ownership.cluster
                );
            }
            self.ensure_no_sessions_for_recreation()?;
            self.destroy_inner().context(
                "Could not clean up interrupted owned creation; run `kds cluster destroy`, then `kds cluster create`",
            )?;
        }
        self.ensure_no_sessions_for_recreation()?;
        self.run("kind", &["version".into()], None, None, QUICK)?
            .checked("kind version")?;
        let cgroup = self
            .run(
                "docker",
                &[
                    "info".into(),
                    "--format".into(),
                    "{{.CgroupVersion}}".into(),
                ],
                None,
                None,
                QUICK,
            )?
            .checked("Docker daemon health")?;
        ensure!(
            cgroup.trim() == "2",
            "Docker cgroup v2 is required (observed {cgroup:?}); enable it in WSL/Docker"
        );
        let platform = self.daemon_platform()?;
        let cache = self.cache_blueprint()?;
        // Never allow kind to read or update ~/.kube/config, including on failure.
        self.run(
            "kind",
            &[
                "create".into(),
                "cluster".into(),
                "--name".into(),
                self.ownership.cluster.clone(),
                "--image".into(),
                self.image.clone(),
                "--config".into(),
                path_string(&cache.join("kind.yaml"))?,
                "--kubeconfig".into(),
                path_string(&self.kubeconfig())?,
                "--wait".into(),
                "0s".into(),
            ],
            None,
            None,
            LONG,
        )?
        .checked("kind create cluster (partial clusters remain owned; destroy and retry)")?;
        secure_file(&self.kubeconfig())?;
        self.verify_cluster_owner()?;
        self.kubectl(
            None,
            &[
                "apply",
                "--server-side",
                "--force-conflicts",
                "-f",
                &path_string(&cache.join("calico.yaml"))?,
            ],
            None,
            LONG,
        )?;
        self.kubectl(
            None,
            &[
                "wait",
                "nodes",
                "--all",
                "--for=condition=Ready",
                "--timeout=300s",
            ],
            None,
            LONG,
        )?;
        self.kubectl(
            None,
            &["apply", "-f", &path_string(&cache.join("storage.yaml"))?],
            None,
            QUICK,
        )?;
        self.kubectl(
            None,
            &["apply", "-f", &path_string(&cache.join("traefik.yaml"))?],
            None,
            QUICK,
        )?;
        for image in IMAGES {
            preload_lab_image(
                &self.root.join("tmp"),
                &self.ownership.cluster,
                image,
                platform,
                |program, args| {
                    self.run(program, args, None, None, LONG)?
                        .checked(&format!("Preload {image}: {program}"))?;
                    Ok(())
                },
            )?;
        }
        self.install_operators(&cache)?;
        self.kubectl(
            None,
            &[
                "config",
                "set-context",
                &self.context(),
                "--namespace=default",
            ],
            None,
            QUICK,
        )?;
        self.baseline_health()?;
        self.verify_network_policy()?;
        self.verify_certificate_operator()?;
        let snapshot = self.fingerprint()?;
        let baseline = Baseline {
            blueprint: self.blueprint_id(),
            fingerprint: snapshot.fingerprint,
            inventory: Some(snapshot.inventory),
        };
        write_json(&self.root.join("baseline.json"), &baseline)?;
        Ok(format!(
            "Created {} using {}: Calico policy enforcement, storage, Traefik, cert-manager issuance and Metrics API verified; kubeconfig {}",
            self.ownership.cluster, self.image, self.kubeconfig().display()
        ))
    }

    fn destroy_inner(&self) -> Result<()> {
        self.require_linux()?;
        if self.cluster_exists()? {
            self.verify_container_ownership(false)?;
            self.run(
                "kind",
                &[
                    "delete".into(),
                    "cluster".into(),
                    "--name".into(),
                    self.ownership.cluster.clone(),
                    "--kubeconfig".into(),
                    path_string(&self.kubeconfig())?,
                ],
                None,
                None,
                LONG,
            )?
            .checked("kind delete owned cluster")?;
            ensure!(
                !self.cluster_exists()?,
                "kind returned success but the owned cluster still exists"
            );
        }
        for name in ["kubeconfig", "baseline.json", "session.json"] {
            remove_file_if_exists(&self.root.join(name))?;
        }
        let sessions = self.root.join("sessions");
        reject_symlink(&sessions)?;
        for entry in fs::read_dir(sessions)? {
            let entry = entry?;
            ensure!(
                entry.file_type()?.is_file(),
                "Unexpected entry in saved sessions"
            );
            remove_file_if_exists(&entry.path())?;
        }
        Ok(())
    }

    fn start_inner(&self, lab: &Lab) -> Result<LabSession> {
        validate_lab(lab)?;
        self.require_linux()?;
        if self.cluster_exists()? {
            self.verify_container_ownership(false)?;
            if let Err(error) = self
                .verify_cluster_owner()
                .and_then(|_| self.reuse_health())
            {
                self.ensure_no_sessions_for_recreation().with_context(|| {
                    format!("Owned cluster baseline verification failed: {error:#}")
                })?;
                eprintln!("Recreating owned lab cluster: {error:#}");
                self.destroy_inner()
                    .context("Safely remove non-baseline owned cluster")?;
                self.create_inner()?;
            }
        } else {
            self.create_inner()?;
        }
        let nonce = digest(
            format!(
                "{}:{}:{}",
                self.ownership.owner,
                lab.id,
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
            )
            .as_bytes(),
        );
        let namespace = format!("kds-{}-{}", lab.id, &nonce[..8]);
        let workspaces = self.root.join("workspaces");
        fs::create_dir_all(&workspaces)?;
        reject_symlink(&workspaces)?;
        secure_dir(&workspaces)?;
        let workspace = workspaces.join(&namespace);
        fs::create_dir(&workspace).context("Create fresh lab workspace")?;
        secure_dir(&workspace)?;
        let mut session = LabSession {
            lab_id: lab.id.clone(),
            namespace,
            workspace,
            started_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        };
        for (name, contents) in &lab.assets {
            let path = session.workspace.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
                ensure_no_symlinks(&session.workspace, parent)?;
            }
            private_write(&path, substitute(contents, &session)?.as_bytes())?;
        }
        let namespace_object = json!({
            "apiVersion":"v1","kind":"Namespace",
            "metadata":{
                "name":session.namespace,
                "labels":{OWNER_LABEL:self.ownership.owner, LAB_LABEL:lab.id}
            }
        });
        self.kubectl(
            None,
            &["create", "-f", "-"],
            Some(&serde_json::to_vec(&namespace_object)?),
            QUICK,
        )?;
        write_json(&self.session_path(&session), &session)?;
        write_json(&self.root.join("session.json"), &session)?;
        let setup = if lab.setup.trim().is_empty() {
            json!({
                "apiVersion":"v1","kind":"Pod","metadata":{"name":"kds-probe","labels":{"app":"kds-probe"}},
                "spec":{"containers":[{"name":"probe","image":IMAGES[2],"command":["sh","-c","sleep 86400"]}]}
            }).to_string()
        } else {
            substitute(&lab.setup, &session)?
        };
        self.apply_fixture(&setup, &session.namespace)
            .context("Lab setup failed; the owned session is retained for inspection/reset")?;
        let probe: Value = serde_json::from_str(&self.kubectl(
            Some(&session.namespace),
            &["get", "pod", "kds-probe", "-o", "json"],
            None,
            QUICK,
        )?)
        .context("Setup must create Pod kds-probe")?;
        ensure!(
            probe
                .pointer("/metadata/labels/app")
                .and_then(Value::as_str)
                == Some("kds-probe"),
            "Setup Pod kds-probe must have label app=kds-probe"
        );
        self.kubectl(
            Some(&session.namespace),
            &[
                "wait",
                "pod/kds-probe",
                "--for=condition=Ready",
                "--timeout=120s",
            ],
            None,
            LONG,
        )?;
        self.kubectl(
            None,
            &[
                "config",
                "set-context",
                &self.context(),
                &format!("--namespace={}", session.namespace),
            ],
            None,
            QUICK,
        )?;
        self.complete_session_setup(&mut session)?;
        Ok(session)
    }

    fn complete_session_setup(&self, session: &mut LabSession) -> Result<()> {
        let mut ready = session.clone();
        ready.started_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        write_json(&self.session_path(session), &ready)?;
        if let Err(error) = write_json(&self.root.join("session.json"), &ready) {
            write_json(&self.session_path(session), session)
                .context("Failed to restore session registry after active-session save failed")?;
            return Err(error).context("Persist ready session timestamp");
        }
        *session = ready;
        Ok(())
    }

    fn stop_inner(&self, session: &LabSession) -> Result<()> {
        self.verify_saved_session(session)?;
        self.verify_cluster_owner()?;
        self.delete_owned_namespace(&session.namespace, &session.lab_id)?;
        if self.root.join("session.json").exists() {
            let current = self.current()?;
            if current.namespace == session.namespace {
                remove_file_if_exists(&self.root.join("session.json"))?;
                self.kubectl(
                    None,
                    &[
                        "config",
                        "set-context",
                        &self.context(),
                        "--namespace=default",
                    ],
                    None,
                    QUICK,
                )?;
            }
        }
        remove_file_if_exists(&self.session_path(session))?;
        remove_file_if_exists(
            &self
                .root
                .join("sessions")
                .join(format!("{}.kubeconfig", session.namespace)),
        )?;
        Ok(())
    }

    fn validate_session(&self, session: &LabSession) -> Result<()> {
        validate_id(&session.lab_id)?;
        let prefix = format!("kds-{}-", session.lab_id);
        ensure!(
            session
                .namespace
                .strip_prefix(&prefix)
                .is_some_and(|suffix| is_hex(suffix, 8)),
            "Invalid session namespace"
        );
        ensure!(
            session.workspace == self.root.join("workspaces").join(&session.namespace),
            "Session workspace is outside its app-owned path"
        );
        ensure_no_symlinks(&self.root, &session.workspace)?;
        Ok(())
    }

    fn verify_session_owner(&self, session: &LabSession) -> Result<()> {
        self.verify_saved_session(session)?;
        self.verify_cluster_owner()?;
        self.namespace_owner(&session.namespace, &session.lab_id)?;
        Ok(())
    }

    fn verify_session(&self, lab: &Lab, session: &LabSession) -> Result<()> {
        ensure!(lab.id == session.lab_id, "Lab/session mismatch");
        self.verify_session_owner(session)?;
        Ok(())
    }

    fn session_path(&self, session: &LabSession) -> PathBuf {
        self.root
            .join("sessions")
            .join(format!("{}.json", session.namespace))
    }

    fn verify_saved_session(&self, session: &LabSession) -> Result<()> {
        self.validate_session(session)?;
        let saved: LabSession = read_json(&self.session_path(session))
            .context("Session is not registered to this app data directory")?;
        ensure!(
            saved.lab_id == session.lab_id
                && saved.namespace == session.namespace
                && saved.workspace == session.workspace
                && saved.started_at == session.started_at,
            "Session differs from its app-owned record"
        );
        Ok(())
    }

    fn namespace_owner(&self, namespace: &str, lab_id: &str) -> Result<()> {
        ensure!(
            self.owned_namespace_exists(namespace, lab_id)?,
            "Lab namespace {namespace} no longer exists"
        );
        Ok(())
    }

    fn owned_namespace_exists(&self, namespace: &str, lab_id: &str) -> Result<bool> {
        let output = self.kubectl(
            None,
            &[
                "get",
                "namespace",
                namespace,
                "--ignore-not-found",
                "-o",
                "json",
            ],
            None,
            QUICK,
        )?;
        if output.trim().is_empty() {
            return Ok(false);
        }
        let namespace: Value = serde_json::from_str(&output)?;
        verify_namespace_labels(&namespace, &self.ownership.owner, lab_id)?;
        Ok(true)
    }

    fn delete_owned_namespace(&self, namespace: &str, lab_id: &str) -> Result<()> {
        // Never interpret a prefix or the local session file alone as proof of ownership.
        if !self.owned_namespace_exists(namespace, lab_id)? {
            return Ok(());
        }
        self.kubectl(
            None,
            &[
                "delete",
                "namespace",
                namespace,
                "--wait=true",
                "--timeout=120s",
            ],
            None,
            LONG,
        )
        .context("Delete verified lab namespace (finalizers may require cluster recreation)")?;
        for attempt in 0..30 {
            let volumes: Value = serde_json::from_str(&self.kubectl(
                None,
                &["get", "persistentvolumes", "-o", "json"],
                None,
                QUICK,
            )?)?;
            if !items(&volumes)?.iter().any(|volume| {
                volume
                    .pointer("/spec/claimRef/namespace")
                    .and_then(Value::as_str)
                    == Some(namespace)
            }) {
                return Ok(());
            }
            if attempt < 29 {
                thread::sleep(Duration::from_secs(2));
            }
        }
        bail!("Persistent volumes from {namespace} have not been reclaimed; recreate the owned cluster")
    }

    fn apply_fixture(&self, manifest: &str, namespace: &str) -> Result<()> {
        ensure!(!manifest.trim().is_empty(), "Fixture manifest is empty");
        let parsed = self
            .kubectl(
                Some(namespace),
                &[
                    "create",
                    "--dry-run=client",
                    "--validate=false",
                    "-f",
                    "-",
                    "-o",
                    "json",
                ],
                Some(manifest.as_bytes()),
                QUICK,
            )
            .context("Parse lab fixture without applying it")?;
        let mut objects = parse_fixture_output(&parsed)?;
        validate_fixture(&mut objects, namespace)?;
        self.kubectl(
            Some(namespace),
            &[
                "apply",
                "--server-side",
                "--force-conflicts",
                "--field-manager=kds-lab",
                "-f",
                "-",
            ],
            Some(&serde_json::to_vec(&objects)?),
            LONG,
        )?;
        Ok(())
    }

    fn validate_reference_scope(
        &self,
        program: &str,
        args: &[String],
        session: &LabSession,
    ) -> Result<()> {
        if program == "kubectl" {
            if matches!(
                args[0].as_str(),
                "apply" | "create" | "replace" | "run" | "expose"
            ) {
                let mut preview = self.kube_args(Some(&session.namespace));
                preview.extend(args.iter().cloned());
                preview.extend([
                    "--dry-run=client".into(),
                    "--validate=false".into(),
                    "-o=json".into(),
                ]);
                let output = self
                    .run("kubectl", &preview, None, Some(&session.workspace), LONG)?
                    .checked("Validate namespace scope of reference command")?;
                let mut object = parse_fixture_output(&output)?;
                validate_fixture(&mut object, &session.namespace)?;
            } else {
                ensure!(
                    !args.iter().any(|arg| matches!(
                        arg.as_str(),
                        "-f" | "--filename" | "-k" | "--kustomize"
                    ) || arg.starts_with("--filename=")
                        || arg.starts_with("--kustomize=")),
                    "This reference operation must name a namespace-scoped resource, not a file"
                );
                let index = if matches!(args[0].as_str(), "set" | "rollout") {
                    2
                } else {
                    1
                };
                let target = args
                    .get(index)
                    .context("Reference command must name its resource")?;
                validate_resource_name(target.split('/').next().unwrap_or_default())?;
            }
        } else {
            ensure!(args[0] != "uninstall", "Reference uninstall is not supported; it may delete unverified cluster-scoped release resources");
            let mut preview = vec![
                "--kubeconfig".into(),
                path_string(&self.kubeconfig())?,
                "--kube-context".into(),
                self.context(),
                "--namespace".into(),
                session.namespace.clone(),
                "template".into(),
            ];
            let mut index = 1;
            while index < args.len() {
                let arg = &args[index];
                if matches!(
                    arg.as_str(),
                    "--install" | "--wait" | "--wait-for-jobs" | "--atomic" | "--cleanup-on-fail"
                ) {
                    index += 1;
                } else if arg == "--timeout" {
                    ensure!(index + 1 < args.len(), "Missing Helm timeout");
                    index += 2;
                } else if arg.starts_with("--timeout=") || arg.starts_with("--wait=") {
                    index += 1;
                } else {
                    preview.push(arg.clone());
                    index += 1;
                }
            }
            let output = self
                .run("helm", &preview, None, Some(&session.workspace), LONG)?
                .checked("Render reference chart for namespace-scope validation")?;
            let parsed = self.kubectl(
                Some(&session.namespace),
                &[
                    "create",
                    "--dry-run=client",
                    "--validate=false",
                    "-f",
                    "-",
                    "-o",
                    "json",
                ],
                Some(output.as_bytes()),
                QUICK,
            )?;
            let mut object = parse_fixture_output(&parsed)?;
            validate_fixture(&mut object, &session.namespace)?;
        }
        Ok(())
    }

    fn cluster_exists(&self) -> Result<bool> {
        self.require_linux()?;
        let output = self
            .run(
                "docker",
                &[
                    "ps".into(),
                    "-a".into(),
                    "--filter".into(),
                    format!("label=io.x-k8s.kind.cluster={}", self.ownership.cluster),
                    "--format".into(),
                    "{{.Names}}".into(),
                ],
                None,
                None,
                QUICK,
            )?
            .checked("Inspect only this app's kind containers")?;
        Ok(!output.trim().is_empty())
    }

    fn verify_cluster_owner(&self) -> Result<()> {
        self.verify_container_ownership(true)
    }

    fn verify_container_ownership(&self, check_api: bool) -> Result<()> {
        self.require_linux()?;
        let on_disk: Ownership = read_json(&self.root.join("owner.json"))?;
        ensure!(
            on_disk.owner == self.ownership.owner
                && on_disk.cluster == self.ownership.cluster
                && on_disk.root == self.root
                && on_disk.version == 1,
            "Ownership marker changed; refusing cluster access"
        );
        let nodes = self
            .run(
                "docker",
                &[
                    "ps".into(),
                    "-a".into(),
                    "--filter".into(),
                    format!("label=io.x-k8s.kind.cluster={}", self.ownership.cluster),
                    "--format".into(),
                    "{{.Names}}".into(),
                ],
                None,
                None,
                QUICK,
            )?
            .checked("List only this app-owned kind cluster's containers")?;
        let names = nodes
            .lines()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        ensure!(!names.is_empty(), "Owned kind containers are missing");
        if check_api {
            ensure!(
                names.contains(&self.control_plane().as_str()),
                "Owned kind control-plane container is missing"
            );
        }
        let mut api_port = None;
        for node in names {
            let inspected = self
                .run(
                    "docker",
                    &["container".into(), "inspect".into(), node.into()],
                    None,
                    None,
                    QUICK,
                )?
                .checked("Verify kind container ownership")?;
            let data: Value = serde_json::from_str(&inspected)?;
            let object = data
                .as_array()
                .and_then(|values| values.first())
                .context("Docker returned empty inspection")?;
            ensure!(
                object
                    .pointer("/Config/Labels/io.x-k8s.kind.cluster")
                    .and_then(Value::as_str)
                    == Some(&self.ownership.cluster),
                "Container is not part of the owned kind cluster"
            );
            let expected_path = path_string(&self.root.join("owner.json"))?;
            let matching = object
                .get("Mounts")
                .and_then(Value::as_array)
                .is_some_and(|mounts| {
                    mounts.iter().any(|mount| {
                        mount.get("Destination").and_then(Value::as_str) == Some(OWNER_MOUNT)
                            && mount.get("Source").and_then(Value::as_str) == Some(&expected_path)
                            && mount.get("RW").and_then(Value::as_bool) == Some(false)
                    })
                });
            ensure!(matching, "Container {node} lacks the exact read-only app ownership mount; refusing access/deletion");
            if check_api && node == self.control_plane() {
                let bindings = object
                    .pointer("/NetworkSettings/Ports/6443~1tcp")
                    .and_then(Value::as_array)
                    .context("Owned API port mapping is missing")?;
                ensure!(
                    bindings.len() == 1 && bindings[0]["HostIp"] == "127.0.0.1",
                    "Owned API must be bound only to loopback"
                );
                api_port = Some(
                    bindings[0]["HostPort"]
                        .as_str()
                        .context("Owned API port is missing")?
                        .to_owned(),
                );
            }
        }
        // Config inspection is local-only and explicitly names our file; never current-context discovery.
        if self.kubeconfig().exists() {
            reject_symlink(&self.kubeconfig())?;
        }
        if check_api && self.kubeconfig().exists() {
            let config: Value = serde_json::from_str(&self.kubectl(
                None,
                &["config", "view", "--raw", "-o", "json"],
                None,
                QUICK,
            )?)?;
            validate_kubeconfig(&config, &self.context())?;
            ensure!(
                config["clusters"][0]["cluster"]["server"]
                    == format!(
                        "https://127.0.0.1:{}",
                        api_port.context("Owned API port is missing")?
                    ),
                "Kubeconfig endpoint does not match the owned Docker control-plane port"
            );
        }
        Ok(())
    }

    fn daemon_platform(&self) -> Result<&'static str> {
        let output = self
            .run(
                "docker",
                &[
                    "version".into(),
                    "--format".into(),
                    "{{.Server.Os}}/{{.Server.Arch}}".into(),
                ],
                None,
                None,
                QUICK,
            )?
            .checked("Detect Docker daemon platform")?;
        native_docker_platform(&output)
    }

    fn install_operators(&self, cache: &Path) -> Result<()> {
        self.verify_cluster_owner()?;
        self.run(
            "helm",
            &[
                "--kubeconfig".into(),
                path_string(&self.kubeconfig())?,
                "--kube-context".into(),
                self.context(),
                "--namespace".into(),
                "cert-manager".into(),
                "upgrade".into(),
                "--install".into(),
                "cert-manager".into(),
                path_string(&cache.join("cert-manager.tgz"))?,
                "--create-namespace".into(),
                "--values".into(),
                path_string(&cache.join("cert-manager-values.yaml"))?,
                "--wait".into(),
                "--wait-for-jobs".into(),
                "--timeout".into(),
                "300s".into(),
            ],
            None,
            None,
            LONG,
        )?
        .checked(&format!(
            "Install pinned cert-manager {CERT_MANAGER_VERSION} with CRDs"
        ))?;
        self.kubectl(
            None,
            &[
                "apply",
                "-f",
                &path_string(&cache.join("metrics-server.yaml"))?,
            ],
            None,
            LONG,
        )?;
        // This testing-only exception is applied exclusively after verifying our disposable kind owner.
        self.kubectl(
            Some("kube-system"),
            &[
                "patch",
                "deployment",
                "metrics-server",
                "--type=json",
                "-p",
                METRICS_SERVER_PATCH,
            ],
            None,
            QUICK,
        )?;
        Ok(())
    }

    fn verify_metrics_api(&self) -> Result<()> {
        self.kubectl(
            None,
            &[
                "wait",
                "apiservice/v1beta1.metrics.k8s.io",
                "--for=condition=Available",
                "--timeout=120s",
            ],
            None,
            LONG,
        )?;
        for attempt in 0..30 {
            let response = self.kubectl(
                None,
                &["get", "--raw=/apis/metrics.k8s.io/v1beta1/nodes"],
                None,
                QUICK,
            )?;
            let metrics: Value = serde_json::from_str(&response)?;
            let expected = [
                self.control_plane(),
                format!("{}-worker", self.ownership.cluster),
            ];
            let complete = expected.iter().all(|name| {
                items(&metrics).is_ok_and(|nodes| {
                    nodes.iter().any(|node| {
                        node.pointer("/metadata/name").and_then(Value::as_str) == Some(name)
                            && node
                                .pointer("/usage/cpu")
                                .and_then(Value::as_str)
                                .is_some_and(|cpu| !cpu.is_empty())
                            && node
                                .pointer("/usage/memory")
                                .and_then(Value::as_str)
                                .is_some_and(|memory| !memory.is_empty())
                    })
                })
            });
            if complete {
                return Ok(());
            }
            if attempt < 29 {
                thread::sleep(Duration::from_secs(2));
            }
        }
        bail!("Metrics API is available but did not return CPU/memory usage for both owned nodes")
    }

    fn verify_certificate_operator(&self) -> Result<()> {
        let namespace = format!("kds-certcheck-{}", &self.ownership.owner[..8]);
        let namespace_object = json!({
            "apiVersion":"v1","kind":"Namespace","metadata":{
                "name":namespace,"labels":{OWNER_LABEL:self.ownership.owner,LAB_LABEL:"certcheck"}
            }
        });
        self.kubectl(
            None,
            &["create", "-f", "-"],
            Some(&serde_json::to_vec(&namespace_object)?),
            QUICK,
        )?;
        let fixture = json!({"apiVersion":"v1","kind":"List","items":[
            {"apiVersion":"cert-manager.io/v1","kind":"Issuer","metadata":{"name":"baseline-selfsigned"},
             "spec":{"selfSigned":{}}},
            {"apiVersion":"cert-manager.io/v1","kind":"Certificate","metadata":{"name":"baseline-tls"},
             "spec":{"secretName":"baseline-tls","dnsNames":["baseline.kds.invalid"],
                "issuerRef":{"name":"baseline-selfsigned","kind":"Issuer","group":"cert-manager.io"}}}
        ]});
        self.apply_fixture(&fixture.to_string(), &namespace)?;
        for resource in [
            "issuers.cert-manager.io/baseline-selfsigned",
            "certificates.cert-manager.io/baseline-tls",
        ] {
            self.kubectl(
                Some(&namespace),
                &["wait", resource, "--for=condition=Ready", "--timeout=120s"],
                None,
                LONG,
            )
            .context("cert-manager failed real self-signed certificate issuance")?;
        }
        let secret: Value = serde_json::from_str(&self.kubectl(
            Some(&namespace),
            &["get", "secret", "baseline-tls", "-o", "json"],
            None,
            QUICK,
        )?)?;
        ensure!(
            secret["type"] == "kubernetes.io/tls"
                && secret
                    .pointer("/data/tls.crt")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty())
                && secret
                    .pointer("/data/tls.key")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty()),
            "cert-manager did not create a populated TLS Secret"
        );
        self.delete_owned_namespace(&namespace, "certcheck")?;
        Ok(())
    }

    fn baseline_health(&self) -> Result<()> {
        let nodes: Value = serde_json::from_str(&self.kubectl(
            None,
            &["get", "nodes", "-o", "json"],
            None,
            QUICK,
        )?)?;
        ensure!(
            items(&nodes)?.len() == 2,
            "Baseline requires exactly two owned nodes"
        );
        for node in items(&nodes)? {
            ensure!(
                node.pointer(&format!("/metadata/labels/{}", pointer_escape(OWNER_LABEL)))
                    .and_then(Value::as_str)
                    == Some(&self.ownership.owner),
                "Node ownership label missing or changed"
            );
            ensure!(
                node.pointer("/spec/unschedulable").and_then(Value::as_bool) != Some(true),
                "Node is cordoned"
            );
            ensure!(
                node.pointer("/status/conditions")
                    .and_then(Value::as_array)
                    .is_some_and(|conditions| {
                        conditions.iter().any(|condition| {
                            condition["type"] == "Ready" && condition["status"] == "True"
                        })
                    }),
                "A cluster node is not Ready"
            );
        }
        for (namespace, workload) in [
            ("kube-system", "daemonset/calico-node"),
            ("kube-system", "deployment/calico-kube-controllers"),
            ("kube-system", "deployment/coredns"),
            ("kube-system", "daemonset/kube-proxy"),
            ("local-path-storage", "deployment/local-path-provisioner"),
            ("kds-system", "deployment/traefik"),
            ("cert-manager", "deployment/cert-manager"),
            ("cert-manager", "deployment/cert-manager-webhook"),
            ("cert-manager", "deployment/cert-manager-cainjector"),
            ("kube-system", "deployment/metrics-server"),
        ] {
            self.kubectl(
                Some(namespace),
                &["rollout", "status", workload, "--timeout=120s"],
                None,
                LONG,
            )
            .with_context(|| format!("Baseline workload {namespace}/{workload} is unhealthy"))?;
        }
        let storage: Value = serde_json::from_str(&self.kubectl(
            None,
            &["get", "storageclasses", "-o", "json"],
            None,
            QUICK,
        )?)?;
        let defaults = items(&storage)?
            .iter()
            .filter(|class| {
                class
                    .pointer("/metadata/annotations/storageclass.kubernetes.io~1is-default-class")
                    .and_then(Value::as_str)
                    == Some("true")
            })
            .collect::<Vec<_>>();
        ensure!(
            defaults.len() == 1
                && defaults[0]["metadata"]["name"] == "standard"
                && defaults[0]["provisioner"] == "rancher.io/local-path",
            "Exactly one default local-path StorageClass is required"
        );
        let ingress: Value = serde_json::from_str(&self.kubectl(
            None,
            &["get", "ingressclass", "traefik", "-o", "json"],
            None,
            QUICK,
        )?)?;
        ensure!(
            ingress["spec"]["controller"] == "traefik.io/ingress-controller",
            "Traefik IngressClass is missing or changed"
        );
        let ready = self.kubectl(None, &["get", "--raw=/readyz"], None, QUICK)?;
        ensure!(
            ready.trim() == "ok",
            "Kubernetes API readiness failed: {ready}"
        );
        self.kubectl(
            None,
            &[
                "wait",
                "crd/issuers.cert-manager.io",
                "crd/certificates.cert-manager.io",
                "--for=condition=Established",
                "--timeout=120s",
            ],
            None,
            LONG,
        )?;
        self.verify_metrics_api()?;
        Ok(())
    }

    fn reuse_health(&self) -> Result<()> {
        let mut baseline: Baseline = read_json(&self.root.join("baseline.json"))
            .context("Cluster provisioning did not finish; no verified baseline")?;
        ensure!(
            baseline.blueprint == self.blueprint_id(),
            "Cluster blueprint or KDS_NODE_IMAGE changed"
        );
        self.baseline_health()?;
        let snapshot = self.fingerprint()?;
        let (reason, differences) = match compare_baseline(&baseline, &snapshot) {
            Ok(None) => {
                if baseline.inventory.is_none() {
                    baseline.inventory = Some(snapshot.inventory);
                    write_json(&self.root.join("baseline.json"), &baseline)?;
                }
                return Ok(());
            }
            Ok(Some(differences)) => (
                format!(
                    "Cluster-wide or infrastructure namespace configuration drifted: {}",
                    differences.summary()
                ),
                Some(differences),
            ),
            Err(error) => (format!("{error:#}"), None),
        };
        // Keep both inventories after automatic owned-cluster recreation, without recording configuration values.
        let diagnostic = self.root.join("baseline-drift.json");
        write_json(
            &diagnostic,
            &json!({
                "expected": baseline,
                "observed": snapshot,
                "differences": differences,
                "reason": reason,
            }),
        )?;
        bail!("{reason}; snapshot diagnostic: {}", diagnostic.display())
    }

    fn fingerprint(&self) -> Result<ClusterSnapshot> {
        let discovery = self.kubectl(
            None,
            &[
                "api-resources",
                "--namespaced=false",
                "--verbs=list",
                "-o",
                "name",
            ],
            None,
            QUICK,
        )?;
        let resources = discovery
            .lines()
            .filter(|name| {
                !name.ends_with(".metrics.k8s.io")
                    && !matches!(
                        *name,
                        "componentstatuses"
                            | "blockaffinities.crd.projectcalico.org"
                            | "ipamblocks.crd.projectcalico.org"
                            | "ipamhandles.crd.projectcalico.org"
                    )
            })
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        ensure!(
            !resources.is_empty(),
            "Cluster-scoped API discovery returned no resources"
        );
        let mut objects = BTreeMap::new();
        let namespaces: Value = serde_json::from_str(&self.kubectl(
            None,
            &[
                "get",
                "namespaces",
                "-l",
                &format!("{OWNER_LABEL}={}", self.ownership.owner),
                "-o",
                "json",
            ],
            None,
            QUICK,
        )?)?;
        let mut owned_namespaces = BTreeSet::new();
        for namespace in items(&namespaces)? {
            let name = namespace
                .pointer("/metadata/name")
                .and_then(Value::as_str)
                .context("Namespace has no name")?;
            let lab_id = namespace
                .pointer(&format!("/metadata/labels/{}", pointer_escape(LAB_LABEL)))
                .and_then(Value::as_str)
                .context("Owned namespace has no lab label")?;
            verify_namespace_labels(namespace, &self.ownership.owner, lab_id)?;
            let registered: LabSession = read_json(
                &self.root.join("sessions").join(format!("{name}.json")),
            )
            .context("Namespace claims app ownership but is not a registered lab session")?;
            self.validate_session(&registered)?;
            ensure!(
                registered.namespace == name && registered.lab_id == lab_id,
                "Namespace/session registry mismatch"
            );
            owned_namespaces.insert(name.to_owned());
        }
        let resource_names = resources.iter().cloned().collect::<Vec<_>>().join(",");
        let list: Value = serde_json::from_str(&self.kubectl(
            None,
            &["get", &resource_names, "-o", "json"],
            None,
            QUICK,
        )?)
        .context("Snapshot all discovered cluster-scoped resources")?;
        for object in items(&list)? {
            if (object["kind"] == "Namespace"
                && object
                    .pointer("/metadata/name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| owned_namespaces.contains(name)))
                || (object["kind"] == "PersistentVolume"
                    && object
                        .pointer("/spec/claimRef/namespace")
                        .and_then(Value::as_str)
                        .is_some_and(|name| owned_namespaces.contains(name)))
            {
                continue;
            }
            insert_snapshot(&mut objects, object)?;
        }
        for namespace in [
            "kube-system",
            "local-path-storage",
            "kds-system",
            "kube-public",
            "default",
            "cert-manager",
        ] {
            let list: Value = serde_json::from_str(&self.kubectl(
                Some(namespace),
                &["get", "deployments,daemonsets,statefulsets,services,configmaps,roles,rolebindings,serviceaccounts,networkpolicies,resourcequotas,limitranges", "-o", "json"],
                None, QUICK,
            )?)?;
            for object in items(&list)? {
                if object["kind"] == "ConfigMap" && object["metadata"]["name"] == "kube-root-ca.crt"
                {
                    continue;
                }
                insert_snapshot(&mut objects, object)?;
            }
        }
        ClusterSnapshot::new(resources, objects)
    }

    fn verify_network_policy(&self) -> Result<()> {
        let namespace = format!("kds-baseline-{}", &self.ownership.owner[..8]);
        let fixture = json!({
            "apiVersion":"v1","kind":"List","items":[
                {"apiVersion":"v1","kind":"Namespace","metadata":{"name":namespace,"labels":{OWNER_LABEL:self.ownership.owner,LAB_LABEL:"baseline"}}},
                {"apiVersion":"v1","kind":"Pod","metadata":{"name":"target","namespace":namespace,"labels":{"app":"target"}},"spec":{"containers":[{"name":"web","image":IMAGES[0],"ports":[{"containerPort":80}]}]}},
                {"apiVersion":"v1","kind":"Pod","metadata":{"name":"kds-probe","namespace":namespace,"labels":{"app":"kds-probe"}},"spec":{"containers":[{"name":"probe","image":IMAGES[2],"command":["sh","-c","sleep 2147483647"]}]}},
                {"apiVersion":"v1","kind":"Service","metadata":{"name":"target","namespace":namespace},"spec":{"selector":{"app":"target"},"ports":[{"port":80,"targetPort":80}]}}
            ]
        });
        self.kubectl(
            None,
            &["apply", "-f", "-"],
            Some(&serde_json::to_vec(&fixture)?),
            LONG,
        )?;
        self.kubectl(
            Some(&namespace),
            &[
                "wait",
                "pods",
                "--all",
                "--for=condition=Ready",
                "--timeout=180s",
            ],
            None,
            LONG,
        )?;
        let curl = vec![
            "curl".into(),
            "--silent".into(),
            "--show-error".into(),
            "--noproxy".into(),
            "*".into(),
            "--connect-timeout".into(),
            "3".into(),
            "--max-time".into(),
            "4".into(),
            "--output".into(),
            "/dev/null".into(),
            "--fail".into(),
            "http://target".into(),
        ];
        let mut allowed = false;
        for _ in 0..15 {
            if self.exec_in_pod(&namespace, "kds-probe", &curl)?.code == 0 {
                allowed = true;
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
        ensure!(
            allowed,
            "Baseline HTTP/DNS probe failed before NetworkPolicy; cluster is not usable"
        );
        let deny = json!({
            "apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
            "metadata":{"name":"deny-target","namespace":namespace},
            "spec":{"podSelector":{"matchLabels":{"app":"target"}},"policyTypes":["Ingress"],"ingress":[]}
        });
        self.kubectl(
            Some(&namespace),
            &["apply", "-f", "-"],
            Some(&serde_json::to_vec(&deny)?),
            QUICK,
        )?;
        let mut denied = false;
        for _ in 0..15 {
            let outcome = self.exec_in_pod(&namespace, "kds-probe", &curl)?;
            if outcome.code == 28 {
                denied = true;
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
        ensure!(denied, "Calico did not enforce an ingress deny NetworkPolicy; refusing a false-positive lab baseline");
        self.kubectl(
            Some(&namespace),
            &["delete", "networkpolicy", "deny-target"],
            None,
            QUICK,
        )?;
        let mut restored = false;
        for _ in 0..15 {
            if self.exec_in_pod(&namespace, "kds-probe", &curl)?.code == 0 {
                restored = true;
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
        ensure!(
            restored,
            "Network connectivity did not recover after removing baseline policy"
        );
        self.delete_owned_namespace(&namespace, "baseline")?;
        Ok(())
    }

    fn exec_for_check(
        &self,
        namespace: &str,
        pod: &str,
        command: &[String],
    ) -> Result<PodCheckOutcome> {
        execute_pod_check(
            pod,
            || {
                let output = self.kubectl(
                    Some(namespace),
                    &["get", "pod", pod, "--ignore-not-found", "-o", "json"],
                    None,
                    QUICK,
                )?;
                if output.trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(
                        serde_json::from_str(&output).context("Parse Pod preflight response")?,
                    ))
                }
            },
            || self.exec_in_pod(namespace, pod, command),
        )
    }

    fn exec_in_pod(&self, namespace: &str, pod: &str, command: &[String]) -> Result<ExecOutcome> {
        ensure!(!command.is_empty(), "Exec command is empty");
        let marker = format!(
            "KDS_EXEC_{}",
            &digest(format!("{}:{:?}", self.ownership.owner, SystemTime::now()).as_bytes())[..20]
        );
        // A successful kubectl plus our sentinel proves the process actually ran.
        // API errors, container startup failures and missing executables cannot pass a negative check.
        let script = format!(
            "set +e; \"$@\"; kds_rc=$?; printf '\\n{marker}:%s\\n' \"$kds_rc\" >&2; exit 0"
        );
        let mut args = self.kube_args(Some(namespace));
        args.extend([
            "exec".into(),
            pod.into(),
            "--".into(),
            "sh".into(),
            "-c".into(),
            script,
            "kds-check".into(),
        ]);
        args.extend(command.iter().cloned());
        let output = self.run("kubectl", &args, None, None, Duration::from_secs(60))?;
        parse_exec_outcome(output, &marker)
    }

    fn blueprint_id(&self) -> String {
        digest(format!("kds-blueprint-2\n{}\n{KIND_TEMPLATE}\n{TRAEFIK}\n{STORAGE}\n{CALICO_URL}\n{CALICO_SHA256}\n{CERT_MANAGER_VERSION}\n{CERT_MANAGER_URL}\n{CERT_MANAGER_SHA256}\n{CERT_MANAGER_VALUES}\n{METRICS_SERVER_URL}\n{METRICS_SERVER_SHA256}\n{METRICS_SERVER_PATCH}", self.image).as_bytes())
    }

    fn cache_blueprint(&self) -> Result<PathBuf> {
        let cache = self.root.join("blueprints").join(self.blueprint_id());
        fs::create_dir_all(&cache)?;
        ensure_no_symlinks(&self.root, &cache)?;
        let kind = KIND_TEMPLATE
            .replace("{{owner}}", &self.ownership.owner)
            .replace(
                "{{owner_path}}",
                &serde_json::to_string(&path_string(&self.root.join("owner.json"))?)?,
            );
        for (name, contents) in [
            ("kind.yaml", kind.as_str()),
            ("traefik.yaml", TRAEFIK),
            ("storage.yaml", STORAGE),
            ("cert-manager-values.yaml", CERT_MANAGER_VALUES),
            ("metrics-server-kind-patch.json", METRICS_SERVER_PATCH),
        ] {
            let path = cache.join(name);
            if path.exists() {
                reject_symlink(&path)?;
                ensure!(
                    fs::read(&path)? == contents.as_bytes(),
                    "Cached blueprint {} was modified; remove it and retry",
                    path.display()
                );
            } else {
                private_write(&path, contents.as_bytes())?;
            }
        }
        let calico = cache.join("calico.yaml");
        if !calico.exists() {
            let download = self
                .run(
                    "curl",
                    &[
                        "--fail".into(),
                        "--silent".into(),
                        "--show-error".into(),
                        "--location".into(),
                        "--proto".into(),
                        "=https".into(),
                        "--tlsv1.2".into(),
                        "--connect-timeout".into(),
                        "15".into(),
                        "--max-time".into(),
                        "120".into(),
                        CALICO_URL.into(),
                    ],
                    None,
                    None,
                    Duration::from_secs(130),
                )?
                .checked(
                    "Download pinned Calico manifest (network access required on first creation)",
                )?;
            ensure!(
                digest(download.as_bytes()) == CALICO_SHA256,
                "Upstream Calico manifest SHA-256 mismatch; refusing to apply it"
            );
            private_write(&calico, download.as_bytes())?;
        }
        reject_symlink(&calico)?;
        ensure!(
            digest(&fs::read(&calico)?) == CALICO_SHA256,
            "Cached Calico manifest SHA-256 mismatch"
        );
        self.cache_verified_artifact(
            &cache.join("cert-manager.tgz"),
            CERT_MANAGER_URL,
            CERT_MANAGER_SHA256,
        )?;
        self.cache_verified_artifact(
            &cache.join("metrics-server.yaml"),
            METRICS_SERVER_URL,
            METRICS_SERVER_SHA256,
        )?;
        Ok(cache)
    }

    fn cache_verified_artifact(&self, path: &Path, url: &str, expected: &str) -> Result<()> {
        if !path.exists() {
            let parent = path.parent().context("Artifact path has no parent")?;
            let temporary = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
            self.run(
                "curl",
                &[
                    "--fail".into(),
                    "--silent".into(),
                    "--show-error".into(),
                    "--location".into(),
                    "--proto".into(),
                    "=https".into(),
                    "--proto-redir".into(),
                    "=https".into(),
                    "--tlsv1.2".into(),
                    "--connect-timeout".into(),
                    "15".into(),
                    "--max-time".into(),
                    "180".into(),
                    "--output".into(),
                    path_string(&temporary)?,
                    url.into(),
                ],
                None,
                None,
                Duration::from_secs(190),
            )?
            .checked(&format!("Download pinned component artifact {url}"))?;
            ensure!(
                digest(&fs::read(&temporary)?) == expected,
                "Pinned artifact SHA-256 mismatch for {url}"
            );
            temporary.persist(path).map_err(|error| error.error)?;
            secure_file(path)?;
        }
        reject_symlink(path)?;
        ensure!(
            digest(&fs::read(path)?) == expected,
            "Cached component artifact SHA-256 mismatch: {}",
            path.display()
        );
        Ok(())
    }

    fn kubeconfig(&self) -> PathBuf {
        self.root.join("kubeconfig")
    }
    fn context(&self) -> String {
        format!("kind-{}", self.ownership.cluster)
    }
    fn control_plane(&self) -> String {
        format!("{}-control-plane", self.ownership.cluster)
    }

    fn kube_args(&self, namespace: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "--kubeconfig".into(),
            self.kubeconfig().to_string_lossy().into_owned(),
            "--context".into(),
            self.context(),
            "--request-timeout=30s".into(),
            "--cache-dir".into(),
            self.root
                .join("kubectl-cache")
                .to_string_lossy()
                .into_owned(),
        ];
        if let Some(namespace) = namespace {
            args.extend(["--namespace".into(), namespace.into()]);
        }
        args
    }

    fn kubectl(
        &self,
        namespace: Option<&str>,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String> {
        let mut scoped = self.kube_args(namespace);
        scoped.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.run("kubectl", &scoped, input, None, timeout)?
            .checked(&format!("kubectl {}", args.join(" ")))
    }

    fn run(
        &self,
        program: &str,
        args: &[String],
        input: Option<&[u8]>,
        cwd: Option<&Path>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        let mut command = Command::new(program);
        command.args(args).current_dir(cwd.unwrap_or(&self.root));
        command
            .env("KUBECONFIG", self.kubeconfig())
            .env("DOCKER_CONFIG", &self.docker_config)
            .env("KIND_EXPERIMENTAL_PROVIDER", "docker")
            .env("HELM_KUBECONTEXT", self.context())
            .env("HELM_CACHE_HOME", self.root.join("helm/cache"))
            .env("HELM_CONFIG_HOME", self.root.join("helm/config"))
            .env("HELM_DATA_HOME", self.root.join("helm/data"));
        command
            .env("TMPDIR", self.root.join("tmp"))
            .env("TMP", self.root.join("tmp"))
            .env("TEMP", self.root.join("tmp"));
        for variable in [
            "KUBERNETES_MASTER",
            "KUBECTL_EXTERNAL_DIFF",
            "KUBECONFIG_ORIGINAL",
            "HELM_KUBEAPISERVER",
            "HELM_KUBETOKEN",
            "HELM_KUBEASUSER",
            "HELM_KUBEASGROUPS",
            "HELM_KUBECAFILE",
            "HELM_KUBEINSECURE_SKIP_TLS_VERIFY",
            "HELM_KUBETLS_SERVER_NAME",
        ] {
            command.env_remove(variable);
        }
        run_command(command, input, timeout, program)
    }

    fn require_linux(&self) -> Result<()> {
        ensure!(cfg!(target_os = "linux"), "Cluster operations must run in Linux/WSL, not a Windows executable. Build/run kds inside WSL.");
        Ok(())
    }

    fn lock(&self) -> Result<EngineLock> {
        let path = self.root.join("engine.lock");
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_file(),
                "Engine lock must be a regular file, not a symlink or directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Inspect engine lock file"),
        }
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .context("Open persistent engine lock file")?;
        if let Err(error) = fs2::FileExt::try_lock_exclusive(&file) {
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
            {
                let mut diagnostic = String::new();
                let pid = (&file)
                    .take(64)
                    .read_to_string(&mut diagnostic)
                    .ok()
                    .and_then(|_| diagnostic.trim().parse::<u32>().ok())
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "unavailable".into());
                bail!(
                    "Another engine operation is running ({}; last recorded PID {pid})",
                    path.display()
                );
            }
            return Err(error).context("Acquire exclusive engine advisory lock");
        }
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        file.sync_all()?;
        secure_file(&path)?;
        Ok(EngineLock(file))
    }
}

fn validate_lab(lab: &Lab) -> Result<()> {
    validate_id(&lab.id)?;
    ensure!(
        !lab.title.trim().is_empty() && !lab.objective.trim().is_empty(),
        "Lab title/objective is empty"
    );
    ensure!(!lab.checks.is_empty(), "Lab must contain checks");
    for path in lab.assets.keys() {
        validate_asset_path(path)?;
    }
    for command in &lab.solution_commands {
        validate_reference_command(command)?;
    }
    for check in &lab.checks {
        match check {
            Check::Resource {
                resource,
                name,
                assertions,
                ..
            } => {
                validate_resource_name(resource)?;
                validate_dns_name(name)?;
                ensure!(!assertions.is_empty(), "Resource check has no assertions");
                for assertion in assertions {
                    validate_assertion(assertion)?;
                }
            }
            Check::Http {
                service,
                port,
                path,
                host,
                status,
                ..
            } => {
                validate_dns_name(service)?;
                ensure!(
                    *port > 0 && (100..=599).contains(status),
                    "Invalid HTTP port/status"
                );
                ensure!(
                    path.starts_with('/') && !path.contains(['\r', '\n', '#']),
                    "Invalid HTTP probe path"
                );
                if let Some(host) = host {
                    ensure!(
                        !host.is_empty() && !host.contains(['\r', '\n']),
                        "Invalid HTTP Host header"
                    );
                }
            }
            Check::Exec { pod, command, .. } => {
                validate_dns_name(pod)?;
                ensure!(
                    !command.is_empty() && !command[0].is_empty(),
                    "Empty exec command"
                );
                ensure!(
                    !command.iter().any(|arg| arg.contains('\0')),
                    "NUL in exec command"
                );
            }
        }
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 50
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !id.starts_with('-')
            && !id.ends_with('-'),
        "Invalid lab ID: {id:?}"
    );
    Ok(())
}

fn validate_dns_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 253,
        "Invalid Kubernetes/DNS name"
    );
    for label in name.split('.') {
        ensure!(
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-'),
            "Invalid Kubernetes/DNS name: {name:?}"
        );
    }
    Ok(())
}

fn validate_resource_name(name: &str) -> Result<()> {
    validate_dns_name(name)?;
    let resource = name.split('.').next().unwrap_or_default();
    if let Some((_, group)) = name.split_once('.') {
        ensure!(
            matches!(
                group,
                "apps"
                    | "batch"
                    | "networking.k8s.io"
                    | "rbac.authorization.k8s.io"
                    | "policy"
                    | "discovery.k8s.io"
                    | "autoscaling"
                    | "cert-manager.io"
            ),
            "Unexpected resource API group: {group}"
        );
    }
    if matches!(
        resource,
        "issuer" | "issuers" | "certificate" | "certificates"
    ) {
        ensure!(
            name.split_once('.')
                .is_none_or(|(_, group)| group == "cert-manager.io"),
            "Certificate checks must use cert-manager.io"
        );
        return Ok(());
    }
    ensure!(
        !name.ends_with(".cert-manager.io"),
        "Only Issuer and Certificate checks are allowed in cert-manager.io"
    );
    ensure!(
        matches!(
            resource,
            "pod"
                | "pods"
                | "po"
                | "deployment"
                | "deployments"
                | "deploy"
                | "replicaset"
                | "replicasets"
                | "rs"
                | "statefulset"
                | "statefulsets"
                | "sts"
                | "daemonset"
                | "daemonsets"
                | "ds"
                | "service"
                | "services"
                | "svc"
                | "configmap"
                | "configmaps"
                | "cm"
                | "secret"
                | "secrets"
                | "persistentvolumeclaim"
                | "persistentvolumeclaims"
                | "pvc"
                | "job"
                | "jobs"
                | "cronjob"
                | "cronjobs"
                | "cj"
                | "networkpolicy"
                | "networkpolicies"
                | "netpol"
                | "ingress"
                | "ingresses"
                | "ing"
                | "serviceaccount"
                | "serviceaccounts"
                | "sa"
                | "role"
                | "roles"
                | "rolebinding"
                | "rolebindings"
                | "resourcequota"
                | "resourcequotas"
                | "quota"
                | "limitrange"
                | "limitranges"
                | "limits"
                | "poddisruptionbudget"
                | "poddisruptionbudgets"
                | "pdb"
                | "endpoints"
                | "endpointslice"
                | "endpointslices"
                | "horizontalpodautoscaler"
                | "horizontalpodautoscalers"
                | "hpa"
        ),
        "Resource checks must be namespace-scoped, not {name}"
    );
    Ok(())
}

fn validate_asset_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && !path.contains(['\\', ':', '\0'])
            && !path.starts_with('/')
            && !path.ends_with('/')
            && path.split('/').all(|part| !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
        "Unsafe asset path: {path:?}"
    );
    ensure!(
        Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "Unsafe asset path"
    );
    Ok(())
}

fn validate_reference_command(command: &[String]) -> Result<()> {
    let (program, args) = command
        .split_first()
        .context("Reference command is empty")?;
    if program == "docker" {
        ensure!(
            args.len() == 4 && args[0] == "build" && matches!(args[1].as_str(), "-t" | "--tag"),
            "Only docker build --tag <owned-image> <workspace-context> is allowed"
        );
        validate_reference_image_tag(&args[2])?;
        ensure!(
            !args[3].is_empty() && !args[3].starts_with('-') && !args[3].contains('\0'),
            "Docker build must name a local workspace context"
        );
        return Ok(());
    }
    if program == "kind" {
        ensure!(args.len() == 3 && args[0] == "load" && args[1] == "docker-image",
            "Only kind load docker-image <owned-image> is allowed; cluster names are injected by the engine");
        validate_reference_image_tag(&args[2])?;
        return Ok(());
    }
    ensure!(
        matches!(program.as_str(), "kubectl" | "helm"),
        "Unexpected reference command program: {program}"
    );
    ensure!(!args.is_empty(), "Reference command has no arguments");
    for arg in args {
        ensure!(!arg.contains('\0'), "NUL in reference command");
        let flag = arg.split('=').next().unwrap_or(arg);
        ensure!(
            !matches!(
                flag,
                "--kubeconfig"
                    | "--context"
                    | "--kube-context"
                    | "--namespace"
                    | "-n"
                    | "--server"
                    | "-s"
                    | "--user"
                    | "--cluster"
                    | "--token"
                    | "--as"
                    | "--as-group"
                    | "--all-namespaces"
                    | "-A"
                    | "--raw"
                    | "--kube-apiserver"
                    | "--kube-token"
                    | "--kube-as-user"
                    | "--kube-as-group"
                    | "--post-renderer"
                    | "--post-renderer-args"
            ) && !(arg.starts_with("-n") && !arg.starts_with("--") && arg.len() > 2)
                && !(arg.starts_with("-s") && !arg.starts_with("--") && arg.len() > 2),
            "Reference command cannot override cluster/namespace or execute a host renderer: {arg}"
        );
    }
    if program == "kubectl" {
        ensure!(
            matches!(
                args[0].as_str(),
                "apply"
                    | "create"
                    | "patch"
                    | "set"
                    | "scale"
                    | "rollout"
                    | "label"
                    | "annotate"
                    | "delete"
                    | "wait"
                    | "expose"
                    | "run"
                    | "replace"
            ),
            "Unexpected kubectl reference operation: {}",
            args[0]
        );
    } else {
        ensure!(
            matches!(args[0].as_str(), "install" | "upgrade" | "uninstall"),
            "Unexpected helm reference operation"
        );
    }
    Ok(())
}

fn parse_fixture_output(output: &str) -> Result<Value> {
    let mut objects = serde_json::Deserializer::from_str(output)
        .into_iter::<Value>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Parse every JSON document emitted by kubectl dry-run")?;
    ensure!(
        !objects.is_empty(),
        "kubectl dry-run returned no fixture objects"
    );
    ensure!(
        objects.iter().all(Value::is_object),
        "Fixture output contains a non-object JSON value"
    );
    if objects.len() == 1 {
        return Ok(objects.remove(0));
    }
    Ok(json!({"apiVersion":"v1","kind":"List","items":objects}))
}

fn validate_fixture(object: &mut Value, namespace: &str) -> Result<()> {
    if object["kind"] == "List" {
        let children = object
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .context("Fixture List has no items")?;
        ensure!(!children.is_empty(), "Empty fixture List");
        for child in children {
            validate_fixture(child, namespace)?;
        }
        return Ok(());
    }
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .context("Fixture has no kind")?;
    ensure!(
        matches!(
            kind,
            "Pod"
                | "Deployment"
                | "ReplicaSet"
                | "StatefulSet"
                | "DaemonSet"
                | "Service"
                | "ConfigMap"
                | "Secret"
                | "PersistentVolumeClaim"
                | "Job"
                | "CronJob"
                | "NetworkPolicy"
                | "Ingress"
                | "ServiceAccount"
                | "Role"
                | "RoleBinding"
                | "ResourceQuota"
                | "LimitRange"
                | "PodDisruptionBudget"
                | "Endpoints"
                | "EndpointSlice"
                | "HorizontalPodAutoscaler"
                | "Issuer"
                | "Certificate"
        ),
        "Fixture kind {kind} is not an allowed namespace-scoped resource"
    );
    let api = match kind {
        "Deployment" | "ReplicaSet" | "StatefulSet" | "DaemonSet" => "apps/v1",
        "Job" | "CronJob" => "batch/v1",
        "NetworkPolicy" | "Ingress" => "networking.k8s.io/v1",
        "Role" | "RoleBinding" => "rbac.authorization.k8s.io/v1",
        "PodDisruptionBudget" => "policy/v1",
        "EndpointSlice" => "discovery.k8s.io/v1",
        "HorizontalPodAutoscaler" => "autoscaling/v2",
        "Issuer" | "Certificate" => "cert-manager.io/v1",
        _ => "v1",
    };
    ensure!(
        object["apiVersion"] == api,
        "Fixture {kind} must use API version {api}"
    );
    let metadata = object
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .context("Fixture has no metadata")?;
    validate_dns_name(
        metadata
            .get("name")
            .and_then(Value::as_str)
            .context("Fixture must have metadata.name")?,
    )?;
    if let Some(existing) = metadata.get("namespace") {
        ensure!(
            existing.as_str() == Some(namespace),
            "Fixture targets another namespace"
        );
    }
    metadata.insert("namespace".into(), namespace.into());
    Ok(())
}

fn verify_namespace_labels(namespace: &Value, owner: &str, lab: &str) -> Result<()> {
    let labels = namespace
        .pointer("/metadata/labels")
        .context("Namespace has no ownership labels")?;
    ensure!(
        labels.get(OWNER_LABEL).and_then(Value::as_str) == Some(owner)
            && labels.get(LAB_LABEL).and_then(Value::as_str) == Some(lab),
        "Namespace ownership/lab labels do not match; refusing access/deletion"
    );
    Ok(())
}

fn validate_kubeconfig(config: &Value, context: &str) -> Result<()> {
    let contexts = config
        .get("contexts")
        .and_then(Value::as_array)
        .context("Kubeconfig has no contexts")?;
    let clusters = config
        .get("clusters")
        .and_then(Value::as_array)
        .context("Kubeconfig has no clusters")?;
    let users = config
        .get("users")
        .and_then(Value::as_array)
        .context("Kubeconfig has no users")?;
    ensure!(
        contexts.len() == 1 && clusters.len() == 1 && users.len() == 1,
        "App kubeconfig must contain exactly one isolated cluster/context/user"
    );
    ensure!(
        config["current-context"] == context
            && contexts[0]["name"] == context
            && contexts[0]["context"]["cluster"] == context
            && contexts[0]["context"]["user"] == context
            && clusters[0]["name"] == context
            && users[0]["name"] == context,
        "App kubeconfig context was changed; refusing to use it"
    );
    let server = clusters[0]
        .pointer("/cluster/server")
        .and_then(Value::as_str)
        .context("Missing app API endpoint")?;
    let port = server
        .strip_prefix("https://127.0.0.1:")
        .context("Owned kind API must be bound to loopback")?;
    ensure!(
        port.parse::<u16>().is_ok_and(|port| port > 0),
        "Invalid owned API port"
    );
    ensure!(
        users[0].pointer("/user/exec").is_none()
            && users[0].pointer("/user/auth-provider").is_none(),
        "Exec/auth-provider credentials are forbidden in app kubeconfig"
    );
    ensure!(
        users[0].pointer("/user/client-certificate-data").is_some()
            && users[0].pointer("/user/client-key-data").is_some()
            && clusters[0]
                .pointer("/cluster/certificate-authority-data")
                .is_some(),
        "Owned kind kubeconfig must use embedded certificates"
    );
    Ok(())
}

fn validate_image(image: &str) -> Result<()> {
    ensure!(
        !image.is_empty()
            && !image.starts_with('-')
            && image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"./:@_-".contains(&b))
            && !image.ends_with(":latest")
            && (image
                .rsplit('/')
                .next()
                .is_some_and(|name| name.contains(':'))),
        "KDS_NODE_IMAGE must be an explicitly tagged/digested container image"
    );
    Ok(())
}

/// Object fields and array elements are matched recursively; extra actual data is allowed.
pub fn json_subset(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => expected.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|actual| json_subset(actual, value))
        }),
        (Value::Array(actual), Value::Array(expected)) => expected
            .iter()
            .all(|expected| actual.iter().any(|actual| json_subset(actual, expected))),
        _ => actual == expected,
    }
}

fn json_unordered_eq(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            actual.len() == expected.len()
                && expected.iter().all(|(key, value)| {
                    actual
                        .get(key)
                        .is_some_and(|actual| json_unordered_eq(actual, value))
                })
        }
        (Value::Array(actual), Value::Array(expected)) => {
            if actual.len() != expected.len() {
                return false;
            }
            let mut matched = vec![false; actual.len()];
            expected.iter().all(|expected| {
                if let Some(index) = actual.iter().enumerate().position(|(index, actual)| {
                    !matched[index] && json_unordered_eq(actual, expected)
                }) {
                    matched[index] = true;
                    true
                } else {
                    false
                }
            })
        }
        _ => actual == expected,
    }
}

/// JSON pointers support `*` at any array or object segment. Empty selections never pass all_eq.
pub fn evaluate_assertion(actual: &Value, assertion: &Assertion) -> Result<bool> {
    validate_assertion(assertion)?;
    let selected = select_pointer(actual, &assertion.path)?;
    Ok(match assertion.op.as_str() {
        "exists" => !selected.is_empty(),
        "absent" => selected.is_empty(),
        "eq" => selected.iter().any(|value| **value == assertion.value),
        "unordered_eq" => selected
            .iter()
            .any(|value| json_unordered_eq(value, &assertion.value)),
        "all_eq" => !selected.is_empty() && selected.iter().all(|value| **value == assertion.value),
        "gte" => selected.iter().any(|value| {
            value
                .as_f64()
                .zip(assertion.value.as_f64())
                .is_some_and(|(actual, expected)| actual >= expected)
        }),
        "contains" => {
            selected
                .iter()
                .any(|value| match (value.as_str(), assertion.value.as_str()) {
                    (Some(actual), Some(expected)) => actual.contains(expected),
                    _ => json_subset(value, &assertion.value),
                })
        }
        _ => unreachable!(),
    })
}

fn validate_assertion(assertion: &Assertion) -> Result<()> {
    ensure!(
        assertion.path.is_empty() || assertion.path.starts_with('/'),
        "Assertion path must be a JSON pointer"
    );
    ensure!(
        matches!(
            assertion.op.as_str(),
            "eq" | "unordered_eq" | "all_eq" | "gte" | "exists" | "absent" | "contains"
        ),
        "Unknown assertion operator: {}",
        assertion.op
    );
    if assertion.op == "gte" {
        ensure!(
            assertion.value.is_number(),
            "gte requires a numeric expected value"
        );
    }
    for token in assertion.path.split('/').skip(1) {
        decode_pointer_token(token)?;
    }
    Ok(())
}

fn select_pointer<'a>(actual: &'a Value, path: &str) -> Result<Vec<&'a Value>> {
    if path.is_empty() {
        return Ok(vec![actual]);
    }
    ensure!(path.starts_with('/'), "Not a JSON pointer");
    let mut selected = vec![actual];
    for raw in path.split('/').skip(1) {
        let token = decode_pointer_token(raw)?;
        let mut next = Vec::new();
        for value in selected {
            if token == "*" {
                match value {
                    Value::Array(values) => next.extend(values.iter()),
                    Value::Object(values) => next.extend(values.values()),
                    _ => {}
                }
            } else {
                match value {
                    Value::Object(values) => {
                        if let Some(value) = values.get(&token) {
                            next.push(value);
                        }
                    }
                    Value::Array(values)
                        if token == "0"
                            || (!token.starts_with('0')
                                && token.bytes().all(|b| b.is_ascii_digit())) =>
                    {
                        if let Some(value) = token
                            .parse::<usize>()
                            .ok()
                            .and_then(|index| values.get(index))
                        {
                            next.push(value);
                        }
                    }
                    _ => {}
                }
            }
        }
        selected = next;
    }
    Ok(selected)
}

fn decode_pointer_token(token: &str) -> Result<String> {
    let mut output = String::new();
    let mut chars = token.chars();
    while let Some(character) = chars.next() {
        if character == '~' {
            output.push(match chars.next() {
                Some('0') => '~',
                Some('1') => '/',
                _ => bail!("Invalid JSON pointer escape in {token:?}"),
            });
        } else {
            output.push(character);
        }
    }
    Ok(output)
}

fn pointer_escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn insert_snapshot(snapshot: &mut BTreeMap<String, Value>, object: &Value) -> Result<()> {
    let name = object
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .context("Snapshot object missing name")?;
    let namespace = object
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .context("Snapshot object missing kind")?;
    // CSRs are operational requests: Kubernetes garbage-collects approved ones after one hour.
    // https://kubernetes.io/docs/reference/access-authn-authz/certificate-signing-requests/
    if kind == "CertificateSigningRequest"
        && object["apiVersion"]
            .as_str()
            .is_some_and(|version| version.starts_with("certificates.k8s.io/"))
    {
        return Ok(());
    }
    // Service IPAddress records are allocator output and can outlive deleted namespaces during GC.
    // Keep API discovery, Service desired state, and ServiceCIDR configuration in the fingerprint.
    if kind == "IPAddress"
        && object["apiVersion"]
            .as_str()
            .is_some_and(|version| version.starts_with("networking.k8s.io/"))
        && object
            .pointer("/spec/parentRef/resource")
            .and_then(Value::as_str)
            == Some("services")
        && object
            .pointer("/spec/parentRef/group")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        && ["/spec/parentRef/namespace", "/spec/parentRef/name"]
            .iter()
            .all(|path| {
                object
                    .pointer(path)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            })
    {
        return Ok(());
    }
    let mut value = object.clone();
    value
        .as_object_mut()
        .context("Snapshot is not an object")?
        .remove("status");
    if let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut) {
        for key in [
            "resourceVersion",
            "uid",
            "creationTimestamp",
            "generation",
            "managedFields",
            "deletionTimestamp",
            "deletionGracePeriodSeconds",
            "ownerReferences",
        ] {
            metadata.remove(key);
        }
        if let Some(annotations) = metadata
            .get_mut("annotations")
            .and_then(Value::as_object_mut)
        {
            annotations.retain(|key, _| {
                !matches!(
                    key.as_str(),
                    "kubectl.kubernetes.io/last-applied-configuration"
                        | "deployment.kubernetes.io/revision"
                        | "control-plane.alpha.kubernetes.io/leader"
                        | "projectcalico.org/IPv4Address"
                        | "projectcalico.org/IPv4IPIPTunnelAddr"
                        | "projectcalico.org/IPv4VXLANTunnelAddr"
                        | "volumes.kubernetes.io/controller-managed-attach-detach"
                        | "node.alpha.kubernetes.io/ttl"
                )
            });
            if annotations.is_empty() {
                metadata.remove("annotations");
            }
        }
    }
    if kind == "Node" {
        let spec = value
            .get_mut("spec")
            .and_then(Value::as_object_mut)
            .context("Node spec missing")?;
        spec.retain(|key, _| {
            matches!(
                key.as_str(),
                "taints" | "unschedulable" | "podCIDR" | "podCIDRs" | "providerID"
            )
        });
    }
    if kind == "ConfigMap" && namespace == "kube-public" && name == "cluster-info" {
        if let Some(data) = value.get_mut("data").and_then(Value::as_object_mut) {
            // BootstrapSigner adds/removes token-lifetime signatures; the signed kubeconfig stays protected.
            // https://kubernetes.io/docs/reference/access-authn-authz/bootstrap-tokens/#configmap-signing
            data.retain(|key, _| {
                !key.strip_prefix("jws-kubeconfig-").is_some_and(|id| {
                    id.len() == 6
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                })
            });
        }
    }
    snapshot.insert(format!("{kind}/{namespace}/{name}"), value);
    Ok(())
}

struct ExecOutcome {
    code: i32,
    stdout: String,
    stderr: String,
}

enum PodCheckOutcome {
    Unavailable(String),
    Completed(ExecOutcome),
}

fn execute_pod_check(
    pod: &str,
    fetch: impl FnOnce() -> Result<Option<Value>>,
    execute: impl FnOnce() -> Result<ExecOutcome>,
) -> Result<PodCheckOutcome> {
    let Some(object) = fetch()? else {
        return Ok(PodCheckOutcome::Unavailable(format!(
            "Pod {pod} does not exist"
        )));
    };
    ensure!(
        object["kind"] == "Pod",
        "Pod preflight returned an unexpected API object"
    );
    if object
        .pointer("/metadata/deletionTimestamp")
        .is_some_and(|value| !value.is_null())
    {
        return Ok(PodCheckOutcome::Unavailable(format!(
            "Pod {pod} is terminating"
        )));
    }
    let phase = object
        .pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or("not yet reported");
    if phase != "Running" {
        return Ok(PodCheckOutcome::Unavailable(format!(
            "Pod {pod} is not executable (phase {phase})"
        )));
    }
    let containers = object
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .context("Pod preflight response has no container specification")?;
    let default = object
        .pointer("/metadata/annotations/kubectl.kubernetes.io~1default-container")
        .and_then(Value::as_str)
        .filter(|name| {
            containers
                .iter()
                .any(|container| container["name"].as_str() == Some(*name))
        });
    let container = default
        .or_else(|| {
            containers
                .first()
                .and_then(|container| container["name"].as_str())
        })
        .context("Pod preflight response has no default container")?;
    let running = object
        .pointer("/status/containerStatuses")
        .and_then(Value::as_array)
        .is_some_and(|statuses| {
            statuses.iter().any(|status| {
                status["name"].as_str() == Some(container)
                    && status
                        .pointer("/state/running")
                        .is_some_and(Value::is_object)
            })
        });
    if !running {
        return Ok(PodCheckOutcome::Unavailable(format!(
            "Pod {pod} container {container} is not running"
        )));
    }
    execute().map(PodCheckOutcome::Completed)
}

fn unavailable_check(description: &str, reason: String) -> CheckResult {
    CheckResult {
        description: description.into(),
        passed: false,
        detail: reason,
    }
}

fn grade_exec_probe(
    description: &str,
    success: bool,
    contains: Option<&str>,
    outcome: PodCheckOutcome,
) -> CheckResult {
    let outcome = match outcome {
        PodCheckOutcome::Unavailable(reason) => return unavailable_check(description, reason),
        PodCheckOutcome::Completed(outcome) => outcome,
    };
    let output = format!("{}{}", outcome.stdout, outcome.stderr);
    CheckResult {
        description: description.into(),
        passed: (outcome.code == 0) == success && contains.is_none_or(|text| output.contains(text)),
        detail: format!(
            "Process exited {}; expected {}. {}",
            outcome.code,
            if success { "zero" } else { "nonzero" },
            truncate(&output, 1500)
        ),
    }
}

fn grade_http_probe(description: &str, status: u16, outcome: PodCheckOutcome) -> CheckResult {
    let outcome = match outcome {
        PodCheckOutcome::Unavailable(reason) => return unavailable_check(description, reason),
        PodCheckOutcome::Completed(outcome) => outcome,
    };
    let observed = outcome.stdout.trim();
    CheckResult {
        description: description.into(),
        passed: outcome.code == 0 && observed == status.to_string(),
        detail: format!(
            "HTTP {observed}, expected {status}; curl exit {}{}",
            outcome.code,
            stderr_suffix(&outcome.stderr)
        ),
    }
}

#[derive(Debug)]
struct CommandOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl CommandOutput {
    fn checked(self, operation: &str) -> Result<String> {
        ensure!(
            self.status.success(),
            "{operation} failed ({}): {}{}",
            self.status,
            truncate(&self.stderr, 4000),
            stderr_suffix(&truncate(&self.stdout, 1500))
        );
        Ok(self.stdout)
    }
}

fn parse_exec_outcome(output: CommandOutput, marker: &str) -> Result<ExecOutcome> {
    ensure!(
        output.status.success(),
        "Pod exec infrastructure/API failure (not a legitimate negative result): {}",
        truncate(&format!("{}{}", output.stderr, output.stdout), 3000)
    );
    let prefix = format!("\n{marker}:");
    let (stderr, code) = output
        .stderr
        .rsplit_once(&prefix)
        .context("Pod exec returned no completion sentinel; cannot grade its exit status")?;
    let code: i32 = code
        .trim()
        .parse()
        .context("Invalid exec completion sentinel")?;
    ensure!(
        (0..=255).contains(&code) && code != 126 && code != 127,
        "Pod exec command could not be invoked (exit {code}); not a legitimate negative result"
    );
    Ok(ExecOutcome {
        code,
        stdout: output.stdout,
        stderr: stderr.to_owned(),
    })
}

fn run_command(
    mut command: Command,
    input: Option<&[u8]>,
    timeout: Duration,
    program: &str,
) -> Result<CommandOutput> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("Cannot start {program}; install it on PATH inside Linux/WSL"))?;
    let stdout = child.stdout.take().context("Missing stdout pipe")?;
    let stderr = child.stderr.take().context("Missing stderr pipe")?;
    let out_reader = thread::spawn(move || read_bounded(stdout));
    let err_reader = thread::spawn(move || read_bounded(stderr));
    let writer = input.map(|bytes| {
        let bytes = bytes.to_vec();
        let mut stdin = child.stdin.take().expect("piped stdin");
        thread::spawn(move || stdin.write_all(&bytes))
    });
    let waited = child.wait_timeout(timeout);
    let status = match waited {
        Ok(Some(status)) => status,
        other => {
            terminate_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let stderr = err_reader
                .join()
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            if let Some(writer) = writer {
                let _ = writer.join();
            }
            match other {
                Ok(None) => bail!(
                    "{program} timed out after {}s; subprocess group terminated. {}",
                    timeout.as_secs(),
                    truncate(&stderr, 2000)
                ),
                Err(error) => return Err(error).with_context(|| format!("Wait for {program}")),
                Ok(Some(_)) => unreachable!(),
            }
        }
    };
    // Even a successfully exited command must not leave descendants holding our pipes open.
    terminate_group(child.id());
    let stdout = out_reader
        .join()
        .map_err(|_| anyhow!("stdout reader panicked"))??;
    let stderr = err_reader
        .join()
        .map_err(|_| anyhow!("stderr reader panicked"))??;
    if let Some(writer) = writer {
        let written = writer
            .join()
            .map_err(|_| anyhow!("stdin writer panicked"))?;
        if status.success() {
            written.context("Write command input")?;
        }
    }
    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

fn terminate_group(id: u32) {
    #[cfg(unix)]
    {
        if let Ok(mut kill) = Command::new("kill")
            .args(["-KILL", "--", &format!("-{id}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let _ = kill.wait_timeout(Duration::from_secs(2));
            let _ = kill.kill();
            let _ = kill.wait();
        }
    }
    let _ = id;
}

fn read_bounded(mut reader: impl Read) -> Result<String> {
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let mut overflow = false;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let remaining = OUTPUT_LIMIT.saturating_sub(output.len());
        output.extend_from_slice(&buffer[..count.min(remaining)]);
        overflow |= count > remaining;
    }
    ensure!(
        !overflow,
        "Command output exceeded {OUTPUT_LIMIT} bytes; refusing truncated data"
    );
    String::from_utf8(output).context("Command output is not UTF-8")
}

struct EngineLock(File);
impl Drop for EngineLock {
    fn drop(&mut self) {
        // Keep the inode so contenders cannot accidentally lock different files.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn substitute(value: &str, session: &LabSession) -> Result<String> {
    Ok(value
        .replace("{{namespace}}", &session.namespace)
        .replace("{{workspace}}", &path_string(&session.workspace)?))
}

fn substitute_json(value: Value, session: &LabSession) -> Result<Value> {
    match value {
        Value::String(value) => Ok(Value::String(substitute(&value, session)?)),
        Value::Array(values) => values
            .into_iter()
            .map(|value| substitute_json(value, session))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        Value::Object(values) => values
            .into_iter()
            .map(|(key, value)| Ok((key, substitute_json(value, session)?)))
            .collect::<Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        value => Ok(value),
    }
}

fn items(value: &Value) -> Result<&Vec<Value>> {
    value
        .get("items")
        .and_then(Value::as_array)
        .context("Expected Kubernetes List response")
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .context("Paths must be valid UTF-8")
}
fn stderr_suffix(value: &str) -> String {
    if value.is_empty() {
        String::new()
    } else {
        format!("; {value}")
    }
}
fn truncate(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn reject_symlink(path: &Path) -> Result<()> {
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "Refusing symlink {}",
        path.display()
    );
    Ok(())
}

fn ensure_no_symlinks(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .context("Path escapes app directory")?;
    let mut parent = root.to_path_buf();
    reject_symlink(&parent)?;
    for component in relative.components() {
        ensure!(
            matches!(component, Component::Normal(_)),
            "Unsafe path component"
        );
        parent.push(component);
        reject_symlink(&parent)?;
    }
    Ok(())
}

fn private_create_new(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("Create {}", path.display()))
}

fn preload_lab_image(
    archive_dir: &Path,
    cluster: &str,
    image: &str,
    platform: &str,
    mut execute: impl FnMut(&str, &[String]) -> Result<()>,
) -> Result<()> {
    ensure!(
        matches!(platform, "linux/amd64" | "linux/arm64"),
        "Unsupported kind preload platform {platform}"
    );
    execute(
        "docker",
        &[
            "pull".into(),
            "--platform".into(),
            platform.into(),
            image.into(),
        ],
    )
    .with_context(|| format!("Pull lab image {image} for {platform}"))?;
    load_image_archive(archive_dir, cluster, image, platform, execute)
}

fn load_image_archive(
    archive_dir: &Path,
    cluster: &str,
    image: &str,
    platform: &str,
    mut execute: impl FnMut(&str, &[String]) -> Result<()>,
) -> Result<()> {
    ensure!(
        matches!(platform, "linux/amd64" | "linux/arm64"),
        "Unsupported kind image platform {platform}"
    );
    reject_symlink(archive_dir)?;
    let archive = tempfile::Builder::new()
        .prefix("kds-image-")
        .suffix(".tar")
        .tempfile_in(archive_dir)
        .context("Create app-owned image archive")?
        .into_temp_path();
    let archive_path = path_string(&archive)?;
    // Docker 29's containerd store may retain a multi-platform index without all
    // referenced blobs. Exporting one native platform avoids kind's --all-platforms import failure.
    execute(
        "docker",
        &["image".into(), "save".into(), "--platform".into(), platform.into(),
            "--output".into(), archive_path.clone(), image.into()],
    ).with_context(|| format!(
        "Export single-platform lab image {image} ({platform}); Docker API 1.48+ is required and preload cannot be skipped"
    ))?;
    reject_symlink(&archive)?;
    let metadata = fs::metadata(&archive)?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "Docker produced an empty or invalid archive for {image}"
    );
    execute(
        "kind",
        &[
            "load".into(),
            "image-archive".into(),
            "--name".into(),
            cluster.into(),
            archive_path,
        ],
    )
    .with_context(|| format!("Import {image} ({platform}) into owned kind cluster {cluster}"))
}

fn native_docker_platform(info: &str) -> Result<&'static str> {
    match info.trim() {
        "linux/amd64" | "linux/x86_64" => Ok("linux/amd64"),
        "linux/arm64" | "linux/aarch64" | "linux/arm64/v8" => Ok("linux/arm64"),
        platform => bail!("Unsupported Docker daemon platform {platform:?}; kind labs require native Linux amd64 or arm64"),
    }
}

fn validate_reference_image_tag(image: &str) -> Result<()> {
    if image == "kds-{{namespace}}:v1" {
        return Ok(());
    }
    app_image_namespace(image).map(|_| ())
}

fn app_image_namespace(image: &str) -> Result<&str> {
    let namespace = image
        .strip_prefix("kds-")
        .and_then(|image| image.strip_suffix(":v1"))
        .context("Only the session-owned image kds-<namespace>:v1 is allowed")?;
    validate_dns_name(namespace)?;
    ensure!(namespace.len() <= 63, "Image namespace is too long");
    let (prefix, nonce) = namespace
        .rsplit_once('-')
        .context("Image has no session nonce")?;
    validate_id(
        prefix
            .strip_prefix("kds-")
            .context("Image is not scoped to a kds namespace")?,
    )?;
    ensure!(is_hex(nonce, 8), "Image session nonce is invalid");
    Ok(namespace)
}

fn validate_build_context(workspace: &Path, context: &str) -> Result<PathBuf> {
    let context = Path::new(context);
    let context = if context.is_absolute() {
        context.to_path_buf()
    } else {
        workspace.join(context)
    };
    let context = context
        .canonicalize()
        .context("Resolve local Docker build context")?;
    ensure!(
        context.starts_with(workspace),
        "Docker build context must remain inside the session workspace"
    );
    ensure!(context.is_dir(), "Docker build context must be a directory");
    fn validate_tree(path: &Path) -> Result<()> {
        reject_symlink(path)?;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(
                !kind.is_symlink(),
                "Docker context cannot contain symlinks: {}",
                entry.path().display()
            );
            if kind.is_dir() {
                validate_tree(&entry.path())?;
            } else {
                ensure!(
                    kind.is_file(),
                    "Docker context cannot contain special files"
                );
            }
        }
        Ok(())
    }
    validate_tree(&context)?;
    ensure!(
        context.join("Dockerfile").is_file(),
        "Docker context must contain a Dockerfile"
    );
    Ok(context)
}

fn prepare_docker_config(root: &Path, override_dir: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(directory) = override_dir {
        ensure!(
            !directory.as_os_str().is_empty(),
            "KDS_DOCKER_CONFIG cannot be empty"
        );
        let directory = directory
            .canonicalize()
            .context("KDS_DOCKER_CONFIG must name an existing Docker configuration directory")?;
        ensure!(directory.is_dir(), "KDS_DOCKER_CONFIG is not a directory");
        let config: Value = read_json(&directory.join("config.json"))
            .context("Read explicitly selected KDS_DOCKER_CONFIG/config.json")?;
        ensure!(
            config.is_object(),
            "KDS_DOCKER_CONFIG/config.json must be a JSON object"
        );
        return Ok(directory);
    }
    let directory = root.join("docker");
    if directory.exists() {
        reject_symlink(&directory)?;
    }
    fs::create_dir_all(&directory).context("Create isolated app Docker configuration directory")?;
    reject_symlink(&directory)?;
    secure_dir(&directory)?;
    let config_file = directory.join("config.json");
    if !config_file.exists() {
        let mut file = private_create_new(&config_file)?;
        file.write_all(b"{\"auths\":{}}\n")?;
        file.sync_all()?;
    }
    let config: Value = read_json(&config_file)?;
    ensure!(
        config.is_object(),
        "App-owned Docker config must be a JSON object"
    );
    ensure!(
        config.get("credsStore").is_none() && config.get("credHelpers").is_none(),
        "App-owned Docker config cannot invoke external credential helpers; use KDS_DOCKER_CONFIG explicitly for authenticated configuration"
    );
    secure_file(&config_file)?;
    Ok(directory)
}

fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        reject_symlink(path)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("Write {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    secure_file(path)?;
    Ok(())
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    // Same-directory rename prevents a crash from leaving a half-written session/baseline.
    let parent = path.parent().context("File has no parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.as_file().sync_all()?;
    if path.exists() {
        reject_symlink(path)?;
    }
    file.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("Persist {}", path.display()))?;
    secure_file(path)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    reject_symlink(path)?;
    serde_json::from_slice(&fs::read(path)?).with_context(|| format!("Read {}", path.display()))
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                !metadata.file_type().is_symlink(),
                "Refusing to remove symlink {}",
                path.display()
            );
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn secure_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    let _ = path;
    Ok(())
}

fn secure_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assertion(path: &str, op: &str, value: Value) -> Assertion {
        Assertion {
            path: path.into(),
            op: op.into(),
            value,
        }
    }

    #[test]
    fn wildcard_assertions_distinguish_any_all_and_empty() {
        let value = json!({"pods":[{"ready":true},{"ready":false}],"empty":[],"map":{"a":{"n":2},"b":{"n":4}}});
        assert!(
            evaluate_assertion(&value, &assertion("/pods/*/ready", "eq", json!(true))).unwrap()
        );
        assert!(
            !evaluate_assertion(&value, &assertion("/pods/*/ready", "all_eq", json!(true)))
                .unwrap()
        );
        assert!(
            !evaluate_assertion(&value, &assertion("/empty/*", "all_eq", Value::Null)).unwrap()
        );
        assert!(evaluate_assertion(&value, &assertion("/map/*/n", "gte", json!(4))).unwrap());
        assert!(!evaluate_assertion(&value, &assertion("/map/*/n", "gte", json!(5))).unwrap());
    }

    fn policy_rules() -> Value {
        json!([
            {"from":[{"podSelector":{"matchLabels":{"app":"client"}}},
                     {"namespaceSelector":{"matchLabels":{"team":"platform"}}}],
             "ports":[{"protocol":"TCP","port":80},{"protocol":"TCP","port":443}]},
            {"from":[{"ipBlock":{"cidr":"10.0.0.0/8","except":["10.1.0.0/16","10.2.0.0/16"]}}],
             "ports":[{"protocol":"UDP","port":53}]}
        ])
    }

    #[test]
    fn unordered_eq_accepts_nested_rule_peer_and_port_reordering() {
        let expected = policy_rules();
        let mut reordered = expected.clone();
        reordered[0]["from"].as_array_mut().unwrap().reverse();
        reordered[0]["ports"].as_array_mut().unwrap().reverse();
        reordered[1]["from"][0]["ipBlock"]["except"]
            .as_array_mut()
            .unwrap()
            .reverse();
        reordered.as_array_mut().unwrap().reverse();
        assert!(
            evaluate_assertion(&reordered, &assertion("", "unordered_eq", expected.clone()))
                .unwrap()
        );
        assert!(!evaluate_assertion(&reordered, &assertion("", "eq", expected)).unwrap());
    }

    #[test]
    fn unordered_eq_rejects_an_extra_broad_peer_or_object_field() {
        let expected = policy_rules();
        let mut broadened = expected.clone();
        broadened[0]["from"]
            .as_array_mut()
            .unwrap()
            .push(json!({"namespaceSelector":{}}));
        assert!(
            !evaluate_assertion(&broadened, &assertion("", "unordered_eq", expected.clone()))
                .unwrap()
        );
        assert!(
            evaluate_assertion(&broadened, &assertion("", "contains", expected.clone())).unwrap()
        );
        let mut extra_field = expected.clone();
        extra_field[0]["from"][0]["namespaceSelector"] = json!({});
        assert!(
            !evaluate_assertion(&extra_field, &assertion("", "unordered_eq", expected)).unwrap()
        );
    }

    #[test]
    fn unordered_eq_rejects_a_changed_port() {
        let expected = policy_rules();
        let mut changed = expected.clone();
        changed[0]["ports"][0]["port"] = json!(8080);
        assert!(!evaluate_assertion(&changed, &assertion("", "unordered_eq", expected)).unwrap());
    }

    #[test]
    fn unordered_eq_preserves_array_multiplicity() {
        let actual = json!([{"ports":[80,80,443]}]);
        let expected = json!([{"ports":[443,443,80]}]);
        assert!(!evaluate_assertion(&actual, &assertion("", "unordered_eq", expected)).unwrap());
        assert!(evaluate_assertion(
            &actual,
            &assertion("", "unordered_eq", json!([{"ports":[443,80,80]}]))
        )
        .unwrap());
    }

    fn executable_pod() -> Value {
        json!({
            "apiVersion":"v1","kind":"Pod","metadata":{"name":"target"},
            "spec":{"containers":[{"name":"worker"}]},
            "status":{"phase":"Running","conditions":[{"type":"Ready","status":"False"}],
                "containerStatuses":[{"name":"worker","state":{"running":{}}}]}
        })
    }

    #[test]
    fn absent_exec_target_fails_both_positive_and_negative_checks_without_executing() {
        for success in [true, false] {
            let outcome = execute_pod_check(
                "missing",
                || Ok(None),
                || bail!("exec must not run for a missing Pod"),
            )
            .unwrap();
            let result = grade_exec_probe("Workload result", success, None, outcome);
            assert!(!result.passed, "Missing Pod passed success={success}");
            assert!(result.detail.contains("does not exist"));
        }
        let outcome = execute_pod_check(
            "kds-probe",
            || Ok(None),
            || bail!("HTTP must not run for a missing probe Pod"),
        )
        .unwrap();
        assert!(!grade_http_probe("HTTP result", 200, outcome).passed);
    }

    #[test]
    fn nonrunning_exec_target_never_passes_a_negative_check() {
        for phase in ["Pending", "Succeeded", "Failed", "Running"] {
            let mut pod = executable_pod();
            pod["status"]["phase"] = json!(phase);
            pod["status"]["containerStatuses"][0]["state"] =
                json!({"waiting":{"reason":"CrashLoopBackOff"}});
            let outcome = execute_pod_check(
                "target",
                || Ok(Some(pod)),
                || bail!("exec must not run for an unavailable container"),
            )
            .unwrap();
            assert!(!grade_exec_probe("Expected failure", false, None, outcome).passed);
        }
    }

    #[test]
    fn pod_preflight_and_exec_keep_api_failures_fatal() {
        let result = execute_pod_check(
            "target",
            || bail!("Forbidden: cannot read pods"),
            || {
                Ok(ExecOutcome {
                    code: 1,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            },
        );
        assert!(result.err().unwrap().to_string().contains("Forbidden"));
        let result = execute_pod_check(
            "target",
            || Ok(Some(executable_pod())),
            || bail!("API transport disconnected"),
        );
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("transport disconnected"));
    }

    #[test]
    fn a_running_unready_container_can_produce_a_legitimate_negative_exit() {
        let outcome = execute_pod_check(
            "target",
            || Ok(Some(executable_pod())),
            || {
                Ok(ExecOutcome {
                    code: 1,
                    stdout: "blocked".into(),
                    stderr: String::new(),
                })
            },
        )
        .unwrap();
        assert!(grade_exec_probe("Expected denial", false, Some("blocked"), outcome).passed);
    }

    #[test]
    fn pointers_handle_escaped_keys_null_and_missing() {
        let value = json!({"a/b":{"x~y":null},"array":[1,2],"01":"key"});
        assert!(
            evaluate_assertion(&value, &assertion("/a~1b/x~0y", "exists", Value::Null)).unwrap()
        );
        assert!(
            !evaluate_assertion(&value, &assertion("/a~1b/x~0y", "absent", Value::Null)).unwrap()
        );
        assert!(evaluate_assertion(&value, &assertion("/absent", "absent", Value::Null)).unwrap());
        assert!(evaluate_assertion(&value, &assertion("/01", "eq", json!("key"))).unwrap());
        assert!(
            evaluate_assertion(&value, &assertion("/array/01", "absent", Value::Null)).unwrap()
        );
        assert!(evaluate_assertion(&value, &assertion("/bad~2", "exists", Value::Null)).is_err());
        assert!(evaluate_assertion(&value, &assertion("", "bogus", Value::Null)).is_err());
    }

    #[test]
    fn recursive_subset_checks_nested_maps_and_unordered_arrays() {
        let value = json!({"containers":[{"name":"web","ports":[{"containerPort":80,"protocol":"TCP"}]},{"name":"sidecar"}],"extra":true});
        assert!(json_subset(
            &value,
            &json!({"containers":[{"ports":[{"containerPort":80}]}]})
        ));
        assert!(!json_subset(
            &value,
            &json!({"containers":[{"name":"missing"}]})
        ));
        assert!(!json_subset(&json!(["1"]), &json!([1])));
        assert!(evaluate_assertion(
            &json!({"message":"ready now"}),
            &assertion("/message", "contains", json!("ready"))
        )
        .unwrap());
    }

    #[test]
    fn assets_ids_and_command_programs_are_constrained() {
        for path in [
            "../x",
            "/x",
            "C:\\x",
            "foo\\..\\x",
            "a//b",
            "a/./b",
            "a/../../b",
            "a:b",
        ] {
            assert!(validate_asset_path(path).is_err(), "{path}");
        }
        assert!(validate_asset_path("reference/templates/deployment.yaml").is_ok());
        for id in ["../other", "", "-x", "x-", "X", "space name"] {
            assert!(validate_id(id).is_err());
        }
        for args in [
            vec!["sh", "-c", "echo bad"],
            vec!["/usr/bin/kubectl", "apply", "-f", "x"],
            vec!["kubectl", "--context=work", "apply"],
            vec!["kubectl", "apply", "-nwork", "-f", "x"],
            vec!["kubectl", "config", "use-context", "work"],
            vec!["helm", "install", "x", ".", "--post-renderer=evil"],
        ] {
            assert!(validate_reference_command(
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
            )
            .is_err());
        }
        assert!(validate_reference_command(
            &["kubectl", "apply", "-k", "{{workspace}}/reference"].map(str::to_owned)
        )
        .is_ok());
        assert!(validate_reference_command(
            &["helm", "upgrade", "--install", "web", "./reference/chart"].map(str::to_owned)
        )
        .is_ok());
    }

    #[test]
    fn fixtures_reject_cluster_scope_and_namespace_escape_recursively() {
        let mut fixture = json!({"apiVersion":"v1","kind":"List","items":[
            {"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"ok"}},
            {"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRole","metadata":{"name":"no"}}
        ]});
        assert!(validate_fixture(&mut fixture, "kds-lab").is_err());
        let mut fixture =
            json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"web","namespace":"work"}});
        assert!(validate_fixture(&mut fixture, "kds-lab").is_err());
        let mut fixture = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"web"}});
        validate_fixture(&mut fixture, "kds-lab").unwrap();
        assert_eq!(fixture["metadata"]["namespace"], "kds-lab");
        let mut spoofed_kind =
            json!({"apiVersion":"custom.example/v1","kind":"Pod","metadata":{"name":"escape"}});
        assert!(validate_fixture(&mut spoofed_kind, "kds-lab").is_err());
    }

    #[test]
    fn namespace_prefix_is_not_proof_of_ownership() {
        let namespace = json!({"metadata":{"name":"kds-lab-12345678","labels":{OWNER_LABEL:"other",LAB_LABEL:"lab"}}});
        assert!(verify_namespace_labels(&namespace, "owner", "lab").is_err());
        let namespace = json!({"metadata":{"labels":{OWNER_LABEL:"owner",LAB_LABEL:"lab"}}});
        assert!(verify_namespace_labels(&namespace, "owner", "other").is_err());
        assert!(verify_namespace_labels(&namespace, "owner", "lab").is_ok());
    }

    #[test]
    fn baseline_comparison_migrates_legacy_only_after_exact_configuration_match() {
        let observed = ClusterSnapshot::new(
            BTreeSet::from(["nodes".into()]),
            BTreeMap::from([(
                "Node//control-plane".into(),
                json!({"spec":{"unschedulable":false}}),
            )]),
        )
        .unwrap();
        let mut legacy: Baseline = serde_json::from_value(
            json!({"blueprint":"profile","fingerprint":observed.fingerprint}),
        )
        .unwrap();
        assert!(compare_baseline(&legacy, &observed).unwrap().is_none());
        legacy.fingerprint = "different-desired-configuration".into();
        let error = compare_baseline(&legacy, &observed)
            .err()
            .expect("Never accept or silently rebaseline legacy drift")
            .to_string();
        assert!(
            error.contains("legacy") && error.contains("inventory"),
            "{error}"
        );

        let old = ClusterSnapshot::new(
            BTreeSet::from(["nodes".into()]),
            BTreeMap::from([(
                "Node//control-plane".into(),
                json!({"spec":{"unschedulable":true}}),
            )]),
        )
        .unwrap();
        let mut baseline = Baseline {
            blueprint: "profile".into(),
            fingerprint: old.fingerprint,
            inventory: Some(old.inventory),
        };
        assert_eq!(
            compare_baseline(&baseline, &observed)
                .unwrap()
                .unwrap()
                .changed_objects,
            ["Node//control-plane"]
        );
        baseline.inventory.as_mut().unwrap().version = 999;
        assert!(compare_baseline(&baseline, &observed).is_err());
    }

    #[test]
    fn baseline_inventory_preserves_resource_set_and_hashes_configuration_without_plaintext() {
        let resources = BTreeSet::from([
            "clusterroles.rbac.authorization.k8s.io".into(),
            "certificatesigningrequests.certificates.k8s.io".into(),
        ]);
        let objects = BTreeMap::from([(
            "ClusterRole//reader".into(),
            json!({"rules":[{"resources":["pods"],"verbs":["get"]}],"sensitive-value":"not-for-diagnostics"}),
        )]);
        let snapshot = ClusterSnapshot::new(resources.clone(), objects.clone()).unwrap();
        assert_eq!(snapshot.inventory.resources, resources);
        assert_eq!(
            snapshot.inventory.objects["ClusterRole//reader"],
            digest(&serde_json::to_vec(&objects["ClusterRole//reader"]).unwrap())
        );
        assert_eq!(
            snapshot.fingerprint,
            digest(&serde_json::to_vec(&(resources, objects)).unwrap())
        );
        let baseline = Baseline {
            blueprint: "profile".into(),
            fingerprint: snapshot.fingerprint,
            inventory: Some(snapshot.inventory),
        };
        let serialized = serde_json::to_string(&baseline).unwrap();
        assert!(!serialized.contains("not-for-diagnostics"));
        let restored: Baseline = serde_json::from_str(&serialized).unwrap();
        assert!(restored
            .inventory
            .unwrap()
            .objects
            .contains_key("ClusterRole//reader"));
    }

    #[test]
    fn baseline_inventory_diff_reports_resource_and_object_changes_with_bounded_summaries() {
        let expected = SnapshotInventory {
            version: 1,
            resources: BTreeSet::from(["nodes".into(), "old.example.io".into()]),
            objects: BTreeMap::from([
                ("Node//control-plane".into(), "old-taints".into()),
                ("ClusterRole//removed".into(), "rules".into()),
            ]),
        };
        let observed = SnapshotInventory {
            version: 1,
            resources: BTreeSet::from(["nodes".into(), "new.example.io".into()]),
            objects: BTreeMap::from([
                ("Node//control-plane".into(), "new-taints".into()),
                ("ClusterRole//added".into(), "rules".into()),
            ]),
        };
        let diff = SnapshotDiff::between(&expected, &observed);
        assert_eq!(diff.added_resources, ["new.example.io"]);
        assert_eq!(diff.removed_resources, ["old.example.io"]);
        assert_eq!(diff.added_objects, ["ClusterRole//added"]);
        assert_eq!(diff.removed_objects, ["ClusterRole//removed"]);
        assert_eq!(diff.changed_objects, ["Node//control-plane"]);
        let summary = diff.summary();
        for expected in [
            "new.example.io",
            "old.example.io",
            "ClusterRole//added",
            "ClusterRole//removed",
            "Node//control-plane",
        ] {
            assert!(summary.contains(expected), "{summary}");
        }
        let many = SnapshotDiff {
            added_objects: (0..100)
                .map(|i| format!("ClusterRole//added-{i:03}"))
                .collect(),
            ..SnapshotDiff::default()
        };
        let summary = many.summary();
        assert!(summary.contains("100"));
        assert!(summary.contains("94 more"));
        assert!(!summary.contains("added-006"));
        assert!(summary.len() < 500);
    }

    #[test]
    fn baseline_ignores_service_ip_allocator_lifecycle_but_protects_service_configuration() {
        let service = json!({"apiVersion":"v1","kind":"Service","metadata":{"name":"kubernetes","namespace":"default"},"spec":{"clusterIP":"10.96.0.1","selector":{"app":"control-plane"},"ports":[{"port":443}]}});
        let service_cidr = json!({"apiVersion":"networking.k8s.io/v1","kind":"ServiceCIDR","metadata":{"name":"kubernetes"},"spec":{"cidrs":["10.96.0.0/12"]}});
        let mut baseline = BTreeMap::new();
        insert_snapshot(&mut baseline, &service).unwrap();
        insert_snapshot(&mut baseline, &service_cidr).unwrap();
        let resources = BTreeSet::from([
            "services".into(),
            "ipaddresses.networking.k8s.io".into(),
            "servicecidrs.networking.k8s.io".into(),
        ]);
        let initial = ClusterSnapshot::new(resources.clone(), baseline.clone()).unwrap();
        for (ip, namespace) in [
            ("10.96.125.85", "kds-finished-1234abcd"),
            ("10.96.39.184", "default"),
            ("2001:db8::1", "already-deleted"),
        ] {
            let allocation = json!({"apiVersion":"networking.k8s.io/v1","kind":"IPAddress","metadata":{"name":ip,"labels":{"ipaddress.kubernetes.io/managed-by":"ipallocator"}},"spec":{"parentRef":{"group":"","resource":"services","namespace":namespace,"name":"old-service"}}});
            let mut observed = baseline.clone();
            insert_snapshot(&mut observed, &allocation).unwrap();
            assert_eq!(
                baseline, observed,
                "Service allocations may outlive any namespace, not just active tasks"
            );
            let snapshot = ClusterSnapshot::new(resources.clone(), observed).unwrap();
            assert_eq!(snapshot.fingerprint, initial.fingerprint);
            assert!(snapshot
                .inventory
                .resources
                .contains("ipaddresses.networking.k8s.io"));
        }
        for (object, path, value) in [
            (&service, "/spec/clusterIP", json!("10.96.0.2")),
            (&service, "/spec/selector/app", json!("unexpected")),
            (&service_cidr, "/spec/cidrs", json!(["10.97.0.0/16"])),
        ] {
            let mut changed = object.clone();
            *changed.pointer_mut(path).unwrap() = value;
            let mut observed = baseline.clone();
            insert_snapshot(&mut observed, &changed).unwrap();
            assert_ne!(
                baseline, observed,
                "Service desired config and ServiceCIDR remain protected"
            );
        }
        let custom_allocation = json!({"apiVersion":"example.io/v1","kind":"IPAddress","metadata":{"name":"desired-address"},"spec":{"parentRef":{"resource":"services","namespace":"default","name":"example"}}});
        let mut observed = baseline.clone();
        insert_snapshot(&mut observed, &custom_allocation).unwrap();
        assert_ne!(
            baseline, observed,
            "Same-named custom kinds are not allocator records"
        );
    }

    #[test]
    fn baseline_ignores_certificate_request_lifecycle_not_certificate_configuration() {
        let configured = json!({"apiVersion":"certificates.k8s.io/v1","kind":"ClusterTrustBundle","metadata":{"name":"trust"},"spec":{"trustBundle":"trusted-ca"}});
        let request = json!({"apiVersion":"certificates.k8s.io/v1","kind":"CertificateSigningRequest","metadata":{"name":"node-bootstrap"},"spec":{"signerName":"kubernetes.io/kube-apiserver-client-kubelet","request":"csr"},"status":{"conditions":[{"type":"Approved"}]}});
        let mut baseline = BTreeMap::new();
        insert_snapshot(&mut baseline, &configured).unwrap();
        for state in [
            Value::Null,
            json!({"conditions":[{"type":"Approved"}]}),
            json!({"certificate":"issued"}),
        ] {
            let mut observed = baseline.clone();
            let mut request = request.clone();
            request["status"] = state;
            insert_snapshot(&mut observed, &request).unwrap();
            assert_eq!(
                baseline, observed,
                "CSR creation/approval/issuance/GC is not desired configuration"
            );
        }
        let mut changed = configured.clone();
        changed["spec"]["trustBundle"] = json!("different-ca");
        let mut observed = BTreeMap::new();
        insert_snapshot(&mut observed, &changed).unwrap();
        assert_ne!(
            baseline, observed,
            "Desired certificate trust must remain protected"
        );
    }

    #[test]
    fn baseline_ignores_only_bootstrap_signatures_not_discovery_configuration() {
        let configured = json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"cluster-info","namespace":"kube-public"},"data":{"kubeconfig":"trusted-server-and-ca"}});
        let mut baseline = BTreeMap::new();
        insert_snapshot(&mut baseline, &configured).unwrap();
        let mut signed = configured.clone();
        signed["data"]["jws-kubeconfig-07401b"] = json!("generated-signature");
        let mut observed = BTreeMap::new();
        insert_snapshot(&mut observed, &signed).unwrap();
        assert_eq!(
            baseline, observed,
            "Expiring bootstrap-token signatures are controller output"
        );
        signed["data"]["kubeconfig"] = json!("different-server-or-ca");
        observed.clear();
        insert_snapshot(&mut observed, &signed).unwrap();
        assert_ne!(baseline, observed);
        for (name, namespace) in [("other", "kube-public"), ("cluster-info", "kds-system")] {
            let mut original = configured.clone();
            original["metadata"]["name"] = json!(name);
            original["metadata"]["namespace"] = json!(namespace);
            let mut changed = original.clone();
            changed["data"]["jws-kubeconfig-07401b"] = json!("desired-data");
            let mut first = BTreeMap::new();
            let mut second = BTreeMap::new();
            insert_snapshot(&mut first, &original).unwrap();
            insert_snapshot(&mut second, &changed).unwrap();
            assert_ne!(first, second, "Other ConfigMap data must not be excluded");
        }
    }

    #[test]
    fn baseline_ignores_controller_churn_but_detects_configuration_changes() {
        let a = json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"dns","namespace":"kube-system","uid":"one","resourceVersion":"1","annotations":{"deployment.kubernetes.io/revision":"1"}},"spec":{"replicas":2},"status":{"readyReplicas":2}});
        let mut b = a.clone();
        b["metadata"]["uid"] = json!("two");
        b["metadata"]["resourceVersion"] = json!("900");
        b["metadata"]["annotations"]["deployment.kubernetes.io/revision"] = json!("5");
        b["status"]["readyReplicas"] = json!(0);
        let mut first = BTreeMap::new();
        let mut second = BTreeMap::new();
        insert_snapshot(&mut first, &a).unwrap();
        insert_snapshot(&mut second, &b).unwrap();
        assert_eq!(first, second);
        b["spec"]["replicas"] = json!(0);
        second.clear();
        insert_snapshot(&mut second, &b).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn kubeconfig_cannot_adopt_another_context_or_exec_plugin() {
        let context = "kind-kds-own";
        let mut config = json!({
            "current-context":context,
            "contexts":[{"name":context,"context":{"cluster":context,"user":context}}],
            "clusters":[{"name":context,"cluster":{"server":"https://127.0.0.1:12345","certificate-authority-data":"ca"}}],
            "users":[{"name":context,"user":{"client-certificate-data":"cert","client-key-data":"key"}}]
        });
        validate_kubeconfig(&config, context).unwrap();
        config["clusters"][0]["cluster"]["server"] = json!("https://work.example:6443");
        assert!(validate_kubeconfig(&config, context).is_err());
        config["clusters"][0]["cluster"]["server"] = json!("https://127.0.0.1:12345");
        config["users"][0]["user"]["exec"] = json!({"command":"host-program"});
        assert!(validate_kubeconfig(&config, context).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn negative_exec_requires_a_completed_process_not_an_api_failure() {
        use std::os::unix::process::ExitStatusExt;
        let success = ExitStatus::from_raw(0);
        let completed = CommandOutput {
            status: success,
            stdout: "blocked".into(),
            stderr: "\nTOKEN:1\n".into(),
        };
        assert_eq!(parse_exec_outcome(completed, "TOKEN").unwrap().code, 1);
        let failure = CommandOutput {
            status: ExitStatus::from_raw(256),
            stdout: String::new(),
            stderr: "Error from server: pod not found".into(),
        };
        assert!(parse_exec_outcome(failure, "TOKEN").is_err());
        let missing = CommandOutput {
            status: success,
            stdout: String::new(),
            stderr: "\nTOKEN:127\n".into(),
        };
        assert!(parse_exec_outcome(missing, "TOKEN").is_err());
        let no_sentinel = CommandOutput {
            status: success,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(parse_exec_outcome(no_sentinel, "TOKEN").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_kills_descendants_and_reports_failure() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & wait"]);
        let started = std::time::Instant::now();
        let result = run_command(command, None, Duration::from_millis(100), "test shell");
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn successful_command_does_not_wait_for_background_descendant_pipes() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & echo done"]);
        let started = std::time::Instant::now();
        let output = run_command(command, None, Duration::from_secs(2), "test shell").unwrap();
        assert_eq!(output.stdout.trim(), "done");
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn saved_sessions_and_optional_current_fail_closed_on_corruption() {
        let directory = tempfile::Builder::new()
            .prefix("kds-lab-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        assert!(engine.current_optional().unwrap().is_none());
        let namespace = "kds-test-1234abcd";
        let workspace = engine.root.join("workspaces").join(namespace);
        fs::create_dir_all(&workspace).unwrap();
        let session = LabSession {
            lab_id: "test".into(),
            namespace: namespace.into(),
            workspace,
            started_at: 1,
        };
        write_json(&engine.session_path(&session), &session).unwrap();
        write_json(&engine.root.join("session.json"), &session).unwrap();
        assert_eq!(
            engine.current_optional().unwrap().unwrap().namespace,
            namespace
        );
        let mut changed = session.clone();
        changed.started_at = 2;
        assert!(engine.verify_saved_session(&changed).is_err());
        fs::write(engine.root.join("session.json"), b"{broken").unwrap();
        assert!(engine.current_optional().is_err());
    }

    #[test]
    fn substitutions_apply_inside_nested_assertion_values() {
        let session = LabSession {
            lab_id: "test".into(),
            namespace: "kds-test-1234abcd".into(),
            workspace: PathBuf::from("workspace"),
            started_at: 1,
        };
        let value = substitute_json(
            json!({"subjects":[{"namespace":"{{namespace}}"}]}),
            &session,
        )
        .unwrap();
        assert_eq!(value["subjects"][0]["namespace"], session.namespace);
    }

    #[cfg(unix)]
    #[test]
    fn subprocesses_use_app_owned_docker_config() {
        let directory = tempfile::Builder::new()
            .prefix("kds-docker-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        let output = engine
            .run(
                "sh",
                &["-c".into(), "printf '%s' \"$DOCKER_CONFIG\"".into()],
                None,
                None,
                QUICK,
            )
            .unwrap()
            .checked("Inspect test process environment")
            .unwrap();
        assert_eq!(output, path_string(&engine.root.join("docker")).unwrap());
        let config: Value = read_json(&engine.root.join("docker/config.json")).unwrap();
        assert_eq!(config, json!({"auths":{}}));
    }

    #[test]
    fn explicit_docker_config_override_is_read_without_modification() {
        let directory = tempfile::Builder::new()
            .prefix("kds-docker-test-")
            .tempdir_in(".")
            .unwrap();
        let selected = directory.path().join("authenticated");
        fs::create_dir(&selected).unwrap();
        let original =
            b"{\"auths\":{\"registry.example\":{}},\"credsStore\":\"deliberately-selected\"}\n";
        fs::write(selected.join("config.json"), original).unwrap();
        let root = directory.path().join("app");
        let result = prepare_docker_config(&root, Some(selected.clone())).unwrap();
        assert_eq!(result, selected.canonicalize().unwrap());
        assert_eq!(fs::read(selected.join("config.json")).unwrap(), original);
        assert!(!root.join("docker").exists());
        let missing = directory.path().join("missing");
        assert!(prepare_docker_config(&root, Some(missing.clone())).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn bundled_catalog_is_valid() {
        LabCatalog::load_bundled().unwrap();
    }

    #[test]
    fn recreation_guard_preserves_registered_tasks_even_without_current_session() {
        let directory = tempfile::Builder::new()
            .prefix("kds-recreation-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        engine.ensure_no_sessions_for_recreation().unwrap();
        let mut saved = Vec::new();
        for namespace in ["kds-first-1234abcd", "kds-second-1234abcd"] {
            let lab_id = namespace
                .strip_prefix("kds-")
                .unwrap()
                .strip_suffix("-1234abcd")
                .unwrap();
            let workspace = engine.root.join("workspaces").join(namespace);
            fs::create_dir_all(&workspace).unwrap();
            let session = LabSession {
                lab_id: lab_id.into(),
                namespace: namespace.into(),
                workspace,
                started_at: 1,
            };
            let path = engine.session_path(&session);
            write_json(&path, &session).unwrap();
            saved.push((path.clone(), fs::read(path).unwrap()));
        }
        assert!(engine.current_optional().unwrap().is_none());
        let error = engine
            .ensure_no_sessions_for_recreation()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("recorded active sessions") && error.contains("preserved"),
            "{error}"
        );
        for (path, bytes) in saved {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
        assert!(!engine.root.join("session.json").exists());
    }

    #[test]
    fn recreation_guard_fails_closed_for_current_or_corrupt_session_artifacts() {
        for location in ["current", "registry", "credentials"] {
            let directory = tempfile::Builder::new()
                .prefix("kds-recreation-test-")
                .tempdir_in(".")
                .unwrap();
            let engine = LabEngine::new(directory.path().join("data")).unwrap();
            let path = match location {
                "current" => engine.root.join("session.json"),
                "registry" => engine.root.join("sessions").join("broken.json"),
                _ => engine.root.join("sessions").join("orphaned.kubeconfig"),
            };
            let bytes = b"retained diagnostic state";
            private_write(&path, bytes).unwrap();
            let error = engine
                .ensure_no_sessions_for_recreation()
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("recorded active sessions"),
                "{location}: {error}"
            );
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn training_start_refuses_an_existing_session_without_replacing_it() {
        let directory = tempfile::Builder::new()
            .prefix("kds-training-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        let namespace = "kds-test-1234abcd";
        let workspace = engine.root.join("workspaces").join(namespace);
        fs::create_dir_all(&workspace).unwrap();
        let current = LabSession {
            lab_id: "test".into(),
            namespace: namespace.into(),
            workspace,
            started_at: 1,
        };
        write_json(&engine.session_path(&current), &current).unwrap();
        write_json(&engine.root.join("session.json"), &current).unwrap();
        let pointer = fs::read(engine.root.join("session.json")).unwrap();
        let registry = fs::read(engine.session_path(&current)).unwrap();
        let catalog = LabCatalog::load_bundled().unwrap();
        let error = engine.start_training(&catalog.labs[0]).unwrap_err();
        assert!(error.to_string().contains("stop/reset the current lab"));
        assert!(error.to_string().contains(namespace));
        assert_eq!(fs::read(engine.root.join("session.json")).unwrap(), pointer);
        assert_eq!(fs::read(engine.session_path(&current)).unwrap(), registry);
        assert_eq!(engine.current().unwrap().namespace, namespace);
        engine.lock().unwrap();
    }

    #[test]
    fn engine_lock_contends_and_keeps_the_same_file_after_unlock() {
        let directory = tempfile::Builder::new()
            .prefix("kds-lock-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        let other = LabEngine::new(directory.path().join("data")).unwrap();
        let lock_path = engine.root.join("engine.lock");
        let held = engine.lock().unwrap();
        let error = other
            .lock()
            .err()
            .expect("Concurrent engine operation acquired the lock");
        assert!(error
            .to_string()
            .contains("Another engine operation is running"));
        #[cfg(unix)]
        assert!(error.to_string().contains(&std::process::id().to_string()));
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&lock_path).unwrap().ino()
        };
        drop(held);
        assert!(
            lock_path.is_file(),
            "Unlock must not unlink the shared lock inode"
        );
        let second = other.lock().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&lock_path).unwrap().ino(), inode);
        }
        drop(second);
        assert!(lock_path.is_file());
    }

    #[test]
    fn engine_lock_child_exit_helper() {
        let Some(root) = std::env::var_os("KDS_TEST_LOCK_DIR") else {
            return;
        };
        let engine = LabEngine::new(PathBuf::from(root)).unwrap();
        let _held = engine.lock().unwrap();
        std::process::exit(0);
    }

    #[test]
    fn engine_lock_is_released_when_child_exits_without_drop() {
        let directory = tempfile::Builder::new()
            .prefix("kds-lock-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "lab::tests::engine_lock_child_exit_helper",
                "--nocapture",
            ])
            .env("KDS_TEST_LOCK_DIR", &engine.root);
        run_command(command, None, QUICK, "lock test child")
            .unwrap()
            .checked("Child exits with a held engine lock")
            .unwrap();
        let path = engine.root.join("engine.lock");
        assert!(
            path.is_file(),
            "Child did not leave its diagnostic lock file"
        );
        let previous_pid = fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert_ne!(previous_pid, std::process::id());
        let held = engine
            .lock()
            .expect("A crashed process must not leave the engine locked");
        drop(held);
        assert!(path.is_file());
        assert_eq!(
            fs::read_to_string(path).unwrap().trim(),
            std::process::id().to_string()
        );
    }

    #[test]
    fn ready_session_timestamp_excludes_setup_and_updates_both_saved_records() {
        let directory = tempfile::Builder::new()
            .prefix("kds-lab-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        let namespace = "kds-test-1234abcd";
        let workspace = engine.root.join("workspaces").join(namespace);
        fs::create_dir_all(&workspace).unwrap();
        let mut session = LabSession {
            lab_id: "test".into(),
            namespace: namespace.into(),
            workspace,
            started_at: 1,
        };
        write_json(&engine.session_path(&session), &session).unwrap();
        write_json(&engine.root.join("session.json"), &session).unwrap();
        assert_eq!(
            engine.current().unwrap().started_at,
            1,
            "Diagnostic setup time was lost"
        );
        let ready_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        engine.complete_session_setup(&mut session).unwrap();
        assert!(session.started_at >= ready_at);
        let registered: LabSession = read_json(&engine.session_path(&session)).unwrap();
        assert_eq!(registered.started_at, session.started_at);
        assert_eq!(engine.current().unwrap().started_at, session.started_at);
        engine.verify_saved_session(&session).unwrap();
    }

    #[test]
    fn image_preload_uses_single_platform_archive_and_cleans_it_up() {
        let directory = tempfile::Builder::new()
            .prefix("kds-image-test-")
            .tempdir_in(".")
            .unwrap();
        let mut imported = false;
        preload_lab_image(
            directory.path(),
            "kds-owned",
            "nginx:1.27-alpine",
            "linux/amd64",
            |program, args| {
                if program == "docker" && args[0] == "pull" {
                    ensure!(args
                        .windows(2)
                        .any(|pair| pair == ["--platform", "linux/amd64"]));
                } else if program == "docker" && args[0] == "image" {
                    ensure!(args[1] == "save");
                    ensure!(args
                        .windows(2)
                        .any(|pair| pair == ["--platform", "linux/amd64"]));
                    let output = args
                        .windows(2)
                        .find(|pair| pair[0] == "--output")
                        .context("Archive output is required")?;
                    fs::write(&output[1], b"single-platform-image")?;
                } else if program == "kind" {
                    ensure!(
                        args[1] == "image-archive",
                        "Docker 29 multi-platform archive has missing content"
                    );
                    ensure!(args.windows(2).any(|pair| pair == ["--name", "kds-owned"]));
                    let archive = Path::new(args.last().context("Missing archive path")?);
                    ensure!(
                        archive.starts_with(directory.path()),
                        "Archive escaped app directory"
                    );
                    ensure!(fs::read(archive)? == b"single-platform-image");
                    imported = true;
                } else {
                    bail!("Unexpected preload command");
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(imported);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn image_preload_fails_closed_and_removes_archives_on_every_failure() {
        for fail_at in 1..=3 {
            let directory = tempfile::Builder::new()
                .prefix("kds-image-test-")
                .tempdir_in(".")
                .unwrap();
            let mut calls = 0;
            let result = preload_lab_image(
                directory.path(),
                "kds-owned",
                "busybox:1.37.0",
                "linux/arm64",
                |program, args| {
                    calls += 1;
                    if calls == fail_at {
                        bail!("simulated {program} failure");
                    }
                    if program == "docker" && args[0] == "image" {
                        let output = args.windows(2).find(|pair| pair[0] == "--output").unwrap();
                        fs::write(&output[1], b"arm64-archive")?;
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(calls, fail_at, "Preload continued after a failed command");
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn daemon_platform_detection_does_not_guess_or_use_the_cli_architecture() {
        assert_eq!(
            native_docker_platform("linux/amd64\n").unwrap(),
            "linux/amd64"
        );
        assert_eq!(
            native_docker_platform("linux/x86_64").unwrap(),
            "linux/amd64"
        );
        assert_eq!(
            native_docker_platform("linux/arm64").unwrap(),
            "linux/arm64"
        );
        assert_eq!(
            native_docker_platform("linux/aarch64").unwrap(),
            "linux/arm64"
        );
        for unsupported in ["", "amd64", "windows/amd64", "linux/386", "linux/riscv64"] {
            assert!(native_docker_platform(unsupported).is_err());
        }
    }

    #[test]
    fn image_references_allow_only_owned_tag_build_and_cluster_implicit_load() {
        for command in [
            vec![
                "docker",
                "build",
                "--tag",
                "kds-{{namespace}}:v1",
                "{{workspace}}",
            ],
            vec!["kind", "load", "docker-image", "kds-{{namespace}}:v1"],
        ] {
            validate_reference_command(&command.into_iter().map(str::to_owned).collect::<Vec<_>>())
                .unwrap();
        }
        for command in [
            vec!["docker", "run", "nginx:1.27-alpine"],
            vec!["docker", "build", "-t", "production:v1", "."],
            vec![
                "docker",
                "build",
                "-t",
                "kds-{{namespace}}:v1",
                "--network=host",
                ".",
            ],
            vec![
                "kind",
                "load",
                "docker-image",
                "kds-{{namespace}}:v1",
                "--name",
                "work",
            ],
        ] {
            assert!(validate_reference_command(
                &command.into_iter().map(str::to_owned).collect::<Vec<_>>()
            )
            .is_err());
        }
    }

    #[test]
    fn certificate_fixtures_and_checks_are_namespaced_and_api_specific() {
        for kind in ["Issuer", "Certificate"] {
            let mut object =
                json!({"apiVersion":"cert-manager.io/v1","kind":kind,"metadata":{"name":"tls"}});
            validate_fixture(&mut object, "kds-test").unwrap();
            assert_eq!(object["metadata"]["namespace"], "kds-test");
            object["apiVersion"] = json!("impostor.example/v1");
            assert!(validate_fixture(&mut object, "kds-test").is_err());
        }
        for resource in [
            "issuer",
            "issuers.cert-manager.io",
            "certificate",
            "certificates.cert-manager.io",
        ] {
            validate_resource_name(resource).unwrap();
        }
        assert!(validate_resource_name("clusterissuers.cert-manager.io").is_err());
        let mut cluster = json!({"apiVersion":"cert-manager.io/v1","kind":"ClusterIssuer","metadata":{"name":"escape"}});
        assert!(validate_fixture(&mut cluster, "kds-test").is_err());
    }

    #[test]
    fn multi_document_dry_run_output_validates_every_object_strictly() {
        let first = json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"first"}});
        let second = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"second"}});
        let stream = format!("{first}\n{second}\n");
        let mut parsed = parse_fixture_output(&stream).unwrap();
        validate_fixture(&mut parsed, "kds-test").unwrap();
        assert_eq!(parsed["items"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["items"][1]["metadata"]["namespace"], "kds-test");
        let forbidden = json!({"apiVersion":"v1","kind":"Namespace","metadata":{"name":"work"}});
        let mut parsed = parse_fixture_output(&format!("{first}\n{forbidden}")).unwrap();
        assert!(validate_fixture(&mut parsed, "kds-test").is_err());
        assert!(parse_fixture_output(&format!("{first}\n{{truncated")).is_err());
        assert!(parse_fixture_output(&format!("{first}\nnot-json")).is_err());
        assert!(parse_fixture_output("").is_err());
    }

    #[test]
    fn image_build_context_must_stay_inside_workspace() {
        let directory = tempfile::Builder::new()
            .prefix("kds-build-test-")
            .tempdir_in(".")
            .unwrap();
        let workspace = directory.path().join("workspace");
        let outside = directory.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("Dockerfile"), "FROM busybox:1.37.0\n").unwrap();
        fs::write(outside.join("Dockerfile"), "FROM busybox:1.37.0\n").unwrap();
        let workspace = workspace.canonicalize().unwrap();
        assert_eq!(validate_build_context(&workspace, ".").unwrap(), workspace);
        assert!(validate_build_context(&workspace, "../outside").is_err());
        assert!(validate_build_context(&workspace, "https://example.test/context").is_err());
        assert!(app_image_namespace("registry.example/production:v1").is_err());
        assert!(app_image_namespace("kds-kds-test-1234abcd:latest").is_err());
        assert_eq!(
            app_image_namespace("kds-kds-test-1234abcd:v1").unwrap(),
            "kds-test-1234abcd"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.canonicalize().unwrap(), workspace.join("escape"))
                .unwrap();
            assert!(validate_build_context(&workspace, ".").is_err());
        }
    }

    #[test]
    fn locally_built_image_loader_never_pulls_from_a_registry() {
        let directory = tempfile::Builder::new()
            .prefix("kds-image-test-")
            .tempdir_in(".")
            .unwrap();
        let mut imported = false;
        load_image_archive(
            directory.path(),
            "kds-owned",
            "kds-kds-test-1234abcd:v1",
            "linux/amd64",
            |program, args| {
                if program == "docker" {
                    ensure!(
                        args[0] == "image" && args[1] == "save",
                        "Local image must never be pulled"
                    );
                    let output = args.windows(2).find(|pair| pair[0] == "--output").unwrap();
                    fs::write(&output[1], b"local-app-image")?;
                } else {
                    ensure!(program == "kind" && args[1] == "image-archive");
                    imported = true;
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(imported);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn public_image_load_rejects_another_namespace_before_any_cluster_command() {
        let directory = tempfile::Builder::new()
            .prefix("kds-image-test-")
            .tempdir_in(".")
            .unwrap();
        let engine = LabEngine::new(directory.path().join("data")).unwrap();
        let namespace = "kds-test-1234abcd";
        let workspace = engine.root.join("workspaces").join(namespace);
        fs::create_dir_all(&workspace).unwrap();
        let session = LabSession {
            lab_id: "test".into(),
            namespace: namespace.into(),
            workspace,
            started_at: 1,
        };
        write_json(&engine.session_path(&session), &session).unwrap();
        write_json(&engine.root.join("session.json"), &session).unwrap();
        let error = engine.load_image("kds-kds-other-5678abcd:v1").unwrap_err();
        assert!(error.to_string().contains("current owned namespace"));
    }
}
