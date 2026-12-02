---
authors:
  - "@JimBugwadia"
state: draft
links:
  - https://github.com/ai-openshell/openshell/issues/6073
  - https://github.com/ai-openshell/openshell/issues/5062
  - https://github.com/ai-openshell/openshell/issues/1719
  - https://github.com/ai-openshell/openshell/issues/5847
  - https://github.com/ai-openshell/openshell/issues/3362
  - https://github.com/ai-openshell/openshell/pull/5518
---

# RFC 0030 - Kubernetes Resources for Sandboxes, Templates, and Providers

<!--
See rfc/README.md for the full RFC process and state definitions. Do not
create an RFC until a GitHub issue exists and maintainers have assigned the
RFC number from that issue.
-->

## Summary

This RFC adds an optional Kubernetes controller and three custom resources in
the API group `openshell.ai/v1alpha1`:

- `OpenShellSandbox`
- `OpenShellSandboxTemplate`
- `OpenShellProvider`

You declare long-lived agents in Git, deliver them with
Argo CD or Flux, govern them with Kubernetes RBAC and admission policy, and
wait for them with `kubectl wait`. The controller is an ordinary client of the
gateway's public gRPC API, the same API that the CLI and SDKs use. It never
creates compute resources itself.

Each Kubernetes namespace that opts in maps to one gateway workspace. A new
gateway setting, `workspace_managers`, makes such a workspace
Kubernetes-managed: only the controller can create or change its sandboxes,
templates, and providers. Everyone else can still read them, connect to
sandboxes, and run commands in them. Workspaces without an entry, and gateways
without the controller, work as they do today.

## Motivation

Teams that run agents on Kubernetes already deliver everything else from Git.
Argo CD and Flux can install the OpenShell gateway with its Helm chart, but not
the agents that run inside OpenShell sandboxes. Today you create sandboxes,
templates, and providers only through the gateway, with the CLI, an SDK, or
gRPC. To deploy an agent from Git, teams write scripts that call the CLI from
CI.

Those scripts lose what Kubernetes gives every other workload:

- **Access control.** Permissions live in the gateway, not in namespace RBAC,
  so platform teams manage two access models.
- **Drift detection and self-heal.** A CLI call runs once. Nothing notices
  when the gateway's state stops matching Git.
- **Health.** `kubectl wait` and GitOps health checks can't see a sandbox.
- **Policy and audit.** Admission policy engines such as Kyverno, Gatekeeper,
  and ValidatingAdmissionPolicy don't run, and Kubernetes audit logs don't
  record changes.

The Kubernetes compute driver creates `agents.x-k8s.io/Sandbox` objects, but
they describe pods and the driver owns them. They don't carry policy,
providers, or templates, so they can't serve as the declared intent.

<https://github.com/ai-openshell/openshell/issues/5062> proposed serving
sandboxes from an aggregated API server in the gateway. Reviewers preferred
custom resources and a controller that calls the gateway API, because a
controller supports more than one gateway in a cluster, needs no change to how
the gateway stores data, and works with `kubectl wait`, admission policy, and
GitOps health checks. This RFC describes that design. It needs an RFC because
it adds a public Kubernetes API, a new gateway authorization model for
workspaces, and a component that operators install and run.

## Non-goals

- **Installing or upgrading the gateway.**
  <https://github.com/ai-openshell/openshell/issues/5847> proposes an operator for
  that. The controller works with a gateway installed by the Helm chart, the
  operator, or any other way.
- **Sandboxes created on demand.** Sandboxes created for each user, session,
  or conversation stay on the gateway API. They never become Kubernetes
  resources, so etcd grows with the number of declared agents, not with
  traffic.
- **Mirroring gateway objects into Kubernetes.** Sandboxes created through the
  gateway API in other workspaces don't get resources.
- **Mixed managers in one workspace.** A workspace is either
  Kubernetes-managed or gateway-managed in this RFC.
- **Native declarative apply in the CLI and SDKs.** `openshell apply -f`, with
  gateway-owned recovery, is possible follow-up work. This RFC keeps recovery in
  the controller.
