// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use clap::Parser;
use futures::StreamExt;
use k8s_openapi::api::{
    coordination::v1::Lease,
    core::v1::{Namespace, Secret},
};
use kube::{
    Api, Client, ResourceExt,
    api::{ListParams, Patch, PatchParams},
};
use kube_runtime::{
    Controller, WatchStreamExt,
    controller::{self, Action},
    reflector::{ObjectRef, Store},
    watcher,
};
use openshell_sandbox_controller::{
    ACTIVE_OBSERVATION_SECONDS, AVAILABLE_CONDITION, Binding, FINALIZER, Gateway, GatewayError,
    Missing, OpenShellSandbox, Outcome, Persistence, PersistenceError, RemoteSandbox,
    RestartPolicy, SETTLED_OBSERVATION_SECONDS, SandboxInputs, SandboxSpec, SandboxStatus,
    ServiceAuthorization, Update, advance, availability, crd_manifest, in_transition,
    leader::{Election, LeaseLost},
    namespaces::{Enabled, Labeled, Namespaces, Problem, WORKSPACE_LABEL, assign},
    next_observation, pending_updates,
    provider::{
        self, Desired, OpenShellProvider, ProviderGateway, RefreshStrategy, SecretData,
        SecretReader, SecretsError, Step,
    },
    sync_conditions,
    template::{
        FAMILY_LABEL, GENERATION_LABEL, OpenShellSandboxTemplate, Revision, SOURCE_UID_LABEL,
        TemplateGateway, apply_publish, revision_name, rollout,
    },
};
use openshell_sdk::{
    AuthConfig, ClientConfig, ClientIdentity, OpenShellClient,
    raw::{
        CreateSandboxRequest, DeleteSandboxRequest, GetSandboxRequest,
        proto::{
            self, ConfigureProviderRefreshRequest, CreateProviderRequest,
            CreateSandboxTemplateRequest, DeleteProviderRefreshRequest, DeleteProviderRequest,
            DeleteSandboxTemplateRequest, GetProviderRequest, GetSandboxTemplateRequest,
            ListSandboxTemplatesRequest, SandboxPhase, SandboxResources, SandboxWorkloadConfig,
            SandboxWorkloadTemplate, SandboxWorkloadTemplateSpec, UpdateProviderRequest,
            datamodel::v1::{ObjectMeta, Provider},
        },
    },
};
use serde_json::json;
use tokio::sync::Mutex;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(about = "Applies OpenShell resources in labeled namespaces to gateway workspaces")]
struct Args {
    #[arg(long)]
    print_crd: bool,
    #[arg(long, required_unless_present = "print_crd")]
    gateway: Option<String>,
    /// Seconds between full checks of the namespaces labeled
    /// `openshell.ai/workspace`. The controller also watches them, so this
    /// mainly retries workspaces the gateway couldn't create.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    namespace_resync_seconds: u64,
    /// Extra label selector for the namespaces this controller applies, such
    /// as `openshell.ai/gateway=prod`, when several gateways share a cluster.
    #[arg(long)]
    namespace_selector: Option<String>,
    /// Port for the `/readyz` health endpoint; 0 disables it.
    #[arg(long, default_value_t = 8081)]
    health_port: u16,
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long)]
    tls_ca: Option<PathBuf>,
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Reconciles that may run at once. Bounds the burst of gateway calls
    /// when the controller starts with many existing resources.
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..))]
    max_concurrent_reconciles: u16,
    /// Report the gateway's runtime phase in `status.gatewayPhase`. The
    /// `Available` condition is reported either way.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    report_gateway_phase: bool,
    /// Seconds between checks of a sandbox that isn't changing. Kubernetes
    /// edits and gateway status streams still trigger an immediate check.
    #[arg(
        long,
        default_value_t = SETTLED_OBSERVATION_SECONDS.unsigned_abs(),
        value_parser = clap::value_parser!(u64).range(30..=86_400)
    )]
    settled_observation_seconds: u64,
    /// Run the controllers only while holding this Lease, so several replicas
    /// can run with one active. Without it, run only one replica.
    #[arg(long)]
    leader_election_lease: Option<String>,
    /// Namespace of the Lease (default: the pod's namespace).
    #[arg(long, env = "POD_NAMESPACE", requires = "leader_election_lease")]
    leader_election_namespace: Option<String>,
    /// This replica's identity in the Lease (default: the pod name).
    #[arg(long, env = "POD_NAME", requires = "leader_election_lease")]
    leader_election_identity: Option<String>,
    /// Seconds the Lease stays valid without a renewal.
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(3..))]
    lease_duration_seconds: u64,
    /// Seconds between checks of the credential files; 0 disables reloading.
    /// A rotated Secret mounted as files takes effect without a restart.
    #[arg(long, default_value_t = 10)]
    credential_reload_seconds: u64,
}

struct RpcGateway {
    client: std::sync::RwLock<OpenShellClient>,
}

impl RpcGateway {
    fn grpc(&self) -> openshell_sdk::raw::AuthedGrpcClient {
        self.client
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .raw_grpc()
    }
}

/// The paths of the gateway credentials.
struct CredentialFiles {
    token: Option<PathBuf>,
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
}

/// The contents of the gateway credential files.
#[derive(PartialEq, Eq)]
struct Credentials {
    token: Option<Vec<u8>>,
    ca: Option<Vec<u8>>,
    cert: Option<Vec<u8>>,
    key: Option<Vec<u8>>,
}

impl CredentialFiles {
    fn read(&self) -> std::io::Result<Credentials> {
        let read = |path: &Option<PathBuf>| path.as_ref().map(std::fs::read).transpose();
        Ok(Credentials {
            token: read(&self.token)?,
            ca: read(&self.ca)?,
            cert: read(&self.cert)?,
            key: read(&self.key)?,
        })
    }
}

async fn connect(url: &str, credentials: &Credentials) -> Result<OpenShellClient, String> {
    let mut config = ClientConfig::new(url);
    if let Some(token) = &credentials.token {
        let token = String::from_utf8(token.clone()).map_err(|_| "token file isn't UTF-8")?;
        config.auth = Some(AuthConfig::oidc(token.trim()));
    }
    config.ca_cert.clone_from(&credentials.ca);
    if let (Some(cert), Some(key)) = (&credentials.cert, &credentials.key) {
        config.client_identity = Some(ClientIdentity::new(cert.clone(), key.clone()));
    }
    tokio::time::timeout(CALL_TIMEOUT, OpenShellClient::connect(config))
        .await
        .map_err(|_| "gateway connection timed out".to_owned())?
        .map_err(|_| "gateway connection failed".to_owned())
}

/// Reconnect with new credentials when the files change. Kubernetes updates
/// a mounted Secret atomically, so the certificate and key always match.
/// A failed reconnect keeps the current connection and retries.
async fn reload_credentials(
    gateway: Arc<RpcGateway>,
    url: String,
    files: CredentialFiles,
    mut current: Credentials,
    interval: Duration,
) {
    loop {
        tokio::time::sleep(interval).await;
        let next = match files.read() {
            Ok(next) if next != current => next,
            Ok(_) => continue,
            Err(error) => {
                eprintln!("credential reload: cannot read the credential files: {error}");
                continue;
            }
        };
        match connect(&url, &next).await {
            Ok(client) => {
                *gateway
                    .client
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = client;
                current = next;
                eprintln!("credential reload: reconnected to the gateway with new credentials");
            }
            Err(error) => {
                eprintln!("credential reload: {error}; keeping the current connection");
            }
        }
    }
}

fn sandbox_spec(inputs: &SandboxInputs) -> proto::SandboxSpec {
    let template = inputs.workload.as_ref().map(|workload| {
        let resources = workload.resources.clone().unwrap_or_default();
        let limits: std::collections::BTreeMap<String, prost_types::Value> =
            [("cpu", resources.cpu), ("memory", resources.memory)]
                .into_iter()
                .filter(|(_, quantity)| !quantity.is_empty())
                .map(|(key, quantity)| {
                    (
                        key.to_owned(),
                        prost_types::Value {
                            kind: Some(prost_types::value::Kind::StringValue(quantity)),
                        },
                    )
                })
                .collect();
        proto::SandboxTemplate {
            image: workload.image.clone(),
            environment: workload.environment.clone().into_iter().collect(),
            resources: (!limits.is_empty()).then(|| prost_types::Struct {
                fields: std::collections::BTreeMap::from([(
                    "limits".to_owned(),
                    prost_types::Value {
                        kind: Some(prost_types::value::Kind::StructValue(prost_types::Struct {
                            fields: limits,
                        })),
                    },
                )]),
            }),
            ..Default::default()
        }
    });
    // `SandboxSpec::refusal` blocks an invalid policy before submission.
    let policy = inputs
        .policy
        .as_ref()
        .and_then(|policy| openshell_policy::parse_sandbox_policy(&policy.to_string()).ok());
    proto::SandboxSpec {
        template,
        policy,
        providers: inputs.providers.clone(),
        command: inputs.command.clone(),
        restart_policy: match inputs.restart_policy {
            None => proto::SandboxRestartPolicy::Unspecified,
            Some(RestartPolicy::Never) => proto::SandboxRestartPolicy::Never,
            Some(RestartPolicy::OnFailure) => proto::SandboxRestartPolicy::OnFailure,
            Some(RestartPolicy::Always) => proto::SandboxRestartPolicy::Always,
        }
        .into(),
        ..Default::default()
    }
}

fn create_request(binding: &Binding) -> CreateSandboxRequest {
    CreateSandboxRequest {
        workspace_scope: Some(proto::workspace_selector(&binding.workspace)),
        name: binding.sandbox_name.clone(),
        workload_template: binding.workload_template.clone(),
        request_id: binding.create_request_id.clone(),
        spec: Some(sandbox_spec(&binding.inputs)),
        service_exposures: binding
            .inputs
            .service_exposures
            .iter()
            .map(|exposure| proto::SandboxServiceExposure {
                service: exposure.service.clone(),
                // The schema limits the port to 1-65535; the gateway rejects 0.
                target_port: u32::try_from(exposure.target_port).unwrap_or_default(),
                authorization_mode: match exposure.authorization {
                    None => proto::ServiceAuthorizationMode::Unspecified,
                    Some(ServiceAuthorization::Strip) => proto::ServiceAuthorizationMode::Strip,
                    Some(ServiceAuthorization::BearerPassthrough) => {
                        proto::ServiceAuthorizationMode::BearerPassthrough
                    }
                }
                .into(),
            })
            .collect(),
        // Lets CLI users see which Kubernetes resource owns the sandbox.
        // Informational only: ownership is never inferred from these values.
        annotations: HashMap::from([
            (
                "kubernetes.openshell.ai/namespace".into(),
                binding.namespace.clone(),
            ),
            (
                "kubernetes.openshell.ai/name".into(),
                binding.source_name.clone(),
            ),
            (
                "kubernetes.openshell.ai/uid".into(),
                binding.source_uid.clone(),
            ),
        ]),
        ..Default::default()
    }
}

/// The gateway reports an unknown provider as `provider '<name>' not found`.
fn missing_provider(status: &tonic::Status) -> bool {
    status.code() == tonic::Code::FailedPrecondition
        && status.message().starts_with("provider '")
        && status.message().ends_with("' not found")
}

/// Endpoint results that mean the last exchange failed. No observed exchange
/// isn't a failure: an idle agent stays available.
const FAILED_ENDPOINT_RESULTS: [proto::EndpointResult; 5] = [
    proto::EndpointResult::PolicyDenied,
    proto::EndpointResult::CredentialUnavailable,
    proto::EndpointResult::TlsFailed,
    proto::EndpointResult::TransportFailed,
    proto::EndpointResult::UpstreamRejected,
];

