# Kubernetes Drill Sergeant

A Rust TUI and CLI for **CKAD preparation**: pre-generated theory, source-backed
adversarial review, command muscle-memory drills, real Kubernetes labs, and
timed mock exams. Copilot is a hint-only tutor, never the cluster operator.

CKA, CKS, and broader platform mastery remain future scope. This project is
independent of `linux-drill-sergeant`.

## Run on Windows with WSL 2

The application and labs run inside Linux; Windows remains the host.

From PowerShell in this directory:

```powershell
.\scripts\run.ps1 doctor
.\scripts\run.ps1
```

The launcher uses the `Ubuntu` WSL distribution. Set `KDS_WSL_DISTRO` to choose
another distribution. Rust and a working Docker-compatible engine must be
installed inside that distribution, or Docker Desktop's WSL integration enabled.
Do not install two competing daemons into the same environment.

Inside WSL:

```bash
# Required system packages: a C compiler/linker, curl, tar, CA certificates,
# and a working Docker engine accessible to your user.
# Install a terminal editor such as vim if your distribution has none.

# Install Rust using https://rustup.rs/ if it is missing, then:
. "$HOME/.cargo/env"
bash scripts/bootstrap-wsl.sh
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
cargo run --locked -- doctor --require-labs
cargo run --locked --
```

The bootstrap script installs checksum-verified kind, kubectl, and Helm into
`~/.local/bin`. It does not silently install a system daemon or modify your
shell profile. A first build and cluster creation require internet access.

For a reusable binary:

```bash
cargo install --path . --locked
kds
```

## Learning workflow

Use the function keys to switch views:

| Key | View | Actions |
| --- | --- | --- |
| F1 | Theory | Up/Down lesson, Left/Right section, `q` prediction questions |
| F2 | Drills | Type a command, Enter check, Ctrl+N next, Ctrl+R reveal |
| F3 | Labs | `c` create cluster, Enter prepare, `g` grade, `r` twice reset, `x` twice stop |
| F4 | Mock | `s` start, Up/Down task, `f` flag, `g` twice submit |
| F5 | Shell | Real PTY with interactive bash, completion, history, and editors |
| F6 | Coach | Describe your hypothesis; Enter requests conceptual guidance |
| F7 | Progress | Independent outcomes, assistance, and delayed reviews |
| F8 | Help | Controls and lab boundaries |
| F9 | Hint | Authored hint; forfeits independent credit for this attempt |
| F10 | Quit | Preserves learning state and the running exam deadline |

PageUp/PageDown scroll text. Ctrl+U clears a typed answer. Function keys are
reserved by the application, including when a shell program is running.

Theory is divided into short sections with predictions, misconceptions, and
official references. Written reflections are explicitly **self-assessment**, not
proof that a practical skill has been mastered.

Command drills do not execute commands. They normalize supported resource
aliases, equivalent short/long flags, quoting, and flag order. They are focused
syntax exercises, not a complete shell or a judge of every semantically
equivalent Kubernetes command. Practical labs accept different approaches when
the resulting state satisfies the requirements.

Pasting into a TUI syntax drill, using hints, revealing an answer, or asking for
lab coaching makes that attempt assisted. Independent successes are scheduled
for later review; failures and assisted attempts return sooner. New drills
interleave domains, while due weaknesses take priority. Immediate repetitions
cannot inflate a delayed-retention streak. A single completion is not mastery.

## Real lab environment

```bash
kds cluster create
kds cluster status
kds lab list
kds lab start <lab-id>
kds shell
# Perform the requested work; exit the shell when ready.
kds lab check
kds lab reset
kds lab stop
```

The controller owns a dedicated kind cluster and kubeconfig under the app's data
directory. It does not use or change your normal kubeconfig. Lab resources live
in uniquely named namespaces. Networking and ingress exercises require the
cluster's policy-enforcing CNI and Traefik ingress controller. The profile also
provides metrics-server and cert-manager for application metrics and namespaced
custom-resource exercises.

The 28 authored labs cover workload design, StatefulSets and DaemonSets, rollouts and rollback, Helm,
Kustomize, troubleshooting, configuration and security contexts, quotas, storage,
Services, Ingress, NetworkPolicy, image building, and consuming an operator.
They are original exercises, not recalled certification questions.

For image-building tasks, use the workspace's Dockerfile and the exact image tag
given in the objective, then load it into the owned cluster:

```bash
docker build --tag "kds-$KDS_NAMESPACE:v1" .
kds lab image-load "kds-$KDS_NAMESPACE:v1"
```

The trainer is available on the lab shell's PATH. Its data-directory environment
is preserved so the helper targets the same owned cluster, including in a timed
mock. Docker operations use a private configuration by default, avoiding changes
to your personal Docker credentials. `KDS_DOCKER_CONFIG` explicitly opts into
another Docker configuration directory.

The shell is a **real host shell, not a security sandbox**. The private kubeconfig
prevents accidental default-cluster selection; it does not prevent deliberate
access to other host files or credentials. Use only trusted practice commands.

For another terminal:

```bash
eval "$(kds lab env)"
cd "$KDS_WORKSPACE"
```

