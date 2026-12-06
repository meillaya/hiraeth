//! Provider-run state machine, attempt counters, idempotency keys, and the
//! canonical job queue over the `hiraeth_store` `jobs` table.

use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Default retry budget for one run.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

/// Lifecycle state of one provider run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Planned,
    Fetching,
    Normalized,
    Validated,
    Staged,
    Applying,
    Applied,
    Failed,
    Quarantined,
}

impl RunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Fetching => "fetching",
            Self::Normalized => "normalized",
            Self::Validated => "validated",
            Self::Staged => "staged",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Failed => "failed",
            Self::Quarantined => "quarantined",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "planned" => Some(Self::Planned),
            "fetching" => Some(Self::Fetching),
            "normalized" => Some(Self::Normalized),
            "validated" => Some(Self::Validated),
            "staged" => Some(Self::Staged),
            "applying" => Some(Self::Applying),
            "applied" => Some(Self::Applied),
            "failed" => Some(Self::Failed),
            "quarantined" => Some(Self::Quarantined),
            _ => None,
        }
    }

    /// Applied and quarantined runs cannot change again.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Applied | Self::Quarantined)
    }

    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Failed)
    }

    pub const fn phase(self) -> Option<RunStage> {
        match self {
            Self::Planned => Some(RunStage::Planning),
            Self::Fetching => Some(RunStage::Fetching),
            Self::Normalized => Some(RunStage::Normalizing),
            Self::Validated => Some(RunStage::Validating),
            Self::Staged => Some(RunStage::Staging),
            Self::Applying => Some(RunStage::Applying),
            Self::Applied | Self::Failed | Self::Quarantined => None,
        }
    }

    pub const fn can_transition_to(self, next: Self) -> bool {
        match self {
            Self::Planned => matches!(next, Self::Fetching),
            Self::Fetching => matches!(next, Self::Normalized),
            Self::Normalized => matches!(next, Self::Validated),
            Self::Validated => matches!(next, Self::Staged),
            Self::Staged => matches!(next, Self::Applying),
            Self::Applying => matches!(next, Self::Applied),
            Self::Failed => matches!(next, Self::Fetching),
            Self::Applied | Self::Quarantined => false,
        }
    }
}

/// The stage that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStage {
    Planning,
    Fetching,
    Normalizing,
    Validating,
    Staging,
    Applying,
}

impl RunStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Fetching => "fetching",
            Self::Normalizing => "normalizing",
            Self::Validating => "validating",
            Self::Staging => "staging",
            Self::Applying => "applying",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "planning" => Some(Self::Planning),
            "fetching" => Some(Self::Fetching),
            "normalizing" => Some(Self::Normalizing),
            "validating" => Some(Self::Validating),
            "staging" => Some(Self::Staging),
            "applying" => Some(Self::Applying),
            _ => None,
        }
    }
}

/// Failure detail recorded on a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunError {
    pub stage: RunStage,
    pub message: String,
    pub occurred_at: i64,
}

/// One durable provider run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRun {
    pub id: String,
    pub provider: String,
    pub idempotency_key: String,
    pub state: RunState,
    pub attempts: u32,
    pub max_attempts: u32,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub source_count: u64,
    pub candidate_count: u64,
    pub finding_count: u64,
    pub error: Option<RunError>,
    pub quarantine_reason: Option<String>,
}

impl ProviderRun {
    pub fn new(provider: &str, idempotency_key: &str, now: i64) -> Result<Self> {
        let provider = provider.trim();
        let idempotency_key = idempotency_key.trim();
        if provider.is_empty() {
            bail!("provider is required");
        }
        if idempotency_key.is_empty() {
            bail!("idempotency key is required");
        }
        Ok(Self {
            id: run_id(provider, idempotency_key),
            provider: provider.to_string(),
            idempotency_key: idempotency_key.to_string(),
            state: RunState::Planned,
            attempts: 0,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            created_at: now,
            updated_at: now,
            started_at: None,
            finished_at: None,
            source_count: 0,
            candidate_count: 0,
            finding_count: 0,
            error: None,
            quarantine_reason: None,
        })
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }

    pub fn can_retry(&self) -> bool {
        self.state == RunState::Failed && self.attempts < self.max_attempts
    }