fn remote(sandbox: openshell_sdk::raw::Sandbox) -> Result<RemoteSandbox, GatewayError> {
    let meta = sandbox.metadata.ok_or(GatewayError::Uncertain)?;
    let phase = sandbox
        .status
        .as_ref()
        .and_then(|s| SandboxPhase::try_from(s.phase).ok())
        .map_or_else(
            || "Unknown".to_owned(),
            |p| {
                p.as_str_name().strip_prefix("SANDBOX_PHASE_").map_or_else(
                    || "Unknown".to_owned(),
                    |v| {
                        let lower = v.to_ascii_lowercase();
                        let mut chars = lower.chars();
                        chars.next().map_or_else(String::new, |c| {
                            c.to_uppercase().collect::<String>() + chars.as_str()
                        })
                    },
                )
            },
        );
    let status = sandbox.status.unwrap_or_default();
    let unreachable_endpoints = status
        .endpoint_statuses
        .iter()
        .filter(|endpoint| {
            proto::EndpointResult::try_from(endpoint.last_result)
                .is_ok_and(|result| FAILED_ENDPOINT_RESULTS.contains(&result))
        })
        .count();
    Ok(RemoteSandbox {
        id: meta.id,
        name: meta.name,
        phase,
        policy_version: status.current_policy_version,
        restart_count: status.restart_count,
        unreachable_endpoints: u32::try_from(unreachable_endpoints).unwrap_or(u32::MAX),
    })
}

#[async_trait]
impl Gateway for RpcGateway {
    async fn create(&self, binding: &Binding) -> Result<RemoteSandbox, GatewayError> {
        let request = create_request(binding);
        let result = tokio::time::timeout(CALL_TIMEOUT, self.grpc().create_sandbox(request))
            .await
            .map_err(|_| GatewayError::Uncertain)?;
        match result {
            Ok(response) => remote(
                response
                    .into_inner()
                    .sandbox
                    .ok_or(GatewayError::Uncertain)?,
            ),
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                Err(GatewayError::Collision)
            }
            // Only the workload template lookup reports NotFound on create.
            Err(status) if status.code() == tonic::Code::NotFound => {
                Err(GatewayError::Missing(Missing::Template))
            }
            Err(status) if missing_provider(&status) => {
                Err(GatewayError::Missing(Missing::Provider))
            }
            // Validation and authorization refusals precede any gateway side
            // effect.
            Err(status)
                if matches!(
                    status.code(),
                    tonic::Code::InvalidArgument
                        | tonic::Code::NotFound
                        | tonic::Code::FailedPrecondition
                        | tonic::Code::PermissionDenied
                        | tonic::Code::Unauthenticated
                ) =>
            {
                Err(GatewayError::Rejected)
            }
            Err(_) => Err(GatewayError::Uncertain),
        }
    }

    async fn get(&self, binding: &Binding) -> Result<Option<RemoteSandbox>, GatewayError> {
        let result = tokio::time::timeout(
            CALL_TIMEOUT,
            self.grpc().get_sandbox(GetSandboxRequest {
                workspace_scope: Some(proto::workspace_selector(&binding.workspace)),
                name: binding.sandbox_name.clone(),
            }),
        )
        .await
        .map_err(|_| GatewayError::Uncertain)?;
        match result {
            Ok(response) => remote(
                response
                    .into_inner()
                    .sandbox
                    .ok_or(GatewayError::Uncertain)?,
            )
            .map(Some),
            Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
            Err(_) => Err(GatewayError::Uncertain),
        }
    }

    async fn delete(&self, binding: &Binding, sandbox_id: &str) -> Result<(), GatewayError> {
        tokio::time::timeout(
            CALL_TIMEOUT,
            self.grpc().delete_sandbox(DeleteSandboxRequest {
                workspace_scope: Some(proto::workspace_selector(&binding.workspace)),
                name: binding.sandbox_name.clone(),
                allow_missing: true,
                request_id: binding.delete_request_id.clone(),
                expected_sandbox_id: sandbox_id.to_string(),
            }),
        )
        .await
        .map_err(|_| GatewayError::Uncertain)?
        .map_err(|status| {
            if status.code() == tonic::Code::Aborted {
                GatewayError::Collision
            } else {
                GatewayError::Uncertain
            }
        })?;
        Ok(())
    }

    async fn update(
        &self,
        binding: &Binding,
        update: &Update,
        spec: &SandboxSpec,
    ) -> Result<Option<u32>, GatewayError> {
        let scope = Some(proto::workspace_selector(&binding.workspace));
        let sandbox = binding.sandbox_name.clone();
        let mut grpc = self.grpc();
        let call = async {
            match update {
                Update::Attach(provider) => grpc
                    .attach_sandbox_provider(proto::AttachSandboxProviderRequest {
                        workspace_scope: scope,
                        sandbox,
                        provider: provider.clone(),
                        ..Default::default()
                    })
                    .await
                    .map(|_| None),
                Update::Detach(provider) => grpc
                    .detach_sandbox_provider(proto::DetachSandboxProviderRequest {
                        workspace_scope: scope,
                        sandbox,
                        provider: provider.clone(),
                        ..Default::default()
                    })
                    .await
                    .map(|_| None),
                Update::Policy => {
                    // `SandboxSpec::refusal` blocks an invalid policy first.
                    let policy = spec.inputs.policy.as_ref().and_then(|policy| {
                        openshell_policy::parse_sandbox_policy(&policy.to_string()).ok()
                    });
                    grpc.update_config(proto::UpdateConfigRequest {
                        workspace_scope: scope,
                        sandbox,
                        policy,
                        ..Default::default()
                    })
                    .await
                    .map(|response| Some(response.into_inner().version))
                }
                Update::Stop => grpc
                    .stop_sandbox(proto::StopSandboxRequest {
                        workspace_scope: scope,
                        name: sandbox,
                        ..Default::default()
                    })
                    .await
                    .map(|_| None),
                Update::Start => grpc
                    .start_sandbox(proto::StartSandboxRequest {
                        workspace_scope: scope,
                        name: sandbox,
                        ..Default::default()
                    })
                    .await
                    .map(|_| None),
            }
        };
        match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(Ok(version)) => Ok(version),
            // Repeating an attach or detach that already happened is success.
            Ok(Err(status))
                if matches!(
                    (update, status.code()),
                    (Update::Attach(_), tonic::Code::AlreadyExists)
                        | (Update::Detach(_), tonic::Code::NotFound)
                ) =>
            {
                Ok(None)
            }
            Ok(Err(status)) if missing_provider(&status) => {
                Err(GatewayError::Missing(Missing::Provider))
            }
            Ok(Err(status))
                if matches!(
                    status.code(),
                    tonic::Code::InvalidArgument
                        | tonic::Code::FailedPrecondition
                        | tonic::Code::PermissionDenied
                ) =>
            {
                Err(GatewayError::Rejected)
            }
            // A timeout or any other failure may have applied; try again.
            Ok(Err(_)) | Err(_) => Err(GatewayError::Uncertain),
        }
    }
}

fn template_request(revision: &Revision) -> CreateSandboxTemplateRequest {
    let resources = revision.spec.resources.clone().unwrap_or_default();
    CreateSandboxTemplateRequest {
        workspace_scope: Some(proto::workspace_selector(&revision.workspace)),
        request_id: String::new(),
        template: Some(SandboxWorkloadTemplate {
            metadata: Some(ObjectMeta {
                name: revision.name.clone(),
                labels: HashMap::from([
                    (FAMILY_LABEL.into(), revision.family.clone()),
                    (GENERATION_LABEL.into(), revision.generation.to_string()),
                    (SOURCE_UID_LABEL.into(), revision.source_uid.clone()),
                ]),
                ..Default::default()
            }),
            spec: Some(SandboxWorkloadTemplateSpec {
                workload: Some(SandboxWorkloadConfig {
                    image: revision.spec.image.clone(),
                    environment: revision.spec.environment.clone().into_iter().collect(),
                    resources: Some(SandboxResources {
                        cpu: resources.cpu,
                        memory: resources.memory,
                        gpu: None,
                    }),
                }),
                ..Default::default()
            }),
        }),
    }
}

#[async_trait]
impl TemplateGateway for RpcGateway {
    async fn publish(&self, revision: &Revision) -> Result<(), GatewayError> {
        let result = tokio::time::timeout(
            CALL_TIMEOUT,
            self.grpc()
                .create_sandbox_template(template_request(revision)),
        )
        .await
        .map_err(|_| GatewayError::Uncertain)?;
        match result {
            Ok(_) => Ok(()),
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                // Adopt only a revision this resource published earlier.
                let existing = tokio::time::timeout(
                    CALL_TIMEOUT,
                    self.grpc().get_sandbox_template(GetSandboxTemplateRequest {
                        workspace_scope: Some(proto::workspace_selector(&revision.workspace)),
                        name: revision.name.clone(),
                    }),
                )
                .await
                .map_err(|_| GatewayError::Uncertain)?
                .map_err(|_| GatewayError::Uncertain)?
                .into_inner()
                .template
                .and_then(|t| t.metadata)
                .ok_or(GatewayError::Uncertain)?;
                if existing.labels.get(SOURCE_UID_LABEL) == Some(&revision.source_uid) {
                    Ok(())
                } else {
                    Err(GatewayError::Collision)
                }
            }
            Err(status)
                if matches!(
                    status.code(),
                    tonic::Code::InvalidArgument
                        | tonic::Code::FailedPrecondition
                        | tonic::Code::PermissionDenied
                        | tonic::Code::Unauthenticated
                ) =>
            {
                Err(GatewayError::Rejected)
            }
            Err(_) => Err(GatewayError::Uncertain),
        }
    }

    async fn remove_all(&self, workspace: &str, source_uid: &str) -> Result<(), GatewayError> {
        let listed = tokio::time::timeout(
            CALL_TIMEOUT,
            self.grpc()
                .list_sandbox_templates(ListSandboxTemplatesRequest {
                    workspace_scope: Some(proto::workspace_selector(workspace)),
                    page_size: 1000,
                    page_token: String::new(),
                    label_selector: format!("{SOURCE_UID_LABEL}={source_uid}"),
                }),
        )
        .await
        .map_err(|_| GatewayError::Uncertain)?
        .map_err(|_| GatewayError::Uncertain)?
        .into_inner();
        for template in listed.templates {
            let name = template.metadata.map(|m| m.name).unwrap_or_default();
            let result = tokio::time::timeout(
                CALL_TIMEOUT,
                self.grpc()
                    .delete_sandbox_template(DeleteSandboxTemplateRequest {
                        workspace_scope: Some(proto::workspace_selector(workspace)),
                        name,
                        allow_missing: true,
                        request_id: String::new(),
                    }),
            )
            .await
            .map_err(|_| GatewayError::Uncertain)?;
            match result {
                Ok(_) => {}
                Err(status) if status.code() == tonic::Code::FailedPrecondition => {
                    return Err(GatewayError::Rejected);
                }
                Err(_) => return Err(GatewayError::Uncertain),
            }
        }
        Ok(())
    }
}

fn refresh_strategy(strategy: RefreshStrategy) -> proto::ProviderCredentialRefreshStrategy {
    match strategy {
        RefreshStrategy::OAuth2RefreshToken => {
            proto::ProviderCredentialRefreshStrategy::Oauth2RefreshToken
        }
        RefreshStrategy::OAuth2ClientCredentials => {
            proto::ProviderCredentialRefreshStrategy::Oauth2ClientCredentials
        }
        RefreshStrategy::GoogleServiceAccountJwt => {
            proto::ProviderCredentialRefreshStrategy::GoogleServiceAccountJwt
        }
        RefreshStrategy::AwsStsAssumeRole => {
            proto::ProviderCredentialRefreshStrategy::AwsStsAssumeRole
        }
        RefreshStrategy::GithubAppInstallation => {
            proto::ProviderCredentialRefreshStrategy::GithubAppInstallation
        }
    }
}

/// Provider fields for a create or update. Removed keys are sent empty, which
/// the gateway treats as a delete.
fn provider_message(desired: &Desired) -> Provider {
    fn removed(keys: &[String]) -> impl Iterator<Item = (String, String)> + '_ {
        keys.iter().map(|key| (key.clone(), String::new()))
    }
    Provider {
        metadata: Some(ObjectMeta {
            name: desired.name.clone(),
            labels: HashMap::from([(SOURCE_UID_LABEL.into(), desired.source_uid.clone())]),
            ..Default::default()
        }),
        r#type: desired.type_.clone(),
        profile_workspace: if desired.global_profile {
            String::new()
        } else {
            desired.workspace.clone()
        },
        credentials: desired
            .credentials
            .clone()
            .into_iter()
            .chain(removed(&desired.removed_credentials))
            .collect(),
        config: desired
            .config
            .clone()
            .into_iter()
            .chain(removed(&desired.removed_config))
            .collect(),
        ..Default::default()
    }
}

