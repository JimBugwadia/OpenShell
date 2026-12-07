#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Runs the walkthrough in README.md: installs everything in one kind
# cluster and checks it, following the runbook's steps:
#   1. Create a kind cluster with Cilium as the CNI, so NetworkPolicy is
#      enforced, and install cert-manager and the Agent Sandbox controller.
#   2. Install the OpenShell gateway with its Helm chart and register it with
#      the CLI through a port-forward.
#   3. Issue the controller its own client certificate, install the
#      controller in its own namespace, opt in namespace agents with the
#      openshell.ai/workspace label, and check that the controller created
#      workspace agents as its manager and the CLI can't change it.
#   3a. Check the other namespace cases: a resource in a namespace without
#      the label is rejected, a second labeled namespace gets its own
#      workspace, a missing Secrets RoleBinding shows in provider status and
#      readiness, and two namespaces can't share a workspace.
#   4. Declare a provider, a template, and a sandbox; wait for all three to be
#      Ready and run a command in the sandbox.
#   5. Check that the sandbox's workload pod can't open connections directly,
#      while an ordinary pod can.
#   5a. With E2E_ARGOCD=1, deliver two sandboxes from a Helm chart with Argo
#      CD, and check sync, health, drift detection with self-heal, and prune.
#   6. Delete namespace agents and check that the gateway sandbox, template,
#      and provider are removed and the namespace finishes deleting.
# The CLI configuration lives in a temporary directory, so your registered
# gateways don't change. The script deletes the cluster unless
# E2E_KEEP_CLUSTER=1, and exits nonzero on any failed check.
#
# Environment:
#   E2E_CLUSTER            kind cluster name (default: openshell-e2e)
#   E2E_PORT               local port for the gateway port-forward (default: 18080)
#   E2E_RELEASE            install the published gateway chart at this
#                          version, such as 0.1.11, from E2E_CHART_REPO.
#                          Unset (default): build the gateway image and use
#                          the chart from this checkout.
#   E2E_CHART_REPO         gateway chart repository (default: oci://quay.io/ai-openshell/charts)
#   CONTROLLER_REPO        checkout of https://github.com/ai-openshell/kubernetes-controllers.
#                          Set: build the controller image from it and use its
#                          chart. Unset (default): install the published
#                          controller chart from E2E_CONTROLLER_CHART_REPO.
#   E2E_CONTROLLER_CHART_REPO  controller chart repository
#                          (default: oci://ghcr.io/ai-openshell/kubernetes-controllers/charts)
#   E2E_CONTROLLER_VERSION published controller chart version (default: latest)
#   E2E_UPSTREAM_IMAGE_TAG sandbox and supervisor image tag without E2E_RELEASE
#                          (default: the upstream commit this checkout is based
#                          on, from remote upstream)
#   E2E_CILIUM_VERSION     Cilium version (default: 1.18.1)
#   E2E_AGENT_SANDBOX_VERSION  Agent Sandbox release (default: v1.0.12)
#   E2E_CERT_MANAGER_VERSION   cert-manager release (default: v1.18.2)
#   E2E_ARGOCD=1           also run the Argo CD check
#   E2E_ARGOCD_VERSION     Argo CD version (default: v3.1.8)
#   E2E_KEEP_CLUSTER=1     keep the cluster afterward
#   DEMO_PAUSE=1           pause between steps
#   OPENSHELL_CLI          CLI binary (default: openshell)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CLUSTER="${E2E_CLUSTER:-openshell-e2e}"
PORT="${E2E_PORT:-18080}"
RELEASE_VERSION="${E2E_RELEASE:-}"
CHART_REPO="${E2E_CHART_REPO:-oci://quay.io/ai-openshell/charts}"
CONTROLLER_REPO="${CONTROLLER_REPO:-}"
CONTROLLER_CHART_REPO="${E2E_CONTROLLER_CHART_REPO:-oci://ghcr.io/ai-openshell/kubernetes-controllers/charts}"
CONTROLLER_VERSION="${E2E_CONTROLLER_VERSION:-}"
CILIUM_VERSION="${E2E_CILIUM_VERSION:-1.18.1}"
AGENT_SANDBOX_VERSION="${E2E_AGENT_SANDBOX_VERSION:-v1.0.12}"
CERT_MANAGER_VERSION="${E2E_CERT_MANAGER_VERSION:-v1.18.2}"
CONTROLLER_IDENTITY=openshell-sandbox-controller
ARGOCD_VERSION="${E2E_ARGOCD_VERSION:-v3.1.8}"
CLI="${OPENSHELL_CLI:-openshell}"
GW=kind
NAMESPACE=agents
CONTROLLER_NAMESPACE=openshell-controller
RELEASE=openshell-controller
DEPLOYMENT="${RELEASE}-openshell-sandbox-controller"
export KUBECONFIG="${ROOT}/target/${CLUSTER}.kubeconfig"