    /// Start (or retry) the fetch stage and increment the attempt counter.
    pub fn begin(&mut self, now: i64) -> Result<()> {
        if !matches!(self.state, RunState::Planned | RunState::Failed) {
            bail!("run {} cannot begin from {}", self.id, self.state.as_str());
        }
        if self.state == RunState::Failed && !self.can_retry() {
            bail!("run {} exhausted {} attempts", self.id, self.max_attempts);
        }
        self.attempts += 1;
        self.state = RunState::Fetching;
        self.updated_at = now;
        self.started_at.get_or_insert(now);
        self.finished_at = None;
        self.error = None;
        self.quarantine_reason = None;
        Ok(())
    }

    /// Advance to the next ordered stage.
    pub fn advance(&mut self, now: i64) -> Result<RunState> {
        let next = match self.state {
            RunState::Fetching => RunState::Normalized,
            RunState::Normalized => RunState::Validated,
            RunState::Validated => RunState::Staged,
            RunState::Staged => RunState::Applying,
            RunState::Applying => RunState::Applied,
            other => bail!("run {} cannot advance from {}", self.id, other.as_str()),
        };
        self.transition(next, now)?;
        Ok(next)
    }

    /// Move to a non-failure state, checking the transition table.
    pub fn transition(&mut self, next: RunState, now: i64) -> Result<()> {
        if matches!(next, RunState::Failed | RunState::Quarantined) {
            bail!("use fail or quarantine to enter {}", next.as_str());
        }
        if !self.state.can_transition_to(next) {
            bail!(
                "invalid run transition {} -> {}",
                self.state.as_str(),
                next.as_str()
            );
        }
        self.state = next;
        self.updated_at = now;
        if next == RunState::Applied {
            self.finished_at = Some(now);
        }
        Ok(())
    }

    /// Record a failure at the stage that failed.
    pub fn fail(&mut self, stage: RunStage, message: impl Into<String>, now: i64) -> Result<()> {
        if self.state.is_terminal() {
            bail!("run {} is terminal", self.id);
        }
        self.state = RunState::Failed;
        self.error = Some(RunError {
            stage,
            message: message.into(),
            occurred_at: now,
        });
        self.finished_at = Some(now);
        self.updated_at = now;
        Ok(())
    }

    /// Quarantine a run so it cannot be retried automatically.
    pub fn quarantine(&mut self, reason: impl Into<String>, now: i64) -> Result<()> {
        if self.state.is_terminal() {
            bail!("run {} is terminal", self.id);
        }
        self.state = RunState::Quarantined;
        self.quarantine_reason = Some(reason.into());
        self.finished_at = Some(now);
        self.updated_at = now;
        Ok(())
    }

    /// Record phase counts.
    pub fn record_counts(
        &mut self,
        source_count: u64,
        candidate_count: u64,
        finding_count: u64,
        now: i64,
    ) {
        self.source_count = source_count;
        self.candidate_count = candidate_count;
        self.finding_count = finding_count;
        self.updated_at = now;
    }
}

/// Build the idempotency key for a provider dataset checksum.
pub fn idempotency_key(provider: &str, content_checksum: &str) -> String {
    format!("{}:{}", provider.trim(), content_checksum.trim())
}

/// Deterministic UUIDv5 run id from provider and idempotency key.
pub fn run_id(provider: &str, idempotency_key: &str) -> String {
    let key = format!(
        "hiraeth:ingest:run:{}:{}",
        provider.trim(),
        idempotency_key.trim()
    );
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
}

/// Durable provider-run storage boundary.
pub trait RunStore {
    fn get(&self, id: &str) -> Result<Option<ProviderRun>>;
    fn find_by_idempotency_key(
        &self,
        provider: &str,
        idempotency_key: &str,
    ) -> Result<Option<ProviderRun>>;
    fn put(&mut self, run: &ProviderRun) -> Result<()>;
    fn list(&self, provider: Option<&str>) -> Result<Vec<ProviderRun>>;
    fn active_for_provider(&self, provider: &str) -> Result<Option<ProviderRun>>;
}

/// Enqueue a run once per `(provider, idempotency key)`.
///
/// Returns `(run, created)`; a repeated key returns the existing run and
/// `created == false`.
pub fn enqueue<S: RunStore + ?Sized>(
    store: &mut S,
    provider: &str,
    idempotency_key: &str,
    now: i64,
) -> Result<(ProviderRun, bool)> {
    if let Some(existing) = store.find_by_idempotency_key(provider, idempotency_key)? {
        return Ok((existing, false));
    }
    let run = ProviderRun::new(provider, idempotency_key, now)?;
    store.put(&run)?;
    Ok((run, true))
}

