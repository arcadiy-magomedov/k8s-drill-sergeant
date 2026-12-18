use crate::content::{Catalog, Drill};
use crate::progress::Progress;
use anyhow::{bail, Context, Result};

#[derive(Debug, Clone)]
pub struct DrillInstance {
    pub definition: Drill,
    pub prompt: String,
    pub answers: Vec<String>,
    pub namespace: String,
    pub name: String,
}

impl DrillInstance {
    pub fn new(definition: &Drill, seed: u64) -> Self {
        let colors = ["amber", "cedar", "coral", "indigo", "maple", "slate"];
        let namespace = format!("team-{}", colors[(seed % colors.len() as u64) as usize]);
        let name = format!(
            "app-{}",
            colors[((seed / 7 + 3) % colors.len() as u64) as usize]
        );
        let render = |text: &str| {
            text.replace("{{namespace}}", &namespace)
                .replace("{{name}}", &name)
                .replace("{{image}}", "nginx:1.27-alpine")
        };
        let mut answers = vec![render(&definition.command)];
        answers.extend(definition.alternatives.iter().map(|a| render(a)));
        Self {
            definition: definition.clone(),
            prompt: render(&definition.prompt),
            answers,
            namespace,
            name,
        }
    }

    pub fn check(&self, answer: &str) -> Result<bool> {
        let submitted = normalize(answer)?;
        for expected in &self.answers {
            if submitted
                == normalize(expected).with_context(|| {
                    format!("Invalid authored command for {}", self.definition.id)
                })?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn hint(&self, index: usize) -> Option<String> {
        self.definition.hints.get(index).map(|h| {
            h.replace("{{namespace}}", &self.namespace)
                .replace("{{name}}", &self.name)
                .replace("{{image}}", "nginx:1.27-alpine")
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct NormalizedCommand {
    program: String,
    positional: Vec<String>,
    flags: Vec<(String, Option<String>)>,
}

fn flag_name(flag: &str) -> &str {
    match flag {
        "-n" => "--namespace",
        "-o" => "--output",
        "-l" => "--selector",
        "-f" => "--filename",
        "-c" => "--container",
        "-A" => "--all-namespaces",
        "-w" => "--watch",
        "-i" => "--stdin",
        "-t" => "--tty",
        "-p" => "--previous",
        _ => flag,
    }
}

fn boolean_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--all"
            | "--all-namespaces"
            | "--watch"
            | "--force"
            | "--overwrite"
            | "--rm"
            | "--stdin"
            | "--tty"
            | "--previous"
            | "--all-containers"
            | "--show-labels"
            | "--allow-missing-template-keys"
            | "--wait"
            | "--atomic"
            | "--install"
            | "--create-namespace"
            | "--reuse-values"
            | "--ignore-not-found"
            | "--save-config"
            | "--timestamps"
            | "--containers"
            | "--no-headers"
            | "--show-kind"
    )
}

fn resource_alias(value: &str) -> String {
    let (head, tail) = value.split_once('/').unwrap_or((value, ""));
    let canonical = match head {
        "po" | "pods" => "pod",
        "deploy" | "deployments" => "deployment",
        "svc" | "services" => "service",
        "cm" | "configmaps" => "configmap",
        "secrets" => "secret",
        "sa" | "serviceaccounts" => "serviceaccount",
        "rs" | "replicasets" => "replicaset",
        "ds" | "daemonsets" => "daemonset",
        "sts" | "statefulsets" => "statefulset",
        "cj" | "cronjobs" => "cronjob",
        "jobs" => "job",
        "ing" | "ingresses" => "ingress",
        "netpol" | "networkpolicies" => "networkpolicy",
        "pvc" | "persistentvolumeclaims" => "persistentvolumeclaim",
        "ns" | "namespaces" => "namespace",
        _ => head,
    };
    if tail.is_empty() {
        canonical.to_string()
    } else {
        format!("{canonical}/{tail}")
    }
}

pub fn normalize(command: &str) -> Result<NormalizedCommand> {
    if command.contains(['\n', '\r']) {
        bail!("Enter one command on one line");
    }
    let words = shell_words::split(command).context("Unclosed quotation in command")?;
    let (program, rest) = words.split_first().context("Enter a command")?;
    if !matches!(program.as_str(), "kubectl" | "k" | "helm") {
        bail!("This drill expects kubectl (or k) or helm");
    }
    let mut positional = Vec::new();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if matches!(
            token.as_str(),
            "|" | ">" | ">>" | "<" | ";" | "&&" | "||" | "&"
        ) {
            bail!("This syntax drill expects a single command without shell operators");
        }
        if token == "--" {
            positional.extend(rest[i..].iter().cloned());
            break;
        }
        if token == "-it" || token == "-ti" {
            flags.push(("--stdin".to_string(), None));
            flags.push(("--tty".to_string(), None));
        } else if token.starts_with('-') {
            let patch = positional.first().is_some_and(|verb| verb == "patch");
            let canonical_flag = |name: &str| {
                if patch && name == "-p" {
                    "--patch".to_string()
                } else {
                    flag_name(name).to_string()
                }
            };
            let short = token.get(..2).unwrap_or(token);
            if token.len() > 2
                && matches!(short, "-n" | "-o" | "-l" | "-f" | "-c")
                && !token[2..].starts_with('=')
            {
                flags.push((canonical_flag(short), Some(token[2..].to_string())));
            } else if let Some((name, value)) = token.split_once('=') {
                let name = canonical_flag(name);
                let value = if boolean_flag(&name) && value == "true" {
                    None
                } else {
                    Some(value.to_string())
                };
                flags.push((name, value));
            } else {
                let name = canonical_flag(token);
                if boolean_flag(&name) {
                    flags.push((name, None));
                } else {
                    let value = rest
                        .get(i + 1)
                        .filter(|v| !v.starts_with('-'))
                        .with_context(|| format!("Flag {token} needs a value"))?;
                    flags.push((name, Some(value.clone())));
                    i += 1;
                }
            }
        } else {
            positional.push(token.clone());
        }
        i += 1;
    }
    if program != "helm" {
        if let Some(first) = positional.first() {
            let first_target = matches!(
                first.as_str(),
                "get"
                    | "describe"
                    | "delete"
                    | "edit"
                    | "patch"
                    | "label"
                    | "annotate"
                    | "scale"
                    | "create"
                    | "expose"
                    | "wait"
            ) || (matches!(first.as_str(), "logs" | "exec")
                && positional.get(1).is_some_and(|value| value.contains('/')));
            let second_target = first == "rollout"
                || (first == "set"
                    && positional.get(1).is_some_and(|action| {
                        matches!(
                            action.as_str(),
                            "image" | "resources" | "env" | "serviceaccount"
                        )
                    }));
            let index = if first_target {
                Some(1)
            } else if second_target {
                Some(2)
            } else {
                None
            };
            if let Some(resource) = index.and_then(|index| positional.get_mut(index)) {
                *resource = resource_alias(resource);
            }
        }
    }
    flags.sort();
    Ok(NormalizedCommand {
        program: if program == "k" {
            "kubectl".into()
        } else {
            program.clone()
        },
        positional,
        flags,
    })
}

pub fn next_drill<'a>(catalog: &'a Catalog, progress: &Progress, at: u64) -> Result<&'a Drill> {
    let previous_domain = progress
        .attempts
        .iter()
        .rev()
        .find(|attempt| attempt.kind == "drill")
        .and_then(|attempt| {
            catalog
                .drills
                .iter()
                .find(|drill| drill.id == attempt.item_id)
        })
        .map(|drill| drill.domain.as_str());
    catalog
        .drills
        .iter()
        .enumerate()
        .min_by_key(|(index, drill)| {
            let schedule = progress.schedules.get(&format!("drill:{}", drill.id));
            let same_domain = u8::from(previous_domain == Some(drill.domain.as_str()));
            match schedule {
                Some(s) if s.due_at <= at => (0, s.due_at, same_domain, *index),
                None => (1, 0, same_domain, *index),
                Some(s) => (2, s.due_at, same_domain, *index),
            }
        })
        .map(|(_, drill)| drill)
        .context("The curriculum contains no drills")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_position_flag_aliases_and_resource_aliases_are_equivalent() {
        assert_eq!(
            normalize("kubectl -n team-a get po -l app=web -o wide").unwrap(),
            normalize("k get pods --output=wide --namespace=team-a --selector=app=web").unwrap()
        );
    }

    #[test]
    fn wrong_target_or_extra_destructive_flags_are_not_accepted() {
        assert_ne!(
            normalize("kubectl delete pod web -n team-a").unwrap(),
            normalize("kubectl delete pod web --all -n team-a").unwrap()
        );
        assert_ne!(
            normalize("kubectl get pods -n team-a").unwrap(),
            normalize("kubectl get pods -n team-b").unwrap()
        );
    }

    #[test]
    fn joined_short_options_and_explicit_boolean_true_are_supported() {
        assert_eq!(
            normalize("kubectl get pods -nteam-a -owide --show-labels=true").unwrap(),
            normalize("k -n team-a get po --output wide --show-labels").unwrap()
        );
        assert_ne!(
            normalize("kubectl delete pod web --wait=false").unwrap(),
            normalize("kubectl delete pod web --wait").unwrap()
        );
    }

    #[test]
    fn patch_and_previous_logs_have_context_sensitive_short_flags() {
        assert_eq!(
            normalize("kubectl patch deploy/web -p '{\"spec\":{\"replicas\":2}}'").unwrap(),
            normalize("kubectl patch deployment/web --patch '{\"spec\":{\"replicas\":2}}'")
                .unwrap()
        );
        assert_eq!(
            normalize("kubectl logs patch -p").unwrap(),
            normalize("kubectl logs patch --previous").unwrap()
        );
        assert_eq!(
            normalize("kubectl set image deploy/web app=nginx:1.27-alpine").unwrap(),
            normalize("kubectl set image deployment/web app=nginx:1.27-alpine").unwrap()
        );
    }

    #[test]
    fn quoted_jsonpath_survives_parsing_and_argument_order_is_preserved() {
        assert_eq!(
            normalize("kubectl get pods -o 'jsonpath={.items[*].metadata.name}'").unwrap(),
            normalize("kubectl get pods --output=jsonpath={.items[*].metadata.name}").unwrap()
        );
        assert!(normalize("kubectl get pods && rm -rf /").is_err());
        assert!(normalize("kubectl get pods\nrm -rf /").is_err());
    }

    #[test]
    fn variations_change_names_without_changing_the_required_operation() {
        let catalog = Catalog::load().unwrap();
        for drill in &catalog.drills {
            let instance = DrillInstance::new(drill, 47);
            assert!(
                instance.check(&instance.answers[0]).unwrap(),
                "Invalid authored drill {}",
                drill.id
            );
            assert!(!instance.prompt.contains("{{"));
        }
    }

    #[test]
    fn scheduler_interleaves_new_domains_but_prioritizes_due_weaknesses() {
        let catalog = Catalog::load().unwrap();
        let first = &catalog.drills[0];
        let mut progress = Progress::default();
        progress.record(crate::progress::Attempt {
            kind: "drill".into(),
            item_id: first.id.clone(),
            passed: false,
            assisted: false,
            elapsed_seconds: 30,
            timestamp: 1000,
            details: String::new(),
        });
        assert_ne!(
            next_drill(&catalog, &progress, 1001).unwrap().domain,
            first.domain
        );
        assert_eq!(next_drill(&catalog, &progress, 1300).unwrap().id, first.id);
    }
}