bold=$'\033[1m'; green=$'\033[32m'; red=$'\033[31m'; dim=$'\033[2m'; reset=$'\033[0m'
[ -t 1 ] || { bold=; green=; red=; dim=; reset=; }
step() { printf '\n%s==> %s%s\n' "${bold}" "$*" "${reset}"; pause; }
run() { printf '%s$ %s%s\n' "${dim}" "$*" "${reset}"; "$@"; }
pass() { printf '%s✔ %s%s\n' "${green}" "$*" "${reset}"; }
fail() { printf '%s✘ %s%s\n' "${red}" "$*" "${reset}" >&2; exit 1; }
pause() { if [ "${DEMO_PAUSE:-0}" = "1" ]; then read -r -p "   [Enter to continue]" </dev/tty; fi; }
os() { "${CLI}" -g "${GW}" "$@"; }
# Run a busybox connection check and print CONNECTED or BLOCKED.
probe='nc -w 5 -z 1.1.1.1 443 && echo CONNECTED || echo BLOCKED'

for command in kind kubectl helm cilium docker "${CLI}"; do
  command -v "${command}" >/dev/null 2>&1 || fail "required command not found: ${command}"
done
if [ -n "${CONTROLLER_REPO}" ]; then
  [ -f "${CONTROLLER_REPO}/Dockerfile" ] && [ -d "${CONTROLLER_REPO}/charts/openshell-sandbox-controller" ] \
    || fail "CONTROLLER_REPO=${CONTROLLER_REPO} isn't a kubernetes-controllers checkout"
  CONTROLLER_REPO="$(cd "${CONTROLLER_REPO}" && pwd)"
fi
docker info >/dev/null 2>&1 || fail "docker daemon is not reachable"
if kind get clusters 2>/dev/null | grep -Fxq "${CLUSTER}"; then
  fail "kind cluster ${CLUSTER} already exists; delete it or set E2E_CLUSTER"
fi
if lsof -nP -iTCP:"${PORT}" -sTCP:LISTEN >/dev/null 2>&1; then
  fail "port ${PORT} is in use; set E2E_PORT"
fi
mkdir -p "${ROOT}/target"
STATE="$(mktemp -d "${ROOT}/target/in-cluster-demo.XXXXXX")"
export XDG_CONFIG_HOME="${STATE}/config"
MTLS="${XDG_CONFIG_HOME}/openshell/gateways/${GW}/mtls"

created_cluster=0 forward_pid=''
cleanup() {
  result=$?
  trap - EXIT INT TERM
  printf '\n%s==> Cleaning up%s\n' "${bold}" "${reset}"
  if [ "${result}" -ne 0 ] && [ "${created_cluster}" = "1" ]; then
    echo "--- controller log ---" >&2
    kubectl logs -n "${CONTROLLER_NAMESPACE}" "deployment/${DEPLOYMENT}" --tail=40 >&2 2>/dev/null || true
    echo "--- gateway log ---" >&2
    kubectl logs -n openshell openshell-0 --tail=40 >&2 2>/dev/null || true
  fi
  [ -n "${forward_pid}" ] && kill "${forward_pid}" 2>/dev/null
  if [ "${created_cluster}" = "1" ]; then
    if [ "${E2E_KEEP_CLUSTER:-0}" = "1" ]; then
      echo "Kept cluster ${CLUSTER}; KUBECONFIG=${KUBECONFIG}"
      echo "CLI configuration: XDG_CONFIG_HOME=${XDG_CONFIG_HOME}"
      echo "Restart the port-forward with: kubectl -n openshell port-forward svc/openshell ${PORT}:8080"
      exit "${result}"
    fi
    kind delete cluster --name "${CLUSTER}" --kubeconfig "${KUBECONFIG}" >/dev/null 2>&1 || true
    rm -f "${KUBECONFIG}"
  fi
  rm -rf "${STATE}"
  exit "${result}"
}
trap cleanup EXIT INT TERM

