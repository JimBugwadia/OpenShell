// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Namespaces that opt in to the controller, and the gateway workspace each
//! one maps to.
//!
//! A namespace opts in with the [`WORKSPACE_LABEL`] label, whose value names
//! its gateway workspace. Two namespaces can't share a workspace: the one
//! labeled first keeps it, and the other reports a conflict.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{PoisonError, RwLock};

/// Label that opts a namespace in. Its value is the gateway workspace.
pub const WORKSPACE_LABEL: &str = "openshell.ai/workspace";

/// Why the controller can't apply a namespace's resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The label value isn't a valid workspace name.
    InvalidWorkspace,
    /// Another namespace, created earlier, maps to the same workspace.
    WorkspaceConflict,
    /// The controller couldn't find or create the workspace on the gateway.
    WorkspaceUnavailable,
}

impl Problem {
    /// The reason reported in resource status.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::InvalidWorkspace => "InvalidWorkspace",
            Self::WorkspaceConflict => "WorkspaceConflict",
            Self::WorkspaceUnavailable => "WorkspaceUnavailable",
        }
    }
}

/// An opted-in namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enabled {
    pub workspace: String,
    pub problem: Option<Problem>,
}

/// A labeled namespace, as listed from Kubernetes.
#[derive(Clone, Debug)]
pub struct Labeled {
    pub namespace: String,
    pub workspace: String,
    /// Creation time, as RFC 3339; earlier namespaces keep a shared workspace.
    pub created: String,
}

/// Whether `name` is a valid gateway workspace name: a DNS-1123 label.
#[must_use]
pub fn valid_workspace(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
}

/// Maps each labeled namespace to its workspace. Of several namespaces with
/// the same workspace, the oldest keeps it, then the first by name.
#[must_use]
pub fn assign(labeled: &[Labeled]) -> BTreeMap<String, Enabled> {
    let mut ordered: Vec<&Labeled> = labeled.iter().collect();
    ordered.sort_by(|a, b| (&a.created, &a.namespace).cmp(&(&b.created, &b.namespace)));
    let mut claimed = BTreeSet::new();
    ordered
        .into_iter()
        .map(|labeled| {
            let problem = if !valid_workspace(&labeled.workspace) {
                Some(Problem::InvalidWorkspace)
            } else if claimed.insert(labeled.workspace.clone()) {
                None
            } else {
                Some(Problem::WorkspaceConflict)
            };
            (
                labeled.namespace.clone(),
                Enabled {
                    workspace: labeled.workspace.clone(),
                    problem,
                },
            )
        })
        .collect()
}

/// The namespaces whose mapping differs between `old` and `new`.
#[must_use]
pub fn changed(
    old: &BTreeMap<String, Enabled>,
    new: &BTreeMap<String, Enabled>,
) -> BTreeSet<String> {
    old.keys()
        .chain(new.keys())
        .filter(|namespace| old.get(*namespace) != new.get(*namespace))
        .cloned()
        .collect()
}

/// The opted-in namespaces, shared by the reconcilers.
#[derive(Debug, Default)]
pub struct Namespaces {
    enabled: RwLock<BTreeMap<String, Enabled>>,
    /// Namespaces whose Secrets the controller isn't allowed to read.
    secrets_forbidden: RwLock<BTreeSet<String>>,
    /// Whether the last attempt to list namespaces failed.
    list_failed: RwLock<bool>,
}

impl Namespaces {
    /// A registry with these namespaces already enabled.
    #[must_use]
    pub fn with(enabled: BTreeMap<String, Enabled>) -> Self {
        Self {
            enabled: RwLock::new(enabled),
            ..Self::default()
        }
    }

    /// The namespace's mapping, or `None` when it hasn't opted in.
    #[must_use]
    pub fn get(&self, namespace: &str) -> Option<Enabled> {
        self.enabled
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(namespace)
            .cloned()
    }

    /// The opted-in namespace names.
    #[must_use]
    pub fn names(&self) -> BTreeSet<String> {
        self.enabled
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Replaces the mappings after listing namespaces. Returns the namespaces
    /// that opted in, opted out, or changed workspace or problem, whose
    /// resources must be reconciled again.
    pub fn replace(&self, enabled: BTreeMap<String, Enabled>) -> BTreeSet<String> {
        *self
            .list_failed
            .write()
            .unwrap_or_else(PoisonError::into_inner) = false;
        self.secrets_forbidden
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|namespace| enabled.contains_key(namespace));
        let mut current = self.enabled.write().unwrap_or_else(PoisonError::into_inner);
        let changed = changed(&current, &enabled);
        *current = enabled;
        changed
    }

