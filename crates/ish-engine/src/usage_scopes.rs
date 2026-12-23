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
    spend: Mutex<JobSpend>,
}

/// A job's usage: its live scope while it runs (which holds the launching run's chain), and just
/// the numbers once it has ended, so an ended job holds no run alive.
enum JobSpend {
    Live(Arc<RunUsage>),
    Ended(JobUsage),
}

impl JobUsageScope {
    /// A scope for a job launched now, under the run being executed on this task, if any.
    pub fn launch() -> Self {
        let scope = RunUsage::detached_scope(current_run_usage());
        Self {
            id: register_usage_scope(&scope),
            spend: Mutex::new(JobSpend::Live(scope)),
        }
    }

    /// The id the job's nested runs pass as `delegation.usage_scope`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What the job has used so far, and the part of it in the launching run's totals.
    pub fn usage(&self) -> JobUsage {
        match &*self.spend.lock() {
            JobSpend::Live(scope) => {
                let (total, forwarded) = scope.totals_and_forwarded();
                JobUsage {
                    total: UsageCounts::of(total),
                    in_launching_run: UsageCounts::of(forwarded),
                }
            }
            JobSpend::Ended(usage) => *usage,
        }
    }

    /// The job has ended: keep its numbers and let go of the runs it was launched under.
    pub fn end(&self) {
        let usage = self.usage();
        *self.spend.lock() = JobSpend::Ended(usage);
    }

    /// The live scope the job's runs start under (`None` once the job has ended).
    pub(crate) fn scope(&self) -> Option<Arc<RunUsage>> {
        match &*self.spend.lock() {
            JobSpend::Live(scope) => Some(Arc::clone(scope)),
            JobSpend::Ended(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_loop::BudgetLimits;

    #[tokio::test]
    async fn an_ended_job_keeps_its_numbers_and_holds_no_run_alive() {
        let run = RunUsage::begin(BudgetLimits::default(), None);
        let launching = Arc::downgrade(&run);
        let job = crate::turn_loop::within_run_usage(run, async { JobUsageScope::launch() }).await;
        assert!(
            launching.upgrade().is_some(),
            "a running job adds to its launching run"
        );
        crate::turn_loop::UsageLedger::new(job.scope().unwrap()).add_unlisted(
            7,
            2,
            0,
            Some(1.0),
            false,
        );
        job.end();
        assert!(launching.upgrade().is_none(), "an ended job holds no run");
        assert_eq!(job.usage().total.prompt_tokens, 7);
        assert_eq!(job.usage().in_launching_run.prompt_tokens, 7);
    }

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