step "1. Create a kind cluster with Cilium and install cert-manager and Agent Sandbox"
cat >"${STATE}/kind.yaml" <<'YAML'
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
networking:
  # Cilium replaces kind's default CNI, which doesn't enforce NetworkPolicy.
  disableDefaultCNI: true
YAML
created_cluster=1
run kind create cluster --name "${CLUSTER}" --config "${STATE}/kind.yaml" --kubeconfig "${KUBECONFIG}"
run cilium install --version "${CILIUM_VERSION}" --wait
run cilium status --wait --wait-duration 5m >/dev/null
run kubectl apply -f "https://github.com/cert-manager/cert-manager/releases/download/${CERT_MANAGER_VERSION}/cert-manager.yaml" >/dev/null
run kubectl -n cert-manager rollout status deployment --timeout=180s
run kubectl apply -f "https://github.com/kubernetes-sigs/agent-sandbox/releases/download/${AGENT_SANDBOX_VERSION}/sandbox.yaml"
run kubectl -n agent-sandbox-system rollout status deployment --timeout=180s
pass "cluster ${CLUSTER} runs Cilium ${CILIUM_VERSION}, cert-manager ${CERT_MANAGER_VERSION}, and Agent Sandbox ${AGENT_SANDBOX_VERSION}"

step "2. Install the gateway and register it with the CLI"
# cert-manager keeps the gateway's CA, so step 3 can issue the controller a
# certificate of its own. The controller becomes the manager of each
# workspace it creates. The CLI keeps the chart's client certificate,
# CN=openshell-client, and can't change those workspaces.
cat >"${STATE}/gateway-values.yaml" <<VALUES
certManager:
  enabled: true
gatewayConfig:
  openshell.gateway:
    workspace_provisioners: ["mtls:${CONTROLLER_IDENTITY}"]
VALUES
if [ -n "${RELEASE_VERSION}" ]; then
  run helm install openshell "${CHART_REPO}/openshell" --version "${RELEASE_VERSION}" \
    -f "${STATE}/gateway-values.yaml" --namespace openshell --create-namespace --wait --timeout 8m
else
  upstream_tag="${E2E_UPSTREAM_IMAGE_TAG:-$(git -C "${ROOT}" merge-base HEAD upstream/main 2>/dev/null || true)}"
  [ -n "${upstream_tag}" ] \
    || fail "can't find the upstream base commit; add remote upstream or set E2E_UPSTREAM_IMAGE_TAG"
  run env IMAGE_TAG=demo bash "${ROOT}/examples/kubernetes-sandbox-crd/build-gateway-image.sh" \
    >"${STATE}/gateway-build.log" 2>&1 \
    || { tail -20 "${STATE}/gateway-build.log" >&2; fail "gateway image build failed"; }
  run kind load docker-image openshell/gateway:demo --name "${CLUSTER}" >/dev/null
  run helm install openshell "${ROOT}/deploy/helm/openshell" -f "${STATE}/gateway-values.yaml" \
    --namespace openshell --create-namespace --wait --timeout 8m \
    --set gateway.image.registry=docker.io --set gateway.image.repository=openshell/gateway \
    --set gateway.image.tag=demo --set gateway.image.pullPolicy=Never \
    --set sandboxRuntime.image.tag="${upstream_tag}" --set supervisor.image.tag="${upstream_tag}"