/// In-memory [`RunStore`] for tests and dry runs.
#[derive(Debug, Default)]
pub struct MemoryRunStore {
    runs: BTreeMap<String, ProviderRun>,
}

impl MemoryRunStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.runs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }
}

impl RunStore for MemoryRunStore {
    fn get(&self, id: &str) -> Result<Option<ProviderRun>> {
        Ok(self.runs.get(id).cloned())
    }

    fn find_by_idempotency_key(
        &self,
        provider: &str,
        idempotency_key: &str,
    ) -> Result<Option<ProviderRun>> {
        Ok(self
            .runs
            .values()
            .find(|run| run.provider == provider && run.idempotency_key == idempotency_key)
            .cloned())
    }

    fn put(&mut self, run: &ProviderRun) -> Result<()> {
        self.runs.insert(run.id.clone(), run.clone());
        Ok(())
    }

    fn list(&self, provider: Option<&str>) -> Result<Vec<ProviderRun>> {
        let mut runs = self
            .runs
            .values()
            .filter(|run| provider.is_none_or(|provider| run.provider == provider))
            .cloned()
            .collect::<Vec<_>>();
        runs.sort_by(|left, right| {
            (left.created_at, left.id.as_str()).cmp(&(right.created_at, right.id.as_str()))
        });
        Ok(runs)
    }

    fn active_for_provider(&self, provider: &str) -> Result<Option<ProviderRun>> {
        Ok(self
            .runs
            .values()
            .filter(|run| run.provider == provider && !run.state.is_terminal())
            .max_by_key(|run| (run.updated_at, run.created_at))
            .cloned())
    }
}

// ---------------------------------------------------------------------------
// Canonical job queue over `hiraeth_store`'s existing `jobs` table.

/// State of a durable queue job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Ready,
    Running,
    Done,
    Failed,
}

impl JobState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ready" => Some(Self::Ready),
            "running" => Some(Self::Running),
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }
}

/// One durable job row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub kind: String,
    pub payload: Value,
    pub state: JobState,
    pub run_at: i64,
    pub attempts: u32,
    pub max_attempts: u32,
    pub idempotency_key: Option<String>,
    pub lease_owner: Option<String>,
    pub lease_until: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A job to enqueue.
#[derive(Debug, Clone)]
pub struct NewJob {
    pub kind: String,
    pub payload: Value,
    pub idempotency_key: Option<String>,
    pub run_at: i64,
    pub max_attempts: u32,
}

impl NewJob {
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self {
            kind: kind.into(),
            payload,
            idempotency_key: None,
            run_at: 0,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }

    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    pub fn at(mut self, run_at: i64) -> Self {
        self.run_at = run_at;
        self
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts;
        self
    }
}

/// Queue operations over the canonical `jobs` table.
pub trait JobStore {
    /// Insert a job once per `(kind, idempotency_key)`.
    fn enqueue(&mut self, job: &NewJob, now: i64) -> Result<(Job, bool)>;
    /// Claim one ready job or an expired running job.
    fn claim(&mut self, now: i64, lease_seconds: i64) -> Result<Option<Job>>;
    /// Claim one job whose kind is in `kinds` (empty means any kind).
    fn claim_kinds(&mut self, now: i64, lease_seconds: i64, kinds: &[&str]) -> Result<Option<Job>>;
    /// Complete a claimed job. Compare-and-set on the lease owner.
    fn complete(&mut self, id: &str, owner: &str, now: i64) -> Result<()>;
    /// Fail a claimed job. Retries until `max_attempts` is exhausted.
    fn fail(
        &mut self,
        id: &str,
        owner: &str,
        error: &str,
        now: i64,
        retry_delay_seconds: i64,
    ) -> Result<JobState>;
    fn get(&self, id: &str) -> Result<Option<Job>>;
    fn list(&self, state: Option<JobState>) -> Result<Vec<Job>>;
}

const JOB_COLUMNS: &str = "id, kind, payload_json, state, run_at, attempts, max_attempts,
     idempotency_key, lease_owner, lease_until, last_error, created_at, updated_at";

