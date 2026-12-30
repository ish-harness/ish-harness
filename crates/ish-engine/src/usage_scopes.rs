//! Usage scopes a nested run can join by id.
//!
//! A run started in the same process but not on the task of the run it belongs to (a host-function
//! subagent the host runs as its own `agent.run`, a background job of the SDK fleet) finds that
//! run's totals through an opaque id: `delegation.usage_scope`. The id names a [`RunUsage`] in a
//! process-wide registry; a run whose `delegation` names it (`RunnerConfig::usage_scope`) starts as a
//! child of that run, so its usage adds to the enclosing run's totals and the enclosing
//! run's budgets bound it, exactly as for a subagent run on the same task.
//!
//! A run that a session's turn delegated is held to that session wherever it runs: an id given out under a
//! session also names what the turn may use ([`Carried`]), and the run that joins by it runs under that.
//!
//! The registry holds no run alive: an id is valid while its run (or the job that holds the
//! scope) is, and until that run has taken its final totals. Ids mean nothing in another process.

use crate::access::ToolAccess;
use crate::async_delegation::{JobUsage, UsageCounts};
use crate::turn_loop::{current_run_usage, RunUsage};
use ish_caps::jobs::JobOwner;
use ish_caps::session_reach::Reach;
use ish_data_plane::redact::Redactor;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};

static USAGE_SCOPES: LazyLock<Mutex<HashMap<String, Weak<RunUsage>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// What a turn gives the work it delegates, so that it binds also off the turn's task: the session's mode,
/// rules and questions, what it reaches, and whose its shell jobs are.
pub(crate) struct Carried {
    access: Arc<dyn ToolAccess>,
    reach: Arc<RwLock<Reach>>,
    owner: Option<JobOwner>,
    run: Option<String>,
    masker: Option<Arc<Redactor>>,
}

static CARRIED: LazyLock<Mutex<HashMap<String, Weak<Carried>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl Carried {
    /// That of the running task; `None` where nothing binds its tools.
    fn current() -> Option<Self> {
        Some(Self {
            access: crate::access::current_detached()?,
            reach: ish_caps::session_reach::carried(),
            owner: ish_caps::jobs::current_job_owner(),
            run: ish_caps::jobs::current_job_run(),
            masker: ish_caps::jobs::current_run_masker(),
        })
    }

    /// Say that the runs which join by `id` are held to `self`, as long as it is kept.
    fn name(self: &Arc<Self>, id: &str) {
        let mut carried = CARRIED.lock();
        carried.retain(|_, entry| entry.strong_count() > 0);
        carried.insert(id.to_string(), Arc::downgrade(self));
    }

    /// Run `future`, a run that joins by the id `scope`, under what that id carries. One on the task of its
    /// turn has it already.
    pub(crate) async fn joined<F: Future>(scope: Option<&str>, future: F) -> F::Output {
        let carried = scope
            .filter(|_| crate::access::current().is_none())
            .and_then(|id| CARRIED.lock().get(id)?.upgrade());
        let Some(carried) = carried else {
            return future.await;
        };
        ish_caps::session_reach::within(
            Arc::clone(&carried.reach),
            crate::access::within(
                Some(Arc::clone(&carried.access)),
                ish_caps::jobs::with_job_owner(
                    carried.owner.clone(),
                    ish_caps::jobs::with_job_run(
                        carried.run.clone(),
                        ish_caps::jobs::with_output_masker(carried.masker.clone(), future),
                    ),
                ),
            ),
        )
        .await
    }
}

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
    let usage = current_run_usage()?;
    let id = register_usage_scope(&usage);
    if let Some(carried) = Carried::current() {
        usage.carried.get_or_init(|| Arc::new(carried)).name(&id);
    }
    Some(id)
}

/// The usage scope of one background job: created when the job is launched, it collects what
/// the job's nested runs spend and forwards it to the run being executed on the launching task
/// while that run lasts. It stays valid as long as this value is kept.
pub struct JobUsageScope {
    id: String,
    spend: Mutex<JobSpend>,
    /// Kept after the job ended too: a run that joins it late is held as much.
    _carried: Option<Arc<Carried>>,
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
        let id = register_usage_scope(&scope);
        let carried = Carried::current().map(Arc::new);
        if let Some(carried) = &carried {
            carried.name(&id);
        }
        Self {
            id,
            spend: Mutex::new(JobSpend::Live(scope)),
            _carried: carried,
        }
    }

    /// The id the job's nested runs pass as `delegation.usage_scope`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether [`Self::end`] was called.
    pub fn has_ended(&self) -> bool {
        matches!(*self.spend.lock(), JobSpend::Ended(_))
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