fi
kubectl -n openshell port-forward svc/openshell "${PORT}:8080" >"${STATE}/port-forward.log" 2>&1 &
forward_pid=$!
mkdir -p "${MTLS}"
for file in ca.crt tls.crt tls.key; do
  kubectl -n openshell get secret openshell-client-tls -o "jsonpath={.data.${file//./\\.}}" \
    | base64 -d >"${MTLS}/${file}"
done
for _ in $(seq 1 30); do
  lsof -nP -iTCP:"${PORT}" -sTCP:LISTEN >/dev/null 2>&1 && break
  sleep 1
done
# With --local, the CLI imports the client certificate of a gateway installed
# on this machine, such as one from Homebrew, over the files copied above.
# Point that import at an empty location so the chart's certificate stays.
run env OPENSHELL_LOCAL_TLS_DIR="${STATE}/no-local-tls" \
  "${CLI}" gateway add "https://127.0.0.1:${PORT}" --local --name "${GW}" >/dev/null
status="$(os status 2>&1 || true)"
grep -q "Status: Connected" <<<"${status}" || { echo "${status}" >&2; fail "the CLI can't connect to the gateway"; }
pass "gateway $(awk '/Version:/ {print $2}' <<<"${status}") is Connected through 127.0.0.1:${PORT}"

step "3. Install the controller in ${CONTROLLER_NAMESPACE} and opt in namespace ${NAMESPACE}"
if [ -n "${CONTROLLER_REPO}" ]; then
  run docker build -t openshell/sandbox-controller:demo "${CONTROLLER_REPO}" >"${STATE}/image-build.log" 2>&1 \
    || { tail -20 "${STATE}/image-build.log" >&2; fail "controller image build failed"; }
  run kind load docker-image openshell/sandbox-controller:demo --name "${CLUSTER}" >/dev/null
  controller_chart=("${CONTROLLER_REPO}/charts/openshell-sandbox-controller"
    --set image.repository=openshell/sandbox-controller --set image.tag=demo --set image.pullPolicy=Never)
else
  controller_chart=("${CONTROLLER_CHART_REPO}/openshell-sandbox-controller")
  if [ -n "${CONTROLLER_VERSION}" ]; then
    controller_chart+=(--version "${CONTROLLER_VERSION}")
  fi
fi
# The gateway chart's CA issuer signs the controller's certificate. The OU is
# the role that the chart's client certificate also carries.
kubectl apply -f - <<YAML
apiVersion: cert-manager.io/v1
kind: Certificate
metadata:
  name: ${CONTROLLER_IDENTITY}
  namespace: openshell
spec:
  secretName: ${CONTROLLER_IDENTITY}-tls
  commonName: ${CONTROLLER_IDENTITY}
  subject:
    organizationalUnits: [openshell-user]
  privateKey:
    algorithm: ECDSA
    size: 256
  usages: [client auth, digital signature, key encipherment]
  issuerRef:
    name: openshell-ca-issuer
    kind: Issuer
YAML
run kubectl -n openshell wait --for=condition=Ready "certificate/${CONTROLLER_IDENTITY}" --timeout=120s
CONTROLLER_MTLS="${STATE}/controller-mtls"
mkdir -p "${CONTROLLER_MTLS}"
for file in ca.crt tls.crt tls.key; do
  kubectl -n openshell get secret "${CONTROLLER_IDENTITY}-tls" -o "jsonpath={.data.${file//./\\.}}" \
    | base64 -d >"${CONTROLLER_MTLS}/${file}"
done
run kubectl create namespace "${NAMESPACE}"
run kubectl label namespace "${NAMESPACE}" "openshell.ai/workspace=${NAMESPACE}"
run kubectl create namespace "${CONTROLLER_NAMESPACE}"
run kubectl -n "${CONTROLLER_NAMESPACE}" create secret generic gateway-tls \
  --from-file="${CONTROLLER_MTLS}/ca.crt" --from-file="${CONTROLLER_MTLS}/tls.crt" \
  --from-file="${CONTROLLER_MTLS}/tls.key"
