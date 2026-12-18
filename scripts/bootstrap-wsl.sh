#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != Linux ]]; then
    printf 'Run this script inside WSL 2 or Linux.\n' >&2
    exit 1
fi

for tool in curl tar sha256sum docker; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        printf 'Missing %s. Install build-essential, curl, ca-certificates and a Docker-compatible runtime first.\n' "$tool" >&2
        exit 1
    fi
done
docker info >/dev/null

case "$(uname -m)" in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) printf 'Unsupported architecture: %s\n' "$(uname -m)" >&2; exit 1 ;;
esac

bin="$HOME/.local/bin"
mkdir -p "$bin"
tmp="$(mktemp -d)"
trap 'rm -f "$tmp/kind" "$tmp/kind.sha256sum" "$tmp/kubectl" "$tmp/kubectl.sha256" "$tmp/helm.tar.gz" "$tmp/helm.sha256sum"; rmdir "$tmp" 2>/dev/null || true' EXIT

kind_version=v0.33.0
kubectl_version=v1.37.0
helm_version=v4.3.3

printf 'Installing kind %s, kubectl %s, Helm %s into %s\n' \
    "$kind_version" "$kubectl_version" "$helm_version" "$bin"

curl -fLSs "https://github.com/kubernetes-sigs/kind/releases/download/$kind_version/kind-linux-$arch" -o "$tmp/kind"
curl -fLSs "https://github.com/kubernetes-sigs/kind/releases/download/$kind_version/kind-linux-$arch.sha256sum" -o "$tmp/kind.sha256sum"
printf '%s  %s\n' "$(awk '{print $1}' "$tmp/kind.sha256sum")" "$tmp/kind" | sha256sum -c -
install -m 0755 "$tmp/kind" "$bin/kind"

curl -fLSs "https://dl.k8s.io/release/$kubectl_version/bin/linux/$arch/kubectl" -o "$tmp/kubectl"
curl -fLSs "https://dl.k8s.io/release/$kubectl_version/bin/linux/$arch/kubectl.sha256" -o "$tmp/kubectl.sha256"
printf '%s  %s\n' "$(cat "$tmp/kubectl.sha256")" "$tmp/kubectl" | sha256sum -c -
install -m 0755 "$tmp/kubectl" "$bin/kubectl"

archive="helm-$helm_version-linux-$arch.tar.gz"
curl -fLSs "https://get.helm.sh/$archive" -o "$tmp/helm.tar.gz"
curl -fLSs "https://get.helm.sh/$archive.sha256sum" -o "$tmp/helm.sha256sum"
printf '%s  %s\n' "$(awk '{print $1}' "$tmp/helm.sha256sum")" "$tmp/helm.tar.gz" | sha256sum -c -
tar -xzOf "$tmp/helm.tar.gz" "linux-$arch/helm" > "$bin/helm"
chmod 0755 "$bin/helm"

printf '\nAdd this directory to PATH in your shell profile:\nexport PATH="$HOME/.local/bin:$PATH"\n'
"$bin/kind" version
"$bin/kubectl" version --client
"$bin/helm" version --short
