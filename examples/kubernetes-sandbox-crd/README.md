# Run OpenShell sandboxes from Kubernetes

This walkthrough builds OpenShell from your checkout, installs it on a kind
cluster, and runs agent sandboxes declared as Kubernetes resources. It takes
about 30 minutes, most of it building images.

[`demo.sh`](demo.sh) runs the same steps, checks each result, and deletes the
cluster. Add `DEMO_PAUSE=1` to pause between steps when you present,
`E2E_ARGOCD=1` to also run the Argo CD steps, and `E2E_KEEP_CLUSTER=1` to keep
the cluster:

```shell
DEMO_PAUSE=1 examples/kubernetes-sandbox-crd/demo.sh
```

The controller lives in
[ai-openshell/kubernetes-controllers](https://github.com/ai-openshell/kubernetes-controllers).
By default, `demo.sh` installs its published chart. To build the controller
from a checkout of that repository instead, set `CONTROLLER_REPO`:

```shell
CONTROLLER_REPO=../kubernetes-controllers examples/kubernetes-sandbox-crd/demo.sh
```

| File | Purpose |
|---|---|
| `README.md` | This walkthrough |
| `demo.sh` | Runs the walkthrough and checks each step |
| `build-gateway-image.sh` | Builds the gateway image from your checkout |
| `argocd/` | Sample template and sandbox that the Argo CD step syncs |

## How it fits together

- The **gateway** runs in namespace `openshell` and creates sandboxes as pods
  through Agent Sandbox.
- The **controller**, from
  [ai-openshell/kubernetes-controllers](https://github.com/ai-openshell/kubernetes-controllers),
  runs in namespace `openshell-controller`. It applies the
  `OpenShellSandbox`, `OpenShellSandboxTemplate`, and `OpenShellProvider`
  resources in each namespace labeled `openshell.ai/workspace=<workspace>` to
  that gateway workspace, and creates the workspace. This walkthrough uses
  namespace and workspace `agents`.
- The gateway makes the controller the **workspace manager** of each
  workspace it creates. Only the manager can change the sandboxes, templates,
  and providers in that workspace, so Kubernetes stays the source of truth.

## Before you start

You need Docker, [kind](https://kind.sigs.k8s.io/), kubectl, Helm 3.8 or later,
the [Cilium CLI](https://github.com/cilium/cilium-cli), and a Rust toolchain.
Your checkout needs a remote named `upstream` that points at
https://github.com/ai-openshell/openshell, so you can pick sandbox images that
match it. Run every command from the root of your checkout.

Build the CLI from your checkout and put it first on your `PATH`. Older CLIs
don't show workspace managers:

```shell
cargo build --release -p openshell-cli
export PATH="$PWD/target/release:$PATH"
```

### Create a cluster that enforces NetworkPolicy

The gateway isolates each sandbox with NetworkPolicy: the workload pod may talk
only to its supervisor pod, which applies the sandbox's network policy and adds
provider credentials. kind's default network plugin accepts NetworkPolicy
objects but doesn't enforce them, so replace it with Cilium:

```shell
printf 'kind: Cluster\napiVersion: kind.x-k8s.io/v1alpha4\nnetworking:\n  disableDefaultCNI: true\n' \
  | kind create cluster --name openshell --config -
cilium install --version 1.18.1 --wait
```

Until Cilium is running, the node reports `NotReady`; that's expected.

### Install cert-manager and Agent Sandbox

The gateway chart uses [cert-manager](https://cert-manager.io) to keep a CA
that can issue the controller its own client certificate. The gateway creates
each sandbox's pods through
[Agent Sandbox](https://github.com/kubernetes-sigs/agent-sandbox) v1.0.12 or
later:

```shell
kubectl apply -f https://github.com/cert-manager/cert-manager/releases/download/v1.18.2/cert-manager.yaml
kubectl -n cert-manager rollout status deployment
kubectl apply -f https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.12/sandbox.yaml
kubectl -n agent-sandbox-system rollout status deployment
```

## Install the gateway

Build the gateway image and load it into the cluster:

```shell
IMAGE_TAG=demo examples/kubernetes-sandbox-crd/build-gateway-image.sh
kind load docker-image openshell/gateway:demo --name openshell
```

Install the gateway chart from `deploy/helm/openshell` with cert-manager, and
list the controller's identity, `CN=openshell-sandbox-controller`, as a workspace
provisioner, so it becomes the manager of each workspace it creates. You issue
that certificate when you install the controller. The sandbox and supervisor
images use the upstream commit your checkout is based on:

```shell
cat > target/gateway-values.yaml <<'EOF'
certManager:
  enabled: true
gatewayConfig:
  openshell.gateway:
    workspace_provisioners: ["mtls:openshell-sandbox-controller"]
EOF
BASE=$(git merge-base HEAD upstream/main)
helm install openshell deploy/helm/openshell -f target/gateway-values.yaml \
  --namespace openshell --create-namespace --wait --timeout 8m \
  --set gateway.image.registry=docker.io --set gateway.image.repository=openshell/gateway \
  --set gateway.image.tag=demo --set gateway.image.pullPolicy=Never \
  --set sandboxRuntime.image.tag="$BASE" --set supervisor.image.tag="$BASE"
```

The chart also creates a client certificate, `CN=openshell-client`, in Secret
`openshell-client-tls`. You use it with the CLI, so the CLI can read workspace
`agents` but can't change it. Never give the controller's certificate to a
person or another tool: the gateway accepts changes from anyone who has it.

## Connect the CLI

The gateway has no external address, so reach it through a port-forward. Run
this in a second terminal and leave it running:

```shell
kubectl -n openshell port-forward svc/openshell 18080:8080
```

Back in the first terminal, register the gateway as `k8s` with the chart's
client certificate:

```shell
MTLS=~/.config/openshell/gateways/k8s/mtls
mkdir -p "$MTLS"
for f in ca.crt tls.crt tls.key; do
  kubectl -n openshell get secret openshell-client-tls \
    -o "jsonpath={.data.${f//./\\.}}" | base64 -d > "$MTLS/$f"
done
OPENSHELL_LOCAL_TLS_DIR=/nonexistent \
  openshell gateway add https://127.0.0.1:18080 --local --name k8s
openshell -g k8s status
```

`status` shows `Status: Connected`. `OPENSHELL_LOCAL_TLS_DIR=/nonexistent`
stops the CLI from replacing the files you just copied with the certificate of
a gateway installed on your machine. Adding a gateway makes it the active one;
to switch back, run `openshell gateway select <name>`.

The controller creates sandboxes in workspace `agents`, and CLI commands
without `--workspace` use a different, default workspace. To make `agents` the
default for this shell:

```shell
export OPENSHELL_WORKSPACE=agents
```

Commands in this walkthrough still pass `--workspace agents`, so they work
without it. To list sandboxes in every workspace, use
`sandbox list --all-workspaces`.

## Install the controller

Issue the controller its own client certificate from the gateway chart's CA
issuer. It has the same `OU` role as the chart's client certificate:

```shell
kubectl apply -f - <<'EOF'
apiVersion: cert-manager.io/v1
kind: Certificate
metadata:
  name: openshell-sandbox-controller
  namespace: openshell
spec:
  secretName: openshell-sandbox-controller-tls
  commonName: openshell-sandbox-controller
  subject:
    organizationalUnits: [openshell-user]
  privateKey:
    algorithm: ECDSA
    size: 256
  usages: [client auth, digital signature, key encipherment]
  issuerRef:
    name: openshell-ca-issuer
    kind: Issuer
EOF
kubectl -n openshell wait --for=condition=Ready certificate/openshell-sandbox-controller
```

Run the controller in its own namespace. If it ran in `agents`, deleting that
namespace would delete the controller before it could clean up the gateway
sandboxes. Copy the certificate there, then install the controller's chart
from
[ai-openshell/kubernetes-controllers](https://github.com/ai-openshell/kubernetes-controllers):

```shell
kubectl create namespace agents
kubectl label namespace agents openshell.ai/workspace=agents
kubectl create namespace openshell-controller
CTRL=$(mktemp -d)
for f in ca.crt tls.crt tls.key; do
  kubectl -n openshell get secret openshell-sandbox-controller-tls \
    -o "jsonpath={.data.${f//./\\.}}" | base64 -d > "$CTRL/$f"
done
kubectl -n openshell-controller create secret generic gateway-tls \
  --from-file="$CTRL/ca.crt" --from-file="$CTRL/tls.crt" --from-file="$CTRL/tls.key"
rm -rf "$CTRL"

helm install openshell-controller \
  oci://ghcr.io/ai-openshell/kubernetes-controllers/charts/openshell-sandbox-controller \
  --namespace openshell-controller --wait \
  --set gateway.url=https://openshell.openshell.svc:8080 \
  --set gateway.tls.secretName=gateway-tls \
  --set "secretsNamespaces={agents}"
kubectl -n openshell-controller logs deployment/openshell-controller-openshell-sandbox-controller
```

To run a controller you build yourself, build its image from a checkout of
that repository, load it into the cluster, and install the chart from the
checkout:

```shell
docker build -t openshell/sandbox-controller:demo ../kubernetes-controllers
kind load docker-image openshell/sandbox-controller:demo --name openshell
helm install openshell-controller ../kubernetes-controllers/charts/openshell-sandbox-controller \
  --namespace openshell-controller --wait \
  --set image.repository=openshell/sandbox-controller --set image.tag=demo \
  --set image.pullPolicy=Never \
  --set gateway.url=https://openshell.openshell.svc:8080 \
  --set gateway.tls.secretName=gateway-tls \
  --set "secretsNamespaces={agents}"
```

The label opts namespace `agents` in and names its workspace, and
`secretsNamespaces` lets the controller read provider Secrets there. The chart
also installs the three CRDs and an admission policy that rejects OpenShell
resources in namespaces without the label. The log shows `acquired lease`
and `created workspace agents` once the controller is running.

When cert-manager renews the controller's certificate, copy it to Secret
`gateway-tls` again. The controller reloads it without a restart.

Check that the CLI can't change the workspace:

```shell
openshell -g k8s sandbox create --workspace agents --name cli-write-check --detach -- true
```

The gateway rejects it: "this workspace is managed by another identity".

To see who manages the workspace, run `openshell -g k8s workspace get agents`.
The `Managers` line shows `mtls:openshell-sandbox-controller`.

## Add a namespace

Each team can have its own namespace and workspace. Label the namespace. If
its providers reference Secrets, also let the controller read them; a namespace
without such providers needs no RoleBinding:

```shell
kubectl create namespace team-b
kubectl label namespace team-b openshell.ai/workspace=team-b
kubectl create rolebinding openshell-controller-openshell-sandbox-controller-secrets -n team-b \
  --clusterrole=openshell-controller-openshell-sandbox-controller-openshell-controller-secrets \
  --serviceaccount=openshell-controller:openshell-controller-openshell-sandbox-controller
```

Instead of `kubectl create rolebinding`, you can add the namespace to
`secretsNamespaces` and upgrade the controller release. If you delete and
recreate a namespace, label it and create any RoleBinding again; with Argo CD,
keep both in the application that creates the namespace.

The controller watches namespaces, so within a few seconds
`openshell -g k8s workspace get team-b` shows the controller as its manager.
Two namespaces can't share a workspace: the namespace created first keeps it,
and resources in the other report `WorkspaceConflict`.

## Declare a sandbox

A template supplies the image and environment, and a sandbox runs it. A
sandbox needs no credentials; to add them, see
[Give a sandbox credentials](#optional-give-a-sandbox-credentials).

```shell
kubectl apply -f - <<'EOF'
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandboxTemplate
metadata:
  name: demo-agent
  namespace: agents
spec:
  image: nvcr.io/nvidia/base/ubuntu:24.04
  environment:
    AGENT_RELEASE: "1"
---
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandbox
metadata:
  name: support-agent
  namespace: agents
spec:
  templateRef:
    name: demo-agent
EOF
kubectl -n agents wait --for=condition=Ready ossbxt/demo-agent --timeout=120s
kubectl -n agents wait --for=condition=Available ossbx/support-agent --timeout=400s
kubectl -n agents get ossbxt,ossbx
```

Run a command in the sandbox:

```shell
NAME=$(kubectl -n agents get ossbx support-agent -o jsonpath='{.status.sandboxName}')
openshell -g k8s sandbox exec "$NAME" --workspace agents --no-tty -- echo hello
```

The gateway runs each sandbox as two pods in namespace `openshell`: a workload
pod (`agents--os-...`) that runs the template's image, and a supervisor pod
(`os-supervisor-...`) that holds the credentials and enforces the sandbox's
policy:

```shell
kubectl -n openshell get pods
```

## Check that NetworkPolicy is enforced

Run the same connection check in the workload pod's network and in an ordinary
pod. An ephemeral container shares the workload pod's network, and so its
NetworkPolicy:

```shell
WORKLOAD=$(kubectl -n openshell get pod -l openshell.ai/boundary-role=workload \
  -o jsonpath='{.items[0].metadata.name}')
kubectl -n openshell debug "$WORKLOAD" -it --image=busybox:1.36 --profile=general \
  -- sh -c 'nc -w 5 -z 1.1.1.1 443 && echo CONNECTED || echo BLOCKED'
kubectl run netcheck -it --rm --restart=Never --image=busybox:1.36 \
  -- sh -c 'nc -w 5 -z 1.1.1.1 443 && echo CONNECTED || echo BLOCKED'
```

The workload pod prints `BLOCKED` and the ordinary pod prints `CONNECTED`. The
workload's traffic can leave only through its supervisor. With kind's default
network plugin, both would print `CONNECTED`.

## Optional: Give a sandbox credentials

Skip this section unless your agent calls an external service, such as
GitHub. A provider supplies the credentials without exposing them to the
agent. The token stays in a Kubernetes Secret, and no resource's spec or
status contains it. The controller sends it to the gateway, which stores it
and adds it to the sandbox's outbound requests to that service.

The gateway needs the GitHub provider profile before it accepts a `github`
provider, so import it from your checkout first. Then create the Secret and the
provider, and attach the provider to the running sandbox:

```shell
openshell -g k8s provider profile import -f providers/github.yaml --workspace agents
kubectl -n agents create secret generic github-token --from-literal=token=YOUR_TOKEN
kubectl apply -f - <<'EOF'
apiVersion: openshell.ai/v1alpha1
kind: OpenShellProvider
metadata:
  name: github
  namespace: agents
spec:
  type: github
  credentials:
    - name: GITHUB_TOKEN
      secretKeyRef:
        name: github-token
        key: token
EOF
kubectl -n agents wait --for=condition=Ready osprov/github --timeout=120s
kubectl -n agents patch ossbx support-agent --type=merge -p '{"spec":{"providers":["github"]}}'
kubectl -n agents wait --for=jsonpath='{.status.applied.providers[0]}'=github ossbx/support-agent --timeout=120s
```

To attach the provider when you create a sandbox, add `providers: [github]`
to its spec instead.

## Change a sandbox

You can change `policy`, `providers`, and `stopped` on a running sandbox. The
controller applies the change to the gateway and records it in
`status.applied`:

```shell
kubectl -n agents patch ossbx support-agent --type=merge -p '{"spec":{"stopped":true}}'
kubectl -n agents get ossbx support-agent -o jsonpath='{.status.gatewayPhase}{"\n"}'
kubectl -n agents patch ossbx support-agent --type=merge -p '{"spec":{"stopped":false}}'
```

`gatewayPhase` reports `Stopped`, then `Ready` again after you clear
`stopped`.

`templateRef`, `workload`, `command`, `restartPolicy`, and `serviceExposures`
can't change. To run a different workload, create a new sandbox. Changing a
template publishes a new revision: new sandboxes use it, and running sandboxes
keep the revision they started with.

## Deliver sandboxes with Argo CD

Argo CD syncs, diffs, and prunes these resources like any other. If you don't
run Argo CD yet, install it with
[Getting Started](https://argo-cd.readthedocs.io/en/stable/getting_started/).

Add a health check to ConfigMap `argocd-cm` in namespace `argocd`, so that
Argo CD waits for the controller:

```yaml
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
```

The check reads `Available`, which is `True` once the agent runs with its
policy and hasn't restarted for `minReadySeconds`. A stopped sandbox stays
`Available` with reason `Stopped`, so stopping and starting it never changes
the Application's health.

Then point an Application with destination namespace `agents` at the Git path
or chart that holds your resources. This one syncs the sample template and
sandbox in [`argocd`](argocd) from the branch your checkout tracks, so push the
branch first, or replace `repoURL`, `targetRevision`, and `path` with your own:

```shell
REPO_URL=$(git remote get-url origin)
REVISION=$(git branch --show-current)
kubectl apply -f - <<EOF
apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: agents
  namespace: argocd
spec:
  project: default
  source:
    repoURL: $REPO_URL
    targetRevision: $REVISION
    path: examples/kubernetes-sandbox-crd/argocd
  destination:
    server: https://kubernetes.default.svc
    namespace: agents
  syncPolicy:
    automated:
      prune: true
      selfHeal: true
EOF
kubectl -n argocd get application agents
kubectl -n agents get ossbx argo-agent
```

The Application shows `Synced` and `Healthy` once sandbox `argo-agent` is
`Available`. With `prune` and `selfHeal`:

- The Application is `Healthy` once every sandbox is `Available`, and
  `Degraded` while one is blocked or crash looping.
- An edit made outside Git makes the Application `OutOfSync`, and Argo CD
  restores the declared spec.
- Removing a sandbox from Git deletes it. Its finalizer holds the resource
  until the gateway sandbox is gone.

## Troubleshoot

Start with the resource's status and the controller log:

```shell
kubectl -n agents get ossbx support-agent -o jsonpath='{.status.phase} {.status.reason}{"\n"}'
kubectl -n openshell-controller logs deployment/openshell-controller-openshell-sandbox-controller
```

`Progressing` means the controller is retrying by itself. `Blocked` means you
need to act:

| Reason | What to do |
|---|---|
| `TemplateNotFound` | Create the template that `templateRef.name` names, in the sandbox's namespace. |
| `TemplateNamespaceNotAllowed` | Templates must be in the sandbox's namespace. Remove `templateRef.namespace`. |
| `ProviderNotFound` | Create the `OpenShellProvider`, or the gateway provider, that `providers` names. |
| `SecretNotFound` | Create the Secret and key that the provider's `secretKeyRef` names. |
| `PolicyInvalid` | Fix `spec.policy`; the gateway rejected it. |
| `UpdateRejected` | The gateway refused a change to `policy` or `providers`. Correct the spec. |
| `CreateRejected`, `PublishRejected`, `ProviderRejected` | Run `openshell -g k8s workspace get <workspace>` and check that `Managers` lists the controller's certificate CN. |
| `SecretsForbidden` | Create the Secrets RoleBinding in the namespace. See [Add a namespace](#add-a-namespace). |
| `WorkspaceConflict` | Another namespace, created earlier, uses this workspace. Change this namespace's `openshell.ai/workspace` label. |
| `WorkspaceUnavailable` | The controller can't create the workspace. Check the controller log and that `workspace_provisioners` lists its certificate CN. |
| `NamespaceNotEnabled` | The namespace lost its `openshell.ai/workspace` label. Label it again. |
| `NameCollision` | A gateway object with this name exists, and the controller didn't create it. Rename the resource. |
| `IdentityMismatch` | The gateway sandbox with this name was replaced outside the controller. Delete and recreate the resource. |

A resource that reports `CreateReplayExhausted`, `DeleteReplayExhausted`,
`NameCollision`, or `BindingChanged` won't delete by itself. Check the gateway
sandbox before you remove its finalizer; see the
[controller README](https://github.com/ai-openshell/kubernetes-controllers#readme).

## Clean up

Delete the namespaces first, so that the controller removes the gateway
objects. The finalizers hold each resource until its gateway object is gone,
which takes about a minute:

```shell
kubectl delete namespace agents team-b
openshell -g k8s sandbox list --workspace agents
```

The list is empty. Stop the port-forward, then remove the gateway registration
and the cluster:

```shell
openshell gateway remove k8s
kind delete cluster --name openshell
```

On a cluster you keep, uninstall the releases instead. Helm keeps the CRDs, and
deleting them also deletes every remaining resource of these kinds:

```shell
helm uninstall openshell-controller -n openshell-controller
helm uninstall openshell -n openshell
kubectl delete crd openshellsandboxes.openshell.ai \
  openshellsandboxtemplates.openshell.ai openshellproviders.openshell.ai
```
