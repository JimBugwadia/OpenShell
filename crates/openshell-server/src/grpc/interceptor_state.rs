// SPDX-License-Identifier: Apache-2.0

//! Metadata sent to gateway interceptors as `validate` current state.
//!
//! The gateway loads the object an update or delete targets after
//! `modify_operation`, so the state matches the request that `validate` sees.
//! It sends only the object's `metadata`: no spec, status, or credentials.
//! For attach and detach, it also sends the provider's metadata under
//! `provider`. A missing object, or a caller that cannot read it, leaves the
//! state unset; the handler then reports the same error it reports without
//! interceptors.

use openshell_core::proto::datamodel::v1::{ObjectMeta, WorkspaceSelector};
use openshell_core::proto::{
    AddWorkspaceMemberRequest, AttachSandboxProviderRequest, DeleteProviderRequest,
    DeleteSandboxRequest, DeleteSandboxTemplateRequest, DeleteWorkspaceRequest,
    DetachSandboxProviderRequest, Provider, RemoveWorkspaceMemberRequest, ResumeSandboxRequest,
    Sandbox, SandboxWorkloadTemplate, StartSandboxRequest, StopSandboxRequest,
    SuspendSandboxRequest, UpdateConfigRequest, UpdateProviderRequest, UpdateSandboxRequest,
    Workspace, WorkspaceMember,
};
use openshell_gateway_interceptors::CurrentState;
use prost::Message;
use tonic::{Code, Status};

use crate::ServerState;
use crate::auth::principal::Principal;
use crate::auth::workspace_authz::{
    MinWorkspaceRole, authorize_workspace, selected_workspace_name,
};

const OPEN_SHELL: &str = "/openshell.v1.OpenShell/";
const SANDBOX_UPDATES: &str = "/openshell.v1.SandboxUpdates/";

const SANDBOX_TYPE: &str = "openshell.v1.Sandbox";
const PROVIDER_TYPE: &str = "openshell.datamodel.v1.Provider";
const TEMPLATE_TYPE: &str = "openshell.v1.SandboxWorkloadTemplate";
const WORKSPACE_TYPE: &str = "openshell.datamodel.v1.Workspace";
const MEMBER_TYPE: &str = "openshell.v1.WorkspaceMember";

/// Object a route updates or deletes.
enum Target<'a> {
    Sandbox(&'a str, Option<&'a WorkspaceSelector>),
    Provider(&'a str, Option<&'a WorkspaceSelector>),
    Template(&'a str, Option<&'a WorkspaceSelector>),
    Workspace(&'a str),
    Member(&'a str, Option<&'a WorkspaceSelector>),
}