    /// Records that listing namespaces failed.
    pub fn list_failed(&self) {
        *self
            .list_failed
            .write()
            .unwrap_or_else(PoisonError::into_inner) = true;
    }

    /// Records whether the controller may read the namespace's Secrets.
    /// Returns true when that changed.
    pub fn set_secrets_forbidden(&self, namespace: &str, forbidden: bool) -> bool {
        let mut set = self
            .secrets_forbidden
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if forbidden {
            set.insert(namespace.to_owned())
        } else {
            set.remove(namespace)
        }
    }

    /// Whether the controller was refused the namespace's Secrets.
    #[must_use]
    pub fn secrets_forbidden(&self, namespace: &str) -> bool {
        self.secrets_forbidden
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(namespace)
    }

    /// Problems that make the controller unready: ones an administrator
    /// fixes in its permissions or connection, not in a namespace's resources.
    #[must_use]
    pub fn health_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if *self
            .list_failed
            .read()
            .unwrap_or_else(PoisonError::into_inner)
        {
            problems.push("can't list namespaces; check the controller's RBAC".to_owned());
        }
        for namespace in self
            .secrets_forbidden
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            problems.push(format!(
                "can't read Secrets in namespace {namespace}; bind the controller's Secrets \
                 ClusterRole there with a RoleBinding"
            ));
        }
        for (namespace, enabled) in self
            .enabled
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            if enabled.problem == Some(Problem::WorkspaceUnavailable) {
                problems.push(format!(
                    "can't find or create workspace {} for namespace {namespace} on the gateway",
                    enabled.workspace
                ));
            }
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labeled(namespace: &str, workspace: &str, created: &str) -> Labeled {
        Labeled {
            namespace: namespace.into(),
            workspace: workspace.into(),
            created: created.into(),
        }
    }

    #[test]
    fn the_oldest_namespace_keeps_a_shared_workspace() {
        let assigned = assign(&[
            labeled("team-b", "agents", "2026-11-02T00:00:00Z"),
            labeled("team-a", "agents", "2026-11-01T00:00:00Z"),
            labeled("team-c", "Not_Valid", "2026-11-01T00:00:00Z"),
            labeled("team-d", "other", "2026-11-03T00:00:00Z"),
        ]);
        assert_eq!(assigned["team-a"].problem, None);
        assert_eq!(assigned["team-b"].problem, Some(Problem::WorkspaceConflict));
        assert_eq!(assigned["team-c"].problem, Some(Problem::InvalidWorkspace));
        assert_eq!(assigned["team-d"].problem, None);
    }

    #[test]
    fn replace_reports_namespaces_that_opt_in_out_or_change() {
        let enabled = |workspace: &str, problem| Enabled {
            workspace: workspace.into(),
            problem,
        };
        let namespaces = Namespaces::with(BTreeMap::from([
            ("same".to_owned(), enabled("same", None)),
            ("removed".to_owned(), enabled("removed", None)),
            ("relabeled".to_owned(), enabled("old", None)),
            (
                "fixed".to_owned(),
                enabled("fixed", Some(Problem::WorkspaceUnavailable)),
            ),
        ]));
        let changed = namespaces.replace(BTreeMap::from([
            ("same".to_owned(), enabled("same", None)),
            ("added".to_owned(), enabled("added", None)),
            ("relabeled".to_owned(), enabled("new", None)),
            ("fixed".to_owned(), enabled("fixed", None)),
        ]));
        assert_eq!(
            changed.into_iter().collect::<Vec<_>>(),
            ["added", "fixed", "relabeled", "removed"]
        );
    }

    #[test]
    fn health_reports_permission_and_gateway_problems_only() {
        let namespaces = Namespaces::with(BTreeMap::from([
            (
                "a".to_owned(),
                Enabled {
                    workspace: "a".into(),
                    problem: Some(Problem::WorkspaceConflict),
                },
            ),
            (
                "b".to_owned(),
                Enabled {
                    workspace: "b".into(),
                    problem: Some(Problem::WorkspaceUnavailable),
                },
            ),
        ]));
        assert!(namespaces.set_secrets_forbidden("a", true));
        let problems = namespaces.health_problems();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(namespaces.set_secrets_forbidden("a", false));
        assert_eq!(namespaces.health_problems().len(), 1);
    }
}
