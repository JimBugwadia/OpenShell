# Kubernetes sandbox CRD

The Kubernetes controller for the `OpenShellSandbox`,
`OpenShellSandboxTemplate`, and `OpenShellProvider` resources lives in
[ai-openshell/kubernetes-controllers](https://github.com/ai-openshell/kubernetes-controllers).
To build, install, and run it, follow that repository's README and its
`charts/openshell-sandbox-controller` Helm chart. The chart sets the gateway
address with `gateway.url`, the controller's client certificate with
`gateway.tls.secretName`, and the namespaces whose Secrets the controller reads
with `secretsNamespaces`. The controller connects with the client certificate
CN `openshell-sandbox-controller`.

This walkthrough shows the gateway side: the workspace managers setting that
lets only the controller change the sandboxes in a workspace. It takes about 15
minutes.

## Before you start

You need Docker and a Rust toolchain, port 18291 free, and the OpenShell 0.1.6
supervisor and sandbox images available to Docker. Run every command from the
root of your OpenShell checkout. The build output goes in its `target`
directory.

## Check that only the manager changes sandboxes

Run the script: it generates its own certificates and gateway
configuration, which are tedious to set up by hand.

```shell
DEMO_PAUSE=1 tasks/scripts/test-workspace-managers-gateway.sh
```

It starts a gateway from this checkout with:

```toml
[openshell.gateway.workspace_managers]
default = ["mtls:openshell-k8s-controller", "mtls:agent-executor"]
```

and four client certificates: `openshell-k8s-controller` (a manager),
`agent-executor` (a second manager: a service that creates a sandbox per
conversation with the existing sandbox API), `openshell-cli` (an ordinary user), and
`oncall` with `OU=operator`.

| Step | What happens | Point out |
| :- | :- | :- |
| 1 | `openshell-cli` tries `sandbox create` | Rejected: "this workspace is managed by another identity" |
| 2 | `openshell-k8s-controller` creates `managed-1` | The sandbox records `internal.openshell.ai/workspace-manager: mtls:openshell-k8s-controller` and the list in effect |
| 3 | `openshell-cli` lists, then tries `delete` and `stop` | Reading works; changes are rejected |
| 4 | The gateway restarts with an extra manager in the list | It refuses to start while sandboxes exist, and starts again with the original list |
| 5 | `oncall` deletes `managed-1` | Operators keep an emergency stop and delete |
| 6 | Revisions `agent-r1` and `agent-r2` of template family `agent` are published, and `agent-executor` creates `session-1` from `--template agent` | The session resolves to `agent-r2` and records `agent-executor` as its manager; the controller can't delete it. `openshell-cli` can't publish a template, and `agent-executor` can't delete the controller's |

The script uses a temporary directory for everything, including the CLI's
configuration, so it doesn't change your registered gateways.

## Troubleshooting

- **A step fails in the script:** the script prints the gateway log and cleans
  up what it created.
- **Port 18291 is in use:** set `MANAGERS_TEST_PORT`.
