use crate::config::{RoleQuota, ServerConfig};
use crate::error::AppError;
use dashmap::{mapref::entry::Entry, DashMap};
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{oneshot, Semaphore};
use tokio_util::sync::CancellationToken;

/// Longest a caller waits for its job's result.
pub const JOB_TIMEOUT: Duration = Duration::from_secs(25);
/// Longest a job waits for a free express/heavy slot before being turned away. It outlasts one
/// job, so the first waiter of a lane always gets its turn. Together with `JOB_TIMEOUT` it stays
/// below the default HTTP request timeout of 60 s.
pub const QUEUE_WAIT: Duration = Duration::from_secs(30);
/// Largest estimated cost accepted for one job: what `JOB_TIMEOUT` can finish, with a margin.
pub const MAX_COST_MS: u64 = 20_000;
/// Jobs estimated at or below this run in the express lane.
const EXPRESS_MAX_MS: u64 = 500;

/// Why the engine did not return the job's own result.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EngineError {
    #[error("User quota exceeded")]
    QuotaExceeded,
    #[error("Compute capacity full")]
    CapacityFull,
    #[error("Execution timed out")]
    TimedOut,
    #[error("Worker panicked")]
    WorkerPanicked,
    #[error("Compute complexity limit exceeded. Estimated {0}ms exceeds maximum allowed limit of {MAX_COST_MS}ms; narrow the request")]
    TooCostly(u64),
}

impl From<EngineError> for AppError {
    fn from(e: EngineError) -> Self {
        let msg = e.to_string();
        match e {
            EngineError::QuotaExceeded => AppError::TooManyRequests(msg),
            EngineError::CapacityFull => AppError::ServiceUnavailable(msg),
            EngineError::TimedOut => AppError::GatewayTimeout(msg),
            EngineError::WorkerPanicked => AppError::InternalServerError(msg),
            EngineError::TooCostly(_) => AppError::LimitExceeded(msg),
        }
    }
}

#[derive(Clone, Copy)]
enum Lane {
    Express,
    Heavy,
}

/// One user's jobs in flight, indexed by `Lane`.
pub type LaneCounts = [usize; 2];

/// Counts one job against its user until dropped. Users with nothing in flight have no entry.
struct UserPermit {
    in_flight: Arc<DashMap<String, LaneCounts>>,
    user_id: String,
    lane: Lane,
}

impl Drop for UserPermit {
    fn drop(&mut self) {
        // One entry guard for both steps, so no acquisition can slip in between.
        if let Entry::Occupied(mut user) = self.in_flight.entry(self.user_id.clone()) {
            user.get_mut()[self.lane as usize] -= 1;
            if user.get().iter().all(|&n| n == 0) {
                user.remove();
            }
        }
    }
}

#[derive(Clone)]
pub struct AstreaComputeEngine {
    pub express_pool: Arc<ThreadPool>,
    pub heavy_pool: Arc<ThreadPool>,
    pub express_limit: Arc<Semaphore>,
    pub heavy_limit: Arc<Semaphore>,
    /// Jobs in flight per user; holds only users with work in flight.
    pub user_limits: Arc<DashMap<String, LaneCounts>>,
    pub job_quota: RoleQuota,
    /// How long a job may wait for a free pool slot (bounds queueing behind long jobs).
    pub queue_wait: Duration,
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

fn build_pool(lane: &'static str, threads: usize) -> Arc<ThreadPool> {
    Arc::new(
        ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(move |i| format!("rayon-{lane}-{i}"))
            // Without a handler, a panic escaping a spawned job aborts the process.
            .panic_handler(move |payload| {
                tracing::error!(lane, panic = panic_message(&*payload), "Rayon job panicked");
            })
            .build()
            .unwrap_or_else(|e| panic!("Failed to build {lane} Rayon thread pool: {e}")),
    )
}

impl AstreaComputeEngine {
    pub fn new(config: &ServerConfig) -> Self {
        Self {
            express_pool: build_pool("express", config.express_cores),
            heavy_pool: build_pool("heavy", config.heavy_cores),
            express_limit: Arc::new(Semaphore::new(config.express_cores)),
            heavy_limit: Arc::new(Semaphore::new(config.heavy_cores)),
            user_limits: Arc::new(DashMap::new()),
            job_quota: config.compute_job_quota.clone(),
            queue_wait: QUEUE_WAIT,
        }
    }