struct RawJob {
    id: Vec<u8>,
    kind: String,
    payload_json: String,
    state: String,
    run_at: i64,
    attempts: i64,
    max_attempts: i64,
    idempotency_key: Option<String>,
    lease_owner: Option<String>,
    lease_until: Option<i64>,
    last_error: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl RawJob {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            payload_json: row.get(2)?,
            state: row.get(3)?,
            run_at: row.get(4)?,
            attempts: row.get(5)?,
            max_attempts: row.get(6)?,
            idempotency_key: row.get(7)?,
            lease_owner: row.get(8)?,
            lease_until: row.get(9)?,
            last_error: row.get(10)?,
            created_at: row.get(11)?,
            updated_at: row.get(12)?,
        })
    }

    fn into_job(self) -> Result<Job> {
        Ok(Job {
            id: Uuid::from_slice(&self.id)
                .context("job id is not a UUID")?
                .to_string(),
            kind: self.kind,
            payload: serde_json::from_str(&self.payload_json).context("parse job payload")?,
            state: JobState::parse(&self.state)
                .with_context(|| format!("unknown job state {}", self.state))?,
            run_at: self.run_at,
            attempts: u32::try_from(self.attempts).context("job attempts out of range")?,
            max_attempts: u32::try_from(self.max_attempts)
                .context("job max_attempts out of range")?,
            idempotency_key: self.idempotency_key,
            lease_owner: self.lease_owner,
            lease_until: self.lease_until,
            last_error: self.last_error,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

fn read_job(conn: &rusqlite::Connection, id: &str) -> Result<Option<Job>> {
    let sql = format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?1");
    let id = job_id_bytes(id)?;
    let raw = conn
        .query_row(&sql, params![id], RawJob::from_row)
        .optional()
        .context("read job")?;
    raw.map(RawJob::into_job).transpose()
}

fn job_id_bytes(id: &str) -> Result<Vec<u8>> {
    Ok(Uuid::parse_str(id)
        .with_context(|| format!("job id {id} is not a UUID"))?
        .as_bytes()
        .to_vec())
}

fn unique_violation(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(code, _)) => {
            code.code == rusqlite::ErrorCode::ConstraintViolation
        }
        _ => false,
    }
}

impl JobStore for Store {
    fn enqueue(&mut self, job: &NewJob, now: i64) -> Result<(Job, bool)> {
        let kind = job.kind.trim();
        if kind.is_empty() {
            bail!("job kind is required");
        }
        if job.max_attempts == 0 {
            bail!("job max_attempts must be positive");
        }
        let payload = serde_json::to_string(&job.payload).context("serialize job payload")?;
        let run_at = if job.run_at == 0 { now } else { job.run_at };
        let key = job
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty());

        let tx = self
            .conn
            .transaction()
            .context("begin job enqueue transaction")?;
        if let Some(key) = key {
            let existing_sql =
                format!("SELECT {JOB_COLUMNS} FROM jobs WHERE kind = ?1 AND idempotency_key = ?2");
            if let Some(raw) = tx
                .query_row(&existing_sql, params![kind, key], RawJob::from_row)
                .optional()
                .context("lookup idempotent job")?
            {
                tx.commit().context("commit job enqueue lookup")?;
                return Ok((raw.into_job()?, false));
            }
        }

        let id = match key {
            Some(key) => Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("hiraeth:job:{kind}:{key}").as_bytes(),
            )
            .to_string(),
            None => Uuid::new_v4().to_string(),
        };
        let id_bytes = job_id_bytes(&id)?;

        let insert = if key.is_some() {
            "INSERT OR IGNORE INTO jobs(
                 id, kind, payload_json, state, run_at, attempts, max_attempts,
                 idempotency_key, lease_owner, lease_until, last_error, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'ready', ?4, 0, ?5, ?6, NULL, NULL, NULL, ?7, ?7)"
        } else {
            "INSERT INTO jobs(
                 id, kind, payload_json, state, run_at, attempts, max_attempts,
                 idempotency_key, lease_owner, lease_until, last_error, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'ready', ?4, 0, ?5, NULL, NULL, NULL, NULL, ?6, ?6)"
        };
        let changed = match key {
            Some(key) => tx
                .execute(
                    insert,
                    params![id_bytes, kind, payload, run_at, job.max_attempts, key, now],
                )
                .context("enqueue job")?,
            None => tx
                .execute(
                    insert,
                    params![id_bytes, kind, payload, run_at, job.max_attempts, now],
                )
                .context("enqueue job")?,
        };

        let stored = if changed == 1 {
            read_job(&tx, &id)?.context("enqueued job disappeared")?
        } else if let Some(key) = key {
            let sql =
                format!("SELECT {JOB_COLUMNS} FROM jobs WHERE kind = ?1 AND idempotency_key = ?2");
            let raw = tx
                .query_row(&sql, params![kind, key], RawJob::from_row)
                .context("read idempotent job")?;
            raw.into_job()?
        } else {
            bail!("job insert was ignored without an idempotency key");
        };
        tx.commit().context("commit job enqueue")?;
        Ok((stored, changed == 1))
    }

    fn claim(&mut self, now: i64, lease_seconds: i64) -> Result<Option<Job>> {
        claim_job(&mut self.conn, now, lease_seconds, &[])
    }

    fn claim_kinds(&mut self, now: i64, lease_seconds: i64, kinds: &[&str]) -> Result<Option<Job>> {
        claim_job(&mut self.conn, now, lease_seconds, kinds)
    }

    fn complete(&mut self, id: &str, owner: &str, now: i64) -> Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE jobs SET state = 'done', lease_owner = NULL, lease_until = NULL,
                     updated_at = ?1
                 WHERE id = ?2 AND state = 'running' AND lease_owner = ?3",
                params![now, job_id_bytes(id)?, owner],
            )
            .context("complete job")?;
        if changed != 1 {
            bail!("job {id} is not claimed by owner {owner}");
        }
        Ok(())
    }

    fn fail(
        &mut self,
        id: &str,
        owner: &str,
        error: &str,
        now: i64,
        retry_delay_seconds: i64,
    ) -> Result<JobState> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin job failure transaction")?;
        let current = tx
            .query_row(
                "SELECT state, attempts, max_attempts, lease_owner FROM jobs WHERE id = ?1",
                params![job_id_bytes(id)?],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .context("read job failure state")?;
        let Some((state, attempts, max_attempts, lease_owner)) = current else {
            bail!("job {id} does not exist");
        };
        if state != "running" || lease_owner.as_deref() != Some(owner) {
            bail!("job {id} is not claimed by owner {owner}");
        }
        let next = if attempts >= max_attempts {
            JobState::Failed
        } else {
            JobState::Ready
        };
        let run_at = if next == JobState::Ready {
            now.saturating_add(retry_delay_seconds.max(0))
        } else {
            now
        };
        let changed = tx
            .execute(
                "UPDATE jobs SET state = ?1, run_at = ?2, lease_owner = NULL, lease_until = NULL,
                     last_error = ?3, updated_at = ?4
                 WHERE id = ?5 AND state = 'running' AND lease_owner = ?6",
                params![next.as_str(), run_at, error, now, job_id_bytes(id)?, owner],
            )
            .context("record job failure")?;
        if changed != 1 {
            bail!("job failure compare-and-set failed for {id}");
        }
        tx.commit().context("commit job failure")?;
        Ok(next)
    }

    fn get(&self, id: &str) -> Result<Option<Job>> {
        read_job(&self.conn, id)
    }

    fn list(&self, state: Option<JobState>) -> Result<Vec<Job>> {
        let mut jobs = Vec::new();
        match state {
            Some(state) => {
                let sql = format!(
                    "SELECT {JOB_COLUMNS} FROM jobs WHERE state = ?1
                     ORDER BY run_at, created_at, id"
                );
                let mut statement = self.conn.prepare(&sql).context("prepare job list")?;
                let mut rows = statement
                    .query(params![state.as_str()])
                    .context("query job list")?;
                while let Some(row) = rows.next().context("read job list")? {
                    jobs.push(RawJob::from_row(row)?.into_job()?);
                }
            }
            None => {
                let sql = format!("SELECT {JOB_COLUMNS} FROM jobs ORDER BY run_at, created_at, id");
                let mut statement = self.conn.prepare(&sql).context("prepare job list")?;
                let mut rows = statement.query([]).context("query job list")?;
                while let Some(row) = rows.next().context("read job list")? {
                    jobs.push(RawJob::from_row(row)?.into_job()?);
                }
            }
        }
        Ok(jobs)
    }
}

