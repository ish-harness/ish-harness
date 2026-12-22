//! Usage scopes a nested run can join by id.
//!
//! A run started in the same process but not on the task of the run it belongs to (a host-function
//! subagent the host runs as its own `agent.run`, a background job of the SDK fleet) finds that
//! run's totals through an opaque id: `delegation.usage_scope`. The id names a [`RunUsage`] in a
//! process-wide registry; a run whose `delegation` names it (`RunnerConfig::usage_scope`) starts as a
//! child of that run, so its usage adds to the enclosing run's totals and the enclosing
//! run's budgets bound it, exactly as for a subagent run on the same task.
//!
//! The registry holds no run alive: an id is valid while its run (or the job that holds the
//! scope) is, and until that run has taken its final totals. Ids mean nothing in another process.

use crate::async_delegation::{JobUsage, UsageCounts};
use crate::turn_loop::{current_run_usage, RunUsage};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};

static USAGE_SCOPES: LazyLock<Mutex<HashMap<String, Weak<RunUsage>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Register `scope` and return its id (`us_` and 32 hex digits). Entries whose scope is gone are
/// removed on the way.
pub(crate) fn register_usage_scope(scope: &Arc<RunUsage>) -> String {
    let id = format!("us_{}", uuid::Uuid::new_v4().simple());
    let mut scopes = USAGE_SCOPES.lock();
    scopes.retain(|_, entry| entry.strong_count() > 0);
    scopes.insert(id.clone(), Arc::downgrade(scope));
    id
}

/// The scope `id` names: `None` for an unknown id, a scope that is gone, or a run that has
/// already taken its final totals.
pub(crate) fn usage_scope(id: &str) -> Option<Arc<RunUsage>> {
    let scope = USAGE_SCOPES.lock().get(id)?.upgrade()?;
    (!scope.is_closed()).then_some(scope)
}

/// The id of the run being executed on this task (registered now), if any: what a host subagent
/// invocation carries as `delegation.usage_scope`.
pub(crate) fn current_usage_scope_id() -> Option<String> {
    current_run_usage().map(|usage| register_usage_scope(&usage))
}

/// The usage scope of one background job: created when the job is launched, it collects what
/// the job's nested runs spend and forwards it to the run being executed on the launching task
/// while that run lasts. It stays valid as long as this value is kept.
pub struct JobUsageScope {
    id: String,
    scope: Arc<RunUsage>,
}

impl JobUsageScope {
    /// A scope for a job launched now, under the run being executed on this task, if any.
    pub fn launch() -> Self {
        let scope = RunUsage::detached_scope(current_run_usage());
        Self {
            id: register_usage_scope(&scope),
            scope,
        }
    }

    /// The id the job's nested runs pass as `delegation.usage_scope`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What the job has used so far, and the part of it in the launching run's totals.
    pub fn usage(&self) -> JobUsage {
        let (total, forwarded) = self.scope.totals_and_forwarded();
        JobUsage {
            total: UsageCounts::of(total),
            in_launching_run: UsageCounts::of(forwarded),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_loop::BudgetLimits;

    #[test]
    fn an_id_names_its_scope_until_the_scope_is_gone_or_closed() {
        let run = RunUsage::begin(BudgetLimits::default(), None);
        let id = register_usage_scope(&run);
        assert!(id.starts_with("us_") && id.len() == 35, "{id}");
        assert!(Arc::ptr_eq(&usage_scope(&id).unwrap(), &run));
        assert!(usage_scope("us_unknown").is_none());
        run.close();
        assert!(
            usage_scope(&id).is_none(),
            "a closed run takes nothing more"
        );
        let other = RunUsage::begin(BudgetLimits::default(), None);
        let other_id = register_usage_scope(&other);
        drop(other);
        assert!(usage_scope(&other_id).is_none(), "a dropped run is gone");
        // The next registration removes the dead entry.
        let _third = register_usage_scope(&run);
        assert!(!USAGE_SCOPES.lock().contains_key(&other_id));
    }
}