    /// Estimated cost of an all-pairs conjunction search, or an error if it is over the limit.
    ///
    /// Every satellite is propagated at every step, and every pair is compared at every step.
    /// Both constants were measured on one core (release build, 600-5000 satellites, 1-72 h).
    pub fn estimate_complexity(
        num_satellites: usize,
        duration_days: f64,
        step_seconds: f64,
    ) -> Result<u64, AppError> {
        for (name, value) in [
            ("duration_days", duration_days),
            ("step_seconds", step_seconds),
        ] {
            if !(value.is_finite() && value > 0.0) {
                return Err(AppError::BadRequest(format!(
                    "{name} must be greater than 0"
                )));
            }
        }
        const PROPAGATION_MS: f64 = 0.002;
        const PAIR_STEP_MS: f64 = 0.000_012;
        let satellites = num_satellites as f64;
        let pairs = satellites * (satellites - 1.0).max(0.0) / 2.0;
        let steps = duration_days * 86400.0 / step_seconds;

        let estimated_ms = (steps * (satellites * PROPAGATION_MS + pairs * PAIR_STEP_MS)) as u64;
        Ok(Self::check_cost(estimated_ms)?)
    }

    fn check_cost(estimated_ms: u64) -> Result<u64, EngineError> {
        if estimated_ms > MAX_COST_MS {
            return Err(EngineError::TooCostly(estimated_ms));
        }
        Ok(estimated_ms)
    }

    /// Admits a job if the user is below both their role quota (all lanes together) and their
    /// share of the lane: all slots but one, so that no user can fill a lane alone. A lane with a
    /// single slot is shared by turns, because each user has one place in its first-come queue.
    fn acquire_user(
        &self,
        user_id: String,
        user_role: &str,
        lane: Lane,
        lane_size: usize,
    ) -> Result<UserPermit, EngineError> {
        let quota = self.job_quota.for_role(user_role);
        let lane_share = lane_size.saturating_sub(1).max(1);
        // The entry guard holds the shard lock, so check and increment are atomic.
        match self.user_limits.entry(user_id.clone()) {
            Entry::Occupied(mut user) => {
                let counts = user.get_mut();
                if counts.iter().sum::<usize>() >= quota || counts[lane as usize] >= lane_share {
                    return Err(EngineError::QuotaExceeded);
                }
                counts[lane as usize] += 1;
            }
            // Quotas are positive, so a user's first job always fits.
            Entry::Vacant(user) => {
                let mut counts = LaneCounts::default();
                counts[lane as usize] = 1;
                user.insert(counts);
            }
        }
        Ok(UserPermit {
            in_flight: self.user_limits.clone(),
            user_id,
            lane,
        })
    }

    /// Per-user quota, swimlane choice, Rayon handoff and timeout, with no caching.
    /// Outer `Err` is an engine failure (cost, quota, capacity, timeout, panic); the
    /// closure's own result comes back untouched in the inner `Result`.
    ///
    /// The job owns its user and lane slots until it really stops: a caller that times out
    /// or disconnects cancels the token but does not free the slot under a running job.
    pub async fn run<T, E, F>(
        &self,
        estimated_ms: u64,
        user_id: String,
        user_role: String,
        compute_closure: F,
    ) -> Result<Result<T, E>, EngineError>
    where
        T: Send + 'static,
        E: Send + 'static,
        F: FnOnce(CancellationToken) -> Result<T, E> + Send + 'static,
    {
        Self::check_cost(estimated_ms)?;

        // Swimlane routing (Rayon pool selection based on estimated_ms)
        let (lane, pool, slots) = if estimated_ms <= EXPRESS_MAX_MS {
            (Lane::Express, &self.express_pool, &self.express_limit)
        } else {
            (Lane::Heavy, &self.heavy_pool, &self.heavy_limit)
        };
        let user_permit =
            self.acquire_user(user_id, &user_role, lane, pool.current_num_threads())?;
        let lane_permit = tokio::time::timeout(self.queue_wait, slots.clone().acquire_owned())
            .await
            .map_err(|_| EngineError::CapacityFull)?
            .map_err(|_| EngineError::CapacityFull)?;

        let (tx, rx) = oneshot::channel();
        let cancel_token = CancellationToken::new();
        let job_token = cancel_token.clone();
        // Cancels the job when this future ends: timeout, or the caller went away.
        let _drop_guard = cancel_token.drop_guard();

        pool.spawn(move || {
            let slots = (user_permit, lane_permit);
            // Nobody is waiting for a job cancelled while it was queued.
            if job_token.is_cancelled() {
                return;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| compute_closure(job_token)));
            drop(slots);
            let _ = tx.send(outcome.map_err(|payload| {
                tracing::error!(panic = panic_message(&*payload), "Compute job panicked");
                EngineError::WorkerPanicked
            }));
        });

        tokio::time::timeout(JOB_TIMEOUT, rx)
            .await
            .map_err(|_| EngineError::TimedOut)?
            .map_err(|_| EngineError::WorkerPanicked)?
    }
}