// Keep this helper available for callers that map a database constraint error
// from an alternate enqueue implementation.
pub fn is_job_unique_violation(error: &anyhow::Error) -> bool {
    unique_violation(error)
}

fn claim_job(
    conn: &mut Connection,
    now: i64,
    lease_seconds: i64,
    kinds: &[&str],
) -> Result<Option<Job>> {
    let lease_until = now.saturating_add(lease_seconds.max(1));
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin job claim transaction")?;

    // Crash recovery: an expired lease that already used every attempt can
    // never run again, so make that state explicit before claiming.
    tx.execute(
        "UPDATE jobs SET state = 'failed', lease_owner = NULL, lease_until = NULL,
             last_error = COALESCE(last_error, 'lease expired after max attempts'),
             updated_at = ?1
         WHERE state = 'running' AND lease_until IS NOT NULL AND lease_until <= ?1
           AND attempts >= max_attempts",
        params![now],
    )
    .context("recover exhausted leases")?;
    tx.execute(
        "UPDATE jobs SET state = 'failed', lease_owner = NULL, lease_until = NULL,
             last_error = COALESCE(last_error, 'retry limit exhausted'),
             updated_at = ?1
         WHERE state = 'ready' AND attempts >= max_attempts",
        params![now],
    )
    .context("recover exhausted ready jobs")?;

    let mut sql = format!(
        "SELECT {JOB_COLUMNS} FROM jobs
         WHERE ((state = 'ready' AND run_at <= ?1)
             OR (state = 'running' AND lease_until IS NOT NULL AND lease_until <= ?1))
           AND attempts < max_attempts"
    );
    let mut args = vec![rusqlite::types::Value::Integer(now)];
    if !kinds.is_empty() {
        sql.push_str(" AND kind IN (");
        for (index, kind) in kinds.iter().enumerate() {
            if index > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("?{}", index + 2));
            args.push(rusqlite::types::Value::Text((*kind).to_string()));
        }
        sql.push(')');
    }
    sql.push_str(" ORDER BY run_at, created_at, id LIMIT 1");
    let candidate = tx
        .query_row(&sql, rusqlite::params_from_iter(args), RawJob::from_row)
        .optional()
        .context("select job claim")?;
    let Some(candidate) = candidate else {
        tx.commit().context("commit empty job claim")?;
        return Ok(None);
    };

    let owner = Uuid::new_v4().to_string();
    let changed = tx
        .execute(
            "UPDATE jobs SET state = 'running', attempts = attempts + 1,
                 lease_owner = ?1, lease_until = ?2, last_error = NULL, updated_at = ?3
             WHERE id = ?4
               AND ((state = 'ready' AND run_at <= ?3)
                 OR (state = 'running' AND lease_until IS NOT NULL AND lease_until <= ?3))",
            params![owner, lease_until, now, candidate.id],
        )
        .context("claim job CAS")?;
    if changed != 1 {
        bail!(
            "job claim compare-and-set failed for {}",
            Uuid::from_slice(&candidate.id).context("claimed job id is not a UUID")?
        );
    }
    let candidate_id = Uuid::from_slice(&candidate.id)
        .context("claimed job id is not a UUID")?
        .to_string();
    let claimed = read_job(&tx, &candidate_id)?.context("claimed job disappeared")?;
    tx.commit().context("commit job claim")?;
    Ok(Some(claimed))
}

