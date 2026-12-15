#!/usr/bin/env bash
# Run from the repository root in the dev shell. Requires local Docker, BTF and cgroup v2.
set -euo pipefail
export KIND_EXPERIMENTAL_PROVIDER=docker DOCKER_CONTEXT=default
unset DOCKER_HOST
[[ $(docker context inspect default -f '{{.Endpoints.docker.Host}}') == unix://* ]]
[[ $(docker info -f '{{.CgroupVersion}}') == 2 ]]
name=ms-$(cat /proc/sys/kernel/random/uuid)
tmp=$(mktemp -d)
export KUBECONFIG=$tmp/config
testdir=$tmp/scenario/test
out=$tmp/scenario/out
k() { kubectl --context "kind-$name" --request-timeout=70s "$@"; }
cleanup() {
    if [[ $? != 0 && -s $KUBECONFIG ]]; then
        k get events --field-selector involvedObject.kind=Pod || true
        k logs collector || true
        k logs victim --previous || true
    fi
    if [[ -f $tmp/creating ]]; then kind delete cluster --name "$name"; fi
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
mkdir -p "$testdir/lib" "$out"

# Use the node's bundled pause image as a scratch filesystem. Copy only the Nix runtime libs.
cargo build --example kind_collector --bin microscope --message-format=json-render-diagnostics > "$tmp/build.json"
collector=$(jq -er 'select(.target.name == "kind_collector" and .executable != null) | .executable' "$tmp/build.json")
cli=$(jq -er 'select(.target.name == "microscope" and .executable != null) | .executable' "$tmp/build.json")
strip -o "$testdir/collector" "$collector"
ldd "$collector" | awk '$3 ~ /^\/nix\// {print $3}' | xargs cp -Lt "$testdir/lib"
CGO_ENABLED=0 go build -o "$testdir/victim" scripts/kind/victim.go

touch "$tmp/creating"
kind create cluster --name "$name" --wait 90s --config - <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
- role: control-plane
  extraMounts:
  - hostPath: $tmp/scenario
    containerPath: /scenario
EOF
wait_file() {
    local deadline=$((SECONDS + 45))
    until [[ -f $1 ]]; do
        if (( SECONDS >= deadline )); then echo "Timed out waiting for $1" >&2; return 1; fi
        sleep 0.2
    done
}
k create -f scripts/kind/collector.yaml
wait_file "$out/started"
k create -f scripts/kind/victim.yaml
k wait --for=condition=Ready pod/victim --timeout=45s
pid=$(docker top "$name-control-plane" -eo pid,args | awk '$2 == "/test/victim" {print $1}')
[[ $pid =~ ^[0-9]+$ ]]
echo "Triggering a 32 MiB cgroup OOM for host PID $pid"
printf %s "$pid" > "$testdir/trigger"
k wait --for=jsonpath='{.status.containerStatuses[0].restartCount}'=1 pod/victim --timeout=60s
k get pod victim -o json | jq -e '.status.containerStatuses[0].lastState.terminated | select(.reason == "OOMKilled" and .exitCode == 137)'
k wait --for=jsonpath='{.status.phase}'=Succeeded pod/collector --timeout=65s

query() { "$cli" "$@" --run "$out" --format json; }
query logs --event oom_kill --fields pid | jq -e --arg pid "$pid" '.rows[] | select((.pid | tostring) == $pid)' | tee "$tmp/oom.json"
query logs --event container_restart --fields pod | jq -e '.rows[] | select(.pod == "victim" and (.body | contains("restart_count=1 reason=OOMKilled")))'
query logs --event k8s_event --fields pod | jq -e --slurpfile oom "$tmp/oom.json" 'first(.rows[] | select(.pod == "victim" and .ts > $oom[0].ts and (.body | startswith("Started:"))))'
query metrics kind_restart_value --by pod | jq -e '.rows[] | select(.pod == "victim" and .last_value == 42)'
