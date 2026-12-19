// SPDX-License-Identifier: Apache-2.0

//! Current object metadata for validate-phase gateway interceptors.
//!
//! The gateway reads the metadata of each existing object an intercepted
//! write touches after `modify_operation` and immediately before `validate`,
//! so validate bindings see the objects named by the final operation. Only
//! `ObjectMeta` leaves this module: spec, status, and credentials never reach
//! the interceptor.

use openshell_core::proto::datamodel::v1::{ObjectMeta, WorkspaceSelector};
use openshell_core::proto::{
    ApproveAllDraftChunksRequest, ApproveDraftChunkRequest, AttachSandboxProviderRequest,
    ClearDraftChunksRequest, ConfigureProviderRefreshRequest, CreateSshSessionRequest,
    DeleteProviderRefreshRequest, DeleteProviderRequest, DeleteSandboxRequest,
    DeleteSandboxTemplateRequest, DeleteServiceRequest, DetachSandboxProviderRequest,
    EditDraftChunkRequest, ExposeServiceRequest, Provider, RejectDraftChunkRequest,
    ResumeSandboxRequest, RotateProviderCredentialRequest, Sandbox, SandboxWorkloadTemplate,
    StartSandboxRequest, StopSandboxRequest, SubmitPolicyAnalysisRequest, SuspendSandboxRequest,
    UndoDraftChunkRequest, UpdateConfigRequest, UpdateProviderRequest, UpdateSandboxRequest,
};
use openshell_gateway_interceptors::{
    CurrentObjects, CurrentStateFuture, CurrentStateSource, RpcSelector,
};
use prost::Message;
use tonic::Status;

use crate::ServerState;
use crate::auth::principal::Principal;
use crate::persistence::{ObjectType, SetResourceVersion, Store};

const OPEN_SHELL: &str = "openshell.v1.OpenShell";
const SANDBOX_UPDATES: &str = "openshell.v1.SandboxUpdates";

const SANDBOX: &str = "sandbox";
const PROVIDER: &str = "provider";
const SANDBOX_TEMPLATE: &str = "sandboxTemplate";

/// Loads current object metadata from the gateway store for one request.
pub struct GatewayCurrentState<'a> {
    pub state: &'a ServerState,
    pub principal: Option<&'a Principal>,
}

impl CurrentStateSource for GatewayCurrentState<'_> {
    fn load<'a>(
        &'a self,
        selector: &'a RpcSelector,
        operation: &'a [u8],
    ) -> CurrentStateFuture<'a> {
        Box::pin(load_current_objects(
            &self.state.store,
            self.principal,
            selector,
            operation,
        ))
    }
}

/// An existing object an operation touches.
struct Target<'a> {
    kind: &'static str,
    workspace: Option<&'a WorkspaceSelector>,
    name: &'a str,
}

impl<'a> Target<'a> {
    fn new(kind: &'static str, workspace: Option<&'a WorkspaceSelector>, name: &'a str) -> Self {
        Self {
            kind,
            workspace,
            name,
        }
    }
}

fn decode<M: Message + Default>(operation: &[u8]) -> Result<M, Status> {
    M::decode(operation)
        .map_err(|error| Status::invalid_argument(format!("invalid gRPC message: {error}")))
}