#[cfg(test)]
mod tests {
    use super::{
        JobState, JobStore, MemoryRunStore, NewJob, ProviderRun, RunStage, RunState, RunStore,
        enqueue, idempotency_key, run_id,
    };
    use hiraeth_store::Store;
    use serde_json::json;

    #[test]
    fn state_machine_happy_path() {
        let mut run = ProviderRun::new("test_press", "checksum", 100).expect("run");
        assert_eq!(run.state, RunState::Planned);
        assert_eq!(run.state.phase(), Some(RunStage::Planning));

        run.begin(101).expect("begin");
        assert_eq!(run.state, RunState::Fetching);
        assert_eq!(run.attempts, 1);
        assert_eq!(run.started_at, Some(101));

        for expected in [
            RunState::Normalized,
            RunState::Validated,
            RunState::Staged,
            RunState::Applying,
            RunState::Applied,
        ] {
            assert_eq!(
                run.advance(102 + expected as i64).expect("advance"),
                expected
            );
        }
        assert!(run.state.is_terminal());
        assert_eq!(run.finished_at, Some(108));
        assert_eq!(run.attempts, 1);
    }

    #[test]
    fn rejects_out_of_order_and_terminal_transitions() {
        let mut run = ProviderRun::new("test_press", "checksum", 100).expect("run");
        assert!(run.advance(101).is_err());
        run.begin(101).expect("begin");
        assert!(run.transition(RunState::Staged, 102).is_err());
        assert!(run.transition(RunState::Failed, 102).is_err());
        run.fail(RunStage::Fetching, "timeout", 102).expect("fail");
        assert_eq!(run.state, RunState::Failed);
        assert_eq!(
            run.error.as_ref().map(|error| error.stage),
            Some(RunStage::Fetching)
        );
        assert!(run.can_retry());
        run.begin(103).expect("retry");
        assert_eq!(run.attempts, 2);
        assert_eq!(run.state, RunState::Fetching);
        run.quarantine("bad source", 104).expect("quarantine");
        assert_eq!(run.state, RunState::Quarantined);
        assert!(!run.can_retry());
        assert!(run.advance(105).is_err());
    }