Do not use the generated environment for work clusters. `KDS_NODE_IMAGE` can
select another kind-compatible image when intentionally testing a different
version. The default profile and bootstrap tooling target Kubernetes v1.37,
verified against official exam information on 2026-12-18; exam versions change.

Namespace-scoped labs can be reset independently. For a known clean cluster-wide
baseline, explicitly rebuild:

```bash
kds cluster destroy --yes
kds cluster create
```

Progress is separate from the cluster and survives recreation. Cleanup refuses
unowned environments rather than adopting an existing personal/work cluster.
Changes to the baseline capability profile recreate only the verified owned
cluster; learner progress is retained.
Automatic replacement is refused while lab sessions are registered, so preparing
another mock task cannot erase earlier tasks. If infrastructure genuinely drifts,
stop or abort practice before explicitly rebuilding the owned cluster.

Only one training lab is active at a time. Stop it before preparing another lab
or a mock; this prevents hidden, abandoned namespaces from accumulating. Mock
tasks intentionally coexist and are cleaned up together with `exam abort`.

## Copilot coach

Install and authenticate Copilot CLI separately. The app searches for `copilot`
and then `copilot.exe`, allowing an authenticated Windows installation to be used
from WSL when Windows interoperability is available.

Set `KDS_COPILOT` to an executable path if needed. No shell command string is
evaluated to launch it.

```bash
kds coach --lesson <lesson-id> "Why can a running Pod still receive no traffic?"
```

The adapter disables model-visible tools, built-in MCP tools, custom
instructions, and interactive question tools. It does not send reference
solutions, hidden grading checks, kubeconfig contents, or terminal history.
Only published lesson context, the objective/permitted hints, and your typed
question/chat history are supplied.

The CLI still uses your Copilot account and its applicable managed policies.
Generated text is not a security boundary: the app withholds code-like replies,
but cannot mathematically guarantee that every natural-language answer is
non-revealing. Authored hints remain available offline. Authentication,
availability, and response-format errors are displayed explicitly.

## CKAD mock mode

```bash
kds exam start
kds exam task 1
kds shell
kds exam flag 1
kds exam status
kds exam submit
kds exam status
kds exam abort --yes
```

A default mock has 15 original performance-based tasks across all five CKAD
domains and a persistent 120-minute deadline. Preparation does not consume exam
time. Lessons, drills, coaching, hints, reference fixes, and intermediate training
grades are blocked until submission or abort.

After submission, review the results and run `kds exam abort --yes` (or press
`a` twice in F4) to remove that mock's namespaces before starting another mock.

Tasks are isolated by namespace in one practice cluster. The shell uses the
selected task's namespace. The TUI closes its shell at expiry and submits for
grading; CLI users submit after the deadline. Restarting the app does not restart
the clock.

Scores use domain weighting and partial practical checks. They are training
feedback, **not an official score prediction**. Follow current Linux Foundation
documentation-access rules yourself; the app does not reproduce or enforce the
secure browser, proctoring, or every restriction of the real exam.

The [official technical instructions](https://docs.linuxfoundation.org/tc-docs/certification/tips-cka-and-ckad)
currently require entering a designated SSH host for each task. This trainer uses
the local WSL shell and task-specific kubeconfigs instead; it reproduces workload
behavior and timed assessment, not that remote-host topology.

Never use this app or Copilot during an actual certification exam.

## Scriptable practice and progress

```bash
kds learn
kds learn <lesson-id> --section 1
kds question <lesson-id> --index 1
kds question <lesson-id> --index 1 --answer "My prediction..."
kds drill list
kds drill next
kds drill check 'kubectl ...'
kds drill hint
kds progress
kds progress --json
```

Data defaults to the platform's local application-data directory. `--data-dir`
or `KDS_DATA_DIR` selects another directory. Progress updates are locked and
atomically replaced; corrupt state is reported rather than silently discarded.

## Content quality and validation

`content/ckad.json` contains the pre-generated curriculum and drills.
`content/review.json` records independent adversarial review, official sources
checked, per-lesson verdicts, and the exact content SHA-256. The application
refuses to teach theory that lacks approval for its bundled revision.

`content/labs.json` contains setup, objectives, hints, hidden checks, assets, and
reference fixes. References are bundled for development and explicit remediation;
they are not passed to the tutor. This self-study app is not tamper-proof.

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo run --locked -- validate

# These commands provision/change only the app-owned practice environment:
kds lab verify <lab-id>
kds lab verify --all
```

Live verification requires each initial state to fail at least one check, the
reference fix to pass all checks, and cleanup to succeed. Evidence is written to
`lab-validation.json` in the data directory, with the exact lab-catalog SHA-256
and per-lab results. Reference validation does not award learner mastery.
Applying `kds lab reveal --yes` is explicit remediation and marks the attempt
assisted.

## Scope and limitations

The current application is CKAD-only. It does not promise CKA node-recovery labs,
CKS host hardening, or production-environment isolation. Cluster images and
network components require maintenance as Kubernetes evolves.

Theory is published only after source-backed adversarial review. Runtime
Copilot-generated lab authoring is not enabled: new exercise packages must pass
the same review and executable validation as bundled labs before publication.
