# OpenShell Kubernetes controller Helm chart

> **Experimental** - this chart deploys the Kubernetes controller.
> The resource API and chart values can change without notice.

This chart runs the OpenShell Kubernetes controller as a Deployment. The
controller watches `OpenShellSandbox`, `OpenShellSandboxTemplate`, and
`OpenShellProvider` resources in every namespace labeled
`openshell.ai/workspace=<workspace>`, and applies each namespace's resources
to that workspace of an OpenShell gateway through the gateway's API. It
creates the workspace if it doesn't exist. The gateway can run in this
cluster, another cluster, or outside Kubernetes.

The chart installs:

- The three OpenShell CRDs, generated from the controller binary. They're kept
  when you uninstall the release.
- A ServiceAccount; a ClusterRole and ClusterRoleBinding for the OpenShell
  resources and for watching namespaces; and a Role for the leader Lease in the
  release namespace. The OpenShell resources are granted cluster-wide so that
  deleting a namespace can't remove the controller's access before its
  finalizers finish.
- A ClusterRole that reads Secrets, with no ClusterRoleBinding. A RoleBinding
  grants it in one namespace: the chart creates one in each namespace in
  `secretsNamespaces`, or you create them yourself.
- A ValidatingAdmissionPolicy that rejects OpenShell resources in a namespace
  without the label, so they fail when you apply them.
- The `openshell-sandbox-platform` and `openshell-sandbox-developer`
  ClusterRoles for people. Bind them per namespace with a RoleBinding.
- A Deployment with one replica that reconciles while it holds a leader
  Lease. The Lease keeps the old and new pods from reconciling at once during
  a rolling update. Set `replicaCount` to 2 for a standby that takes over
  within seconds if the leader stops.

## Before you install

1. Issue a client certificate for the controller from the gateway's client CA,
   and don't use it for anything else. If people or other tools share it, they
   can change the controller's workspaces too. With the gateway chart, set
   `certManager.enabled=true` and request the certificate from its
   `<release>-ca-issuer` Issuer.

2. List the certificate's identity in the gateway's `workspace_provisioners`,
   so the controller becomes the manager of each workspace it creates. For a
   certificate with the common name `openshell-sandbox-controller`:

   ```toml
   [openshell.gateway]
   workspace_provisioners = ["mtls:openshell-sandbox-controller"]
   ```

3. Install the release in its own namespace, not in a namespace it applies.
   If it ran there, deleting that namespace would delete the controller
   before it could clean up the gateway sandboxes. Store the gateway CA and
   the controller's certificate and key in a Secret in the release namespace:

   ```shell
   kubectl create namespace openshell-controller
   kubectl create secret generic openshell-controller-tls -n openshell-controller \
     --from-file=ca.crt --from-file=tls.crt --from-file=tls.key
   ```

## Install

```shell
helm install openshell-controller deploy/helm/openshell-sandbox-controller \
  --namespace openshell-controller \
  --set gateway.url=https://openshell.openshell.svc:8080 \
  --set gateway.tls.secretName=openshell-controller-tls \
  --set "secretsNamespaces={agents}"
```

## Add a namespace

Label the namespace with its gateway workspace, and let the controller read
its Secrets:

```shell
kubectl label namespace agents openshell.ai/workspace=agents
kubectl create rolebinding openshell-controller-openshell-sandbox-controller-secrets -n agents \
  --clusterrole=openshell-controller-openshell-sandbox-controller-openshell-controller-secrets \
  --serviceaccount=openshell-controller:openshell-controller-openshell-sandbox-controller
```

Instead of the `kubectl create rolebinding` command, you can add the namespace
to `secretsNamespaces` and upgrade the release. When namespaces come and go,
create the RoleBinding with the tooling that creates the namespace, such as an
Argo CD application or a Kyverno generate rule, so a recreated namespace gets
it back.