/// Return the metadata of the existing objects that `operation` touches, or
/// `None` when the method does not write an existing object.
pub async fn load_current_objects(
    store: &Store,
    principal: Option<&Principal>,
    selector: &RpcSelector,
    operation: &[u8],
) -> Result<Option<CurrentObjects>, Status> {
    macro_rules! sandbox_named {
        ($request:ty, $field:ident) => {{
            let request = decode::<$request>(operation)?;
            return load_targets(
                store,
                principal,
                &[Target::new(
                    SANDBOX,
                    request.workspace_scope.as_ref(),
                    &request.$field,
                )],
            )
            .await
            .map(Some);
        }};
    }
    macro_rules! provider_named {
        ($request:ty, $field:ident) => {{
            let request = decode::<$request>(operation)?;
            return load_targets(
                store,
                principal,
                &[Target::new(
                    PROVIDER,
                    request.workspace_scope.as_ref(),
                    &request.$field,
                )],
            )
            .await
            .map(Some);
        }};
    }

    match (selector.service.as_str(), selector.method.as_str()) {
        (SANDBOX_UPDATES, "UpdateSandbox") => sandbox_named!(UpdateSandboxRequest, name),
        (OPEN_SHELL, "AttachSandboxProvider") => {
            let request = decode::<AttachSandboxProviderRequest>(operation)?;
            sandbox_and_provider(
                store,
                principal,
                request.workspace_scope.as_ref(),
                &request.sandbox,
                &request.provider,
            )
            .await
        }
        (OPEN_SHELL, "DetachSandboxProvider") => {
            let request = decode::<DetachSandboxProviderRequest>(operation)?;
            sandbox_and_provider(
                store,
                principal,
                request.workspace_scope.as_ref(),
                &request.sandbox,
                &request.provider,
            )
            .await
        }
        (OPEN_SHELL, "DeleteSandbox") => sandbox_named!(DeleteSandboxRequest, name),
        (OPEN_SHELL, "StopSandbox") => sandbox_named!(StopSandboxRequest, name),
        (OPEN_SHELL, "StartSandbox") => sandbox_named!(StartSandboxRequest, name),
        (OPEN_SHELL, "SuspendSandbox") => sandbox_named!(SuspendSandboxRequest, name),
        (OPEN_SHELL, "ResumeSandbox") => sandbox_named!(ResumeSandboxRequest, name),
        (OPEN_SHELL, "CreateSshSession") => sandbox_named!(CreateSshSessionRequest, sandbox),
        (OPEN_SHELL, "ExposeService") => sandbox_named!(ExposeServiceRequest, sandbox),
        (OPEN_SHELL, "DeleteService") => sandbox_named!(DeleteServiceRequest, sandbox),
        (OPEN_SHELL, "SubmitPolicyAnalysis") => sandbox_named!(SubmitPolicyAnalysisRequest, name),
        (OPEN_SHELL, "ApproveDraftChunk") => sandbox_named!(ApproveDraftChunkRequest, sandbox),
        (OPEN_SHELL, "RejectDraftChunk") => sandbox_named!(RejectDraftChunkRequest, sandbox),
        (OPEN_SHELL, "ApproveAllDraftChunks") => {
            sandbox_named!(ApproveAllDraftChunksRequest, sandbox)
        }
        (OPEN_SHELL, "EditDraftChunk") => sandbox_named!(EditDraftChunkRequest, sandbox),
        (OPEN_SHELL, "UndoDraftChunk") => sandbox_named!(UndoDraftChunkRequest, sandbox),
        (OPEN_SHELL, "ClearDraftChunks") => sandbox_named!(ClearDraftChunksRequest, sandbox),
        (OPEN_SHELL, "UpdateConfig") => {
            let request = decode::<UpdateConfigRequest>(operation)?;
            // Global updates change gateway-wide settings, not a stored object.
            if request.global {
                return Ok(None);
            }
            load_targets(
                store,
                principal,
                &[Target::new(
                    SANDBOX,
                    request.workspace_scope.as_ref(),
                    &request.sandbox,
                )],
            )
            .await
            .map(Some)
        }
        (OPEN_SHELL, "UpdateProvider") => {
            let request = decode::<UpdateProviderRequest>(operation)?;
            let name = request
                .provider
                .as_ref()
                .and_then(|provider| provider.metadata.as_ref())
                .map_or("", |metadata| metadata.name.as_str());
            load_targets(
                store,
                principal,
                &[Target::new(
                    PROVIDER,
                    request.workspace_scope.as_ref(),
                    name,
                )],
            )
            .await
            .map(Some)
        }
        (OPEN_SHELL, "ConfigureProviderRefresh") => {
            provider_named!(ConfigureProviderRefreshRequest, provider)
        }
        (OPEN_SHELL, "RotateProviderCredential") => {
            provider_named!(RotateProviderCredentialRequest, provider)
        }
        (OPEN_SHELL, "DeleteProviderRefresh") => {
            provider_named!(DeleteProviderRefreshRequest, provider)
        }
        (OPEN_SHELL, "DeleteProvider") => provider_named!(DeleteProviderRequest, name),
        (OPEN_SHELL, "DeleteSandboxTemplate") => {
            let request = decode::<DeleteSandboxTemplateRequest>(operation)?;
            load_targets(
                store,
                principal,
                &[Target::new(
                    SANDBOX_TEMPLATE,
                    request.workspace_scope.as_ref(),
                    &request.name,
                )],
            )
            .await
            .map(Some)
        }
        _ => Ok(None),
    }
}

