//! Cadence scheduling for provider sources.
//!
//! Fetching is G5, so the scheduler only creates idempotent `planned` provider
//! runs for due sources. A later fetchd/worker phase can claim those runs. An
//! existing non-terminal run suppresses new scheduling for that provider.

use crate::canonical::insert_run;
use crate::run::{JobStore, NewJob, ProviderRun, RunState};
use anyhow::{Context, Result};
use hiraeth_store::Store;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

/// One provider whose cadence window is due.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueProvider {
    pub provider: String,
    pub name: Option<String>,
    pub cadence_hours: u32,
    pub last_run_at: Option<i64>,
}

/// Scheduling result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleSummary {
    pub enabled: bool,
    pub due: usize,
    pub scheduled: usize,
    pub jobs_enqueued: usize,
    pub runs: Vec<ProviderRun>,
}

/// Return enabled providers whose cadence window is due and have no active run.
pub fn due_providers(store: &Store, now: i64, limit: usize) -> Result<Vec<DueProvider>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut statement = store
        .conn
        .prepare(
            "SELECT ps.provider, ps.name, ps.cadence_hours,
                    (SELECT MAX(COALESCE(r.finished_at, r.started_at, r.created_at))
                       FROM provider_runs r WHERE r.provider_source_id = ps.id),
                    (SELECT COUNT(*) FROM provider_runs r
                      WHERE r.provider_source_id = ps.id
                        AND r.status NOT IN ('applied', 'quarantined', 'failed'))
             FROM provider_sources ps
             WHERE ps.enabled = 1
             ORDER BY ps.provider
             LIMIT ?1",
        )
        .context("prepare due provider query")?;
    let rows = statement
        .query_map(params![limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .context("query due providers")?;
    let mut due = Vec::new();
    for row in rows {
        let (provider, name, cadence_hours, last_run_at, active) =
            row.context("read due provider")?;
        if active > 0 {
            continue;
        }
        let cadence_hours = u32::try_from(cadence_hours).context("cadence out of range")?;
        let interval = i64::from(cadence_hours.max(1)) * 3600;
        let is_due = last_run_at.is_none_or(|last| now.saturating_sub(last) >= interval);
        if is_due {
            due.push(DueProvider {
                provider,
                name,
                cadence_hours,
                last_run_at,
            });
        }
    }
    Ok(due)
}

/// Create idempotent planned runs for due providers.
pub fn schedule_due_providers(
    store: &mut Store,
    now: i64,
    kill_switch: bool,
    requested_by: &str,
) -> Result<ScheduleSummary> {
    schedule_due_providers_filtered(store, now, kill_switch, requested_by, None)
}

/// Schedule only providers in `allowed` when a filter is supplied.
pub fn schedule_due_providers_filtered(
    store: &mut Store,
    now: i64,
    kill_switch: bool,
    requested_by: &str,
    allowed: Option<&BTreeSet<String>>,
) -> Result<ScheduleSummary> {
    if kill_switch {
        return Ok(ScheduleSummary {
            enabled: false,
            due: 0,
            scheduled: 0,
            jobs_enqueued: 0,
            runs: Vec::new(),
        });
    }
    let due = due_providers(store, now, 500)?
        .into_iter()
        .filter(|provider| allowed.is_none_or(|allowed| allowed.contains(&provider.provider)))
        .collect::<Vec<_>>();
    let mut scheduled = Vec::new();
    let mut jobs_enqueued = 0usize;
    for provider in &due {
        let interval = i64::from(provider.cadence_hours.max(1)) * 3600;
        let window = now - now.rem_euclid(interval);
        let key = format!("cadence:{}:{window}", provider.provider);
        let source_id = crate::ids::provider_source_id(&provider.provider);
        let existing: Option<Vec<u8>> = store
            .conn
            .query_row(
                "SELECT id FROM provider_runs
                 WHERE provider_source_id = ?1 AND idempotency_key = ?2",
                params![&source_id[..], key],
                |row| row.get(0),
            )
            .ok();
        if existing.is_some() {
            continue;
        }
        let run = ProviderRun::new(&provider.provider, &key, now)?;
        let stored = insert_run(
            store,
            &run,
            Some(requested_by),
            &json!({
                "source": "cadence",
                "cadence_hours": provider.cadence_hours,
                "window_start": window,
                "fetch": "pending_g5",
            }),
            now,
        )?;
        if stored.state == RunState::Planned {
            let job = NewJob::new(
                "ingest.fetch",
                json!({
                    "provider_run_id": stored.id,
                    "provider": provider.provider,
                }),
            )
            .with_idempotency_key(format!("fetch:{}:{window}", provider.provider))
            .with_max_attempts(3);
            let (_, created) = store.enqueue(&job, now)?;
            if created {
                jobs_enqueued += 1;
            }
            scheduled.push(stored);
        }
    }
    Ok(ScheduleSummary {
        enabled: true,
        due: due.len(),
        scheduled: scheduled.len(),
        jobs_enqueued,
        runs: scheduled,
    })
}

#[cfg(test)]
mod tests {
    use super::{due_providers, schedule_due_providers};
    use crate::canonical::{ProviderSourceInput, save_run, upsert_provider_source};
    use crate::run::{JobStore, RunState};
    use hiraeth_store::Store;
    use serde_json::json;

    fn source() -> ProviderSourceInput {
        ProviderSourceInput {
            provider: "test_press".to_string(),
            name: Some("Test Press".to_string()),
            source_mode: "dataset".to_string(),
            manifest_path: None,
            manifest_checksum: None,
            base_uri: None,
            source_hosts: vec!["example.test".to_string()],
            cover_hosts: vec![],
            permission_basis: Some("fixture".to_string()),
            cover_cache_policy: Some("cache_allowed".to_string()),
            cadence_hours: 24,
            enabled: true,
            rate_limit: json!({}),
        }
    }

    #[test]
    fn schedules_once_per_cadence_window_and_respects_kill_switch() {
        let mut store = Store::open_in_memory().expect("store");
        let now = 1_700_000_000;
        upsert_provider_source(&mut store, &source(), now).expect("source");
        assert_eq!(due_providers(&store, now, 10).expect("due").len(), 1);

        let first = schedule_due_providers(&mut store, now, false, "test").expect("schedule");
        assert_eq!((first.due, first.scheduled, first.jobs_enqueued), (1, 1, 1));
        assert_eq!(first.runs[0].state, RunState::Planned);
        let jobs = store.list(None).expect("jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, "ingest.fetch");

        // The active planned run suppresses a second scheduling pass.
        let second = schedule_due_providers(&mut store, now + 5, false, "test").expect("schedule");
        assert_eq!((second.scheduled, second.jobs_enqueued), (0, 0));
        let killed = schedule_due_providers(&mut store, now + 10, true, "test").expect("kill");
        assert!(!killed.enabled);
        assert_eq!(killed.scheduled, 0);

        let mut run = first.runs[0].clone();
        run.state = RunState::Applied;
        run.finished_at = Some(now);
        run.updated_at = now;
        save_run(&mut store, &run).expect("complete run");

        // Same cadence window remains idempotent.
        let same_window =
            schedule_due_providers(&mut store, now + 60, false, "test").expect("schedule");
        assert_eq!(same_window.scheduled, 0);
        // Next cadence window schedules a new run.
        let next_window =
            schedule_due_providers(&mut store, now + 24 * 3600, false, "test").expect("schedule");
        assert_eq!((next_window.scheduled, next_window.jobs_enqueued), (1, 1));
        assert_ne!(next_window.runs[0].id, first.runs[0].id);
    }

    #[test]
    fn disabled_sources_are_never_due() {
        let mut store = Store::open_in_memory().expect("store");
        let mut input = source();
        input.enabled = false;
        upsert_provider_source(&mut store, &input, 100).expect("source");
        assert!(due_providers(&store, 100, 10).expect("due").is_empty());
        let summary = schedule_due_providers(&mut store, 100, false, "test").expect("schedule");
        assert_eq!(summary.scheduled, 0);
    }
}