    #[test]
    fn attempt_budget_is_enforced() {
        let mut run = ProviderRun::new("test_press", "checksum", 100)
            .expect("run")
            .with_max_attempts(2);
        run.begin(101).expect("attempt one");
        run.fail(RunStage::Fetching, "first", 102)
            .expect("fail one");
        run.begin(103).expect("attempt two");
        assert_eq!(run.attempts, 2);
        run.fail(RunStage::Normalizing, "second", 104)
            .expect("fail two");
        assert!(!run.can_retry());
        assert!(run.begin(105).is_err());
    }

    #[test]
    fn enqueue_is_idempotent_per_key() {
        let mut store = MemoryRunStore::new();
        let key = idempotency_key("test_press", "checksum-a");
        let (first, created) = enqueue(&mut store, "test_press", &key, 100).expect("enqueue");
        assert!(created);
        let (second, created) = enqueue(&mut store, "test_press", &key, 200).expect("enqueue");
        assert!(!created);
        assert_eq!(first.id, second.id);
        assert_eq!(store.len(), 1);
        assert_eq!(
            store
                .find_by_idempotency_key("test_press", &key)
                .expect("lookup")
                .expect("run")
                .id,
            first.id
        );
        assert_eq!(run_id("test_press", &key), first.id);

        let (third, created) =
            enqueue(&mut store, "test_press", "checksum-b", 300).expect("enqueue");
        assert!(created);
        assert_ne!(third.id, first.id);
        assert_eq!(store.list(Some("test_press")).expect("list").len(), 2);
    }

    #[test]
    fn memory_store_tracks_active_run() {
        let mut store = MemoryRunStore::new();
        let (mut run, _) = enqueue(&mut store, "test_press", "a", 100).expect("enqueue");
        run.begin(101).expect("begin");
        store.put(&run).expect("put");
        let active = store
            .active_for_provider("test_press")
            .expect("active")
            .expect("run");
        assert_eq!(active.id, run.id);
        run.fail(RunStage::Fetching, "stop", 102).expect("fail");
        store.put(&run).expect("put");
        assert_eq!(
            store
                .active_for_provider("test_press")
                .expect("active")
                .expect("run")
                .state,
            RunState::Failed
        );
        run.quarantine("blocked", 103).expect("quarantine");
        store.put(&run).expect("put");
        assert!(
            store
                .active_for_provider("test_press")
                .expect("active")
                .is_none()
        );
    }

    fn queue_store() -> Store {
        Store::open_in_memory().expect("open canonical store")
    }

    #[test]
    fn one_claim_per_job() {
        let mut store = queue_store();
        let (job, created) = store
            .enqueue(&NewJob::new("ingest.apply", json!({"run": "one"})), 100)
            .expect("enqueue");
        assert!(created);
        assert_eq!(job.state, JobState::Ready);
        assert_eq!(job.attempts, 0);

        let claimed = store.claim(100, 30).expect("claim").expect("job");
        assert_eq!(claimed.id, job.id);
        assert_eq!(claimed.state, JobState::Running);
        assert_eq!(claimed.attempts, 1);
        assert_eq!(claimed.lease_until, Some(130));
        let owner = claimed.lease_owner.clone().expect("lease owner");

        assert!(
            store.claim(101, 30).expect("second claim").is_none(),
            "one live lease per job"
        );
        store.complete(&job.id, &owner, 102).expect("complete");
        assert_eq!(
            store.get(&job.id).expect("get").expect("job").state,
            JobState::Done
        );
        assert!(store.claim(103, 30).expect("claim done").is_none());
    }

    #[test]
    fn lease_expiry_reclaims_crashed_job() {
        let mut store = queue_store();
        let (job, _) = store
            .enqueue(&NewJob::new("ingest.apply", json!({})), 100)
            .expect("enqueue");
        let first = store.claim(100, 10).expect("claim").expect("job");
        assert_eq!(first.id, job.id);
        assert!(store.claim(105, 10).expect("live lease").is_none());

        let reclaimed = store.claim(111, 10).expect("reclaim").expect("job");
        assert_eq!(reclaimed.id, job.id);
        assert_eq!(reclaimed.attempts, 2);
        assert_ne!(reclaimed.lease_owner, first.lease_owner);
        let owner = reclaimed.lease_owner.expect("owner");
        store.complete(&job.id, &owner, 112).expect("complete");
    }