async fn sandbox_and_provider(
    store: &Store,
    principal: Option<&Principal>,
    workspace: Option<&WorkspaceSelector>,
    sandbox: &str,
    provider: &str,
) -> Result<Option<CurrentObjects>, Status> {
    load_targets(
        store,
        principal,
        &[
            Target::new(SANDBOX, workspace, sandbox),
            Target::new(PROVIDER, workspace, provider),
        ],
    )
    .await
    .map(Some)
}

async fn load_targets(
    store: &Store,
    principal: Option<&Principal>,
    targets: &[Target<'_>],
) -> Result<CurrentObjects, Status> {
    let mut objects = CurrentObjects::new();
    for target in targets {
        if target.name.is_empty() {
            continue;
        }
        // The handler rejects a missing or all-workspaces selection; there is
        // no object to describe.
        let Ok(workspace) = crate::auth::workspace_authz::selected_workspace_name(target.workspace)
        else {
            continue;
        };
        let metadata = match target.kind {
            SANDBOX => metadata_by_name::<Sandbox>(store, workspace, target.name, |sandbox| {
                sandbox.metadata
            })
            .await?
            // A sandbox principal can only act on its own sandbox, so do not
            // describe another one.
            .filter(|metadata| match principal {
                Some(Principal::Sandbox(caller)) => metadata.id == caller.sandbox_id,
                _ => true,
            }),
            PROVIDER => {
                metadata_by_name::<Provider>(store, workspace, target.name, |provider| {
                    provider.metadata
                })
                .await?
            }
            SANDBOX_TEMPLATE => {
                metadata_by_name::<SandboxWorkloadTemplate>(
                    store,
                    workspace,
                    target.name,
                    |template| template.metadata,
                )
                .await?
            }
            _ => None,
        };
        if let Some(metadata) = metadata {
            objects.insert(target.kind, metadata);
        }
    }
    Ok(objects)
}

async fn metadata_by_name<T>(
    store: &Store,
    workspace: &str,
    name: &str,
    metadata: impl FnOnce(T) -> Option<ObjectMeta>,
) -> Result<Option<ObjectMeta>, Status>
where
    T: Message + Default + ObjectType + SetResourceVersion,
{
    store
        .get_message_by_name::<T>(workspace, name)
        .await
        .map(|object| object.and_then(metadata))
        .map_err(|error| {
            Status::internal(format!(
                "load current {} for gateway interceptors failed: {error}",
                T::object_type()
            ))
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use openshell_core::proto::{
        CreateSandboxRequest, SandboxSpec, SandboxStatus, SandboxWorkloadTemplateSpec,
        workspace_selector,
    };

    use super::*;
    use crate::auth::principal::{SandboxIdentitySource, SandboxPrincipal};

    const WORKSPACE: &str = "agents";

    fn meta(id: &str, name: &str, owner: &str) -> ObjectMeta {
        ObjectMeta {
            id: id.into(),
            name: name.into(),
            workspace: WORKSPACE.into(),
            labels: HashMap::from([("example.com/owner".into(), owner.into())]),
            annotations: HashMap::from([("example.com/note".into(), "kept".into())]),
            ..ObjectMeta::default()
        }
    }

    fn selector(service: &str, method: &str) -> RpcSelector {
        RpcSelector {
            service: service.into(),
            method: method.into(),
        }
    }

    #[allow(clippy::unnecessary_wraps)] // Matches the request field type.
    fn scope() -> Option<WorkspaceSelector> {
        Some(workspace_selector(WORKSPACE.to_string()))
    }

    struct Fixture {
        store: Store,
        sandbox: ObjectMeta,
        provider: ObjectMeta,
        template: ObjectMeta,
    }

    async fn fixture() -> Fixture {
        let store = Store::connect("sqlite::memory:").await.unwrap();
        store
            .put_message(&Sandbox {
                metadata: Some(meta("sb-1", "dev-1", "user-42")),
                spec: Some(SandboxSpec {
                    providers: vec!["llm".into()],
                    ..SandboxSpec::default()
                }),
                status: Some(SandboxStatus {
                    agent_pod: "status-only-value".into(),
                    ..SandboxStatus::default()
                }),
                host_key_fingerprint: "SHA256:fingerprint-value".into(),
                ..Sandbox::default()
            })
            .await
            .unwrap();
        store
            .put_message(&Provider {
                metadata: Some(meta("pr-1", "llm", "user-42")),
                r#type: "openai".into(),
                credentials: HashMap::from([("OPENAI_API_KEY".into(), "sk-secret".into())]),
                config: HashMap::from([("region".into(), "config-value".into())]),
                ..Provider::default()
            })
            .await
            .unwrap();
        store
            .put_message(&SandboxWorkloadTemplate {
                metadata: Some(meta("tp-1", "base", "user-42")),
                spec: Some(SandboxWorkloadTemplateSpec::default()),
            })
            .await
            .unwrap();
        let stored = |object: Option<ObjectMeta>| object.unwrap();
        Fixture {
            sandbox: stored(
                store
                    .get_message_by_name::<Sandbox>(WORKSPACE, "dev-1")
                    .await
                    .unwrap()
                    .unwrap()
                    .metadata,
            ),
            provider: stored(
                store
                    .get_message_by_name::<Provider>(WORKSPACE, "llm")
                    .await
                    .unwrap()
                    .unwrap()
                    .metadata,
            ),
            template: stored(
                store
                    .get_message_by_name::<SandboxWorkloadTemplate>(WORKSPACE, "base")
                    .await
                    .unwrap()
                    .unwrap()
                    .metadata,
            ),
            store,
        }
    }

    async fn load(
        fixture: &Fixture,
        service: &str,
        method: &str,
        operation: &impl Message,
    ) -> Option<CurrentObjects> {
        load_current_objects(
            &fixture.store,
            None,
            &selector(service, method),
            &operation.encode_to_vec(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn attach_and_detach_receive_sandbox_and_provider_metadata() {
        let fixture = fixture().await;
        let expected = CurrentObjects::from([
            (SANDBOX, fixture.sandbox.clone()),
            (PROVIDER, fixture.provider.clone()),
        ]);
        assert_ne!(fixture.sandbox.resource_version, 0);

        let attach = AttachSandboxProviderRequest {
            workspace_scope: scope(),
            sandbox: "dev-1".into(),
            provider: "llm".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "AttachSandboxProvider", &attach).await,
            Some(expected.clone())
        );
        let detach = DetachSandboxProviderRequest {
            workspace_scope: scope(),
            sandbox: "dev-1".into(),
            provider: "llm".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "DetachSandboxProvider", &detach).await,
            Some(expected)
        );
    }

    #[tokio::test]
    async fn sandbox_writes_receive_sandbox_metadata() {
        let fixture = fixture().await;
        let expected = Some(CurrentObjects::from([(SANDBOX, fixture.sandbox.clone())]));
        let name = || "dev-1".to_string();
        let operations: Vec<(&str, &str, Vec<u8>)> = vec![
            (
                SANDBOX_UPDATES,
                "UpdateSandbox",
                UpdateSandboxRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "DeleteSandbox",
                DeleteSandboxRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "StopSandbox",
                StopSandboxRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "StartSandbox",
                StartSandboxRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "SuspendSandbox",
                SuspendSandboxRequest {
                    workspace_scope: scope(),
                    name: name(),
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "ResumeSandbox",
                ResumeSandboxRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "CreateSshSession",
                CreateSshSessionRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "ExposeService",
                ExposeServiceRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "DeleteService",
                DeleteServiceRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "SubmitPolicyAnalysis",
                SubmitPolicyAnalysisRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "UpdateConfig",
                UpdateConfigRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "ApproveDraftChunk",
                ApproveDraftChunkRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "RejectDraftChunk",
                RejectDraftChunkRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "ApproveAllDraftChunks",
                ApproveAllDraftChunksRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "EditDraftChunk",
                EditDraftChunkRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "UndoDraftChunk",
                UndoDraftChunkRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                OPEN_SHELL,
                "ClearDraftChunks",
                ClearDraftChunksRequest {
                    workspace_scope: scope(),
                    sandbox: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
        ];
        for (service, method, operation) in operations {
            let loaded =
                load_current_objects(&fixture.store, None, &selector(service, method), &operation)
                    .await
                    .unwrap();
            assert_eq!(loaded, expected, "{service}/{method}");
        }
    }

    #[tokio::test]
    async fn provider_writes_receive_provider_metadata() {
        let fixture = fixture().await;
        let expected = Some(CurrentObjects::from([(PROVIDER, fixture.provider.clone())]));
        let name = || "llm".to_string();
        let operations: Vec<(&str, Vec<u8>)> = vec![
            (
                "UpdateProvider",
                UpdateProviderRequest {
                    workspace_scope: scope(),
                    provider: Some(Provider {
                        metadata: Some(ObjectMeta {
                            name: name(),
                            ..ObjectMeta::default()
                        }),
                        ..Provider::default()
                    }),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "ConfigureProviderRefresh",
                ConfigureProviderRefreshRequest {
                    workspace_scope: scope(),
                    provider: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "RotateProviderCredential",
                RotateProviderCredentialRequest {
                    workspace_scope: scope(),
                    provider: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "DeleteProviderRefresh",
                DeleteProviderRefreshRequest {
                    workspace_scope: scope(),
                    provider: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "DeleteProvider",
                DeleteProviderRequest {
                    workspace_scope: scope(),
                    name: name(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
        ];
        for (method, operation) in operations {
            let loaded = load_current_objects(
                &fixture.store,
                None,
                &selector(OPEN_SHELL, method),
                &operation,
            )
            .await
            .unwrap();
            assert_eq!(loaded, expected, "{method}");
        }
    }

    #[tokio::test]
    async fn template_delete_receives_template_metadata() {
        let fixture = fixture().await;
        let delete = DeleteSandboxTemplateRequest {
            workspace_scope: scope(),
            name: "base".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "DeleteSandboxTemplate", &delete).await,
            Some(CurrentObjects::from([(
                SANDBOX_TEMPLATE,
                fixture.template.clone()
            )]))
        );
    }

    #[tokio::test]
    async fn absent_objects_are_omitted() {
        let fixture = fixture().await;
        let missing_provider = AttachSandboxProviderRequest {
            workspace_scope: scope(),
            sandbox: "dev-1".into(),
            provider: "missing".into(),
            ..Default::default()
        };
        assert_eq!(
            load(
                &fixture,
                OPEN_SHELL,
                "AttachSandboxProvider",
                &missing_provider
            )
            .await,
            Some(CurrentObjects::from([(SANDBOX, fixture.sandbox.clone())]))
        );

        let missing_sandbox = StopSandboxRequest {
            workspace_scope: scope(),
            name: "missing".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "StopSandbox", &missing_sandbox).await,
            Some(CurrentObjects::new())
        );

        let other_workspace = StopSandboxRequest {
            workspace_scope: Some(workspace_selector("other".to_string())),
            name: "dev-1".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "StopSandbox", &other_workspace).await,
            Some(CurrentObjects::new())
        );

        let no_workspace = StopSandboxRequest {
            name: "dev-1".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "StopSandbox", &no_workspace).await,
            Some(CurrentObjects::new())
        );
    }

    #[tokio::test]
    async fn methods_without_existing_objects_send_no_current_state() {
        let fixture = fixture().await;
        let create = CreateSandboxRequest {
            workspace_scope: scope(),
            name: "dev-1".into(),
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "CreateSandbox", &create).await,
            None
        );
        let global = UpdateConfigRequest {
            global: true,
            ..Default::default()
        };
        assert_eq!(
            load(&fixture, OPEN_SHELL, "UpdateConfig", &global).await,
            None
        );
    }

    #[tokio::test]
    async fn sandbox_principal_sees_only_its_own_sandbox() {
        let fixture = fixture().await;
        let principal = |sandbox_id: &str| {
            Principal::Sandbox(SandboxPrincipal {
                sandbox_id: sandbox_id.into(),
                source: SandboxIdentitySource::BootstrapJwt {
                    issuer: "openshell-gateway:test".into(),
                    auth_epoch: None,
                },
                trust_domain: None,
            })
        };
        let operation = SubmitPolicyAnalysisRequest {
            workspace_scope: scope(),
            name: "dev-1".into(),
            ..Default::default()
        }
        .encode_to_vec();
        let selector = selector(OPEN_SHELL, "SubmitPolicyAnalysis");

        let own = load_current_objects(
            &fixture.store,
            Some(&principal("sb-1")),
            &selector,
            &operation,
        )
        .await
        .unwrap();
        assert_eq!(
            own,
            Some(CurrentObjects::from([(SANDBOX, fixture.sandbox.clone())]))
        );
        let other = load_current_objects(
            &fixture.store,
            Some(&principal("sb-2")),
            &selector,
            &operation,
        )
        .await
        .unwrap();
        assert_eq!(other, Some(CurrentObjects::new()));
    }
}
