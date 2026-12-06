// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use openshell_sandbox_controller::{
    Applied, Binding, ConditionStatus, Gateway, GatewayError, Missing, Outcome, Persistence,
    PersistenceError, RemoteSandbox, SandboxInputs, SandboxSpec, SandboxStatus, TemplateRef,
    Update, advance, availability, crd, pending_updates, sync_conditions, template::rollout,
};

const NOW: i64 = 10_000;
const MIN_READY: i64 = 30;

struct Store {
    durable: Mutex<SandboxStatus>,
    fail: bool,
}

#[async_trait]
impl Persistence for Store {
    async fn save(&self, status: &SandboxStatus) -> Result<(), PersistenceError> {
        if self.fail {
            return Err(PersistenceError);
        }
        *self.durable.lock().unwrap() = status.clone();
        Ok(())
    }
}

struct MockGateway<'a> {
    store: &'a Store,
    create_results: Mutex<VecDeque<Result<RemoteSandbox, GatewayError>>>,
    current: Mutex<Option<RemoteSandbox>>,
    creates: Mutex<Vec<String>>,
    deletes: Mutex<Vec<String>>,
    delete_error: bool,
    delete_collision: bool,
}

#[async_trait]
impl Gateway for MockGateway<'_> {
    async fn create(&self, binding: &Binding) -> Result<RemoteSandbox, GatewayError> {
        let durable = self.store.durable.lock().unwrap();
        assert!(
            durable.journal.create_attempts > 0,
            "intent must precede RPC"
        );
        assert_eq!(&durable.journal.binding, binding);
        self.creates
            .lock()
            .unwrap()
            .push(binding.create_request_id.clone());
        self.create_results.lock().unwrap().pop_front().unwrap()
    }

    async fn get(&self, _: &Binding) -> Result<Option<RemoteSandbox>, GatewayError> {
        Ok(self.current.lock().unwrap().clone())
    }

    async fn delete(&self, binding: &Binding, sandbox_id: &str) -> Result<(), GatewayError> {
        let durable = self.store.durable.lock().unwrap();
        assert_eq!(
            durable.sandbox_id.as_deref(),
            Some(sandbox_id),
            "delete must name the recorded sandbox"
        );
        assert!(durable.journal.delete_attempts > 0);
        self.deletes
            .lock()
            .unwrap()
            .push(binding.delete_request_id.clone());
        if self.delete_collision {
            Err(GatewayError::Collision)
        } else if self.delete_error {
            Err(GatewayError::Uncertain)
        } else {
            Ok(())
        }
    }
}

fn initial() -> SandboxStatus {
    SandboxStatus::new(
        Binding::new(
            "fd229996-bc63-413e-9dc0-cc5f05abe5bd",
            "agent",
            "agents",
            "http://gateway:8080",
            "default",
            "agent-v1",
            NOW,
        )
        .unwrap(),
        1,
    )
}

fn remote(status: &SandboxStatus, phase: &str) -> RemoteSandbox {
    RemoteSandbox {
        id: "gateway-id".into(),
        name: status.journal.binding.sandbox_name.clone(),
        phase: phase.into(),
        ..RemoteSandbox::default()
    }
}

fn mock(store: &Store) -> MockGateway<'_> {
    MockGateway {
        store,
        create_results: Mutex::default(),
        current: Mutex::default(),
        creates: Mutex::default(),
        deletes: Mutex::default(),
        delete_error: false,
        delete_collision: false,
    }
}