rm -rf "${CONTROLLER_MTLS}"
run helm install "${RELEASE}" "${controller_chart[@]}" \
  --namespace "${CONTROLLER_NAMESPACE}" --wait \
  --set "secretsNamespaces={${NAMESPACE}}" \
  --set gateway.url=https://openshell.openshell.svc:8080 \
  --set gateway.tls.secretName=gateway-tls
# Read whole outputs before matching: with pipefail, grep -q can fail a
# pipeline by closing it early. The controller logs "Successfully acquired
# lease"; match it in any case.
leader() {
  local log
  log="$(kubectl -n "${CONTROLLER_NAMESPACE}" logs "deployment/${DEPLOYMENT}" 2>/dev/null | tr '[:upper:]' '[:lower:]')"
  [[ "${log}" == *"acquired lease"* ]]
}
for _ in $(seq 1 30); do
  leader && break
  sleep 1
done
leader || fail "the controller didn't take its Lease"
# The controller creates the workspace and becomes its manager.
managed() { [[ "$(os workspace get "$1" 2>&1)" == *"Managers: mtls:${CONTROLLER_IDENTITY}"* ]]; }
wait_managed() {
  for _ in $(seq 1 60); do
    managed "$1" && return 0
    sleep 2
  done
  os workspace get "$1" >&2 || true
  fail "the controller didn't create workspace $1 as its manager"
}
wait_managed "${NAMESPACE}"
output="$(os sandbox create --workspace "${NAMESPACE}" --name cli-write-check --detach -- true 2>&1 || true)"
[[ "${output}" == *"managed by another identity"* ]] \
  || { echo "${output}" >&2; fail "the CLI created a sandbox in controller-managed workspace ${NAMESPACE}"; }
pass "controller created workspace ${NAMESPACE} as its manager; the CLI can't change it"

step "3a. Check namespaces that aren't opted in, a second namespace, and a conflict"
sandbox_in() {
  printf 'apiVersion: openshell.ai/v1alpha1\nkind: OpenShellSandbox\nmetadata:\n  name: probe\n  namespace: %s\nspec: {}\n' "$1"
}
run kubectl create namespace unlabeled
output="$(sandbox_in unlabeled | kubectl apply -f - 2>&1 || true)"
[[ "${output}" == *"has no valid openshell.ai/workspace label"* ]] \
  || { echo "${output}" >&2; fail "a sandbox in an unlabeled namespace was accepted"; }
pass "a sandbox in a namespace without the label is rejected when applied"

# A second team opts in a namespace without a Secrets RoleBinding.
run kubectl create namespace team-b
run kubectl label namespace team-b openshell.ai/workspace=team-b
wait_managed team-b
run os provider profile import -f "${ROOT}/providers/github.yaml" --workspace team-b >/dev/null
run kubectl create secret generic github-token -n team-b --from-literal=token=demo-not-a-real-token
kubectl apply -f - <<YAML
apiVersion: openshell.ai/v1alpha1
kind: OpenShellProvider
metadata:
  name: github
  namespace: team-b
spec:
  type: github
  credentials:
    - name: GITHUB_TOKEN
      secretKeyRef:
        name: github-token
        key: token
YAML
run kubectl wait --for=jsonpath='{.status.reason}'=SecretsForbidden osprov/github -n team-b --timeout=120s
run kubectl -n "${CONTROLLER_NAMESPACE}" wait --for=condition=Ready=false pod \
  -l app.kubernetes.io/instance="${RELEASE}" --timeout=60s
pass "without a RoleBinding, the provider reports SecretsForbidden and the controller isn't ready"
run kubectl create rolebinding "${DEPLOYMENT}-secrets" -n team-b \
  --clusterrole="${DEPLOYMENT}-${CONTROLLER_NAMESPACE}-secrets" \
  --serviceaccount="${CONTROLLER_NAMESPACE}:${DEPLOYMENT}"
run kubectl wait --for=condition=Ready osprov/github -n team-b --timeout=120s
run kubectl -n "${CONTROLLER_NAMESPACE}" wait --for=condition=Ready pod \
  -l app.kubernetes.io/instance="${RELEASE}" --timeout=60s
pass "after the RoleBinding, the provider is Ready in workspace team-b and the controller is ready"