/// Refusals that precede any gateway side effect.
fn refused(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::InvalidArgument
            | tonic::Code::NotFound
            | tonic::Code::FailedPrecondition
            | tonic::Code::PermissionDenied
            | tonic::Code::Unauthenticated
    )
}

impl RpcGateway {
    /// The provider's owner label, `Ok(None)` when it doesn't exist.
    async fn provider_owner(
        &self,
        workspace: &str,
        name: &str,
    ) -> Result<Option<(String, String)>, GatewayError> {
        let result = tokio::time::timeout(
            CALL_TIMEOUT,
            self.grpc().get_provider(GetProviderRequest {
                workspace_scope: Some(proto::workspace_selector(workspace)),
                name: name.into(),
            }),
        )
        .await
        .map_err(|_| GatewayError::Uncertain)?;
        match result {
            Ok(response) => {
                let provider = response
                    .into_inner()
                    .provider
                    .ok_or(GatewayError::Uncertain)?;
                let owner = provider
                    .metadata
                    .and_then(|m| m.labels.get(SOURCE_UID_LABEL).cloned())
                    .unwrap_or_default();
                Ok(Some((owner, provider.r#type)))
            }
            Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
            Err(_) => Err(GatewayError::Uncertain),
        }
    }
}

#[async_trait]
impl ProviderGateway for RpcGateway {
    async fn apply(&self, desired: &Desired) -> Result<(), GatewayError> {
        let workspace = Some(proto::workspace_selector(&desired.workspace));
        let mut grpc = self.grpc();
        let result = match self
            .provider_owner(&desired.workspace, &desired.name)
            .await?
        {
            None => {
                tokio::time::timeout(
                    CALL_TIMEOUT,
                    grpc.create_provider(CreateProviderRequest {
                        workspace_scope: workspace.clone(),
                        provider: Some(provider_message(desired)),
                        request_id: String::new(),
                    }),
                )
                .await
            }
            Some((owner, _)) if owner != desired.source_uid => return Err(GatewayError::Collision),
            Some((_, kind)) if !kind.eq_ignore_ascii_case(&desired.type_) => {
                return Err(GatewayError::Rejected);
            }
            Some(_) => {
                tokio::time::timeout(
                    CALL_TIMEOUT,
                    grpc.update_provider(UpdateProviderRequest {
                        workspace_scope: workspace.clone(),
                        provider: Some(provider_message(desired)),
                        request_id: String::new(),
                        ..Default::default()
                    }),
                )
                .await
            }
        }
        .map_err(|_| GatewayError::Uncertain)?;
        match result {
            Ok(_) => {}
            // A concurrent create; the next reconcile checks its owner.
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                return Err(GatewayError::Uncertain);
            }
            Err(status) if refused(&status) => return Err(GatewayError::Rejected),
            Err(_) => return Err(GatewayError::Uncertain),
        }
        for credential in &desired.retired_refresh {
            tokio::time::timeout(
                CALL_TIMEOUT,
                grpc.delete_provider_refresh(DeleteProviderRefreshRequest {
                    workspace_scope: workspace.clone(),
                    provider: desired.name.clone(),
                    credential_key: credential.clone(),
                    allow_missing: true,
                    request_id: String::new(),
                }),
            )
            .await
            .map_err(|_| GatewayError::Uncertain)?
            .map_err(|status| {
                if refused(&status) {
                    GatewayError::Rejected
                } else {
                    GatewayError::Uncertain
                }
            })?;
        }
        for refresh in &desired.refresh {
            tokio::time::timeout(
                CALL_TIMEOUT,
                grpc.configure_provider_refresh(ConfigureProviderRefreshRequest {
                    workspace_scope: workspace.clone(),
                    provider: desired.name.clone(),
                    credential_key: refresh.credential.clone(),
                    strategy: refresh_strategy(refresh.strategy).into(),
                    material: refresh.material.clone().into_iter().collect(),
                    secret_material_keys: refresh.secret_keys.clone(),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|_| GatewayError::Uncertain)?
            .map_err(|status| {
                if refused(&status) {
                    GatewayError::Rejected
                } else {
                    GatewayError::Uncertain
                }
            })?;
        }
        Ok(())
    }

    async fn remove(
        &self,
        workspace: &str,
        name: &str,
        source_uid: &str,
    ) -> Result<(), GatewayError> {
        match self.provider_owner(workspace, name).await? {
            None => return Ok(()),
            Some((owner, _)) if owner != source_uid => return Err(GatewayError::Collision),
            Some(_) => {}
        }
        let result = tokio::time::timeout(
            CALL_TIMEOUT,
            self.grpc().delete_provider(DeleteProviderRequest {
                workspace_scope: Some(proto::workspace_selector(workspace)),
                name: name.into(),
                allow_missing: true,
                request_id: String::new(),
            }),
        )
        .await
        .map_err(|_| GatewayError::Uncertain)?;
        match result {
            Ok(_) => Ok(()),
            // The gateway refuses to delete a provider that sandboxes use.
            Err(status) if status.code() == tonic::Code::FailedPrecondition => {
                Err(GatewayError::Rejected)
            }
            Err(_) => Err(GatewayError::Uncertain),
        }
    }
}

/// Gives a reader for a namespace's Secrets.
trait SecretSource: Send + Sync {
    fn reader(&self, namespace: &str) -> Box<dyn SecretReader>;
}

/// Reads Secrets from Kubernetes, and records a namespace where the
/// controller's RBAC refuses them.
struct KubeSecretSource {
    client: Client,
    namespaces: Arc<Namespaces>,
    /// Asks the namespace sync to start the namespace's Secret watch.
    reads: futures::channel::mpsc::UnboundedSender<()>,
}

impl SecretSource for KubeSecretSource {
    fn reader(&self, namespace: &str) -> Box<dyn SecretReader> {
        Box::new(KubeSecrets {
            api: Api::namespaced(self.client.clone(), namespace),
            namespace: namespace.to_owned(),
            namespaces: Arc::clone(&self.namespaces),
            reads: self.reads.clone(),
        })
    }
}

/// Reads Secrets in one namespace.
struct KubeSecrets {
    api: Api<Secret>,
    namespace: String,
    namespaces: Arc<Namespaces>,
    reads: futures::channel::mpsc::UnboundedSender<()>,
}

#[async_trait]
impl SecretReader for KubeSecrets {
    async fn read(&self, name: &str) -> Result<Option<SecretData>, SecretsError> {
        let _ = self.reads.unbounded_send(());
        let secret = match self.api.get_opt(name).await {
            Ok(secret) => {
                self.namespaces
                    .set_secrets_forbidden(&self.namespace, false);
                secret
            }
            Err(kube::Error::Api(status)) if status.code == 403 => {
                self.namespaces.set_secrets_forbidden(&self.namespace, true);
                return Err(SecretsError);
            }
            Err(_) => return Err(SecretsError),
        };
        Ok(secret.map(|secret| SecretData {
            resource_version: secret.resource_version().unwrap_or_default(),
            data: secret
                .data
                .unwrap_or_default()
                .into_iter()
                .map(|(key, value)| (key, value.0))
                .collect(),
        }))
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("Kubernetes request failed")]
    Kube(#[from] kube::Error),
    #[error("Kubernetes persistence failed")]
    Persistence(#[from] PersistenceError),
    #[error("reading a Secret failed")]
    Secrets(#[from] SecretsError),
    #[error("resource lacks a valid UUID identity or generation")]
    Identity,
}

struct Context {
    client: Client,
    /// Opted-in namespaces and their workspaces.
    namespaces: Arc<Namespaces>,
    secrets: Arc<dyn SecretSource>,
    gateway: Arc<dyn Gateway>,
    template_gateway: Arc<dyn TemplateGateway>,
    provider_gateway: Arc<dyn ProviderGateway>,
    gateway_url: String,
    report_gateway_phase: bool,
    /// Seconds between observations of a settled sandbox.
    settled_observation: i64,
    /// Gateway status streams; `None` disables them, and polling remains.
    watches: Option<Arc<StatusWatches>>,
    /// Reconciles a template when a sandbox that uses it changes its
    /// revision or availability, so the rollout counts stay current.
    rollouts: Option<Trigger<OpenShellSandboxTemplate>>,
}

/// Delay before checking again a resource whose namespace can't be applied.
const NAMESPACE_WAIT: Duration = Duration::from_secs(30);

impl Context {
    fn api<K>(&self, namespace: &str) -> Api<K>
    where
        K: kube::Resource<Scope = kube::core::NamespaceResourceScope>,
        K::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), namespace)
    }

    /// The workspace for a template or provider in `namespace`, or the reason
    /// the controller can't apply it. Deleting proceeds despite a conflict or
    /// an unavailable workspace, because the gateway removes only objects
    /// that this resource created.
    fn workspace_for(&self, namespace: &str, deleting: bool) -> Result<String, &'static str> {
        match self.namespaces.get(namespace) {
            None => Err("NamespaceNotEnabled"),
            Some(Enabled {
                problem: Some(Problem::InvalidWorkspace),
                ..
            }) => Err(Problem::InvalidWorkspace.reason()),
            Some(Enabled {
                workspace,
                problem: None,
            }) => Ok(workspace),
            Some(Enabled {
                workspace,
                problem: Some(_),
            }) if deleting => Ok(workspace),
            Some(Enabled {
                problem: Some(problem),
                ..
            }) => Err(problem.reason()),
        }
    }

    fn watch_status(&self, name: &str, namespace: &str, status: &SandboxStatus, min_ready: i64) {
        if let Some(watches) = &self.watches {
            watches.watch(name, namespace, status, min_ready);
        }
    }

    fn persistence(
        &self,
        api: Api<OpenShellSandbox>,
        object: &OpenShellSandbox,
        now: i64,
    ) -> KubePersistence {
        KubePersistence {
            api,
            object: Mutex::new(object.clone()),
            now,
            report_gateway_phase: self.report_gateway_phase,
            rollouts: self.rollouts.clone(),
        }
    }
}

/// Most status streams open at once. Sandboxes beyond the limit fall back to
/// polling.
const MAX_STATUS_WATCHES: usize = 256;
/// Longest time one status stream stays open.
const STATUS_WATCH_LIMIT: Duration = Duration::from_mins(10);

/// Reconciles a sandbox as soon as the gateway reports a new phase or a
/// change to its availability.
///
/// A stream is open only while a sandbox changes state, so a settled fleet
/// holds none. Polling remains the fallback for lost or refused streams.
struct StatusWatches {
    gateway: Arc<RpcGateway>,
    /// Resources with an open stream.
    open: std::sync::Mutex<HashSet<String>>,
    trigger: futures::channel::mpsc::UnboundedSender<ObjectRef<OpenShellSandbox>>,
}

impl StatusWatches {
    /// Opens a stream for the sandbox unless one is already open. A phase or
    /// `Available` reason other than the ones in `recorded` triggers a
    /// reconcile.
    fn watch(
        self: &Arc<Self>,
        name: &str,
        namespace: &str,
        recorded: &SandboxStatus,
        min_ready: i64,
    ) {
        let binding = &recorded.journal.binding;
        let recorded = recorded.clone();
        let key = format!("{namespace}/{name}");
        {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            if open.len() >= MAX_STATUS_WATCHES || !open.insert(key.clone()) {
                return;
            }
        }
        let watches = Arc::clone(self);
        let reference = ObjectRef::<OpenShellSandbox>::new(name).within(namespace);
        let request = proto::WatchSandboxRequest {
            workspace_scope: Some(proto::workspace_selector(&binding.workspace)),
            sandbox: binding.sandbox_name.clone(),
            follow_status: true,
            stop_on_terminal: true,
            ..Default::default()
        };
        tokio::spawn(async move {
            let changed = tokio::time::timeout(
                STATUS_WATCH_LIMIT,
                watches.changed(request, recorded, min_ready),
            )
            .await
            .unwrap_or(false);
            // Close before the reconcile, so it can open a new stream.
            watches
                .open
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
            if changed {
                let _ = watches.trigger.unbounded_send(reference);
            }
        });
    }

    /// Waits for the gateway to report a phase or `Available` reason other
    /// than the ones in `recorded`. Returns false when the stream fails or
    /// ends first; polling then takes over.
    async fn changed(
        &self,
        request: proto::WatchSandboxRequest,
        recorded: SandboxStatus,
        min_ready: i64,
    ) -> bool {
        let Ok(response) = self.gateway.grpc().watch_sandbox(request).await else {
            return false;
        };
        let reason = recorded
            .conditions
            .iter()
            .find(|c| c.type_ == AVAILABLE_CONDITION)
            .map(|c| c.reason.clone());
        let mut stream = response.into_inner();
        while let Some(Ok(event)) = stream.next().await {
            if let Some(proto::sandbox_stream_event::Payload::Sandbox(sandbox)) = event.payload
                && let Ok(remote) = remote(sandbox)
                && let Ok(now) = unix_now()
            {
                if recorded.gateway_phase.as_deref() != Some(remote.phase.as_str()) {
                    return true;
                }
                let mut observed = recorded.clone();
                observed.observe_restarts(remote.restart_count, now);
                let (_, observed_reason) = availability(&remote, &observed, now, min_ready);
                if reason.as_deref() != Some(observed_reason) {
                    return true;
                }
            }
        }
        false
    }
}

struct KubePersistence {
    api: Api<OpenShellSandbox>,
    object: Mutex<OpenShellSandbox>,
    /// Reconcile time used for condition transitions.
    now: i64,
    report_gateway_phase: bool,
    rollouts: Option<Trigger<OpenShellSandboxTemplate>>,
}

/// What a template's rollout counts depend on.
fn rollout_key(sandbox: &OpenShellSandbox) -> (Option<String>, bool, bool) {
    let status = sandbox.status.as_ref();
    (
        status.and_then(|status| status.template_revision.clone()),
        status.is_some_and(SandboxStatus::is_available),
        sandbox.metadata.deletion_timestamp.is_some(),
    )
}

#[async_trait]
impl Persistence for KubePersistence {
    async fn save(&self, status: &SandboxStatus) -> Result<(), PersistenceError> {
        // Derive conditions on every write so they never lag phase and reason.
        let mut status = status.clone();
        sync_conditions(&mut status, self.now);
        if !self.report_gateway_phase {
            status.gateway_phase = None;
        }
        let mut current = self.object.lock().await;
        if current.status.as_ref() == Some(&status) {
            return Ok(());
        }
        let before = rollout_key(&current);
        *current = self
            .api
            .patch_status(
                &current.name_any(),
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {"resourceVersion": current.resource_version(), "uid": current.uid()},
                    "status": status
                })),
            )
            .await
            .map_err(|_| PersistenceError)?;
        if let (Some(rollouts), Some(reference)) = (&self.rollouts, &current.spec.template_ref)
            && rollout_key(&current) != before
        {
            let namespace = reference
                .namespace
                .clone()
                .unwrap_or_else(|| current.namespace().unwrap_or_default());
            let _ = rollouts.unbounded_send(ObjectRef::new(&reference.name).within(&namespace));
        }
        Ok(())
    }
}