    #[test]
    fn retry_limit_transitions_to_failed() {
        let mut store = queue_store();
        let (job, _) = store
            .enqueue(
                &NewJob::new("ingest.apply", json!({})).with_max_attempts(2),
                100,
            )
            .expect("enqueue");

        let first = store.claim(100, 10).expect("claim").expect("job");
        let owner = first.lease_owner.expect("owner");
        let state = store
            .fail(&job.id, &owner, "transient", 101, 5)
            .expect("fail");
        assert_eq!(state, JobState::Ready);
        assert_eq!(store.get(&job.id).expect("get").expect("job").run_at, 106);

        let second = store.claim(106, 10).expect("claim").expect("job");
        let owner = second.lease_owner.expect("owner");
        let state = store
            .fail(&job.id, &owner, "still bad", 107, 5)
            .expect("fail");
        assert_eq!(state, JobState::Failed);
        let failed = store.get(&job.id).expect("get").expect("job");
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.attempts, 2);
        assert_eq!(failed.last_error.as_deref(), Some("still bad"));
        assert!(store.claim(108, 10).expect("claim").is_none());
    }

    #[test]
    fn idempotency_and_no_duplicate_side_effects() {
        let mut store = queue_store();
        let job = NewJob::new("ingest.apply", json!({"corpus": "x"}))
            .with_idempotency_key("test_press:checksum");
        let (first, created) = store.enqueue(&job, 100).expect("enqueue");
        assert!(created);
        let (same, created) = store.enqueue(&job, 200).expect("duplicate enqueue");
        assert!(!created);
        assert_eq!(same.id, first.id);
        assert_eq!(store.list(None).expect("list").len(), 1);

        let claimed = store.claim(100, 30).expect("claim").expect("job");
        let owner = claimed.lease_owner.expect("owner");
        store.complete(&first.id, &owner, 101).expect("complete");
        assert!(
            store.complete(&first.id, &owner, 102).is_err(),
            "stale completion must not duplicate side effects"
        );
        let (after, created) = store.enqueue(&job, 300).expect("enqueue after done");
        assert!(!created);
        assert_eq!(after.id, first.id);
        assert_eq!(after.state, JobState::Done);
        assert_eq!(store.list(None).expect("list").len(), 1);
    }

    #[test]
    fn future_jobs_and_state_filters_work() {
        let mut store = queue_store();
        let (early, _) = store
            .enqueue(&NewJob::new("a", json!({})).at(100), 100)
            .expect("enqueue early");
        let (late, _) = store
            .enqueue(&NewJob::new("b", json!({})).at(200), 100)
            .expect("enqueue late");
        let claimed = store.claim(100, 10).expect("claim").expect("job");
        assert_eq!(claimed.id, early.id);
        let owner = claimed.lease_owner.expect("owner");
        store.complete(&early.id, &owner, 101).expect("complete");
        assert!(store.claim(150, 10).expect("claim future").is_none());
        let claimed = store.claim(200, 10).expect("claim late").expect("job");
        assert_eq!(claimed.id, late.id);

        let done = store.list(Some(JobState::Done)).expect("done list");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, early.id);
        let running = store.list(Some(JobState::Running)).expect("running list");
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].id, late.id);
    }

    #[test]
    fn claim_kinds_skips_unrelated_jobs() {
        let mut store = queue_store();
        let (export, _) = store
            .enqueue(&NewJob::new("export-index", json!({})), 100)
            .expect("export job");
        let (ingest, _) = store
            .enqueue(&NewJob::new("ingest.apply", json!({})), 100)
            .expect("ingest job");

        let claimed = store
            .claim_kinds(100, 10, &["ingest.apply"])
            .expect("claim ingest")
            .expect("job");
        assert_eq!(claimed.id, ingest.id);
        let owner = claimed.lease_owner.expect("owner");
        store.complete(&ingest.id, &owner, 101).expect("complete");

        let claimed = store
            .claim_kinds(101, 10, &["ingest.apply"])
            .expect("claim again");
        assert!(claimed.is_none());
        assert_eq!(
            store.get(&export.id).expect("get").expect("job").state,
            JobState::Ready,
            "unrelated jobs remain ready"
        );
    }
}