# A namespace labeled later can't take an existing namespace's workspace.
run kubectl create namespace team-b-copy
run kubectl label namespace team-b-copy openshell.ai/workspace=team-b
kubectl apply -f - <<YAML
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandboxTemplate
metadata:
  name: copy
  namespace: team-b-copy
spec:
  image: nvcr.io/nvidia/base/ubuntu:24.04
YAML
run kubectl wait --for=jsonpath='{.status.reason}'=WorkspaceConflict ossbxt/copy -n team-b-copy --timeout=120s
pass "a second namespace for workspace team-b reports WorkspaceConflict"
run kubectl delete namespace unlabeled team-b team-b-copy --timeout=300s

step "4. Declare a provider, a template, and a sandbox"
run os provider profile import -f "${ROOT}/providers/github.yaml" --workspace "${NAMESPACE}" >/dev/null
run kubectl create secret generic github-token -n "${NAMESPACE}" --from-literal=token=demo-not-a-real-token
kubectl apply -f - <<YAML
apiVersion: openshell.ai/v1alpha1
kind: OpenShellProvider
metadata:
  name: github
  namespace: ${NAMESPACE}
spec:
  type: github
  credentials:
    - name: GITHUB_TOKEN
      secretKeyRef:
        name: github-token
        key: token
---
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandboxTemplate
metadata:
  name: demo-agent
  namespace: ${NAMESPACE}
spec:
  image: nvcr.io/nvidia/base/ubuntu:24.04
  environment:
    AGENT_RELEASE: "1"
---
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandbox
metadata:
  name: support-agent
  namespace: ${NAMESPACE}
spec:
  templateRef:
    name: demo-agent
YAML
run kubectl wait --for=condition=Ready osprov/github ossbxt/demo-agent -n "${NAMESPACE}" --timeout=120s
run kubectl wait --for=condition=Available ossbx/support-agent -n "${NAMESPACE}" --timeout=400s
run kubectl get osprov,ossbxt,ossbx -n "${NAMESPACE}"
NAME="$(kubectl get ossbx support-agent -n "${NAMESPACE}" -o jsonpath='{.status.sandboxName}')"
run kubectl get pods -n openshell
output="$(os sandbox exec "${NAME}" --workspace "${NAMESPACE}" --no-tty -- echo "hello from ${NAME}")"
[ "${output}" = "hello from ${NAME}" ] || fail "sandbox exec returned: ${output}"
pass "sandbox ${NAME} is Available without a provider, runs as pods in namespace openshell, and runs commands"

# As the team runbook does: attach the provider to the running sandbox.
run kubectl -n "${NAMESPACE}" patch ossbx support-agent --type=merge -p '{"spec":{"providers":["github"]}}'
run kubectl wait --for=jsonpath='{.status.applied.providers[0]}'=github ossbx/support-agent -n "${NAMESPACE}" --timeout=120s
run kubectl wait --for=condition=Ready ossbx/support-agent -n "${NAMESPACE}" --timeout=120s
pass "provider github is attached to the running sandbox"

run kubectl -n "${NAMESPACE}" patch ossbx support-agent --type=merge -p '{"spec":{"stopped":true}}'
# The controller follows the gateway's status stream while the sandbox
# changes state, so status catches up well before the settled poll.
run kubectl wait --for=jsonpath='{.status.gatewayPhase}'=Stopped ossbx/support-agent -n "${NAMESPACE}" --timeout=90s
run kubectl -n "${NAMESPACE}" patch ossbx support-agent --type=merge -p '{"spec":{"stopped":false}}'
run kubectl wait --for=jsonpath='{.status.gatewayPhase}'=Ready ossbx/support-agent -n "${NAMESPACE}" --timeout=90s
run kubectl wait --for=condition=Available ossbx/support-agent -n "${NAMESPACE}" --timeout=120s
output="$(os sandbox exec "${NAME}" --workspace "${NAMESPACE}" --no-tty -- echo restarted)"
[ "${output}" = "restarted" ] || fail "sandbox exec after restart returned: ${output}"
pass "stopping and starting the sandbox through spec.stopped works"