- **Rollout strategies.** This RFC adds no canaries, session migration, or
  zero-downtime replacement. Delivery tooling owns those.
- **A policy resource, shared templates across namespaces, and sandbox sets.**
  They can follow without changing the fields defined here.

## Proposal

### Architecture

The controller watches the three resources in every namespace that opts in,
and applies each one to the namespace's gateway workspace. Kubernetes stores
the declared intent and the controller's recovery journal. The gateway
database remains the record of each object's configuration and state.

```mermaid
graph LR
    Git --> GitOps[Argo CD or Flux]
    GitOps --> API[Kubernetes API server]
    API -->|watch| Ctrl[OpenShell controller]
    Ctrl -->|status| API
    Ctrl -->|gRPC, own identity| GW[Gateway]
    CLI[CLI and SDKs] -->|gRPC| GW
    GW --> DB[(Gateway database)]
    GW --> Drivers[Compute drivers]
```

- **The controller is optional.** The gateway doesn't depend on it, and a
  gateway outside Kubernetes works unchanged.
- **It uses only the public API.** The controller calls the same gRPC methods
  as the CLI. It has no access to the gateway database or the compute driver.
- **It has its own identity.** It authenticates to the gateway with its own
  mTLS client certificate, `CN=openshell-k8s-controller`, separate from every
  user's, so the gateway can tell its calls apart. Its Kubernetes
  ServiceAccount is used only for the Kubernetes API; the gateway doesn't see
  it.
- **It runs separately from the gateway.** It's a Rust Deployment with
  Lease-based leader election, packaged as a standalone Helm chart rather than
  a sub-chart of the gateway chart. It can run in the gateway's cluster or in
  another one, and you upgrade it on its own schedule. Sharing Rust code lets
  it validate policy with the gateway's own parser.

### Resources

All three resources are namespaced, in API group `openshell.ai`, version
`v1alpha1`.

| Resource | Short name | Gateway object |
|---|---|---|
| `OpenShellSandbox` | `ossbx` | A sandbox. |
| `OpenShellSandboxTemplate` | `ossbxt` | A template family. Each spec change publishes a new revision. |
| `OpenShellProvider` | `osprov` | A provider. Credentials come from Kubernetes Secrets in the same namespace. |

```yaml
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandboxTemplate
metadata:
  name: support-agent
  namespace: agents
spec:
  image: registry.example.com/support-agent@sha256:9f2c...
  resources:
    cpu: "2"
    memory: 4Gi
---
apiVersion: openshell.ai/v1alpha1
kind: OpenShellProvider
metadata:
  name: nvidia
  namespace: agents
spec:
  type: nvidia
  credentials:
    - name: NVIDIA_API_KEY
      secretKeyRef:
        name: nvidia-credentials
        key: api-key
---
apiVersion: openshell.ai/v1alpha1
kind: OpenShellSandbox
metadata:
  name: support-agent
  namespace: agents
spec:
  templateRef:
    name: support-agent
  providers: [nvidia]
  command: ["/app/agent", "--serve"]
  restartPolicy: Always
  stopped: false
```

**`OpenShellSandbox`** takes the existing sandbox inputs: a `templateRef` or
an inline `workload`, but not both; `providers`; `command`; `restartPolicy`;
`serviceExposures`; and an inline `policy`. It adds `stopped`.

- **Mutable fields** are `providers`, `policy`, and `stopped`. The controller
  attaches and detaches providers, applies the policy, and stops or starts the
  sandbox. The gateway sandbox keeps its ID.
- **Immutable fields** are `templateRef`, `workload`, `command`,
  `restartPolicy`, and `serviceExposures`, because they take effect when the
  sandbox starts. A CEL transition rule in the CRD rejects changes to them, so
  `kubectl apply` fails instead of the sandbox silently keeping its old
  settings. To run a different workload, create a new resource.

**`OpenShellSandboxTemplate`** carries the image and workload settings, so Git
holds the reviewed workload content, not only its name. Gateway templates
can't change in place, so the controller publishes each spec change as a new
revision, named `<name>-r<N>`. New sandboxes use the current revision, and
existing sandboxes keep the revision they started with.
`status.currentRevision` records the latest. A `templateRef` can also name a
gateway template that has no resource.

