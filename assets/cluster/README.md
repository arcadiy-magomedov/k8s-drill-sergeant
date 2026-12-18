# Disposable lab cluster

The Linux/WSL engine requires Docker (cgroup v2), kind >= 0.33, kubectl,
and curl on PATH. It never imports or merges a user's kubeconfig.
The default image is the digest-pinned kind v0.33 Kubernetes v1.37.0 image.
`KDS_NODE_IMAGE` can select another explicitly tagged/digested kind-compatible
image; changing it recreates the owned cluster on the next lab start.

Docker and kind commands, including lab terminals, use an app-owned
`docker/config.json` initialized with empty `auths`, not the user's
`~/.docker/config.json` or inherited `DOCKER_CONFIG`. This avoids WSL credential
helper dependencies such as `docker-credential-desktop.exe`. For deliberately
authenticated registries, set `KDS_DOCKER_CONFIG` to an existing Docker config
directory. The override is read without modification; the user's default
configuration is never edited. Retrying creation automatically recreates an
ownership-verified cluster whose initial provisioning did not finish.

Image preload detects the Docker daemon's Linux amd64/arm64 platform, pulls that
variant, and runs `docker image save --platform` into an app-owned temporary
archive before `kind load image-archive --name <owned-cluster>`. Docker API 1.48+
is required. This avoids incomplete multi-platform archives from Docker 29's
containerd image store. Archives are removed on success and failure; failed
pulls, exports, or imports abort provisioning rather than skipping preload.

The engine caches these manifests and the SHA-256-verified upstream Calico
v3.33.1 manifest under its data directory (tested upstream against Kubernetes
1.35, 1.36, and 1.37). Calico replaces kindnet and an actual
allow/deny/allow network probe verifies NetworkPolicy enforcement at creation.
Kind supplies the local-path provisioner; `storage.yaml` ensures its default
StorageClass. Traefik listens at `traefik.kds-system.svc.cluster.local:80` and
serves `ingressClassName: traefik`. No host ingress ports are exposed.

Each node has a read-only mount of the app's ownership marker. Cluster deletion
requires matching kind Docker labels and that exact mount on every node, even
when the API is broken. Namespace deletion additionally verifies its owner and
lab labels against the locally recorded session. Missing or altered ownership
fails closed.

A baseline covers cluster-scoped resources and infrastructure namespaces,
ignoring controller-generated status, credentials, endpoints, leases, and
resource versions, Calico IP allocations, and native Service IP allocations.
Multiple registered sessions may
coexist; their namespaces and dynamically provisioned volumes are excluded.
Each new lab checks health and the baseline. Drift, failed health, or profile
changes can recreate only the owned cluster when no sessions are registered.
Existing session records block automatic replacement, preserving earlier mock
tasks. Stop or abort practice before explicitly rebuilding a drifted cluster.
The engine never repairs or falls back to another context.