async fn reconcile(object: Arc<OpenShellSandbox>, context: Arc<Context>) -> Result<Action, Error> {
    let name = object.name_any();
    let namespace = object.namespace().unwrap_or_default();
    let api: Api<OpenShellSandbox> = context.api(&namespace);
    let deleting = object.metadata.deletion_timestamp.is_some();
    let has_finalizer = object.finalizers().iter().any(|f| f == FINALIZER);
    // A sandbox already submitted keeps its recorded workspace for cleanup,
    // even after its namespace opts out.
    let recorded = object
        .status
        .as_ref()
        .map(|status| status.journal.binding.workspace.clone());
    let (workspace, problem) = match context.namespaces.get(&namespace) {
        Some(Enabled { workspace, problem }) if problem != Some(Problem::InvalidWorkspace) => {
            (workspace, problem.map(Problem::reason))
        }
        enabled => match recorded {
            Some(recorded) if deleting && has_finalizer => (recorded, None),
            _ => {
                // A sandbox with a status reports why it's held. One without a
                // status has no journal yet, and the admission policy keeps
                // new ones out of namespaces that haven't opted in.
                if let Some(status) = object.status.as_ref()
                    && !deleting
                {
                    let reason = if enabled.is_some() {
                        Problem::InvalidWorkspace.reason()
                    } else {
                        "NamespaceNotEnabled"
                    };
                    if status.reason != reason {
                        let mut status = status.clone();
                        status.phase = "Blocked".into();
                        status.reason = reason.into();
                        let store = context.persistence(api.clone(), &object, unix_now()?);
                        store.save(&status).await?;
                    }
                }
                return Ok(Action::requeue(NAMESPACE_WAIT));
            }
        },
    };
    if !has_finalizer {
        if deleting {
            return Ok(Action::await_change());
        }
        let mut finalizers = object.finalizers().to_vec();
        finalizers.push(FINALIZER.into());
        api.patch(
            &name,
            &PatchParams::default(),
            &Patch::Merge(json!({
                "metadata": {
                    "resourceVersion": object.resource_version(),
                    "uid": object.uid(),
                    "finalizers": finalizers
                }
            })),
        )
        .await?;
        // Observe the acknowledged finalizer before persisting/submitting intent.
        return Ok(Action::requeue(Duration::from_secs(1)));
    }
    let now = unix_now()?;
    let uid = object.uid().ok_or(Error::Identity)?;
    let generation = object.metadata.generation.ok_or(Error::Identity)?;
    // Resolve the template once, before the first submission. The journal then
    // pins the revision, so a later template change never alters this sandbox.
    let refusal = object.spec.refusal(&namespace);
    let template = match (object.status.as_ref(), &object.spec.template_ref) {
        (Some(status), _) => status.journal.binding.workload_template.clone(),
        (None, Some(reference)) if refusal.is_none() => {
            match resolve_template(&context.api(&namespace), &reference.name).await? {
                Some(template) => template,
                None => return Ok(Action::requeue(TEMPLATE_WAIT)),
            }
        }
        // An inline workload, the gateway's default image, or a refused spec.
        (None, _) => String::new(),
    };
    let binding = Binding::new(
        &uid,
        &name,
        &namespace,
        &context.gateway_url,
        &workspace,
        &template,
        now,
    )
    .map_err(|_| Error::Identity)?
    .with_inputs(object.spec.inputs.clone());
    let mut status = object
        .status
        .clone()
        .unwrap_or_else(|| SandboxStatus::new(binding.clone(), generation));
    let store = context.persistence(api.clone(), &object, now);
    let mut expected = binding;
    expected.create_started_at = status.journal.binding.create_started_at;
    // Policy and providers can change after creation; the journal keeps the
    // create inputs so a replayed create sends the original request.
    expected
        .inputs
        .policy
        .clone_from(&status.journal.binding.inputs.policy);
    expected
        .inputs
        .providers
        .clone_from(&status.journal.binding.inputs.providers);
    if status.journal.binding != expected {
        status.phase = "Blocked".into();
        status.reason = "BindingChanged".into();
        store.save(&status).await?;
        return Ok(Action::requeue(Duration::from_secs(30)));
    }
    // A refused spec never reaches the gateway, so deleting it needs no cleanup.
    if let Some(reason) = refusal
        && !deleting
    {
        if status.reason != reason {
            status.phase = "Blocked".into();
            status.reason = reason.into();
            store.save(&status).await?;
        }
        return Ok(Action::requeue(REFUSED_WAIT));
    }
    // Hold a sandbox that isn't submitted yet while its namespace's workspace
    // is in conflict or unavailable.
    if let Some(reason) = problem
        && !deleting
        && status.sandbox_id.is_none()
    {
        if status.reason != reason {
            status.phase = "Blocked".into();
            status.reason = reason.into();
            store.save(&status).await?;
        }
        return Ok(Action::requeue(NAMESPACE_WAIT));
    }
    // Kubernetes can advance generation when deletion metadata changes. The
    // startup fields are checked against the journal above; generation alone
    // must never prevent cleanup of an already accepted sandbox.
    status.observed_generation = generation;
    if let Some(applied) = status.applied.as_mut()
        && applied.refused_generation != generation
    {
        // The spec changed since the gateway refused a change; try again.
        applied.refused = None;
    }
    store.save(&status).await?;
    let min_ready = object.spec.min_ready_seconds();
    if advance(
        &mut status,
        deleting,
        now,
        min_ready,
        context.gateway.as_ref(),
        &store,
    )
    .await?
        == Outcome::Finalize
    {
        let current = store.object.lock().await;
        let finalizers: Vec<_> = current
            .finalizers()
            .iter()
            .filter(|f| f.as_str() != FINALIZER)
            .collect();
        api.patch(
            &name,
            &PatchParams::default(),
            &Patch::Merge(json!({
                "metadata": {
                    "resourceVersion": current.resource_version(),
                    "uid": current.uid(),
                    "finalizers": finalizers
                }
            })),
        )
        .await?;
        return Ok(Action::await_change());
    }
    if !deleting && status.sandbox_id.is_some() {
        let updated = apply_updates(&object.spec, &mut status, generation, &context).await;
        if updated {
            store.save(&status).await?;
        }
        // Follow the gateway while the sandbox changes state, so status
        // catches up as soon as the change completes.
        if updated || in_transition(&status) {
            context.watch_status(&name, &namespace, &status, min_ready);
        }
        if updated {
            return Ok(Action::requeue(Duration::from_secs(
                ACTIVE_OBSERVATION_SECONDS.unsigned_abs(),
            )));
        }
    }
    let mut delay = next_observation(&status, now, deleting, context.settled_observation);
    // Observe again when minReadySeconds ends, even if nothing else changes.
    if let Some(remaining) = status.restart_window_remaining(now, min_ready)
        && !deleting
    {
        delay = delay.min(remaining + 1);
    }
    Ok(Action::requeue(Duration::from_secs(delay.unsigned_abs())))
}

/// Applies changes to policy, providers, and `stopped`. Returns true when
/// status changed and the sandbox should be observed again soon.
async fn apply_updates(
    spec: &SandboxSpec,
    status: &mut SandboxStatus,
    generation: i64,
    context: &Context,
) -> bool {
    let mut applied = status.applied();
    if applied.refused.is_some() {
        return false;
    }
    let phase = status.gateway_phase.clone().unwrap_or_default();
    let updates = pending_updates(spec, status, &phase);
    if updates.is_empty() {
        return false;
    }
    for update in &updates {
        match context
            .gateway
            .update(&status.journal.binding, update, spec)
            .await
        {
            Ok(version) => match update {
                Update::Attach(name) => applied.providers.push(name.clone()),
                Update::Detach(name) => applied.providers.retain(|p| p != name),
                Update::Policy => {
                    applied.policy.clone_from(&spec.inputs.policy);
                    applied.policy_version = version.map(i64::from);
                }
                Update::Stop => applied.stopped = true,
                Update::Start => applied.stopped = false,
            },
            Err(GatewayError::Missing(missing)) => {
                applied.refused = Some(missing_reason(missing).into());
                break;
            }
            Err(GatewayError::Rejected | GatewayError::Collision) => {
                applied.refused = Some("UpdateRejected".into());
                break;
            }
            // Try again on the next reconcile.
            Err(GatewayError::Uncertain) => break,
        }
    }
    if let Some(reason) = &applied.refused {
        applied.refused_generation = generation;
        status.phase = "Blocked".into();
        status.reason.clone_from(reason);
    }
    status.applied = Some(applied);
    true
}

const fn missing_reason(missing: Missing) -> &'static str {
    match missing {
        Missing::Template => "TemplateNotFound",
        Missing::Provider => "ProviderNotFound",
    }
}

/// Delay before checking again for a template that isn't published yet.
const TEMPLATE_WAIT: Duration = Duration::from_secs(10);
/// A refused spec can't change, so it's rechecked only to observe deletion.
const REFUSED_WAIT: Duration = Duration::from_mins(5);