/// Load the stored object targeted by `path`, or `None` for routes without
/// current state, missing objects, and callers that cannot read the object.
pub async fn load(
    state: &ServerState,
    principal: Option<&Principal>,
    path: &str,
    message: &[u8],
) -> Result<Option<CurrentState>, Status> {
    let Some(principal) = principal else {
        return Ok(None);
    };
    let method = if let Some(method) = path.strip_prefix(OPEN_SHELL) {
        method
    } else if path == format!("{SANDBOX_UPDATES}UpdateSandbox") {
        "UpdateSandbox"
    } else {
        return Ok(None);
    };
    let loaded = match method {
        "DeleteSandbox" => {
            let req = decode::<DeleteSandboxRequest>(message)?;
            load_target(
                state,
                principal,
                sandbox(&req.name, req.workspace_scope.as_ref()),
            )
            .await
        }
        "StopSandbox" => {
            let req = decode::<StopSandboxRequest>(message)?;
            load_target(
                state,
                principal,
                sandbox(&req.name, req.workspace_scope.as_ref()),
            )
            .await
        }
        "StartSandbox" => {
            let req = decode::<StartSandboxRequest>(message)?;
            load_target(
                state,
                principal,
                sandbox(&req.name, req.workspace_scope.as_ref()),
            )
            .await
        }
        "SuspendSandbox" => {
            let req = decode::<SuspendSandboxRequest>(message)?;
            load_target(
                state,
                principal,
                sandbox(&req.name, req.workspace_scope.as_ref()),
            )
            .await
        }
        "ResumeSandbox" => {
            let req = decode::<ResumeSandboxRequest>(message)?;
            load_target(
                state,
                principal,
                sandbox(&req.name, req.workspace_scope.as_ref()),
            )
            .await
        }
        "UpdateSandbox" => {
            let req = decode::<UpdateSandboxRequest>(message)?;
            load_target(
                state,
                principal,
                sandbox(&req.name, req.workspace_scope.as_ref()),
            )
            .await
        }
        "AttachSandboxProvider" => {
            let req = decode::<AttachSandboxProviderRequest>(message)?;
            let scope = req.workspace_scope.as_ref();
            load_attachment(state, principal, &req.sandbox, &req.provider, scope).await
        }
        "DetachSandboxProvider" => {
            let req = decode::<DetachSandboxProviderRequest>(message)?;
            let scope = req.workspace_scope.as_ref();
            load_attachment(state, principal, &req.sandbox, &req.provider, scope).await
        }
        "UpdateConfig" => {
            let req = decode::<UpdateConfigRequest>(message)?;
            if req.global {
                return Ok(None);
            }
            let target = sandbox(&req.sandbox, req.workspace_scope.as_ref());
            load_target(state, principal, target).await
        }
        "UpdateProvider" => {
            let req = decode::<UpdateProviderRequest>(message)?;
            let name = req
                .provider
                .as_ref()
                .and_then(|provider| provider.metadata.as_ref())
                .map(|metadata| metadata.name.as_str())
                .unwrap_or_default();
            let target = Target::Provider(name, req.workspace_scope.as_ref());
            load_target(state, principal, target).await
        }
        "DeleteProvider" => {
            let req = decode::<DeleteProviderRequest>(message)?;
            let target = Target::Provider(&req.name, req.workspace_scope.as_ref());
            load_target(state, principal, target).await
        }
        "DeleteSandboxTemplate" => {
            let req = decode::<DeleteSandboxTemplateRequest>(message)?;
            let target = Target::Template(&req.name, req.workspace_scope.as_ref());
            load_target(state, principal, target).await
        }
        "DeleteWorkspace" => {
            let req = decode::<DeleteWorkspaceRequest>(message)?;
            load_target(state, principal, Target::Workspace(&req.name)).await
        }
        "AddWorkspaceMember" => {
            let req = decode::<AddWorkspaceMemberRequest>(message)?;
            let target = Target::Member(&req.principal_subject, req.workspace_scope.as_ref());
            load_target(state, principal, target).await
        }
        "RemoveWorkspaceMember" => {
            let req = decode::<RemoveWorkspaceMemberRequest>(message)?;
            let target = Target::Member(&req.principal_subject, req.workspace_scope.as_ref());
            load_target(state, principal, target).await
        }
        _ => return Ok(None),
    };
    unset_when_unreadable(loaded)
}

/// Treat errors the handler reports itself as unset state.
fn unset_when_unreadable(
    loaded: Result<Option<CurrentState>, Status>,
) -> Result<Option<CurrentState>, Status> {
    match loaded {
        Err(status)
            if matches!(
                status.code(),
                Code::NotFound
                    | Code::PermissionDenied
                    | Code::InvalidArgument
                    | Code::Unauthenticated
            ) =>
        {
            Ok(None)
        }
        loaded => loaded,
    }
}

/// Load the sandbox's metadata, with the provider's under `provider`.
async fn load_attachment(
    state: &ServerState,
    principal: &Principal,
    sandbox_name: &str,
    provider_name: &str,
    scope: Option<&WorkspaceSelector>,
) -> Result<Option<CurrentState>, Status> {
    let Some(mut current) = load_target(state, principal, sandbox(sandbox_name, scope)).await?
    else {
        return Ok(None);
    };
    let provider = load_target(state, principal, Target::Provider(provider_name, scope)).await;
    if let Some(provider) = unset_when_unreadable(provider)? {
        current.related.push(("provider".to_string(), provider));
    }
    Ok(Some(current))
}

fn sandbox<'a>(name: &'a str, workspace: Option<&'a WorkspaceSelector>) -> Target<'a> {
    Target::Sandbox(name, workspace)
}

fn decode<M: Message + Default>(message: &[u8]) -> Result<M, Status> {
    M::decode(message)
        .map_err(|error| Status::invalid_argument(format!("invalid request: {error}")))
}

fn encoded(type_name: &str, message: &impl Message) -> CurrentState {
    CurrentState {
        type_name: type_name.to_string(),
        message: message.encode_to_vec(),
        related: Vec::new(),
    }
}