Templates don't expose warm pools in `v1alpha1`. The gateway derives a warm
pool from a template's startup tuning, `ready_within` and `max_burst`
(<https://github.com/ai-openshell/openshell/pull/5518>), and a pool serves only
the template it came from. Without tuning, the gateway keeps no spare
runtimes, so the controller's revisions cost nothing. A later `spec.startup`
field with `readyWithin` and `maxBurst` must keep pools from following old
revisions:

- **Only the current revision carries startup tuning.** When the controller
  publishes a new revision, it removes the tuning from the previous one, and
  the gateway drains that pool's unclaimed runtimes. Sandboxes that still run
  an old revision are unaffected.
- **The controller deletes superseded revisions that no sandbox uses**, so
  revision history doesn't grow without bound.
- **A new revision starts cold.** Its pool fills after it's published, so
  frequent template changes reduce the benefit of warm pools. Status reports
  the revision, so a rollout can wait for the new pool.

**`OpenShellProvider`** declares a provider with references to Kubernetes
Secrets, for both credentials and per-provider refresh material. The resource
never holds a value. Its `type` can't change.

### Namespaces and workspaces

A namespace opts in with a label whose value names its gateway workspace:

```shell
kubectl label namespace agents openshell.ai/workspace=agents
```

- **One controller serves every labeled namespace.** It watches namespaces
  that carry the label, so a newly labeled namespace takes effect within
  seconds. An optional extra label selector lets several controllers, one per
  gateway, share a cluster.
- **Each workspace maps to one namespace.** If two namespaces carry the same
  value, the namespace created first keeps the workspace, and resources in the
  other report `WorkspaceConflict`. Kubernetes names are unique only within a
  namespace, so two namespaces sharing a workspace could overwrite each
  other's gateway objects.
- **The controller creates missing workspaces.** If the gateway lists the
  controller's identity in `workspace_provisioners`, the controller becomes
  the new workspace's manager. Onboarding a team then needs a label, not a
  gateway configuration change or restart.
- **An admission policy enforces opt-in.** The chart ships a
  ValidatingAdmissionPolicy that rejects OpenShell resources in namespaces
  without a valid label.
- **Labeling a namespace is a privileged action.** The label decides which
  workspace a namespace's resources reach. Clusters where tenants can label
  their own namespaces should restrict who can set `openshell.ai/workspace`.

### Workspace managers

Two gateway settings decide who can change a workspace's objects:

```toml
[openshell.gateway]
# Identities that become the manager of each workspace they create.
workspace_provisioners = ["mtls:openshell-k8s-controller"]

[openshell.gateway.workspace_managers]
# Per workspace, the identities allowed to change its sandboxes, templates,
# and providers.
agents = ["mtls:openshell-k8s-controller"]
```

Each identity is written as `<provider>:<subject>`, the form the gateway's
authentication already produces. The subject is the client certificate CN for
`mtls`, and the token's `sub` claim for `oidc`. So
`mtls:openshell-k8s-controller` means "a caller that presented a client
certificate, issued by the gateway's CA, with `CN=openshell-k8s-controller`".
It isn't a Kubernetes ServiceAccount; see [Open questions](#open-questions)
for that option.

In a managed workspace, only its managers can `create`, `delete`, `stop`, `start`,
`suspend`, `resume`, or `update` sandboxes; `attach` or `detach` providers; expose
services; `approve` or `edit` policy drafts; `create` or `delete` templates; and
`create`, `update`, or `delete` providers. Other authorized callers can still list
and inspect these objects, read logs, and run commands with `sandbox exec`.
Operators, and users with the configured admin role, keep an emergency stop
and delete. The controller then reports the sandbox as missing and doesn't
recreate it.

- **The gateway enforces it by authenticated identity**, not by client type,
  on every interface.
- **The setting is a list of identities, not a mode.** Several controllers,
  for example one per cluster, can manage one workspace, and mixed managers
  can follow later without a data migration.
- **A provisioned workspace records its manager** in the
  `internal.openshell.ai/workspace-managers` annotation when the controller
  creates it. A `workspace_managers` entry takes precedence.
  `openshell workspace get` shows the effective managers, from a new
  `managers` field on `Workspace`.
- **A workspace without an entry is gateway-managed** and works as it does
  today.
- **Roles still apply.** The controller needs the workspace admin role to
  manage templates and providers.

The policy advisor's draft approvals change a running sandbox's policy, so the
manager check blocks them in a Kubernetes-managed workspace. To approve a rule
for a declared sandbox, add it to the sandbox's policy in Git.

### Reconciliation, status, and deletion

The controller records its progress in each resource's status so that a crash,
restart, or leader change never duplicates or loses work.

```mermaid
sequenceDiagram
    participant K as Kubernetes
    participant C as Controller
    participant G as Gateway
    C->>K: Add finalizer
    C->>K: Record create attempt and request ID in status.journal
    C->>G: CreateSandbox (request ID)
    G-->>C: Sandbox ID
    C->>K: Record sandbox ID, Ready=True
    Note over K,C: Resource deleted
    C->>G: DeleteSandbox (expected sandbox ID)
    G-->>C: Accepted
    C->>G: Confirm the sandbox is gone
    C->>K: Remove finalizer
```

- **Finalizers come first.** The controller adds its finalizer before any
  gateway call, and removes it only after the gateway reports the object gone,
  not when it accepts the delete. This also covers deleting the whole
  namespace.
- **Requests are replayed, not repeated.** The controller records each
  attempt in `status.journal` before sending it, and sends the same request ID
  after a lost response or restart.
- **Deletes are pinned.** A new optional `expected_sandbox_id` on
  `DeleteSandboxRequest` makes the gateway delete the sandbox only if its ID
  matches. The controller never deletes a sandbox that replaced the one it
  created.
- **`Ready` describes the declaration.** Each resource has a `Ready`
  condition, `observedGeneration`, `phase`, and `reason`. A sandbox also
  reports `sandboxId`, `templateRevision`, and an informational
  `gatewayPhase`. A provisioned sandbox stays `Ready` while it's stopped,
  suspended, or completed, so sleeping and waking never changes GitOps health.
  Error and unknown phases block. Whether the agent works is a separate
  condition, `Available`; see [Sandbox availability](#sandbox-availability).
- **Failures are visible.** Resources report reasons such as
  `TemplateNotFound`, `PolicyInvalid`, `SecretNotFound`, `SecretsForbidden`,
  `WorkspaceConflict`, `WorkspaceUnavailable`, `NamespaceNotEnabled`, and
  `CreateRejected`, and the controller's `/readyz` endpoint reports problems
  that an administrator must fix.
- **Status stays current without load.** While a sandbox starts or stops, the
  controller follows the gateway's `WatchSandbox` stream, so `gatewayPhase`
  updates within seconds. It checks settled sandboxes every 2 minutes, writes
  status only when it changes, and reconciles at most 16 resources at a time.
  A flag turns `gatewayPhase` off for zero status writes from sleep and wake.

### Sandbox availability

`Ready` means the gateway accepted the declared spec. It doesn't show that the
agent stays up: a process can start, crash, and restart, or run without the
policy or credentials it needs. Each `OpenShellSandbox` therefore has a second
condition, `Available`, the way a Deployment separates `Available` from
rollout progress. GitOps health checks read `Available` instead of `Ready`.

The controller computes `Available` from the gateway's `WatchSandbox` stream,
which it already follows, so it adds no gateway calls and no polling for each
sandbox. `Available` is `True` when all of these hold:

- The sandbox is `READY`.
- `current_policy_version` matches the policy the controller applied.
- Every attached provider reports ready.
- Every endpoint in `endpoint_statuses`, which the gateway checks passively
  for tool servers such as MCP over HTTP, last succeeded.
- `restart_count` hasn't increased for `spec.minReadySeconds`, 30 seconds by
  default.

Otherwise it's `False` with a reason such as `CrashLooping`,
`PolicyNotLoaded`, `ProviderNotReady`, or `EndpointUnreachable`. The
controller keeps one timer for each sandbox inside its window and none after.
A stopped or suspended sandbox reports `Available=True` with reason `Stopped`
or `Suspended`, and a completed sandbox reports reason `Completed`, so sleep
and wake don't change application health.

`OpenShellSandboxTemplate` status reports, for its current revision, how many
sandboxes run it and how many are `Available`, so a GitOps tool can gate a
template change on the sandboxes that use it.

Health checks read `Available` only when `observedGeneration` matches the
resource's generation. In Argo CD, that's a Lua health check; in Flux 2.5 and
later, a CEL expression in `healthCheckExprs`. A check that needs a real
request, such as a test prompt, belongs in a hook that runs once per
application, for example an Argo CD PostSync Job or a Flux post-deployment
test that calls `openshell sandbox exec`.

### Secrets

Kubernetes Secrets are the source of truth for credential values, typically
synced from a secret manager by the External Secrets Operator.

1. You store or rotate a value in a Secret in the team's namespace.
2. The controller reads it, for each `OpenShellProvider` that references it.
3. The controller sends it over the authenticated gateway connection when it
   creates or updates the provider. The gateway stores its copy with its
   configured credential driver: the database, Kubernetes Secrets, or Vault.
4. The sandbox gets a placeholder. The sandbox proxy adds the real value only
   to requests that its policy allows, so the agent never sees it.

- **Access is granted per namespace.** The chart ships a ClusterRole for
  reading Secrets with no ClusterRoleBinding. An administrator grants it in
  each namespace with a RoleBinding, either through the chart's
  `secretsNamespaces` value or with their own tooling. Labeling a namespace
  never grants Secret access by itself. A namespace whose providers reference
  no Secrets needs no RoleBinding.
- **Rotation reaches the gateway within seconds.** The controller watches
  Secret metadata in namespaces whose providers reference Secrets, and
  re-applies only the providers that reference a changed Secret. Provider
  status records each Secret's resource version, never its value.
- **Values never leave their path.** Status, events, and errors don't include
  values, and the controller never calls `RevealSecret`.
- **The controller's access to OpenShell resources is cluster-wide.**
  Deleting a namespace deletes its RoleBindings in no particular order, so a
  namespaced grant could disappear before the controller removed its
  finalizers, and the namespace would never finish deleting. The cluster-wide
  grant covers only `openshell.ai` resources and watching namespaces. Deleting
  resources needs no Secrets.

Shared refresh material, such as one OAuth client secret used by many
providers, belongs in workspace secrets from
[RFC 0024](../0024-workspace-secrets/README.md). A resource for them can
follow once that RFC lands.

### Packaging and operations

The controller ships as a container image and a Helm chart that installs the
CRDs (kept on uninstall), the controller's RBAC, optional ClusterRoles for
platform engineers and developers, the admission policy, and a Deployment with
leader election, a readiness probe, and credential reload. The controller
reloads rotated gateway credentials without a restart.

```shell
helm install openshell-controller deploy/helm/openshell-k8s-controller \
  --namespace openshell-controller --create-namespace \
  --set gateway.url=https://openshell.openshell.svc:8080 \
  --set gateway.tls.secretName=openshell-controller-tls \
  --set "secretsNamespaces={agents}"
kubectl label namespace agents openshell.ai/workspace=agents
kubectl apply -f support-agent.yaml
kubectl wait ossbx/support-agent -n agents --for=condition=Ready
openshell sandbox exec --workspace agents --name support-agent -- echo hello
```

## Implementation plan

The gateway changes and the controller are opt-in, so they can land
incrementally without changing behavior for existing users. A working
implementation, with tests and docs, is on
[`feat/6073-k8s-sandbox-crd/JimBugwadia`](https://github.com/JimBugwadia/OpenShell/tree/feat/6073-k8s-sandbox-crd/JimBugwadia).

1. **Gateway.** Add `workspace_managers` and `workspace_provisioners`, the
   `managers` field on `Workspace`, and `expected_sandbox_id` on
   `DeleteSandboxRequest`. Enforce managers for sandboxes, templates, and
   providers. Document the settings in the gateway configuration reference and
   mark them experimental. Test that only managers can change a managed
   workspace and that unmanaged workspaces are unaffected.
2. **Controller crate.** Add `crates/openshell-k8s-controller` with the three
   resources, the recovery journal, namespace opt-in, Secret handling, status
   streams, the `Available` condition and template rollout status, leader
   election, and credential reload. Unit-test reconciliation
   against a mock gateway, including lost responses, restarts, rejected
   immutable edits, and deletion.
3. **Packaging.** Add the controller image, the
   `deploy/helm/openshell-k8s-controller` chart, and Helm tests for install,
   leader failover, credential rotation, namespace opt-in, and readiness.
4. **Docs.** Add a Kubernetes sandbox resources page, image requirements, a
   walkthrough under `examples/`, the chart README, and rows in the
   `debug-openshell-cluster` skill.
5. **End-to-end validation.** Run the whole stack in a kind cluster with a
   NetworkPolicy-enforcing network plugin, such as Cilium. Confirm that the
   sandbox's workload pod can't open connections directly, that deleting a
   namespace finishes and removes its gateway objects, and that Argo CD
   reports sync, health, self-heal, and prune correctly.

Potential follow-ups after the first release:

- **Warm pools.** Template startup tuning, with the revision rules in
  [Resources](#resources).
- **A read-only runtime view.** A `SandboxRuntime` resource in its own API
  group, such as `runtime.openshell.ai`, served by an aggregated API server
  that reads live state from the gateway, the way metrics-server serves
  `PodMetrics` next to Pods. It would show phase, restarts, endpoints, and
  sandboxes that the controller doesn't manage, such as session sandboxes,
  with no etcd writes, and would replace `gatewayPhase` in sandbox status.

  It's deferred because an aggregated API puts its server in the cluster's
  discovery path. While the server is unavailable, discovery for its group
  fails, clients that discover every group report errors, and namespace
  deletion stalls with `NamespaceDeletionDiscoveryFailure` because the
  namespace controller can't confirm the namespace is empty. CRDs avoid this
  because kube-apiserver serves them. The view therefore needs:

  - At least two replicas, a PodDisruptionBudget, and anti-affinity, like
    other critical cluster add-ons.
  - Independence from the gateway: it keeps serving discovery, and returns a
    stale or empty view with a condition instead of an error when the gateway
    is unreachable, so a gateway outage doesn't become a cluster outage.
  - Read-only access, which avoids admission and write semantics.
  - Delegated authentication, authorization with SubjectAccessReview, and an
    exclusion for its API group in GitOps tools.

  `Available` and `gatewayPhase` cover the first release's needs without
  that commitment.

The API starts at `v1alpha1`, so field changes before `v1beta1` don't need
conversion webhooks. Graduating to `v1beta1` needs a load test that confirms
the etcd and gateway projections under [Risks](#risks).

## Risks

- **Two copies of intent.** Kubernetes stores the declaration and the gateway
  stores the applied state. In a managed workspace only the controller writes,
  so each object has one writer, and status reports the revision that the
  gateway accepted. An administrator's emergency stop or delete still makes
  the two differ; the controller reports the difference instead of undoing it.
- **Deletion depends on the controller.** Finalizers block deletion until the
  controller removes the gateway object, so a controller outage stalls
  namespace deletion. A rejected or never-submitted create releases its
  finalizer without a gateway call, and the runbook documents manual recovery.
  Removing a finalizer by hand leaves the gateway object behind.
- **The namespace label grants a workspace.** Anyone who can label namespaces
  chooses which workspace their resources reach. Mitigations are the
  one-namespace-per-workspace rule, the namespace selector, and admission
  control on namespace labels. Secret access needs a separate RoleBinding.
- **etcd and gateway load.** The prototype stores about 2.8 KB per sandbox
  resource, makes 7 Kubernetes writes from creation to `Ready`, and none while
  `Ready`. 10,000 declared sandboxes would use about 28 MB of etcd and cause
  about 83 gateway checks a second when settled. Each sandbox on the
  Kubernetes driver already stores a Pod and an `agents.x-k8s.io/Sandbox`
  object, so declarations are a small share. On-demand sandboxes stay off
  Kubernetes. A load test must confirm these numbers.
- **Validation errors appear late.** Errors that only the gateway can detect,
  such as an invalid policy, appear as conditions rather than `kubectl apply`
  failures. The CRD schema and CEL rules catch structural errors at admission.
- **A new component to support.** The project takes on a controller, a chart,
  and a Kubernetes API with compatibility obligations once it leaves alpha.

## Alternatives

### An aggregated API server in the gateway

Proposed in <https://github.com/ai-openshell/openshell/issues/5062>. It stores
nothing in etcd and has one source of truth. But a cluster can register only
one server for each API group and version, so it can't serve several gateways.
If the gateway is down, discovery and namespace deletion stall, and watch,
server-side apply, and admission need custom work. An aggregated server
remains a good fit for a read-only runtime view that shows live state with no
etcd writes, not for declared intent; see the follow-ups in
[Implementation plan](#implementation-plan).

### The driver's `agents.x-k8s.io/Sandbox` objects

The Kubernetes driver already creates these objects. They describe pods,
the driver owns them, and they exist only on the Kubernetes driver. They can't
carry policy, providers, or templates, and editing them would bypass the
gateway.

### Running the CLI from CI, or doing nothing

Teams can keep calling the CLI from pipelines. This needs no new code, but it
gives no drift detection, self-heal, health, or admission policy, and keeps
access control in the gateway instead of namespace RBAC.

### Native declarative apply in the gateway first

`openshell apply -f`, with the gateway owning recovery, would serve users
outside Kubernetes too. It needs new durable intent and revision tracking in
the gateway database. Current demand is Kubernetes GitOps, so this RFC keeps
recovery in the controller. If native apply arrives, the gateway can take over
recovery from the controller instead of both owning it, without changing the
resources.

## Prior art

- **Kubernetes operators and controllers**, such as cert-manager and Crossplane
  providers, declare external resources as custom resources and reconcile them
  through the external system's API, with finalizers that guard cleanup. This
  RFC follows the same pattern, including status conditions that GitOps tools
  already understand.
- **metrics-server** serves `PodMetrics` through API aggregation next to Pods
  that etcd stores. It's the model for a later read-only runtime view, and
  shows why intent and live state are better split across two APIs.
- **Argo CD and Flux health checks** read conditions and
  `observedGeneration`. Designing status around them makes sync, health,
  self-heal, and prune work with a short health check.
- **Deployment's `Available` condition and `minReadySeconds`** separate a
  rollout that's progressing from one whose Pods stayed ready long enough to
  count. `Available` on a sandbox follows the same split.
- **[RFC 0024](../0024-workspace-secrets/README.md)** introduces workspace
  secrets for shared refresh material. This RFC leaves shared refresh material
  to it.

## Open questions

- Should the controller authenticate with its Kubernetes ServiceAccount
  instead of a client certificate? The gateway would verify the token with the
  TokenReview API and accept identities such as
  `k8s:system:serviceaccount:openshell-controller:openshell-k8s-controller` in
  `workspace_managers`. This works only when the gateway runs in the same
  cluster.
- Should mixed managers within one workspace follow, letting a session service
  and the controller share a workspace? Which use cases justify the
  per-operation ownership rules that it needs?
- When should policy get its own resource, and should teams share policies
  across namespaces the way they would share templates?
- Should template references across namespaces follow, so platform teams can
  publish shared templates from a namespace they control? Only templates from
  listed namespaces would be allowed to set placement.
- Do agents need a readiness probe that the supervisor runs inside the
  sandbox, beyond stability, endpoint status, and delivery hooks? It would
  test the agent rather than its process, but needs a template field,
  supervisor support, and a gateway condition.
- Should a sandbox set with a replica count follow for interchangeable
  workers, and how would a new template revision reach existing members?