#[tokio::test]
async fn lost_create_response_restarts_from_durable_intent_and_replays() {
    let mut status = initial();
    let accepted = remote(&status, "Ready");
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .extend([Err(GatewayError::Uncertain), Ok(accepted.clone())]);
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(status.reason, "CreateUncertain");
    // Discard all volatile controller state, as on restart.
    let mut restarted = store.durable.lock().unwrap().clone();
    advance(&mut restarted, false, NOW + 30, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(restarted.sandbox_id.as_deref(), Some("gateway-id"));
    {
        let ids = gateway.creates.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }
    *gateway.current.lock().unwrap() = Some(accepted);
    advance(&mut restarted, false, NOW + 60, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(restarted.phase, "Ready");
}

#[tokio::test]
async fn failed_durable_intent_prevents_submission() {
    let mut status = initial();
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: true,
    };
    let gateway = mock(&store);
    assert!(
        advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
            .await
            .is_err()
    );
    assert!(gateway.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn delete_during_ambiguous_create_recovers_receipt_then_waits_for_absence() {
    let mut status = initial();
    let accepted = remote(&status, "Ready");
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .extend([Err(GatewayError::Uncertain), Ok(accepted.clone())]);
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(
        advance(&mut status, true, NOW + 30, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
    *gateway.current.lock().unwrap() = Some(accepted);
    advance(&mut status, true, NOW + 60, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert!(status.journal.delete_accepted);
    assert_eq!(gateway.deletes.lock().unwrap().len(), 1);
    // Successful DeleteSandbox admission is not proof cleanup has completed.
    assert_eq!(
        advance(&mut status, true, NOW + 90, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
    *gateway.current.lock().unwrap() = None;
    assert_eq!(
        advance(&mut status, true, NOW + 120, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Finalize
    );
}

#[tokio::test]
async fn delete_that_finds_a_different_sandbox_blocks_without_finalizing() {
    let mut status = initial();
    let accepted = remote(&status, "Ready");
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let mut gateway = mock(&store);
    gateway.delete_collision = true;
    gateway
        .create_results
        .lock()
        .unwrap()
        .push_back(Ok(accepted.clone()));
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    *gateway.current.lock().unwrap() = Some(accepted);
    assert_eq!(
        advance(&mut status, true, NOW + 30, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
    assert_eq!(status.reason, "IdentityMismatch");
    assert!(!status.journal.delete_accepted);
}

#[tokio::test]
async fn collisions_and_replaced_ids_are_never_adopted_or_deleted() {
    let mut status = initial();
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .push_back(Err(GatewayError::Collision));
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(status.reason, "NameCollision");
    assert!(!store.durable.lock().unwrap().journal.create_may_exist);
    // A first-attempt collision proves no record of ours exists, so deletion
    // completes without adopting or deleting the colliding record.
    assert_eq!(
        advance(&mut status, true, NOW + 30, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Finalize
    );
    assert!(status.sandbox_id.is_none());
    status.sandbox_id = Some("original".into());
    *gateway.current.lock().unwrap() = Some(remote(&status, "Ready"));
    advance(&mut status, true, NOW + 60, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(status.reason, "IdentityMismatch");
    assert!(gateway.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn accepted_stopped_or_missing_sandbox_is_not_recreated() {
    let mut status = initial();
    status.sandbox_id = Some("gateway-id".into());
    status.journal.create_attempts = 1;
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    *gateway.current.lock().unwrap() = Some(remote(&status, "Stopped"));
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(status.gateway_phase.as_deref(), Some("Stopped"));
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Ready", "Provisioned")
    );
    *gateway.current.lock().unwrap() = None;
    advance(&mut status, false, NOW + 30, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(status.reason, "AcceptedSandboxMissing");
    assert!(gateway.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn expired_ambiguous_create_and_delete_fail_closed() {
    let mut status = initial();
    status.journal.create_attempts = 1;
    status.journal.create_may_exist = true;
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    let expired = NOW + 24 * 60 * 60;
    assert_eq!(
        advance(&mut status, true, expired, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
    assert_eq!(status.reason, "CreateReplayExhausted");
    assert!(gateway.creates.lock().unwrap().is_empty());
    status.sandbox_id = Some("gateway-id".into());
    status.journal.delete_started_at = Some(NOW);
    status.journal.delete_attempts = 1;
    *gateway.current.lock().unwrap() = Some(remote(&status, "Ready"));
    advance(&mut status, true, expired, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(status.reason, "DeleteReplayExhausted");
    assert!(gateway.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn lost_delete_response_replays_same_request_and_never_early_finalizes() {
    let mut status = initial();
    status.sandbox_id = Some("gateway-id".into());
    status.journal.create_attempts = 1;
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let mut gateway = mock(&store);
    gateway.delete_error = true;
    *gateway.current.lock().unwrap() = Some(remote(&status, "Ready"));
    advance(&mut status, true, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    let mut restarted = store.durable.lock().unwrap().clone();
    assert_eq!(
        advance(&mut restarted, true, NOW + 30, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
    let ids = gateway.deletes.lock().unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
}

#[test]
fn generated_crd_uses_transition_cel_and_status_subresource() {
    let crd = crd().unwrap();
    let spec_schema =
        &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"];
    // Structural CRD schemas cannot combine properties with additionalProperties.
    assert!(spec_schema.get("additionalProperties").is_none());
    assert_eq!(crd["spec"]["names"]["kind"], "OpenShellSandbox");
    assert_eq!(
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["x-kubernetes-validations"]
            [0]["rule"],
        "has(self.templateRef) == has(oldSelf.templateRef) && (!has(self.templateRef) || self.templateRef == oldSelf.templateRef) && has(self.workload) == has(oldSelf.workload) && (!has(self.workload) || self.workload == oldSelf.workload) && has(self.command) == has(oldSelf.command) && (!has(self.command) || self.command == oldSelf.command) && has(self.restartPolicy) == has(oldSelf.restartPolicy) && (!has(self.restartPolicy) || self.restartPolicy == oldSelf.restartPolicy) && has(self.serviceExposures) == has(oldSelf.serviceExposures) && (!has(self.serviceExposures) || self.serviceExposures == oldSelf.serviceExposures)"
    );
    assert_eq!(
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["x-kubernetes-validations"]
            [1]["rule"],
        "!(has(self.templateRef) && has(self.workload))"
    );
    for field in [
        "templateRef",
        "workload",
        "providers",
        "command",
        "restartPolicy",
        "serviceExposures",
        "policy",
    ] {
        assert!(spec_schema["properties"][field].is_object(), "{field}");
    }
    assert_eq!(
        spec_schema["properties"]["policy"]["x-kubernetes-preserve-unknown-fields"],
        true
    );
    assert!(crd["spec"]["versions"][0]["subresources"]["status"].is_object());
}

#[test]
fn template_in_another_namespace_is_refused() {
    let spec = |namespace: Option<&str>| SandboxSpec {
        template_ref: Some(TemplateRef {
            name: "agent".into(),
            namespace: namespace.map(Into::into),
        }),
        inputs: SandboxInputs::default(),
        stopped: false,
        min_ready_seconds: None,
    };
    assert_eq!(spec(None).refusal("agents"), None);
    assert_eq!(spec(Some("agents")).refusal("agents"), None);
    assert_eq!(
        spec(Some("platform-templates")).refusal("agents"),
        Some("TemplateNamespaceNotAllowed")
    );
}

#[test]
fn invalid_policy_is_refused() {
    let spec = |policy: serde_json::Value| SandboxSpec {
        template_ref: None,
        inputs: SandboxInputs {
            policy: Some(policy),
            ..SandboxInputs::default()
        },
        stopped: false,
        min_ready_seconds: None,
    };
    assert_eq!(
        spec(serde_json::json!({"version": 1, "filesystem_policy": {"read_only": ["/usr"]}}))
            .refusal("agents"),
        None
    );
    assert_eq!(
        spec(serde_json::json!({"version": 1, "unknown_section": true})).refusal("agents"),
        Some("PolicyInvalid")
    );
}

#[tokio::test]
async fn missing_template_or_provider_blocks_with_its_own_reason() {
    for (missing, reason) in [
        (Missing::Template, "TemplateNotFound"),
        (Missing::Provider, "ProviderNotFound"),
    ] {
        let mut status = initial();
        let store = Store {
            durable: Mutex::new(status.clone()),
            fail: false,
        };
        let gateway = mock(&store);
        gateway
            .create_results
            .lock()
            .unwrap()
            .push_back(Err(GatewayError::Missing(missing)));
        advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
            .await
            .unwrap();
        assert_eq!(
            (status.phase.as_str(), status.reason.as_str()),
            ("Blocked", reason)
        );
        // The startup fields can't change, so the controller never retries.
        advance(&mut status, false, NOW + 3600, MIN_READY, &gateway, &store)
            .await
            .unwrap();
        assert_eq!(gateway.creates.lock().unwrap().len(), 1);
        assert_eq!(
            advance(&mut status, true, NOW + 3630, MIN_READY, &gateway, &store)
                .await
                .unwrap(),
            Outcome::Finalize
        );
    }
}

#[test]
fn gateway_name_fits_routable_limit_without_truncating_operation_identity() {
    let status = initial();
    assert_eq!(status.journal.binding.sandbox_name, "os-fd229996bc63413e");
    assert!(status.journal.binding.sandbox_name.len() <= 19);
    assert_eq!(
        status.journal.binding.source_uid,
        "fd229996-bc63-413e-9dc0-cc5f05abe5bd"
    );
    assert_eq!(
        status.journal.binding.create_request_id,
        status.journal.binding.source_uid
    );
}

#[test]
fn generated_crd_has_no_unsigned_formats_and_exposes_printer_columns() {
    let crd = crd().unwrap();
    let text = serde_json::to_string(&crd).unwrap();
    assert!(
        !text.contains("uint32"),
        "Kubernetes does not recognize uint32"
    );
    assert!(!text.contains("\"format\":\"uint"));
    assert_eq!(
        crd["spec"]["names"]["shortNames"],
        serde_json::json!(["ossbx"])
    );
    let columns: Vec<_> = crd["spec"]["versions"][0]["additionalPrinterColumns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        columns,
        [
            "Sandbox",
            "Phase",
            "Reason",
            "Available",
            "Gateway Phase",
            "Template Revision",
            "Sandbox ID",
            "Age"
        ]
    );
    let status = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]["properties"];
    assert_eq!(status["conditions"]["x-kubernetes-list-type"], "map");
    assert_eq!(
        status["journal"]["properties"]["retryAfter"]["format"],
        "date-time"
    );
}

#[test]
fn status_serializes_rfc3339_times_and_separates_journal() {
    let mut status = initial();
    status.journal.retry_after = Some(NOW + 30);
    sync_conditions(&mut status, NOW);
    let value = serde_json::to_value(&status).unwrap();
    assert_eq!(value["sandboxName"], "os-fd229996bc63413e");
    assert_eq!(
        value["journal"]["binding"]["createStartedAt"],
        "1970-01-01T02:46:40Z"
    );
    assert_eq!(value["journal"]["retryAfter"], "1970-01-01T02:47:10Z");
    // Merge patches must clear stale values, so None serializes as null.
    assert!(value["journal"]["deleteStartedAt"].is_null());
    assert!(value["journal"].get("deleteStartedAt").is_some());
    assert!(value.get("createAttempts").is_none());
    assert_eq!(
        value["conditions"][0]["lastTransitionTime"],
        "1970-01-01T02:46:40Z"
    );
    let decoded: SandboxStatus = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, status);
}

#[test]
fn ready_condition_tracks_phase_and_only_moves_transition_time_on_change() {
    let mut status = initial();
    sync_conditions(&mut status, NOW);
    let ready = &status.conditions[0];
    assert_eq!(ready.type_, "Ready");
    assert_eq!(ready.status, ConditionStatus::False);
    assert_eq!(ready.reason, "PendingSubmission");
    assert_eq!(ready.last_transition_time, NOW);

    status.reason = "Accepted".into();
    sync_conditions(&mut status, NOW + 10);
    assert_eq!(status.conditions[0].reason, "Accepted");
    assert_eq!(status.conditions[0].last_transition_time, NOW);

    status.phase = "Ready".into();
    status.reason = "GatewayReady".into();
    status.observed_generation = 2;
    sync_conditions(&mut status, NOW + 20);
    // Until a gateway observation, `Available` is False.
    assert_eq!(status.conditions.len(), 2);
    assert_eq!(status.conditions[1].type_, "Available");
    assert_eq!(status.conditions[1].status, ConditionStatus::False);
    assert_eq!(status.conditions[1].reason, "Starting");
    assert_eq!(status.conditions[0].status, ConditionStatus::True);
    assert_eq!(status.conditions[0].last_transition_time, NOW + 20);
    assert_eq!(status.conditions[0].observed_generation, 2);

    status.phase = "Blocked".into();
    status.reason = "ObservationUnavailable".into();
    sync_conditions(&mut status, NOW + 30);
    assert_eq!(status.conditions[0].status, ConditionStatus::Unknown);
    assert_eq!(status.conditions[0].last_transition_time, NOW + 30);
    // Messages are fixed text selected by reason, never gateway error text.
    status.reason = "SomeFutureReason".into();
    sync_conditions(&mut status, NOW + 40);
    assert_eq!(
        status.conditions[0].message,
        "The sandbox is blocked; investigate the status reason."
    );
}

#[tokio::test]
async fn rejected_create_blocks_without_retry_and_deletes_cleanly() {
    let mut status = initial();
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .push_back(Err(GatewayError::Rejected));
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Blocked", "CreateRejected")
    );
    assert!(!store.durable.lock().unwrap().journal.create_may_exist);
    advance(&mut status, false, NOW + 3600, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(gateway.creates.lock().unwrap().len(), 1);
    assert_eq!(
        advance(&mut status, true, NOW + 3630, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Finalize
    );
}

#[tokio::test]
async fn rejection_after_uncertain_attempt_keeps_replaying_and_blocks_deletion() {
    let mut status = initial();
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .extend([Err(GatewayError::Uncertain), Err(GatewayError::Rejected)]);
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    advance(&mut status, false, NOW + 30, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Progressing", "CreateUncertain")
    );
    assert!(status.journal.create_may_exist);
    assert_eq!(
        advance(&mut status, true, NOW + 60, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
}

#[tokio::test]
async fn crash_after_durable_intent_never_finalizes_without_receipt() {
    let mut status = initial();
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .push_back(Err(GatewayError::Uncertain));
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    // The intent record written before the RPC already marks possible creation.
    let mut journal = store.durable.lock().unwrap().clone();
    journal.reason = "Submitting".into();
    assert!(journal.journal.create_may_exist);
    gateway
        .create_results
        .lock()
        .unwrap()
        .push_back(Err(GatewayError::Uncertain));
    assert_eq!(
        advance(&mut journal, true, NOW + 30, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
}

#[tokio::test]
async fn uncertain_creates_back_off_exponentially_and_report_progressing() {
    let mut status = initial();
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(Err(GatewayError::Uncertain), 10));
    // Attempt n waits 30 * 2^(n-1) seconds, capped at one hour.
    let mut at = NOW;
    for delay in [30, 60, 120, 240, 480, 960, 1920, 3600, 3600] {
        advance(&mut status, false, at, MIN_READY, &gateway, &store)
            .await
            .unwrap();
        assert_eq!(status.phase, "Progressing");
        let attempts = gateway.creates.lock().unwrap().len();
        advance(
            &mut status,
            false,
            at + delay - 1,
            MIN_READY,
            &gateway,
            &store,
        )
        .await
        .unwrap();
        assert_eq!(gateway.creates.lock().unwrap().len(), attempts);
        at += delay;
    }
    advance(&mut status, false, at, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(gateway.creates.lock().unwrap().len(), 10);
    // Ten attempts span over three hours, not five minutes.
    assert!(at - NOW > 3 * 60 * 60);
    advance(&mut status, false, at + 3600, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Blocked", "CreateReplayExhausted")
    );
}

#[test]
fn journals_without_create_may_exist_fail_closed() {
    let mut value = serde_json::to_value(initial()).unwrap();
    value["journal"]
        .as_object_mut()
        .unwrap()
        .remove("createMayExist");
    let status: SandboxStatus = serde_json::from_value(value).unwrap();
    assert!(status.journal.create_may_exist);
}

#[test]
fn settled_sandboxes_are_observed_rarely_and_changing_ones_promptly() {
    use openshell_sandbox_controller::{
        ACTIVE_OBSERVATION_SECONDS, SETTLED_OBSERVATION_SECONDS, next_observation,
    };
    let within = |value: i64, base: i64| value >= base && value <= base + base / 10;
    let settled = SETTLED_OBSERVATION_SECONDS;
    let next = |status: &SandboxStatus, deleting| next_observation(status, NOW, deleting, settled);

    let mut status = initial();
    assert!(within(next(&status, false), ACTIVE_OBSERVATION_SECONDS));
    status.phase = "Ready".into();
    status.gateway_phase = Some("Ready".into());
    assert!(within(next(&status, false), settled));
    // The settled interval is configurable, but never shorter than the active one.
    assert!(within(next_observation(&status, NOW, false, 600), 600));
    assert!(within(
        next_observation(&status, NOW, false, 1),
        ACTIVE_OBSERVATION_SECONDS
    ));
    // Deletion waits for absence promptly, even for a healthy sandbox.
    assert!(within(next(&status, true), ACTIVE_OBSERVATION_SECONDS));
    // A Ready sandbox that is starting or stopping is observed promptly.
    for phase in ["Provisioning", "Starting", "Stopping", "Suspending"] {
        status.gateway_phase = Some(phase.into());
        assert!(
            within(next(&status, false), ACTIVE_OBSERVATION_SECONDS),
            "{phase}"
        );
    }
    for phase in ["Stopped", "Suspended", "Completed"] {
        status.gateway_phase = Some(phase.into());
        assert!(within(next(&status, false), settled), "{phase}");
    }
    // A pending retry is observed when it becomes due.
    status.journal.retry_after = Some(NOW + 100);
    assert!(within(next(&status, false), 100));
    // The jitter is stable for one resource.
    assert_eq!(next(&status, false), next(&status, false));
}

#[tokio::test]
async fn inaccessible_record_during_deletion_is_never_finalized_without_a_delete() {
    // The gateway reports a record the controller can no longer access as not
    // found; the delete then fails, so the finalizer stays.
    let mut status = initial();
    status.sandbox_id = Some("gateway-id".into());
    status.journal.create_attempts = 1;
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let mut gateway = mock(&store);
    gateway.delete_error = true;
    assert_eq!(
        advance(&mut status, true, NOW, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Requeue
    );
    assert_eq!(status.reason, "DeleteUncertain");
    assert_eq!(gateway.deletes.lock().unwrap().len(), 1);
    // A truly missing record finalizes once a delete is accepted.
    gateway.delete_error = false;
    advance(&mut status, true, NOW + 60, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert!(status.journal.delete_accepted);
    assert_eq!(
        advance(&mut status, true, NOW + 120, MIN_READY, &gateway, &store)
            .await
            .unwrap(),
        Outcome::Finalize
    );
}

#[tokio::test]
async fn sleeping_and_waking_keep_health_while_errors_block() {
    let mut status = initial();
    status.sandbox_id = Some("gateway-id".into());
    status.journal.create_attempts = 1;
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    for (phase, expected) in [
        ("Provisioning", ("Progressing", "GatewayProgressing")),
        ("Ready", ("Ready", "GatewayReady")),
        ("Suspending", ("Ready", "Provisioned")),
        ("Suspended", ("Ready", "Provisioned")),
        ("Starting", ("Ready", "Provisioned")),
        ("Completed", ("Ready", "Provisioned")),
        ("Error", ("Blocked", "GatewayNotReady")),
        ("Unknown", ("Blocked", "GatewayNotReady")),
    ] {
        *gateway.current.lock().unwrap() = Some(remote(&status, phase));
        advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
            .await
            .unwrap();
        assert_eq!(
            (status.phase.as_str(), status.reason.as_str()),
            expected,
            "gateway phase {phase}"
        );
        assert_eq!(status.gateway_phase.as_deref(), Some(phase));
    }
    assert!(gateway.creates.lock().unwrap().is_empty());
}

#[test]
fn template_revisions_are_named_by_generation_within_the_gateway_limit() {
    use openshell_sandbox_controller::template::revision_name;
    assert_eq!(
        revision_name("support-agent", 3).as_deref(),
        Some("support-agent-r3")
    );
    assert_eq!(revision_name(&"a".repeat(60), 10), None);
}

#[test]
fn template_status_reports_only_the_published_generation_as_ready() {
    use openshell_sandbox_controller::template::{TemplateStatus, apply_publish};
    let mut status = TemplateStatus::default();
    apply_publish(&mut status, 1, "agent-r1", Ok(()), 10);
    assert_eq!(status.ready_revision(1), Some("agent-r1"));
    assert_eq!(
        status.ready_revision(2),
        None,
        "a newer generation isn't published yet"
    );
    assert_eq!(status.conditions[0].status, ConditionStatus::True);

    apply_publish(&mut status, 2, "agent-r2", Err(GatewayError::Uncertain), 20);
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Progressing", "PublishUncertain")
    );
    assert_eq!(status.conditions[0].status, ConditionStatus::Unknown);
    assert_eq!(status.current_revision.as_deref(), Some("agent-r1"));

    apply_publish(&mut status, 2, "agent-r2", Err(GatewayError::Collision), 30);
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Blocked", "NameCollision")
    );
    apply_publish(&mut status, 2, "agent-r2", Err(GatewayError::Rejected), 40);
    assert_eq!(status.reason, "PublishRejected");
}

#[test]
fn template_crd_is_mutable_and_uses_the_ossbxt_short_name() {
    use openshell_sandbox_controller::template_crd;
    let crd = template_crd().unwrap();
    assert_eq!(
        crd["spec"]["names"]["shortNames"],
        serde_json::json!(["ossbxt"])
    );
    let schema = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"];
    assert!(schema["spec"].get("x-kubernetes-validations").is_none());
    assert_eq!(
        schema["status"]["properties"]["conditions"]["x-kubernetes-list-type"],
        "map"
    );
}

#[test]
fn the_helm_chart_crds_are_current() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/helm/openshell-sandbox-controller/files/crds.yaml"
    );
    let file = std::fs::read_to_string(path).unwrap();
    let start = file.find("apiVersion:").unwrap();
    assert_eq!(
        &file[start..],
        openshell_sandbox_controller::crd_manifest().unwrap(),
        "regenerate files/crds.yaml with --print-crd"
    );
}

fn spec_with(providers: &[&str], policy: Option<serde_json::Value>, stopped: bool) -> SandboxSpec {
    SandboxSpec {
        template_ref: None,
        inputs: SandboxInputs {
            providers: providers.iter().map(|p| (*p).to_string()).collect(),
            policy,
            ..SandboxInputs::default()
        },
        stopped,
        min_ready_seconds: None,
    }
}

fn created_with(providers: &[&str], policy: Option<serde_json::Value>) -> SandboxStatus {
    let mut status = initial();
    status.journal.binding.inputs.providers = providers.iter().map(|p| (*p).to_string()).collect();
    status.journal.binding.inputs.policy = policy;
    status
}

#[test]
fn an_unchanged_spec_needs_no_updates() {
    let policy = Some(serde_json::json!({"version": 1}));
    let status = created_with(&["github"], policy.clone());
    assert!(pending_updates(&spec_with(&["github"], policy, false), &status, "Ready").is_empty());
}

#[test]
fn provider_changes_attach_new_and_detach_removed_providers() {
    let status = created_with(&["github", "nvidia"], None);
    assert_eq!(
        pending_updates(
            &spec_with(&["nvidia", "slack"], None, false),
            &status,
            "Ready"
        ),
        vec![
            Update::Attach("slack".into()),
            Update::Detach("github".into())
        ]
    );
}

#[test]
fn a_changed_policy_is_applied_and_a_removed_policy_is_kept() {
    let old = Some(serde_json::json!({"version": 1}));
    let new = Some(serde_json::json!({"version": 1, "network_policies": {}}));
    let status = created_with(&[], old);
    assert_eq!(
        pending_updates(&spec_with(&[], new, false), &status, "Ready"),
        vec![Update::Policy]
    );
    assert!(pending_updates(&spec_with(&[], None, false), &status, "Ready").is_empty());
}

#[test]
fn stop_waits_for_ready_and_start_only_follows_this_controllers_stop() {
    let status = created_with(&[], None);
    assert!(pending_updates(&spec_with(&[], None, true), &status, "Provisioning").is_empty());
    assert_eq!(
        pending_updates(&spec_with(&[], None, true), &status, "Ready"),
        vec![Update::Stop]
    );
    // Someone else stopped it: leave it stopped.
    assert!(pending_updates(&spec_with(&[], None, false), &status, "Stopped").is_empty());
    let mut stopped_here = status;
    stopped_here.applied = Some(Applied {
        stopped: true,
        ..stopped_here.applied()
    });
    assert_eq!(
        pending_updates(&spec_with(&[], None, false), &stopped_here, "Stopped"),
        vec![Update::Start]
    );
    assert!(pending_updates(&spec_with(&[], None, true), &stopped_here, "Stopped").is_empty());
}

#[tokio::test]
async fn a_refused_change_blocks_the_sandbox_until_the_spec_changes() {
    let mut status = initial();
    let accepted = remote(&status, "Ready");
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    gateway
        .create_results
        .lock()
        .unwrap()
        .push_back(Ok(accepted.clone()));
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    *gateway.current.lock().unwrap() = Some(accepted);
    status.applied = Some(Applied {
        refused: Some("UpdateRejected".into()),
        refused_generation: 2,
        ..status.applied()
    });
    advance(&mut status, false, NOW + 30, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(
        (status.phase.as_str(), status.reason.as_str()),
        ("Blocked", "UpdateRejected")
    );
}

fn observed(status: &SandboxStatus, phase: &str) -> RemoteSandbox {
    RemoteSandbox {
        policy_version: 1,
        ..remote(status, phase)
    }
}

fn available_reason(
    status: &mut SandboxStatus,
    remote: &RemoteSandbox,
    now: i64,
) -> (ConditionStatus, &'static str) {
    status.observe_restarts(remote.restart_count, now);
    availability(remote, status, now, MIN_READY)
}

#[test]
fn availability_reports_each_reason() {
    let mut status = created_with(&[], Some(serde_json::json!({"version": 1})));
    let cases = [
        ("Ready", 1, 0, ConditionStatus::True, "Running"),
        ("Ready", 0, 0, ConditionStatus::False, "PolicyNotLoaded"),
        ("Ready", 1, 2, ConditionStatus::False, "EndpointUnreachable"),
        ("Provisioning", 0, 0, ConditionStatus::False, "Starting"),
        ("Starting", 0, 0, ConditionStatus::False, "Starting"),
        ("Stopped", 0, 0, ConditionStatus::True, "Stopped"),
        ("Stopping", 0, 0, ConditionStatus::True, "Stopped"),
        ("Suspended", 0, 0, ConditionStatus::True, "Suspended"),
        ("Completed", 0, 0, ConditionStatus::True, "Completed"),
        ("Error", 1, 0, ConditionStatus::False, "GatewayNotReady"),
        ("Unknown", 1, 0, ConditionStatus::False, "GatewayNotReady"),
    ];
    for (phase, policy_version, unreachable_endpoints, expected, reason) in cases {
        let remote = RemoteSandbox {
            policy_version,
            unreachable_endpoints,
            ..remote(&status, phase)
        };
        assert_eq!(
            available_reason(&mut status, &remote, NOW),
            (expected, reason),
            "{phase}"
        );
    }
}

#[test]
fn policy_version_follows_the_last_policy_applied() {
    // The gateway's default policy needs no version.
    let mut status = created_with(&[], None);
    assert_eq!(status.expected_policy_version(), 0);
    let default_policy = RemoteSandbox {
        policy_version: 0,
        ..remote(&status, "Ready")
    };
    assert_eq!(
        available_reason(&mut status, &default_policy, NOW).1,
        "Running"
    );
    // A policy sent at creation is version 1; a later update has the version
    // the gateway assigned.
    let mut status = created_with(&[], Some(serde_json::json!({"version": 1})));
    assert_eq!(status.expected_policy_version(), 1);
    status.applied = Some(Applied {
        policy_version: Some(4),
        ..status.applied()
    });
    let stale = RemoteSandbox {
        policy_version: 3,
        ..remote(&status, "Ready")
    };
    assert_eq!(
        available_reason(&mut status, &stale, NOW).1,
        "PolicyNotLoaded"
    );
    let loaded = RemoteSandbox {
        policy_version: 4,
        ..remote(&status, "Ready")
    };
    assert_eq!(available_reason(&mut status, &loaded, NOW).1, "Running");
}

#[test]
fn a_restart_holds_availability_for_min_ready_seconds() {
    let mut status = created_with(&[], Some(serde_json::json!({"version": 1})));
    let running = observed(&status, "Ready");
    assert_eq!(available_reason(&mut status, &running, NOW).1, "Running");
    assert_eq!(status.restart_window_remaining(NOW, MIN_READY), None);

    let restarted = RemoteSandbox {
        restart_count: 1,
        ..observed(&status, "Ready")
    };
    assert_eq!(
        available_reason(&mut status, &restarted, NOW + 100),
        (ConditionStatus::False, "CrashLooping")
    );
    assert_eq!(status.last_restart_time, Some(NOW + 100));
    // The window runs from the increase, not from each observation.
    assert_eq!(
        available_reason(&mut status, &restarted, NOW + 129).1,
        "CrashLooping"
    );
    assert_eq!(
        status.restart_window_remaining(NOW + 129, MIN_READY),
        Some(1)
    );
    assert_eq!(
        available_reason(&mut status, &restarted, NOW + 130),
        (ConditionStatus::True, "Running")
    );
    assert_eq!(status.restart_window_remaining(NOW + 130, MIN_READY), None);
    // A longer minReadySeconds holds it longer.
    assert_eq!(
        availability(&restarted, &status, NOW + 130, 60).1,
        "CrashLooping"
    );
    // A crash loop outranks the starting phase, but not a stopped sandbox.
    let again = RemoteSandbox {
        restart_count: 2,
        ..observed(&status, "Starting")
    };
    assert_eq!(
        available_reason(&mut status, &again, NOW + 200).1,
        "CrashLooping"
    );
    let stopped = RemoteSandbox {
        restart_count: 2,
        ..observed(&status, "Stopped")
    };
    assert_eq!(
        available_reason(&mut status, &stopped, NOW + 201).1,
        "Stopped"
    );
    // A count that resets and rises again is a new restart.
    let reset = observed(&status, "Ready");
    assert_eq!(
        available_reason(&mut status, &reset, NOW + 300).1,
        "Running"
    );
    let rising = RemoteSandbox {
        restart_count: 1,
        ..observed(&status, "Ready")
    };
    assert_eq!(
        available_reason(&mut status, &rising, NOW + 301).1,
        "CrashLooping"
    );
}

#[test]
fn a_first_observation_with_restarts_starts_the_window() {
    let mut status = created_with(&[], None);
    let restarted = RemoteSandbox {
        restart_count: 3,
        ..observed(&status, "Ready")
    };
    assert_eq!(
        available_reason(&mut status, &restarted, NOW).1,
        "CrashLooping"
    );
    assert_eq!(status.restart_count, Some(3));
}

#[tokio::test]
async fn advance_sets_available_from_the_gateway_observation() {
    let mut status = initial();
    status.sandbox_id = Some("gateway-id".into());
    sync_conditions(&mut status, NOW);
    let available = |status: &SandboxStatus| {
        status
            .conditions
            .iter()
            .find(|c| c.type_ == "Available")
            .map(|c| (c.status, c.reason.clone()))
            .unwrap()
    };
    assert_eq!(
        available(&status),
        (ConditionStatus::False, "Starting".to_owned())
    );
    let store = Store {
        durable: Mutex::new(status.clone()),
        fail: false,
    };
    let gateway = mock(&store);
    *gateway.current.lock().unwrap() = Some(RemoteSandbox {
        restart_count: 1,
        ..remote(&status, "Ready")
    });
    advance(&mut status, false, NOW, MIN_READY, &gateway, &store)
        .await
        .unwrap();
    assert_eq!(
        available(&status),
        (ConditionStatus::False, "CrashLooping".to_owned())
    );
    advance(
        &mut status,
        false,
        NOW + MIN_READY,
        MIN_READY,
        &gateway,
        &store,
    )
    .await
    .unwrap();
    assert!(status.is_available());
    assert_eq!(status.conditions[1].last_transition_time, NOW + MIN_READY);
    // The Ready condition is unaffected by availability.
    sync_conditions(&mut status, NOW + MIN_READY);
    assert_eq!(status.conditions[0].status, ConditionStatus::True);
    // A sandbox the gateway refused is never provisioned.
    let mut refused = initial();
    refused.phase = "Blocked".into();
    refused.reason = "CreateRejected".into();
    sync_conditions(&mut refused, NOW);
    assert_eq!(
        available(&refused),
        (ConditionStatus::False, "NotProvisioned".to_owned())
    );
}

#[test]
fn template_rollout_counts_updated_and_available_sandboxes() {
    let sandbox = |template: &str, revision: &str, available: bool| {
        let mut sandbox = openshell_sandbox_controller::OpenShellSandbox::new(
            "agent",
            SandboxSpec {
                template_ref: Some(TemplateRef {
                    name: template.into(),
                    namespace: None,
                }),
                inputs: SandboxInputs::default(),
                stopped: false,
                min_ready_seconds: None,
            },
        );
        let mut status = initial();
        status.sandbox_id = Some("gateway-id".into());
        status.template_revision = Some(revision.into());
        let remote = RemoteSandbox {
            restart_count: u32::from(!available),
            ..remote(&status, "Ready")
        };
        openshell_sandbox_controller::sync_available(&mut status, &remote, NOW, MIN_READY);
        sandbox.status = Some(status);
        sandbox
    };
    let mut deleting = sandbox("agent", "agent-r2", true);
    deleting.metadata.deletion_timestamp =
        Some(serde_json::from_value(serde_json::json!("2026-11-11T00:00:00Z")).unwrap());
    let sandboxes = [
        sandbox("agent", "agent-r2", true),
        sandbox("agent", "agent-r2", false),
        sandbox("agent", "agent-r1", true),
        sandbox("other", "agent-r2", true),
        deleting,
    ];
    assert_eq!(rollout("agent", "agent-r2", &sandboxes), (2, 1));
}

#[test]
fn min_ready_seconds_is_mutable_and_defaults_to_30() {
    let spec = spec_with(&[], None, false);
    assert_eq!(spec.min_ready_seconds(), 30);
    let crd = crd().unwrap();
    let schema = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"];
    assert_eq!(
        schema["properties"]["minReadySeconds"]["minimum"].as_f64(),
        Some(0.0)
    );
    let rule = schema["x-kubernetes-validations"][0]["rule"]
        .as_str()
        .unwrap();
    assert!(!rule.contains("minReadySeconds"));
}