step "5. Check that NetworkPolicy is enforced"
run kubectl -n openshell get networkpolicy
workload="$(kubectl -n openshell get pod -l openshell.ai/boundary-role=workload -o jsonpath='{.items[0].metadata.name}')"
[ -n "${workload}" ] || fail "no workload pod found"
# An ephemeral container shares the workload pod's network, and so its policy.
run kubectl -n openshell debug "${workload}" -q --image=busybox:1.36 --profile=general \
  --container=netcheck -- sh -c "${probe}" >/dev/null 2>&1
for _ in $(seq 1 60); do
  sandboxed="$(kubectl -n openshell logs "${workload}" -c netcheck 2>/dev/null || true)"
  [ -n "${sandboxed}" ] && break
  sleep 1
done
run kubectl run netcheck --restart=Never --image=busybox:1.36 -- sh -c "${probe}" >/dev/null
run kubectl wait --for=jsonpath='{.status.phase}'=Succeeded pod/netcheck --timeout=120s >/dev/null
ordinary="$(kubectl logs netcheck)"
kubectl delete pod netcheck --wait=false >/dev/null
echo "sandbox workload pod: ${sandboxed:-no result}; ordinary pod: ${ordinary}"
[ "${ordinary}" = "CONNECTED" ] || fail "the ordinary pod can't reach the internet, so the check proves nothing"
[ "${sandboxed}" = "BLOCKED" ] || fail "the sandbox workload pod opened a direct connection"
pass "the workload can't connect out directly; its traffic must go through the supervisor"

if [ "${E2E_ARGOCD:-0}" = "1" ]; then
step "5a. Deliver sandboxes with Argo CD: sync, health, drift, and prune"
run kubectl create namespace argocd
run kubectl apply -n argocd --server-side --force-conflicts \
  -f "https://raw.githubusercontent.com/argoproj/argo-cd/${ARGOCD_VERSION}/manifests/install.yaml" >/dev/null
# Argo CD reports a custom resource as Healthy unless it has a health check.
# This one reads the Available condition once the controller has seen the
# current generation.
cat >"${STATE}/argocd-health.yaml" <<'PATCH'
data:
  resource.customizations.health.openshell.ai_OpenShellSandbox: |
    hs = { status = "Progressing", message = "Waiting for the controller" }
    if obj.status ~= nil and obj.status.observedGeneration == obj.metadata.generation then
      for _, condition in ipairs(obj.status.conditions or {}) do
        if condition.type == "Available" then
          hs.message = condition.message
          if condition.status == "True" then
            hs.status = "Healthy"
          elseif obj.status.phase == "Blocked" or condition.reason == "CrashLooping"
              or condition.reason == "EndpointUnreachable" or condition.reason == "GatewayNotReady" then
            hs.status = "Degraded"
          end
        end
      end
    end
    return hs
PATCH
run kubectl -n argocd patch configmap argocd-cm --type merge --patch-file "${STATE}/argocd-health.yaml"

# A chart of two sandboxes (0.1.0) and one (0.2.0), served from the cluster.
chart="${STATE}/argo-agents" repo="${STATE}/chart-repo"
mkdir -p "${chart}/templates" "${repo}"
printf 'apiVersion: v2\nname: argo-agents\nversion: 0.1.0\n' >"${chart}/Chart.yaml"
cat >"${chart}/templates/agents.yaml" <<'TEMPLATE'
{{- range .Values.agents }}
---
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandbox
metadata:
  name: {{ . }}
spec:
  templateRef:
    name: demo-agent
  providers: [github]
{{- end }}
TEMPLATE
printf 'agents: [argo-agent-a, argo-agent-b]\n' >"${chart}/values.yaml"
run helm package "${chart}" --version 0.1.0 --destination "${repo}" >/dev/null
printf 'agents: [argo-agent-a]\n' >"${chart}/values.yaml"
run helm package "${chart}" --version 0.2.0 --destination "${repo}" >/dev/null
run helm repo index "${repo}" --url http://charts.argocd.svc
run kubectl -n argocd create configmap charts --from-file="${repo}"
kubectl apply -n argocd -f - <<'YAML'
apiVersion: v1
kind: Pod
metadata:
  name: charts
  labels: { app: charts }