/// Encode an object of the given type that carries only `metadata`.
fn metadata_only(type_name: &str, metadata: Option<ObjectMeta>) -> CurrentState {
    match type_name {
        SANDBOX_TYPE => encoded(
            type_name,
            &Sandbox {
                metadata,
                ..Default::default()
            },
        ),
        PROVIDER_TYPE => encoded(
            type_name,
            &Provider {
                metadata,
                ..Default::default()
            },
        ),
        TEMPLATE_TYPE => encoded(
            type_name,
            &SandboxWorkloadTemplate {
                metadata,
                ..Default::default()
            },
        ),
        WORKSPACE_TYPE => encoded(
            type_name,
            &Workspace {
                metadata,
                ..Default::default()
            },
        ),
        _ => encoded(
            type_name,
            &WorkspaceMember {
                metadata,
                ..Default::default()
            },
        ),
    }
}

async fn load_target(
    state: &ServerState,
    principal: &Principal,
    target: Target<'_>,
) -> Result<Option<CurrentState>, Status> {
    match target {
        Target::Sandbox(name, selector) => {
            let sandbox: Sandbox = super::sandbox::resolve_and_authorize_sandbox_name(
                state,
                principal,
                name,
                selected_workspace_name(selector)?,
                MinWorkspaceRole::User,
            )
            .await?;
            Ok(Some(metadata_only(SANDBOX_TYPE, sandbox.metadata)))
        }
        Target::Provider(name, selector) => {
            let workspace = readable_workspace(state, principal, selector).await?;
            let provider: Provider =
                super::provider::get_provider_record(state.store.as_ref(), &workspace, name)
                    .await?;
            Ok(Some(metadata_only(PROVIDER_TYPE, provider.metadata)))
        }
        Target::Template(name, selector) => {
            let workspace = readable_workspace(state, principal, selector).await?;
            Ok(
                get_by_name::<SandboxWorkloadTemplate>(state, &workspace, name)
                    .await?
                    .map(|template| metadata_only(TEMPLATE_TYPE, template.metadata)),
            )
        }
        Target::Workspace(name) => {
            if name.is_empty() {
                return Ok(None);
            }
            authorize_workspace(
                &state.store,
                &state.admin_role,
                principal,
                name,
                MinWorkspaceRole::User,
            )
            .await?;
            Ok(get_by_name::<Workspace>(state, "", name)
                .await?
                .map(|workspace| metadata_only(WORKSPACE_TYPE, workspace.metadata)))
        }
        Target::Member(subject, selector) => {
            let workspace = readable_workspace(state, principal, selector).await?;
            Ok(get_by_name::<WorkspaceMember>(state, &workspace, subject)
                .await?
                .map(|member| metadata_only(MEMBER_TYPE, member.metadata)))
        }
    }
}

async fn readable_workspace(
    state: &ServerState,
    principal: &Principal,
    selector: Option<&WorkspaceSelector>,
) -> Result<String, Status> {
    let authz = authorize_workspace(
        &state.store,
        &state.admin_role,
        principal,
        selected_workspace_name(selector)?,
        MinWorkspaceRole::User,
    )
    .await?;
    Ok(
        super::workspace::resolve_workspace(state.store.as_ref(), &authz.workspace)
            .await?
            .name,
    )
}

async fn get_by_name<M>(
    state: &ServerState,
    workspace: &str,
    name: &str,
) -> Result<Option<M>, Status>
where
    M: Message + Default + crate::persistence::ObjectType + crate::persistence::SetResourceVersion,
{
    if name.is_empty() {
        return Ok(None);
    }
    state
        .store
        .get_message_by_name::<M>(workspace, name)
        .await
        .map_err(|error| Status::internal(format!("interceptor state lookup failed: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_type_names_exist_in_the_public_descriptor_set() {
        let pool =
            prost_reflect::DescriptorPool::decode(openshell_core::FILE_DESCRIPTOR_SET).unwrap();
        for type_name in [
            SANDBOX_TYPE,
            PROVIDER_TYPE,
            TEMPLATE_TYPE,
            WORKSPACE_TYPE,
            MEMBER_TYPE,
        ] {
            assert!(pool.get_message_by_name(type_name).is_some(), "{type_name}");
        }
    }
}