/// Gateway template for a sandbox's `templateRef`: the current revision of
/// an `OpenShellSandboxTemplate` with that name, or else the name itself, an
/// existing gateway template. `None` while the named resource isn't published.
async fn resolve_template(
    templates: &Api<OpenShellSandboxTemplate>,
    name: &str,
) -> Result<Option<String>, Error> {
    let Some(template) = templates.get_opt(name).await? else {
        return Ok(Some(name.to_owned()));
    };
    let generation = template.metadata.generation.ok_or(Error::Identity)?;
    Ok(template
        .status
        .as_ref()
        .and_then(|status| status.ready_revision(generation))
        .map(str::to_owned))
}

fn error_policy<K>(_: Arc<K>, _: &Error, _: Arc<Context>) -> Action {
    // Never print server errors: they can contain credentials and workload data.
    eprintln!("reconciliation failed; retrying Kubernetes observation");
    Action::requeue(Duration::from_secs(30))
}

/// Patch the resource's finalizers, guarded by its resource version and UID.
async fn set_finalizers<K>(api: &Api<K>, object: &K, finalizers: Vec<String>) -> Result<(), Error>
where
    K: kube::Resource + Clone + serde::de::DeserializeOwned + std::fmt::Debug + Sync,
{
    api.patch(
        &object.name_any(),
        &PatchParams::default(),
        &Patch::Merge(json!({
            "metadata": {
                "resourceVersion": object.resource_version(),
                "uid": object.uid(),
                "finalizers": finalizers
            }
        })),
    )
    .await?;
    Ok(())
}

/// Publish each generation of a template as an immutable gateway revision.
async fn reconcile_template(
    object: Arc<OpenShellSandboxTemplate>,
    context: Arc<Context>,
) -> Result<Action, Error> {
    let has_finalizer = object.finalizers().iter().any(|f| f == FINALIZER);
    let deleting = object.metadata.deletion_timestamp.is_some();
    let namespace = object.namespace().unwrap_or_default();
    let templates: Api<OpenShellSandboxTemplate> = context.api(&namespace);
    if !has_finalizer && deleting {
        return Ok(Action::await_change());
    }
    let workspace = context.workspace_for(&namespace, deleting);
    if !has_finalizer && workspace.is_ok() {
        let mut finalizers = object.finalizers().to_vec();
        finalizers.push(FINALIZER.into());
        set_finalizers(&templates, object.as_ref(), finalizers).await?;
        return Ok(Action::requeue(Duration::from_secs(1)));
    }
    let now = unix_now()?;
    let name = object.name_any();
    let uid = object.uid().ok_or(Error::Identity)?;
    let generation = object.metadata.generation.ok_or(Error::Identity)?;
    let mut status = object.status.clone().unwrap_or_default();
    let delay = if let Err(reason) = &workspace {
        status.report(generation, "Blocked", reason, now);
        NAMESPACE_WAIT
    } else if deleting {
        let workspace = workspace.as_deref().unwrap_or_default();
        match context.template_gateway.remove_all(workspace, &uid).await {
            Ok(()) => {
                let finalizers = object
                    .finalizers()
                    .iter()
                    .filter(|f| f.as_str() != FINALIZER)
                    .cloned()
                    .collect();
                set_finalizers(&templates, object.as_ref(), finalizers).await?;
                return Ok(Action::await_change());
            }
            Err(GatewayError::Rejected) => {
                status.report(generation, "Blocked", "TemplateInUse", now);
                Duration::from_mins(1)
            }
            Err(_) => {
                status.report(generation, "Progressing", "RemoveUncertain", now);
                Duration::from_secs(30)
            }
        }
    } else if status.ready_revision(generation).is_some() {
        Duration::from_hours(1)
    } else if let Some(revision) = revision_name(&name, generation) {
        let result = context
            .template_gateway
            .publish(&Revision {
                workspace: workspace.clone().unwrap_or_default(),
                name: revision.clone(),
                family: name.clone(),
                generation,
                source_uid: uid.clone(),
                spec: object.spec.clone(),
            })
            .await;
        apply_publish(&mut status, generation, &revision, result, now);
        if status.phase == "Progressing" {
            Duration::from_secs(30)
        } else {
            Duration::from_mins(5)
        }
    } else {
        status.report(generation, "Blocked", "NameTooLong", now);
        Duration::from_hours(1)
    };
    (status.updated_sandboxes, status.available_sandboxes) = match status.ready_revision(generation)
    {
        Some(revision) if !deleting => {
            let sandboxes = context
                .api::<OpenShellSandbox>(&namespace)
                .list(&ListParams::default())
                .await?;
            rollout(&name, revision, &sandboxes.items)
        }
        _ => (0, 0),
    };
    if object.status.as_ref() != Some(&status) {
        templates
            .patch_status(
                &name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {"resourceVersion": object.resource_version(), "uid": uid},
                    "status": status
                })),
            )
            .await?;
    }
    Ok(Action::requeue(delay))
}

/// Apply a provider's spec and Secrets to its gateway provider.
async fn reconcile_provider(
    object: Arc<OpenShellProvider>,
    context: Arc<Context>,
) -> Result<Action, Error> {
    let has_finalizer = object.finalizers().iter().any(|f| f == FINALIZER);
    let deleting = object.metadata.deletion_timestamp.is_some();
    let namespace = object.namespace().unwrap_or_default();
    let providers: Api<OpenShellProvider> = context.api(&namespace);
    if !has_finalizer && deleting {
        return Ok(Action::await_change());
    }
    let workspace = context.workspace_for(&namespace, deleting);
    if !has_finalizer && workspace.is_ok() {
        let mut finalizers = object.finalizers().to_vec();
        finalizers.push(FINALIZER.into());
        set_finalizers(&providers, object.as_ref(), finalizers).await?;
        return Ok(Action::requeue(Duration::from_secs(1)));
    }
    let now = unix_now()?;
    let name = object.name_any();
    let uid = object.uid().ok_or(Error::Identity)?;
    let generation = object.metadata.generation.ok_or(Error::Identity)?;
    let mut status = object.status.clone().unwrap_or_default();
    let step = match &workspace {
        Err(reason) => {
            status.report(generation, "Blocked", reason, now);
            Step::Requeue(NAMESPACE_WAIT.as_secs())
        }
        Ok(workspace) => {
            let secrets = context.secrets.reader(&namespace);
            let synced = provider::sync(
                &object.spec,
                &mut status,
                generation,
                &provider::Source {
                    workspace,
                    name: &name,
                    uid: &uid,
                },
                deleting,
                secrets.as_ref(),
                context.provider_gateway.as_ref(),
                now,
            )
            .await;
            // Report why the provider can't be applied instead of only
            // logging it, so `kubectl get` shows it.
            synced.unwrap_or_else(|SecretsError| {
                let reason = if context.namespaces.secrets_forbidden(&namespace) {
                    "SecretsForbidden"
                } else {
                    "SecretsUnavailable"
                };
                status.report(generation, "Blocked", reason, now);
                Step::Requeue(NAMESPACE_WAIT.as_secs())
            })
        }
    };
    if step == Step::Finalize {
        let finalizers = object
            .finalizers()
            .iter()
            .filter(|f| f.as_str() != FINALIZER)
            .cloned()
            .collect();
        set_finalizers(&providers, object.as_ref(), finalizers).await?;
        return Ok(Action::await_change());
    }
    if object.status.as_ref() != Some(&status) {
        providers
            .patch_status(
                &name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {"resourceVersion": object.resource_version(), "uid": uid},
                    "status": status
                })),
            )
            .await?;
    }
    let Step::Requeue(seconds) = step else {
        unreachable!("finalize returned above")
    };
    Ok(Action::requeue(Duration::from_secs(seconds)))
}

/// Log a failed watch. `error_policy` already logs reconcile failures, and
/// server messages can echo object contents, so only the status code is shown.
fn report<T, E>(
    watching: &'static str,
    result: Result<T, controller::Error<E, watcher::Error>>,
) -> futures::future::Ready<()> {
    match result {
        Err(controller::Error::QueueError(error)) => {
            eprintln!("watching {watching} failed: {}", watch_failure(&error));
        }
        Err(controller::Error::RunnerError(_)) => eprintln!("controller observation failed"),
        _ => {}
    }
    futures::future::ready(())
}

fn watch_code(error: &watcher::Error) -> Option<u16> {
    match error {
        watcher::Error::InitialListFailed(error)
        | watcher::Error::WatchStartFailed(error)
        | watcher::Error::WatchFailed(error) => api_code(error),
        watcher::Error::WatchError(status) => Some(status.code),
        watcher::Error::NoResourceVersion => None,
    }
}

const fn api_code(error: &kube::Error) -> Option<u16> {
    match error {
        kube::Error::Api(status) => Some(status.code),
        _ => None,
    }
}

fn watch_failure(error: &watcher::Error) -> String {
    describe_code(watch_code(error))
}

fn describe_code(code: Option<u16>) -> String {
    match code {
        Some(403) => "HTTP 403: check the controller's RBAC".to_string(),
        Some(code) => format!("HTTP {code}"),
        None => "connection error".to_string(),
    }
}

fn unix_now() -> Result<i64, Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or(Error::Identity)
}

type Trigger<K> = futures::channel::mpsc::UnboundedSender<ObjectRef<K>>;
type ProviderTrigger = Trigger<OpenShellProvider>;

/// Sends each cached resource in `namespaces` to its controller.
fn trigger_in<K>(store: &Store<K>, trigger: &Trigger<K>, namespaces: &BTreeSet<String>)
where
    K: kube::Resource + Clone + 'static,
    K::DynamicType: Default + Eq + std::hash::Hash + Clone,
{
    for object in store.state() {
        if object
            .namespace()
            .is_some_and(|namespace| namespaces.contains(&namespace))
        {
            let _ = trigger.unbounded_send(ObjectRef::from_obj(object.as_ref()));
        }
    }
}

/// Finds the namespaces that opt in, makes sure each one's workspace exists
/// on the gateway, and keeps a Secret watch running in each.
struct NamespaceSync {
    client: Client,
    gateway: Arc<RpcGateway>,
    namespaces: Arc<Namespaces>,
    providers: Store<OpenShellProvider>,
    trigger: ProviderTrigger,
    sandboxes: Store<OpenShellSandbox>,
    sandbox_trigger: Trigger<OpenShellSandbox>,
    templates: Store<OpenShellSandboxTemplate>,
    template_trigger: Trigger<OpenShellSandboxTemplate>,
    secret_watches: std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// Label selector for opted-in namespaces.
    selector: String,
}