spec:
  containers:
    - name: httpd
      image: busybox:1.36
      command: [httpd, -f, -p, "8080", -h, /srv]
      volumeMounts: [{ name: charts, mountPath: /srv }]
  volumes: [{ name: charts, configMap: { name: charts } }]
---
apiVersion: v1
kind: Service
metadata:
  name: charts
spec:
  selector: { app: charts }
  ports: [{ port: 80, targetPort: 8080 }]
YAML
run kubectl -n argocd wait --for=condition=Ready pod/charts --timeout=120s
run kubectl -n argocd rollout status deployment/argocd-repo-server --timeout=300s
run kubectl -n argocd rollout status statefulset/argocd-application-controller --timeout=300s

kubectl apply -f - <<YAML
apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: agents
  namespace: argocd
spec:
  project: default
  source: { repoURL: http://charts.argocd.svc, chart: argo-agents, targetRevision: 0.1.0 }
  destination: { server: https://kubernetes.default.svc, namespace: ${NAMESPACE} }
  syncPolicy: { automated: { prune: true } }
YAML
app() { kubectl -n argocd get application agents -o "jsonpath={.status.sync.status}/{.status.health.status}" 2>/dev/null; }
wait_app() {
  for _ in $(seq 1 300); do
    # $1 is a pattern, such as OutOfSync/*.
    # shellcheck disable=SC2053
    [[ "$(app)" == $1 ]] && return 0
    sleep 2
  done
  fail "Application agents is $(app), not $1"
}
wait_app Synced/Healthy
pass "Argo CD synced two sandboxes, and it reports them Healthy once they're Available"

run kubectl patch ossbx argo-agent-a -n "${NAMESPACE}" --type=merge -p '{"spec":{"providers":[]}}'
wait_app 'OutOfSync/*'
run kubectl -n argocd patch application agents --type=merge \
  -p '{"spec":{"syncPolicy":{"automated":{"prune":true,"selfHeal":true}}}}'
wait_app Synced/Healthy
[ "$(kubectl get ossbx argo-agent-a -n "${NAMESPACE}" -o 'jsonpath={.spec.providers[0]}')" = github ] \
  || fail "self-heal didn't restore the declared provider"
pass "Argo CD detected the changed sandbox and restored it from Git"

pruned="$(kubectl get ossbx argo-agent-b -n "${NAMESPACE}" -o jsonpath='{.status.sandboxName}')"
run kubectl -n argocd patch application agents --type=merge -p '{"spec":{"source":{"targetRevision":"0.2.0"}}}'
run kubectl wait --for=delete ossbx/argo-agent-b -n "${NAMESPACE}" --timeout=300s
wait_app Synced/Healthy
[[ "$(os sandbox get "${pruned}" --workspace "${NAMESPACE}" 2>&1)" == *"not found"* ]] \
  || fail "the pruned sandbox ${pruned} is still in the gateway"
pass "Argo CD pruned argo-agent-b, and the controller deleted its gateway sandbox first"
# Stop delivering before the namespace is deleted; the sandbox stays.
run kubectl -n argocd delete application agents
fi

step "6. Delete namespace ${NAMESPACE}"
started=$(date +%s)
run kubectl delete namespace "${NAMESPACE}" --timeout=300s
echo "namespace deleted in $(( $(date +%s) - started )) seconds"
[[ "$(os sandbox list --workspace "${NAMESPACE}" 2>&1)" == *"No sandboxes found"* ]] \
  || fail "the gateway sandbox is still there"
[[ "$(os sandbox template list --workspace "${NAMESPACE}" 2>&1)" == *"No sandbox templates found"* ]] \
  || fail "the gateway template revisions are still there"
[[ "$(os provider list --workspace "${NAMESPACE}" 2>&1)" == *"No providers found"* ]] \
  || fail "the gateway provider is still there"
pass "the finalizers removed the gateway sandbox, template, and provider, and the namespace is gone"

printf '\n%sPASS: in-cluster demo completed.%s\n' "${green}" "${reset}"