Each namespace maps to its own workspace. If a second namespace has the same
label value, its resources report `WorkspaceConflict` until you change it.
Removing the label stops the controller from applying new resources there;
sandboxes it already created can still be deleted.

When several gateways share a cluster, install one release per gateway, each
with a `namespaceSelector`, such as `openshell.ai/gateway=prod`, and with
`crds.install`, `userRoles.create`, and `admissionPolicy.enabled` set to
`false` in every release but one.

## Check health

The pod is ready unless the controller lacks permissions or can't reach the
gateway. To see why it isn't, read `/readyz`:

```shell
kubectl -n openshell-controller port-forward deploy/openshell-controller-openshell-sandbox-controller 8081 &
curl -s localhost:8081/readyz
```

A provider in a namespace without a Secrets RoleBinding reports
`SecretsForbidden`.

## Rotate credentials

Update the Secret in place. The kubelet updates the mounted files, and the
controller reconnects with the new certificate within
`credentialReloadSeconds` of the update, without a restart. If it can't
connect with the new certificate, it keeps the current connection and tries
again.

## Values

| Key | Default | Description |
|-----|---------|-------------|
| `gateway.url` | `""` | Required. The gateway URL that the controller calls. |
| `gateway.tls.secretName` | `""` | Secret with `ca.crt`, `tls.crt`, and `tls.key`. |
| `gateway.token.secretName` | `""` | Secret with an OIDC bearer token, instead of or with a certificate. |
| `gateway.token.key` | `token` | Key of the token in the Secret. |
| `secretsNamespaces` | `[]` | Namespaces where the chart lets the controller read Secrets. |
| `namespaceSelector` | `""` | Extra label selector for the namespaces this release applies. |
| `namespaceResyncSeconds` | `60` | Seconds between full checks of the labeled namespaces. The controller also watches them, so this mainly retries workspaces the gateway couldn't create. |
| `admissionPolicy.enabled` | `true` | Reject OpenShell resources in unlabeled namespaces. Set `false` in every release but one. |
| `healthPort` | `8081` | Port of the `/readyz` endpoint. |
| `replicaCount` | `1` | Replicas. More than one requires `leaderElection.enabled`. |
| `leaderElection.enabled` | `true` | Run the controllers only in the replica that holds the Lease. |
| `leaderElection.leaseDurationSeconds` | `15` | How long the Lease stays valid without a renewal. |
| `credentialReloadSeconds` | `10` | Seconds between checks for rotated credentials; `0` disables reloading. |
| `maxConcurrentReconciles` | `16` | Reconciles that may run at once. |
| `reportGatewayPhase` | `true` | Report the gateway's runtime phase in `status.gatewayPhase`. The `Available` condition is reported either way. |
| `settledObservationSeconds` | `120` | Seconds between checks of a sandbox that isn't changing, from 30 to 86400. |
| `crds.install` | `true` | Install the CRDs. Set `false` in every release but one. |
| `userRoles.create` | `true` | Create the ClusterRoles for people. Set `false` in every release but one. |
| `image.repository` | `quay.io/ai-openshell/sandbox-controller` | Controller image. |
| `image.tag` | chart `appVersion` | Image tag. |
| `hostAliases` | `[]` | Extra `/etc/hosts` entries, to reach a gateway that cluster DNS doesn't resolve. |

See [values.yaml](values.yaml) for resources, security contexts, and
scheduling values.

## Test

`tasks/scripts/test-sandbox-controller-helm.sh` installs the chart in a kind
cluster against a gateway built from the checkout, then tests leader failover,
credential rotation, and uninstall.

After you change the CRD types, regenerate `files/crds.yaml`; a controller
test fails while it's out of date:

```shell
{ sed -n '1,5p' deploy/helm/openshell-sandbox-controller/files/crds.yaml
  cargo run -q -p openshell-sandbox-controller -- --print-crd
} > crds.yaml.new && mv crds.yaml.new deploy/helm/openshell-sandbox-controller/files/crds.yaml
```