impl NamespaceSync {
    /// Syncs when a labeled namespace changes, and every `interval` to retry
    /// workspaces the gateway couldn't create. Starts Secret watches when
    /// providers read Secrets.
    async fn run(
        self: Arc<Self>,
        interval: Duration,
        mut secret_reads: futures::channel::mpsc::UnboundedReceiver<()>,
    ) {
        let api: Api<Namespace> = Api::all(self.client.clone());
        let mut events = watcher(api, watcher::Config::default().labels(&self.selector))
            .default_backoff()
            .boxed();
        let mut timer = tokio::time::interval(interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick is immediate, and main already synced once.
        timer.tick().await;
        loop {
            tokio::select! {
                event = events.next() => match event {
                    // A namespace that loses the label arrives as a Delete.
                    Some(Ok(
                        watcher::Event::Apply(_)
                        | watcher::Event::Delete(_)
                        | watcher::Event::InitDone,
                    )) => {}
                    Some(Ok(watcher::Event::Init | watcher::Event::InitApply(_))) => continue,
                    Some(Err(error)) => {
                        eprintln!("watching namespaces failed: {}", watch_failure(&error));
                        continue;
                    }
                    None => return,
                },
                _ = timer.tick() => {}
                // A provider read a Secret; make sure its namespace is watched.
                Some(()) = secret_reads.next() => {
                    self.update_secret_watches();
                    continue;
                }
            }
            self.sync_once().await;
        }
    }

    /// Reconciles the resources in namespaces whose mapping changed, so they
    /// don't wait for their next requeue.
    fn reconcile_namespaces(&self, changed: &BTreeSet<String>) {
        if changed.is_empty() {
            return;
        }
        trigger_in(&self.sandboxes, &self.sandbox_trigger, changed);
        trigger_in(&self.templates, &self.template_trigger, changed);
        trigger_in(&self.providers, &self.trigger, changed);
    }

    async fn sync_once(&self) {
        let api: Api<Namespace> = Api::all(self.client.clone());
        let list = match api
            .list(&ListParams::default().labels(&self.selector))
            .await
        {
            Ok(list) => list,
            Err(error) => {
                eprintln!(
                    "listing namespaces failed: {}",
                    describe_code(api_code(&error))
                );
                self.namespaces.list_failed();
                return;
            }
        };
        let labeled: Vec<Labeled> = list
            .items
            .iter()
            .filter_map(|namespace| {
                Some(Labeled {
                    namespace: namespace.name_any(),
                    workspace: namespace.labels().get(WORKSPACE_LABEL)?.clone(),
                    created: namespace
                        .metadata
                        .creation_timestamp
                        .as_ref()
                        .and_then(|time| serde_json::to_value(time).ok())
                        .and_then(|time| time.as_str().map(str::to_owned))
                        .unwrap_or_default(),
                })
            })
            .collect();
        let mut assigned = assign(&labeled);
        for (namespace, enabled) in &mut assigned {
            if enabled.problem.is_none() && !self.ensure_workspace(&enabled.workspace).await {
                eprintln!(
                    "namespace {namespace}: can't find or create workspace {} on the gateway",
                    enabled.workspace
                );
                enabled.problem = Some(Problem::WorkspaceUnavailable);
            }
        }
        let changed = self.namespaces.replace(assigned);
        self.reconcile_namespaces(&changed);
        self.update_secret_watches();
    }

    /// Runs a Secret watch in each opted-in namespace that has a provider
    /// referencing a Secret, and stops the others. A namespace without such a
    /// provider needs no `RoleBinding`, so it mustn't report that it lacks one.
    fn update_secret_watches(&self) {
        let needed: HashSet<String> = self
            .providers
            .state()
            .iter()
            .filter(|provider| provider::references_any_secret(&provider.spec))
            .filter_map(|provider| provider.namespace())
            .filter(|namespace| self.namespaces.get(namespace).is_some())
            .collect();
        let mut watches = self
            .secret_watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        watches.retain(|namespace, watch| {
            let keep = needed.contains(namespace);
            if !keep {
                watch.abort();
                self.namespaces.set_secrets_forbidden(namespace, false);
            }
            keep
        });
        for namespace in needed {
            watches.entry(namespace.clone()).or_insert_with(|| {
                tokio::spawn(watch_secrets(
                    Api::namespaced(self.client.clone(), &namespace),
                    namespace,
                    Arc::clone(&self.namespaces),
                    self.providers.clone(),
                    self.trigger.clone(),
                ))
            });
        }
    }

    /// Whether the workspace exists, creating it if it doesn't. When the
    /// gateway lists the controller in `workspace_provisioners`, the
    /// controller becomes the new workspace's manager.
    async fn ensure_workspace(&self, name: &str) -> bool {
        let found = tokio::time::timeout(
            CALL_TIMEOUT,
            self.gateway
                .grpc()
                .get_workspace(proto::GetWorkspaceRequest {
                    name: name.to_owned(),
                }),
        )
        .await;
        match found {
            Ok(Ok(_)) => return true,
            Ok(Err(status)) if status.code() == tonic::Code::NotFound => {}
            _ => return false,
        }
        let created = tokio::time::timeout(
            CALL_TIMEOUT,
            self.gateway
                .grpc()
                .create_workspace(proto::CreateWorkspaceRequest {
                    name: name.to_owned(),
                    ..Default::default()
                }),
        )
        .await;
        match created {
            Ok(Ok(_)) => {
                eprintln!("created workspace {name}");
                true
            }
            Ok(Err(status)) => status.code() == tonic::Code::AlreadyExists,
            Err(_) => false,
        }
    }
}

/// Reconciles providers when a Secret they reference changes, and records
/// whether the controller may read the namespace's Secrets. Watches metadata
/// only, so Secret values stay out of memory until a provider reads them.
async fn watch_secrets(
    api: Api<kube::core::PartialObjectMeta<Secret>>,
    namespace: String,
    namespaces: Arc<Namespaces>,
    providers: Store<OpenShellProvider>,
    trigger: ProviderTrigger,
) {
    let nudge = |secret: Option<&str>| {
        for provider in providers.state() {
            if provider.namespace().as_deref() == Some(namespace.as_str())
                && secret.is_none_or(|name| provider::references_secret(&provider.spec, name))
            {
                let _ = trigger.unbounded_send(ObjectRef::from_obj(provider.as_ref()));
            }
        }
    };
    let mut events = watcher(api, watcher::Config::default())
        .default_backoff()
        .boxed();
    while let Some(event) = events.next().await {
        let secret = match event {
            Ok(
                watcher::Event::Apply(secret)
                | watcher::Event::Delete(secret)
                | watcher::Event::InitApply(secret),
            ) => Some(secret),
            Ok(watcher::Event::Init | watcher::Event::InitDone) => None,
            Err(error) => {
                let forbidden = watch_code(&error) == Some(403);
                eprintln!(
                    "watching Secrets in namespace {namespace} failed: {}",
                    watch_failure(&error)
                );
                // Let the namespace's providers report the change.
                if namespaces.set_secrets_forbidden(&namespace, forbidden) {
                    nudge(None);
                }
                continue;
            }
        };
        if namespaces.set_secrets_forbidden(&namespace, false) {
            nudge(None);
        }
        if let Some(secret) = secret {
            nudge(Some(&secret.name_any()));
        }
    }
}

/// Serves `/readyz`. A replica is ready while it waits for the Lease, and
/// the leader is ready unless it lacks permissions or can't reach the
/// gateway. Problems in one namespace's resources show in their status.
async fn serve_health(
    listener: tokio::net::TcpListener,
    namespaces: Arc<Namespaces>,
    leading: Arc<AtomicBool>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let problems = if leading.load(Ordering::Relaxed) {
            namespaces.health_problems()
        } else {
            Vec::new()
        };
        tokio::spawn(async move {
            let mut request = [0_u8; 1024];
            let _ = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut request)).await;
            let (status, body) = if problems.is_empty() {
                ("200 OK", "ok\n".to_owned())
            } else {
                ("503 Service Unavailable", problems.join("\n") + "\n")
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if args.print_crd {
        print!("{}", crd_manifest()?);
        return Ok(());
    }
    let gateway_url = args.gateway.ok_or("--gateway is required")?;
    if gateway_url.trim().is_empty() {
        return Err("--gateway must be nonempty".into());
    }
    let files = CredentialFiles {
        token: args.token_file,
        ca: args.tls_ca,
        cert: args.tls_cert,
        key: args.tls_key,
    };
    let credentials = files.read()?;
    let gateway = Arc::new(RpcGateway {
        client: std::sync::RwLock::new(connect(&gateway_url, &credentials).await?),
    });
    if args.credential_reload_seconds > 0 {
        tokio::spawn(reload_credentials(
            Arc::clone(&gateway),
            gateway_url.clone(),
            files,
            credentials,
            Duration::from_secs(args.credential_reload_seconds),
        ));
    }
    let client = Client::try_default().await?;
    let namespaces = Arc::new(Namespaces::default());
    let leading = Arc::new(AtomicBool::new(false));
    if args.health_port != 0 {
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", args.health_port)).await?;
        tokio::spawn(serve_health(
            listener,
            Arc::clone(&namespaces),
            Arc::clone(&leading),
        ));
    }
    let election = match args.leader_election_lease {
        Some(name) => {
            let identity = args
                .leader_election_identity
                .or_else(|| std::env::var("HOSTNAME").ok())
                .filter(|identity| !identity.trim().is_empty())
                .ok_or("--leader-election-identity is required")?;
            let lease_duration = Duration::from_secs(args.lease_duration_seconds);
            let lease_namespace = args
                .leader_election_namespace
                .filter(|namespace| !namespace.trim().is_empty())
                .ok_or("--leader-election-namespace is required")?;
            let leases: Api<Lease> = Api::namespaced(client.clone(), &lease_namespace);
            let election = Election {
                name,
                identity,
                lease_duration,
                retry_period: lease_duration / 3,
            };
            eprintln!(
                "leader election: waiting for Lease {} as {}",
                election.name, election.identity
            );
            election.acquire(&leases).await;
            eprintln!("leader election: acquired Lease {}", election.name);
            Some((election, leases))
        }
        None => None,
    };
    // The resources are watched in every namespace; each reconcile checks
    // that its namespace opted in. Secrets are watched only in opted-in
    // namespaces, where a RoleBinding grants them.
    let (trigger, status_changes) = futures::channel::mpsc::unbounded();
    let watches = Arc::new(StatusWatches {
        gateway: gateway.clone(),
        open: std::sync::Mutex::default(),
        trigger,
    });
    let provider_controller = Controller::new(
        Api::<OpenShellProvider>::all(client.clone()),
        watcher::Config::default(),
    );
    let sandbox_controller = Controller::new(
        Api::<OpenShellSandbox>::all(client.clone()),
        watcher::Config::default(),
    );
    let template_controller = Controller::new(
        Api::<OpenShellSandboxTemplate>::all(client.clone()),
        watcher::Config::default(),
    );
    let (secret_trigger, secret_changes) = futures::channel::mpsc::unbounded();
    let (sandbox_trigger, sandbox_namespace_changes) = futures::channel::mpsc::unbounded();
    let (template_trigger, template_namespace_changes) = futures::channel::mpsc::unbounded();
    let (rollout_trigger, rollout_changes) = futures::channel::mpsc::unbounded();
    let sync = Arc::new(NamespaceSync {
        client: client.clone(),
        gateway: gateway.clone(),
        namespaces: Arc::clone(&namespaces),
        providers: provider_controller.store(),
        trigger: secret_trigger,
        sandboxes: sandbox_controller.store(),
        sandbox_trigger,
        templates: template_controller.store(),
        template_trigger,
        secret_watches: std::sync::Mutex::default(),
        selector: match args.namespace_selector.as_deref().map(str::trim) {
            Some(extra) if !extra.is_empty() => format!("{WORKSPACE_LABEL},{extra}"),
            _ => WORKSPACE_LABEL.to_owned(),
        },
    });
    sync.sync_once().await;
    let (secret_reads, secret_read_events) = futures::channel::mpsc::unbounded();
    tokio::spawn(Arc::clone(&sync).run(
        Duration::from_secs(args.namespace_resync_seconds),
        secret_read_events,
    ));
    leading.store(true, Ordering::Relaxed);
    let context = Arc::new(Context {
        client: client.clone(),
        namespaces,
        secrets: Arc::new(KubeSecretSource {
            client: client.clone(),
            namespaces: Arc::clone(&sync.namespaces),
            reads: secret_reads,
        }),
        gateway: gateway.clone(),
        template_gateway: gateway.clone(),
        provider_gateway: gateway,
        gateway_url,
        report_gateway_phase: args.report_gateway_phase,
        settled_observation: i64::try_from(args.settled_observation_seconds)?,
        watches: Some(watches),
        rollouts: Some(rollout_trigger),
    });
    let config = controller::Config::default().concurrency(args.max_concurrent_reconciles);
    let sandboxes = sandbox_controller
        .reconcile_on(status_changes)
        .reconcile_on(sandbox_namespace_changes)
        .with_config(config.clone())
        .shutdown_on_signal()
        .run(reconcile, error_policy, Arc::clone(&context))
        .for_each(|result| report("sandboxes", result));
    let templates = template_controller
        .reconcile_on(template_namespace_changes)
        .reconcile_on(rollout_changes)
        .with_config(config.clone())
        .shutdown_on_signal()
        .run(reconcile_template, error_policy, Arc::clone(&context))
        .for_each(|result| report("templates", result));
    // A Secret change reconciles every provider that references the Secret,
    // and a namespace change every provider in the namespace.
    let providers = provider_controller
        .reconcile_on(secret_changes)
        .with_config(config)
        .shutdown_on_signal()
        .run(reconcile_provider, error_policy, context)
        .for_each(|result| report("providers", result));
    let controllers = async {
        futures::join!(sandboxes, templates, providers);
    };
    match &election {
        Some((election, leases)) => {
            tokio::select! {
                () = controllers => election.release(leases).await,
                LeaseLost = election.hold(leases) => {
                    // Exit at once: the controllers must stop before another
                    // replica can take the Lease.
                    eprintln!("leader election: lost Lease {}; exiting", election.name);
                    std::process::exit(1);
                }
            }
        }
        None => controllers.await,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, sync::Mutex as SyncMutex};

    use http_body_util::{BodyExt, Full};
    use openshell_sandbox_controller::{
        SandboxSpec, TemplateRef,
        template::{TemplateSpec, TemplateStatus},
    };
    use serde::Serialize;
    use tower::service_fn;

    use super::*;

    type SharedObject = Arc<SyncMutex<OpenShellSandbox>>;
    type SharedTemplate = Arc<SyncMutex<Option<OpenShellSandboxTemplate>>>;
    type CallLog = Arc<SyncMutex<Vec<&'static str>>>;

    struct MockGateway {
        object: SharedObject,
        calls: CallLog,
        published: Arc<SyncMutex<Vec<Revision>>>,
    }

    #[async_trait]
    impl TemplateGateway for MockGateway {
        async fn publish(&self, revision: &Revision) -> Result<(), GatewayError> {
            self.calls.lock().unwrap().push("publish");
            self.published.lock().unwrap().push(revision.clone());
            Ok(())
        }

        async fn remove_all(&self, _: &str, _: &str) -> Result<(), GatewayError> {
            self.calls.lock().unwrap().push("remove");
            Ok(())
        }
    }

    #[async_trait]
    impl ProviderGateway for MockGateway {
        async fn apply(&self, _: &Desired) -> Result<(), GatewayError> {
            self.calls.lock().unwrap().push("apply");
            Ok(())
        }

        async fn remove(&self, _: &str, _: &str, _: &str) -> Result<(), GatewayError> {
            self.calls.lock().unwrap().push("remove");
            Ok(())
        }
    }

    struct NoSecrets;

    #[async_trait]
    impl SecretReader for NoSecrets {
        async fn read(&self, _: &str) -> Result<Option<SecretData>, SecretsError> {
            Ok(None)
        }
    }

    impl SecretSource for NoSecrets {
        fn reader(&self, _: &str) -> Box<dyn SecretReader> {
            Box::new(Self)
        }
    }

    #[async_trait]
    impl Gateway for MockGateway {
        async fn create(&self, binding: &Binding) -> Result<RemoteSandbox, GatewayError> {
            let object = self.object.lock().unwrap();
            assert!(object.finalizers().iter().any(|f| f == FINALIZER));
            let status = object.status.as_ref().unwrap();
            assert!(status.journal.create_attempts > 0);
            assert_eq!(status.journal.binding, *binding);
            self.calls.lock().unwrap().push("create");
            Ok(RemoteSandbox {
                id: "receipt".into(),
                name: binding.sandbox_name.clone(),
                phase: "Ready".into(),
                ..RemoteSandbox::default()
            })
        }

        async fn get(&self, _: &Binding) -> Result<Option<RemoteSandbox>, GatewayError> {
            self.calls.lock().unwrap().push("get");
            Ok(None)
        }

        async fn delete(&self, _: &Binding, _: &str) -> Result<(), GatewayError> {
            // The record is absent, so an allow-missing delete succeeds.
            self.calls.lock().unwrap().push("delete");
            Ok(())
        }
    }

    struct Fixture {
        context: Arc<Context>,
        object: SharedObject,
        template: SharedTemplate,
        calls: CallLog,
        published: Arc<SyncMutex<Vec<Revision>>>,
    }

    fn json_response(status: u16, body: &serde_json::Value) -> http::Response<Full<bytes::Bytes>> {
        http::Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(serde_json::to_vec(body).unwrap().into()))
            .unwrap()
    }

    fn not_found() -> http::Response<Full<bytes::Bytes>> {
        json_response(
            404,
            &json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "NotFound", "code": 404}),
        )
    }

    /// Apply a guarded merge patch the way the API server would, bumping the
    /// resource version.
    fn apply_patch<K: kube::Resource + Serialize + serde::de::DeserializeOwned>(
        object: &mut K,
        endpoint: &str,
        patch: &serde_json::Value,
        calls: &CallLog,
    ) -> serde_json::Value {
        assert_eq!(
            patch["metadata"]["resourceVersion"],
            object.meta().resource_version.clone().unwrap()
        );
        assert_eq!(patch["metadata"]["uid"], object.meta().uid.clone().unwrap());
        let mut value = serde_json::to_value(&*object).unwrap();
        if endpoint.ends_with("/status") {
            calls.lock().unwrap().push("status");
            value["status"] = patch["status"].clone();
        } else {
            calls.lock().unwrap().push("finalizers");
            value["metadata"]["finalizers"] = patch["metadata"]["finalizers"].clone();
        }
        *object = serde_json::from_value(value).unwrap();
        let rv: u64 = object
            .meta()
            .resource_version
            .as_ref()
            .unwrap()
            .parse()
            .unwrap();
        object.meta_mut().resource_version = Some((rv + 1).to_string());
        serde_json::to_value(&*object).unwrap()
    }

    fn fixture() -> (Arc<Context>, SharedObject, CallLog) {
        let fixture = fixture_with_template(None);
        (fixture.context, fixture.object, fixture.calls)
    }

    fn fixture_with_template(template: Option<OpenShellSandboxTemplate>) -> Fixture {
        let mut object = OpenShellSandbox::new(
            "agent",
            SandboxSpec {
                template_ref: Some(TemplateRef {
                    name: "agent-v1".into(),
                    namespace: None,
                }),
                inputs: SandboxInputs::default(),
                stopped: false,
                min_ready_seconds: None,
            },
        );
        object.metadata.uid = Some("fd229996-bc63-413e-9dc0-cc5f05abe5bd".into());
        object.metadata.namespace = Some("agents".into());
        object.metadata.resource_version = Some("1".into());
        object.metadata.generation = Some(1);
        object.metadata.finalizers = Some(vec!["other.example/finalizer".into()]);
        let object = Arc::new(SyncMutex::new(object));
        let template = Arc::new(SyncMutex::new(template));
        let calls = Arc::new(SyncMutex::new(Vec::new()));
        let published = Arc::new(SyncMutex::new(Vec::new()));
        let server_object = Arc::clone(&object);
        let server_template = Arc::clone(&template);
        let server_calls = Arc::clone(&calls);
        let service = service_fn(move |request: http::Request<kube::client::Body>| {
            let object = Arc::clone(&server_object);
            let template = Arc::clone(&server_template);
            let calls = Arc::clone(&server_calls);
            async move {
                let method = request.method().clone();
                let endpoint = request.uri().path().to_owned();
                let is_template = endpoint.contains("/openshellsandboxtemplates/");
                if method == http::Method::GET && endpoint.ends_with("/openshellsandboxes") {
                    let sandbox = serde_json::to_value(&*object.lock().unwrap()).unwrap();
                    return Ok(json_response(
                        200,
                        &json!({
                            "apiVersion": "openshell.ai/v1alpha1",
                            "kind": "OpenShellSandboxList",
                            "metadata": {"resourceVersion": "1"},
                            "items": [sandbox]
                        }),
                    ));
                }
                if method == http::Method::GET {
                    assert!(is_template, "only templates are read: {endpoint}");
                    let template = template.lock().unwrap();
                    return Ok::<_, Infallible>(template.as_ref().map_or_else(not_found, |t| {
                        json_response(200, &serde_json::to_value(t).unwrap())
                    }));
                }
                assert_eq!(method, http::Method::PATCH);
                let bytes = request.into_body().collect().await.unwrap().to_bytes();
                let patch: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let body = if is_template {
                    let mut template = template.lock().unwrap();
                    apply_patch(template.as_mut().unwrap(), &endpoint, &patch, &calls)
                } else {
                    apply_patch(&mut *object.lock().unwrap(), &endpoint, &patch, &calls)
                };
                Ok(json_response(200, &body))
            }
        });
        let client = Client::new(service, "agents");
        let gateway = Arc::new(MockGateway {
            object: Arc::clone(&object),
            calls: Arc::clone(&calls),
            published: Arc::clone(&published),
        });
        let context = Arc::new(Context {
            client,
            namespaces: Arc::new(Namespaces::with(std::collections::BTreeMap::from([(
                "agents".to_owned(),
                Enabled {
                    workspace: "default".into(),
                    problem: None,
                },
            )]))),
            secrets: Arc::new(NoSecrets),
            gateway: gateway.clone(),
            template_gateway: gateway.clone(),
            provider_gateway: gateway,
            gateway_url: "http://gateway:8080".into(),
            report_gateway_phase: true,
            settled_observation: SETTLED_OBSERVATION_SECONDS,
            watches: None,
            rollouts: None,
        });
        Fixture {
            context,
            object,
            template,
            calls,
            published,
        }
    }

    fn declared_template(status: Option<TemplateStatus>) -> OpenShellSandboxTemplate {
        let mut template = OpenShellSandboxTemplate::new(
            "agent-v1",
            TemplateSpec {
                image: "registry.example.com/agent@sha256:9f2c".into(),
                environment: std::collections::BTreeMap::new(),
                resources: None,
            },
        );
        template.metadata.uid = Some("0b5e8f2a-3c1d-4e6f-8a9b-1c2d3e4f5a6b".into());
        template.metadata.namespace = Some("agents".into());
        template.metadata.resource_version = Some("1".into());
        template.metadata.generation = Some(2);
        template.status = status;
        template
    }

    #[tokio::test]
    async fn acknowledged_finalizer_and_durable_intent_precede_create() {
        let (context, object, calls) = fixture();
        let first = object.lock().unwrap().clone();
        reconcile(Arc::new(first), Arc::clone(&context))
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["finalizers"]);
        let second = object.lock().unwrap().clone();
        reconcile(Arc::new(second), context).await.unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["finalizers", "status", "status", "create", "status"]
        );
        assert_eq!(
            object
                .lock()
                .unwrap()
                .status
                .as_ref()
                .unwrap()
                .sandbox_id
                .as_deref(),
            Some("receipt")
        );
    }

    #[tokio::test]
    async fn a_namespace_that_has_not_opted_in_is_left_alone() {
        let (context, object, calls) = fixture();
        context
            .namespaces
            .replace(std::collections::BTreeMap::new());
        let current = object.lock().unwrap().clone();
        reconcile(Arc::new(current), context).await.unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_workspace_conflict_holds_the_sandbox_before_submission() {
        let (context, object, calls) = fixture();
        let conflicted = |problem| {
            std::collections::BTreeMap::from([(
                "agents".to_owned(),
                Enabled {
                    workspace: "default".into(),
                    problem,
                },
            )])
        };
        context
            .namespaces
            .replace(conflicted(Some(Problem::WorkspaceConflict)));
        let first = object.lock().unwrap().clone();
        reconcile(Arc::new(first), Arc::clone(&context))
            .await
            .unwrap();
        let second = object.lock().unwrap().clone();
        reconcile(Arc::new(second), Arc::clone(&context))
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["finalizers", "status"]);
        let reason = |object: &SharedObject| {
            object
                .lock()
                .unwrap()
                .status
                .as_ref()
                .unwrap()
                .reason
                .clone()
        };
        assert_eq!(reason(&object), "WorkspaceConflict");

        // Once the conflict is resolved, the sandbox is created.
        context.namespaces.replace(conflicted(None));
        let third = object.lock().unwrap().clone();
        reconcile(Arc::new(third), Arc::clone(&context))
            .await
            .unwrap();
        assert!(calls.lock().unwrap().contains(&"create"));

        // A submitted sandbox reports that its namespace lost the label.
        context
            .namespaces
            .replace(std::collections::BTreeMap::new());
        let fourth = object.lock().unwrap().clone();
        reconcile(Arc::new(fourth), context).await.unwrap();
        assert_eq!(reason(&object), "NamespaceNotEnabled");
        assert_eq!(
            object.lock().unwrap().status.as_ref().unwrap().phase,
            "Blocked"
        );
    }

    #[tokio::test]
    async fn deleting_before_submission_preserves_other_finalizers_without_gateway_call() {
        let (context, object, calls) = fixture();
        {
            let mut object = object.lock().unwrap();
            object
                .metadata
                .finalizers
                .as_mut()
                .unwrap()
                .push(FINALIZER.into());
            object.metadata.deletion_timestamp =
                Some(serde_json::from_value(json!("2026-11-11T00:00:00Z")).unwrap());
        }
        let snapshot = object.lock().unwrap().clone();
        reconcile(Arc::new(snapshot), context).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["status", "finalizers"]);
        assert_eq!(
            object.lock().unwrap().finalizers(),
            &["other.example/finalizer".to_owned()]
        );
    }

    #[tokio::test]
    async fn deletion_generation_bump_does_not_block_accepted_sandbox_cleanup() {
        let (context, object, calls) = fixture();
        let first = object.lock().unwrap().clone();
        reconcile(Arc::new(first), Arc::clone(&context))
            .await
            .unwrap();
        let second = object.lock().unwrap().clone();
        reconcile(Arc::new(second), Arc::clone(&context))
            .await
            .unwrap();
        {
            let mut object = object.lock().unwrap();
            object.metadata.generation = Some(2);
            object.metadata.deletion_timestamp =
                Some(serde_json::from_value(json!("2026-11-11T00:00:00Z")).unwrap());
        }
        calls.lock().unwrap().clear();
        let deleting = object.lock().unwrap().clone();
        reconcile(Arc::new(deleting), Arc::clone(&context))
            .await
            .unwrap();
        // A missing record isn't proof of deletion until the gateway accepts one.
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["status", "get", "status", "delete", "status"]
        );
        assert!(
            object
                .lock()
                .unwrap()
                .finalizers()
                .iter()
                .any(|f| f == FINALIZER)
        );
        calls.lock().unwrap().clear();
        let accepted = object.lock().unwrap().clone();
        reconcile(Arc::new(accepted), context).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["get", "finalizers"]);
        let object = object.lock().unwrap();
        assert_eq!(object.status.as_ref().unwrap().observed_generation, 2);
        assert!(!object.finalizers().iter().any(|f| f == FINALIZER));
        assert_eq!(object.finalizers(), &["other.example/finalizer".to_owned()]);
    }

    #[tokio::test]
    async fn identical_status_does_not_write_to_kubernetes() {
        let (context, object, calls) = fixture();
        let binding = Binding::new(
            &object.lock().unwrap().uid().unwrap(),
            "agent",
            "agents",
            "http://gateway:8080",
            "default",
            "agent-v1",
            1,
        )
        .unwrap();
        let mut status = SandboxStatus::new(binding, 1);
        sync_conditions(&mut status, 1);
        object.lock().unwrap().status = Some(status.clone());
        let store = KubePersistence {
            api: context.api("agents"),
            object: Mutex::new(object.lock().unwrap().clone()),
            now: 2,
            report_gateway_phase: true,
            rollouts: None,
        };
        store.save(&status).await.unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn create_inputs_map_to_the_sandbox_spec() {
        let inputs = SandboxInputs {
            workload: Some(TemplateSpec {
                image: "registry.example.com/agent:1".into(),
                environment: [("MODE".to_owned(), "prod".to_owned())].into(),
                resources: Some(openshell_sandbox_controller::template::TemplateResources {
                    cpu: "2".into(),
                    memory: String::new(),
                }),
            }),
            providers: vec!["nvidia".into()],
            command: vec!["python".into(), "/app/agent.py".into()],
            restart_policy: Some(RestartPolicy::OnFailure),
            service_exposures: vec![openshell_sandbox_controller::ServiceExposure {
                service: "web".into(),
                target_port: 8080,
                authorization: Some(ServiceAuthorization::BearerPassthrough),
            }],
            policy: Some(json!({
                "version": 1,
                "network_policies": {
                    "github_api": {
                        "name": "github-api-readonly",
                        "endpoints": [{"host": "api.github.com", "port": 443}],
                        "binaries": [{"path": "/usr/bin/curl"}]
                    }
                }
            })),
        };
        let binding = Binding::new(
            "fd229996-bc63-413e-9dc0-cc5f05abe5bd",
            "agent",
            "agents",
            "http://gateway:8080",
            "default",
            "",
            1,
        )
        .unwrap()
        .with_inputs(inputs);
        let request = create_request(&binding);
        let spec = request.spec.unwrap();
        let template = spec.template.unwrap();
        assert_eq!(template.image, "registry.example.com/agent:1");
        assert_eq!(
            template.environment.get("MODE").map(String::as_str),
            Some("prod")
        );
        let limits = &template.resources.unwrap().fields["limits"];
        let Some(prost_types::value::Kind::StructValue(limits)) = &limits.kind else {
            panic!("limits must be a struct");
        };
        assert_eq!(limits.fields.len(), 1, "an empty quantity is omitted");
        assert_eq!(spec.providers, ["nvidia"]);
        assert_eq!(spec.command, ["python", "/app/agent.py"]);
        assert_eq!(
            spec.restart_policy,
            i32::from(proto::SandboxRestartPolicy::OnFailure)
        );
        assert_eq!(request.workload_template, "");
        assert_eq!(request.service_exposures.len(), 1);
        assert_eq!(request.service_exposures[0].target_port, 8080);
        assert_eq!(
            request.service_exposures[0].authorization_mode,
            i32::from(proto::ServiceAuthorizationMode::BearerPassthrough)
        );
        let policy = spec.policy.expect("the policy is sent");
        assert_eq!(policy.version, 1);
        assert!(policy.network_policies.contains_key("github_api"));
    }

    #[test]
    fn provider_message_owns_the_provider_and_clears_removed_keys() {
        let desired = Desired {
            workspace: "default".into(),
            name: "nvidia".into(),
            source_uid: "0b5e8f2a-3c1d-4e6f-8a9b-1c2d3e4f5a6b".into(),
            type_: "nvidia".into(),
            global_profile: false,
            credentials: [("NVIDIA_API_KEY".to_owned(), "value".to_owned())].into(),
            config: [("region".to_owned(), "us".to_owned())].into(),
            removed_credentials: vec!["OLD_KEY".into()],
            removed_config: vec!["old".into()],
            refresh: Vec::new(),
            retired_refresh: Vec::new(),
        };
        let provider = provider_message(&desired);
        let metadata = provider.metadata.unwrap();
        assert_eq!(metadata.name, "nvidia");
        assert_eq!(
            metadata.labels.get(SOURCE_UID_LABEL).map(String::as_str),
            Some("0b5e8f2a-3c1d-4e6f-8a9b-1c2d3e4f5a6b")
        );
        assert_eq!(provider.r#type, "nvidia");
        assert_eq!(
            provider.profile_workspace, "default",
            "a workspace profile by default"
        );
        assert_eq!(provider.credentials["NVIDIA_API_KEY"], "value");
        assert_eq!(provider.credentials["OLD_KEY"], "", "empty deletes the key");
        assert_eq!(provider.config["region"], "us");
        assert_eq!(provider.config["old"], "");
        assert_eq!(
            refresh_strategy(RefreshStrategy::OAuth2ClientCredentials),
            proto::ProviderCredentialRefreshStrategy::Oauth2ClientCredentials
        );
    }

    #[test]
    fn only_the_gateway_provider_message_counts_as_a_missing_provider() {
        let missing = tonic::Status::failed_precondition("provider 'nvidia' not found");
        assert!(missing_provider(&missing));
        let other = tonic::Status::failed_precondition("sandbox updates are not enabled");
        assert!(!missing_provider(&other));
        let wrong_code = tonic::Status::not_found("provider 'nvidia' not found");
        assert!(!missing_provider(&wrong_code));
    }

    #[test]
    fn template_submission_includes_explicit_governance_envelope() {
        let binding = Binding::new(
            "fd229996-bc63-413e-9dc0-cc5f05abe5bd",
            "agent",
            "agents",
            "http://gateway:8080",
            "default",
            "agent-v1",
            1,
        )
        .unwrap();
        let request = create_request(&binding);
        assert_eq!(request.spec, Some(proto::SandboxSpec::default()));
        assert_eq!(request.workload_template, "agent-v1");
        assert_eq!(
            request
                .annotations
                .get("kubernetes.openshell.ai/name")
                .map(String::as_str),
            Some("agent")
        );
        assert_eq!(
            request
                .annotations
                .get("kubernetes.openshell.ai/namespace")
                .map(String::as_str),
            Some("agents")
        );
        assert_eq!(
            request.workspace_scope,
            Some(proto::workspace_selector("default"))
        );
    }

    #[tokio::test]
    async fn sandbox_pins_the_published_revision_of_a_declared_template() {
        let mut ready = TemplateStatus {
            current_revision: Some("agent-v1-r2".into()),
            ..Default::default()
        };
        ready.report(2, "Ready", "Published", 1);
        let fixture = fixture_with_template(Some(declared_template(Some(ready))));
        for _ in 0..2 {
            let snapshot = fixture.object.lock().unwrap().clone();
            reconcile(Arc::new(snapshot), Arc::clone(&fixture.context))
                .await
                .unwrap();
        }
        let object = fixture.object.lock().unwrap();
        let status = object.status.as_ref().unwrap();
        assert_eq!(status.journal.binding.workload_template, "agent-v1-r2");
        assert_eq!(status.template_revision.as_deref(), Some("agent-v1-r2"));
        assert_eq!(
            create_request(&status.journal.binding).workload_template,
            "agent-v1-r2"
        );
    }

    #[tokio::test]
    async fn sandbox_waits_for_an_unpublished_template_without_writing_status() {
        let fixture = fixture_with_template(Some(declared_template(None)));
        for _ in 0..2 {
            let snapshot = fixture.object.lock().unwrap().clone();
            reconcile(Arc::new(snapshot), Arc::clone(&fixture.context))
                .await
                .unwrap();
        }
        assert_eq!(*fixture.calls.lock().unwrap(), vec!["finalizers"]);
        assert!(fixture.object.lock().unwrap().status.is_none());
    }

    #[tokio::test]
    async fn template_generation_is_published_as_a_labeled_revision() {
        let fixture = fixture_with_template(Some(declared_template(None)));
        for _ in 0..2 {
            let snapshot = fixture.template.lock().unwrap().clone().unwrap();
            reconcile_template(Arc::new(snapshot), Arc::clone(&fixture.context))
                .await
                .unwrap();
        }
        assert_eq!(
            *fixture.calls.lock().unwrap(),
            vec!["finalizers", "publish", "status"]
        );
        let revision = fixture.published.lock().unwrap()[0].clone();
        assert_eq!(revision.name, "agent-v1-r2");
        assert_eq!(revision.family, "agent-v1");
        let request = template_request(&revision);
        let labels = &request.template.unwrap().metadata.unwrap().labels;
        assert_eq!(
            labels.get(FAMILY_LABEL).map(String::as_str),
            Some("agent-v1")
        );
        assert_eq!(labels.get(GENERATION_LABEL).map(String::as_str), Some("2"));
        let template = fixture.template.lock().unwrap().clone().unwrap();
        let status = template.status.unwrap();
        assert_eq!(status.ready_revision(2), Some("agent-v1-r2"));

        // A published generation needs no further gateway calls.
        fixture.calls.lock().unwrap().clear();
        let snapshot = fixture.template.lock().unwrap().clone().unwrap();
        reconcile_template(Arc::new(snapshot), Arc::clone(&fixture.context))
            .await
            .unwrap();
        assert!(fixture.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn runtime_phase_is_omitted_when_reporting_is_off() {
        let (context, object, _) = fixture();
        let binding = Binding::new(
            &object.lock().unwrap().uid().unwrap(),
            "agent",
            "agents",
            "http://gateway:8080",
            "default",
            "agent-v1",
            1,
        )
        .unwrap();
        let mut status = SandboxStatus::new(binding, 1);
        status.gateway_phase = Some("Suspended".into());
        let store = KubePersistence {
            api: context.api("agents"),
            object: Mutex::new(object.lock().unwrap().clone()),
            now: 2,
            report_gateway_phase: false,
            rollouts: None,
        };
        store.save(&status).await.unwrap();
        let saved = object.lock().unwrap().status.clone().unwrap();
        assert_eq!(saved.gateway_phase, None);
    }
}
