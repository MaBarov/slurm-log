//! Diagnostic and lifecycle tools: doctor, refresh, wait, pending
//! explanation, and scheduler probes.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::{
    McpServer,
    adoption::{AdoptionEntry, adoption_sha, append_adoption},
    audit,
    helpers::*,
};
use crate::{bank, config::Config, model::Job, slurm};

const WAIT_SLEEP_SLICE: Duration = Duration::from_millis(200);
const WAIT_LOG_WINDOW_BYTES: usize = 256 * 1024;
const PARTITION_ROWS_LIMIT: usize = 2_000;
const SLOW_PROBE_THRESHOLD_MS: u64 = 2_000;

impl McpServer {
    /// End-to-end health and actionable diagnostics for AI agents:
    /// runs real `squeue`, `sacct`, and `sinfo` probes per cluster with timing
    /// and summarizes active jobs/pending reasons, recent 1h accounting outcomes,
    /// partition/CPU/GRES capacity, daemon error details, bank health, and
    /// prioritized `insights`.
    pub(crate) fn doctor(&self) -> Result<Value> {
        let mut cluster_checks = Vec::new();
        let mut warnings = Vec::new();
        let mut insights = Vec::new();
        let mut scheduler_ok = true;
        let mut any_degraded = false;
        let mut total_active_jobs = 0usize;
        let mut total_pending_jobs = 0usize;

        for cluster in &self.config.clusters {
            let squeue_start = Instant::now();
            let squeue_raw = check_squeue(&self.config, cluster);
            let squeue_ms = squeue_start.elapsed().as_millis() as u64;

            let (sacct_raw, sacct_ms) = if cluster.accounting {
                let start = Instant::now();
                let res = check_sacct(&self.config, cluster);
                (Some(res), Some(start.elapsed().as_millis() as u64))
            } else {
                (None, None)
            };

            let sinfo_start = Instant::now();
            let sinfo_raw = check_sinfo(&self.config, cluster);
            let sinfo_ms = sinfo_start.elapsed().as_millis() as u64;

            let squeue_flag = squeue_raw
                .as_ref()
                .map(|_| true)
                .map_err(|e| anyhow::anyhow!("{e:#}"));
            let sacct_flag = sacct_raw.as_ref().map(|r| {
                r.as_ref()
                    .map(|_| true)
                    .map_err(|e| anyhow::anyhow!("{e:#}"))
            });
            let sinfo_flag = sinfo_raw
                .as_ref()
                .map(|_| true)
                .map_err(|e| anyhow::anyhow!("{e:#}"));

            let mut cluster_warnings = Vec::new();
            let mut config_notes = Vec::new();
            if let Err(err) = &squeue_raw {
                cluster_warnings.push(format!(
                    "squeue probe failed: {}",
                    bounded_line(&format!("{err:#}"), 120)
                ));
                warnings.push(format!("{}: squeue probe failed", cluster.name));
                insights.push(doctor_insight(
                    "error",
                    "scheduler",
                    Some(&cluster.name),
                    "squeue failed — live job listing and waiting are impacted.",
                    if cluster.remote() {
                        "Verify SSH connectivity and Slurm availability on this host."
                    } else {
                        "Verify local Slurm CLI (squeue) and controller reachability."
                    },
                ));
            }
            if let Err(err) = &sinfo_raw {
                cluster_warnings.push(format!(
                    "sinfo probe failed: {}",
                    bounded_line(&format!("{err:#}"), 120)
                ));
                warnings.push(format!("{}: sinfo probe failed", cluster.name));
                insights.push(doctor_insight(
                    "error",
                    "scheduler",
                    Some(&cluster.name),
                    "sinfo failed — partition and capacity visibility are unavailable.",
                    "Check Slurm controller health or permissions for sinfo.",
                ));
            }
            if let Some(Err(err)) = &sacct_raw {
                cluster_warnings.push(format!(
                    "sacct probe failed: {}",
                    bounded_line(&format!("{err:#}"), 120)
                ));
                warnings.push(format!("{}: sacct probe failed", cluster.name));
                insights.push(doctor_insight(
                    "warning",
                    "accounting",
                    Some(&cluster.name),
                    "sacct failed — recent/completed job history and exit codes are unavailable.",
                    "Live squeue jobs still work; verify slurmdbd connectivity if history is needed.",
                ));
            }
            if cluster.remote() && cluster.controller.is_none() {
                config_notes.push(
                    "cluster alias doubles as the Slurm federation name (no explicit controller)"
                        .to_string(),
                );
                insights.push(doctor_insight(
                    "info",
                    "config",
                    Some(&cluster.name),
                    "Remote cluster has no explicit Slurm controller name configured.",
                    "Set `controller` in config if the cluster alias differs from the Slurm ClusterName.",
                ));
            }
            if !cluster_warnings.is_empty() {
                scheduler_ok = false;
            }

            let max_probe_ms = [Some(squeue_ms), sacct_ms, Some(sinfo_ms)]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(0);
            if max_probe_ms >= SLOW_PROBE_THRESHOLD_MS {
                any_degraded = true;
                insights.push(doctor_insight(
                    "warning",
                    "latency",
                    Some(&cluster.name),
                    &format!("Slow scheduler probe detected ({max_probe_ms}ms)."),
                    if cluster.remote() {
                        "Check SSH network latency, ControlMaster multiplexing, or controller load."
                    } else {
                        "Slurm controller appears slow; consider longer poll_interval in slurm_wait_job."
                    },
                ));
            }

            let squeue_summary = squeue_raw.as_deref().ok().map(parse_squeue_summary);
            if let Some(summary) = &squeue_summary {
                total_active_jobs += summary.total;
                let pending = *summary.by_state.get("PENDING").unwrap_or(&0);
                total_pending_jobs += pending;
                if pending > 0 && !summary.pending_reasons.is_empty() {
                    let top_reasons = summary
                        .pending_reasons
                        .iter()
                        .take(3)
                        .map(|(reason, count)| format!("{reason} ({count})"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    insights.push(doctor_insight(
                        "info",
                        "queue",
                        Some(&cluster.name),
                        &format!("{pending} pending job(s): {top_reasons}."),
                        "Call slurm_explain_pending on a pending job for partition/capacity details.",
                    ));
                }
            }

            let sacct_summary = sacct_raw
                .as_ref()
                .and_then(|r| r.as_deref().ok())
                .map(parse_sacct_summary);
            if let Some(summary) = &sacct_summary {
                let failed = summary
                    .by_state
                    .iter()
                    .filter(|(state, _)| {
                        state.starts_with("FAILED")
                            || state.starts_with("TIMEOUT")
                            || state.starts_with("OUT_OF_MEMORY")
                            || state.starts_with("NODE_FAIL")
                    })
                    .map(|(_, count)| *count)
                    .sum::<usize>();
                if failed > 0 {
                    any_degraded = true;
                    insights.push(doctor_insight(
                        "warning",
                        "jobs",
                        Some(&cluster.name),
                        &format!("{failed} job(s) failed/timed out/OOM'd in the last hour."),
                        "Call slurm_list_jobs and slurm_diagnose_job on recent failures to inspect logs.",
                    ));
                }
            }

            let sinfo_summary = sinfo_raw.as_deref().ok().map(parse_sinfo_summary);
            if let Some(summary) = &sinfo_summary
                && !summary.down_partitions.is_empty()
            {
                any_degraded = true;
                insights.push(doctor_insight(
                    "warning",
                    "capacity",
                    Some(&cluster.name),
                    &format!(
                        "{} partition(s) unavailable/drained: {}.",
                        summary.down_partitions.len(),
                        summary.down_partitions.join(", ")
                    ),
                    "Prefer healthy `up` partitions before submitting new jobs.",
                ));
            }

            cluster_checks.push(json!({
                "name": cluster.name,
                "transport": if cluster.remote() { "ssh" } else { "local" },
                "controller": cluster.controller(),
                "explicit_controller": cluster.controller,
                "accounting": cluster.accounting,
                "squeue": probe_status(&squeue_flag),
                "sacct": sacct_flag.as_ref().map(probe_status).unwrap_or_else(|| "disabled".into()),
                "sinfo": probe_status(&sinfo_flag),
                "latency_ms": {
                    "squeue": squeue_ms,
                    "sacct": sacct_ms,
                    "sinfo": sinfo_ms
                },
                "active_jobs": squeue_summary.as_ref().map(SqueueSummary::to_json),
                "recent_1h": sacct_summary.as_ref().map(SacctSummary::to_json),
                "capacity": sinfo_summary.as_ref().map(SinfoSummary::to_json),
                "warnings": cluster_warnings,
                "config_notes": config_notes
            }));
        }

        let daemon_res = crate::daemon::ensure_running(&self.config);
        let daemon_ok = daemon_res.is_ok();
        let daemon_error = daemon_res
            .err()
            .map(|error| bounded_line(&format!("{error:#}"), 200));
        if let Some(err) = &daemon_error {
            warnings.push(format!("private daemon unavailable: {err}"));
            insights.push(doctor_insight(
                "error",
                "daemon",
                None,
                &format!("Private daemon did not start/answer: {err}"),
                "Log resolution tools (slurm_read_log, slurm_search_log, slurm_diagnose_job) are impacted.",
            ));
        }

        let bank_health = match bank::catalog(&self.config) {
            Ok(catalog) => {
                if !catalog.catalog_ok {
                    any_degraded = true;
                    insights.push(doctor_insight(
                        "warning",
                        "bank",
                        None,
                        "One or more sbatch banks reported errors.",
                        "Run slurm_refresh_bank or inspect bank paths before calling slurm_submit_job.",
                    ));
                }
                json!({
                    "ok": catalog.catalog_ok,
                    "total_scripts": catalog.scripts.len(),
                    "banks": catalog.banks.iter().map(|bank| json!({
                        "name": bank.name,
                        "path": bank.path,
                        "scripts": bank.scripts,
                        "indexed_at": iso_timestamp(bank.indexed_at),
                        "repo_commit": bank.repo_commit,
                        "fingerprint": format!("{:016x}", bank.fingerprint),
                        "error": bank.error
                    })).collect::<Vec<_>>(),
                    "warnings": catalog.warnings
                })
            }
            Err(error) => {
                warnings.push(format!("sbatch bank catalog unavailable: {error:#}"));
                any_degraded = true;
                insights.push(doctor_insight(
                    "warning",
                    "bank",
                    None,
                    &format!(
                        "sbatch bank catalog unavailable: {}",
                        bounded_line(&format!("{error:#}"), 120)
                    ),
                    "slurm_list_scripts and slurm_submit_job require a healthy bank catalog.",
                ));
                json!({
                    "ok": false,
                    "total_scripts": 0,
                    "banks": [],
                    "warnings": [format!("catalog unavailable: {error:#}")]
                })
            }
        };
        let bank_ok = bank_health["ok"].as_bool().unwrap_or(false);
        let healthy = scheduler_ok && daemon_ok && bank_ok;
        let status = if !scheduler_ok || !daemon_ok {
            "unhealthy"
        } else if !bank_ok || any_degraded {
            "degraded"
        } else {
            "healthy"
        };
        let summary = format!(
            "{status}: {} cluster(s), {total_active_jobs} active job(s) ({total_pending_jobs} pending), daemon {}, bank {}",
            cluster_checks.len(),
            if daemon_ok { "ok" } else { "error" },
            if bank_ok { "ok" } else { "degraded" },
        );

        Ok(json!({
            "ok": true,
            "healthy": healthy,
            "status": status,
            "summary": summary,
            "version": env!("CARGO_PKG_VERSION"),
            "capabilities": {
                "wait_job_unbounded": true,
                "wait_job_signals": ["completion", "state_change", "log_change", "target_state", "log_pattern"]
            },
            "scheduler_health": {
                "ok": scheduler_ok,
                "clusters": cluster_checks
            },
            "bank_health": bank_health,
            "daemon_health": {
                "ok": daemon_ok,
                "error": daemon_error
            },
            "insights": insights,
            "warnings": warnings
        }))
    }

    /// Force a fresh scan of every configured bank and report status and
    /// catalog generation.
    pub(crate) fn refresh_bank(&self) -> Result<Value> {
        let config = self.current_bank_config()?;
        let snapshot = bank::catalog_fresh(&config)?;
        if !snapshot.catalog_ok {
            bail!(
                "sbatch bank catalog unavailable: {}",
                snapshot
                    .banks
                    .iter()
                    .filter_map(|bank| bank.error.as_deref())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
        let generation = catalog_generation(&snapshot.banks);
        Ok(json!({
            "ok": true,
            "refreshed_at": now_iso(),
            "catalog_generation": generation,
            "total": snapshot.scripts.len(),
            "banks": snapshot.banks.iter().map(|bank| json!({
                "name": bank.name,
                "path": bank.path,
                "scripts": bank.scripts,
                "indexed_at": iso_timestamp(bank.indexed_at),
                "repo_commit": bank.repo_commit,
                "fingerprint": format!("{:016x}", bank.fingerprint),
                "error": bank.error
            })).collect::<Vec<_>>(),
            "warnings": snapshot.warnings
        }))
    }

    /// Server-side wait for an expected signal (state change, completion,
    /// target state, log change, or literal log pattern).  Waits without a
    /// time limit by default (`timeout_seconds` omitted, `null`, or `0`) so
    /// agents can run it in the background; honors an explicit positive
    /// `timeout_seconds` when provided.
    #[cfg(test)]
    pub(crate) fn wait_job(&self, args: &JsonObject) -> Result<Value> {
        let cancel = AtomicBool::new(false);
        self.wait_job_cancellable(args, &cancel)
    }

    pub(crate) fn wait_job_cancellable(
        &self,
        args: &JsonObject,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let (cluster, id) = exact_job(&self.config, args)?;
        let spec = wait_spec(args)?;
        wait_job_with(
            cluster,
            id,
            &spec,
            cancel,
            || slurm::authorize_exact_job(&self.config, cluster, id),
            || {
                crate::daemon::log_metadata(&self.config, cluster, id)
                    .ok()
                    .map(|log| log.generation)
            },
            |offset| {
                let result = match offset {
                    None => {
                        crate::daemon::log_window(&self.config, cluster, id, WAIT_LOG_WINDOW_BYTES)
                    }
                    Some(start) => crate::daemon::log_range(
                        &self.config,
                        cluster,
                        id,
                        start,
                        WAIT_LOG_WINDOW_BYTES,
                    ),
                };
                result.ok().map(|log| {
                    let next_offset = log.offset.saturating_add(log.bytes.len() as u64);
                    (
                        String::from_utf8_lossy(&log.bytes).into_owned(),
                        next_offset,
                        log.generation,
                    )
                })
            },
        )
    }

    /// Explain why an owned job is pending: reason, reservation conflict,
    /// and compatible partition availability.  Never auto-switches
    /// partitions; the response only explains.
    pub(crate) fn explain_pending(&self, args: &JsonObject) -> Result<Value> {
        let (cluster, id) = exact_job(&self.config, args)?;
        let job = slurm::authorize_exact_job(&self.config, cluster, id)?;
        if !job.pending() {
            return Ok(json!({
                "ok": true,
                "cluster": cluster,
                "job_id": id,
                "pending": false,
                "state": job.state,
                "note": "job is not pending; nothing to explain"
            }));
        }
        let reason = job.reason.clone();
        let lowered = reason.to_lowercase();
        let reservation_conflict = lowered.contains("reservation")
            || lowered.contains("qos")
            || lowered.contains("priority");
        let partitions = partitions(&self.config, cluster).unwrap_or_default();
        let requested = job.partition.clone();
        let compatible = partitions
            .iter()
            .filter(|partition| {
                (!requested.is_empty()
                    && partition["partition"].as_str() == Some(requested.as_str()))
                    && partition["state"].as_str() == Some("up")
                    && partition["availability"]
                        .as_str()
                        .is_some_and(|value| value != "down" && value != "drain")
            })
            .cloned()
            .collect::<Vec<_>>();
        Ok(json!({
            "ok": true,
            "cluster": cluster,
            "job_id": id,
            "pending": true,
            "reason": reason.clone(),
            "requested_partition": requested,
            "explanation": crate::model::pending_explanation(&reason),
            "reservation_conflict": reservation_conflict,
            "compatible_partitions": compatible,
            "all_partitions": partitions,
            "note": "MCP never auto-switches partitions; a scheduling-only resubmission preview would show the exact delta (partition and nothing else)"
        }))
    }

    /// Adopt a manually submitted job into the MCP provenance ledger.
    /// Records the client-observed batch-script hash and marks the job
    /// `externally_submitted`; never claims an MCP preview authorized it.
    pub(crate) fn adopt_job(&self, args: &JsonObject, client: &str) -> Result<Value> {
        let (cluster, id) = exact_job(&self.config, args)?;
        let expected = required_string(args, "expected_job_name")?;
        let sha = optional_string(args, "batch_script_sha256");
        if let Some(sha) = sha {
            adoption_sha(sha)?;
        }
        audit::record(
            &self.config,
            client,
            "slurm_adopt_job",
            cluster,
            id,
            None,
            "attempted",
        )?;
        let result = (|| {
            let job = slurm::authorize_exact_job(&self.config, cluster, id)?;
            if job.name != expected {
                bail!(
                    "job name changed: expected {expected:?}, found {:?}",
                    job.name
                );
            }
            let entry = AdoptionEntry {
                adopted_at: now_iso(),
                cluster: cluster.into(),
                job_id: id.into(),
                job_name: job.name.clone(),
                observed_state: job.state.clone(),
                batch_script_sha256: sha.map(str::to_string),
                externally_submitted: true,
                source: "manual submission outside MCP".into(),
            };
            append_adoption(&self.config, &entry)?;
            Ok(json!({
                "ok": true,
                "adopted": true,
                "cluster": cluster,
                "job_id": id,
                "job_name": job.name,
                "observed_state": job.state,
                "provenance": {
                    "externally_submitted": true,
                    "batch_script_sha256": entry.batch_script_sha256,
                    "adopted_at": entry.adopted_at,
                    "source": entry.source,
                    "note": "the MCP preview chain never authorized this job"
                }
            }))
        })();
        let status = result.as_ref().map(|_| "adopted").unwrap_or("rejected");
        let _ = audit::record(
            &self.config,
            client,
            "slurm_adopt_job",
            cluster,
            id,
            None,
            status,
        );
        result
    }
}

struct WaitFlags {
    state_change: bool,
    completion: bool,
    log_change: bool,
    target_state: bool,
    log_pattern: bool,
}

struct WaitSpec {
    until: WaitFlags,
    target_states: Vec<String>,
    log_pattern: Option<String>,
    timeout: Option<Duration>,
    poll_interval: Duration,
}

fn optional_wait_timeout(args: &JsonObject) -> Result<Option<Duration>> {
    match args.get("timeout_seconds") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let seconds = value.as_u64().ok_or_else(|| {
                anyhow::anyhow!("timeout_seconds must be null or a non-negative integer")
            })?;
            Ok((seconds > 0).then(|| Duration::from_secs(seconds)))
        }
    }
}

fn wait_spec(args: &JsonObject) -> Result<WaitSpec> {
    let mut until = wait_until(args)?;
    let target_states = optional_strings(args, "target_states")?;
    let log_pattern = optional_string(args, "log_pattern")
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if !target_states.is_empty() {
        until.target_state = true;
    }
    if log_pattern.is_some() {
        until.log_pattern = true;
    }
    if until.target_state && target_states.is_empty() {
        bail!("target_states is required when until includes target_state");
    }
    if until.log_pattern && log_pattern.is_none() {
        bail!("log_pattern is required when until includes log_pattern");
    }
    let timeout = optional_wait_timeout(args)?;
    let poll = optional_usize(args, "poll_interval", 3)?.clamp(1, 60) as u64;
    Ok(WaitSpec {
        until,
        target_states,
        log_pattern,
        timeout,
        poll_interval: Duration::from_secs(poll),
    })
}

fn wait_until(args: &JsonObject) -> Result<WaitFlags> {
    let values = optional_strings(args, "until")?
        .into_iter()
        .map(|value| value.to_lowercase())
        .collect::<Vec<_>>();
    let mut flags = WaitFlags {
        state_change: false,
        completion: false,
        log_change: false,
        target_state: false,
        log_pattern: false,
    };
    if values.is_empty() && args.get("target_states").is_none() && args.get("log_pattern").is_none()
    {
        flags.state_change = true;
    }
    for value in values {
        match value.as_str() {
            "state_change" => flags.state_change = true,
            "completion" => flags.completion = true,
            "log_change" => flags.log_change = true,
            "target_state" => flags.target_state = true,
            "log_pattern" => flags.log_pattern = true,
            _ => bail!("invalid wait condition {value}"),
        }
    }
    Ok(flags)
}

fn matching_target_state<'a>(state: &str, targets: &'a [String]) -> Option<&'a str> {
    let upper = state.to_uppercase();
    targets
        .iter()
        .find(|target| upper.starts_with(target.as_str()))
        .map(String::as_str)
}

fn sleep_cancellable(
    duration: Duration,
    started: Instant,
    timeout: Option<Duration>,
    cancel: &AtomicBool,
) -> bool {
    let mut slept = Duration::ZERO;
    while slept < duration {
        if cancel.load(Ordering::Acquire) {
            return true;
        }
        if let Some(limit) = timeout
            && started.elapsed() >= limit
        {
            return false;
        }
        let mut slice = duration.saturating_sub(slept).min(WAIT_SLEEP_SLICE);
        if let Some(limit) = timeout {
            slice = slice.min(limit.saturating_sub(started.elapsed()));
        }
        if slice.is_zero() {
            return false;
        }
        thread::sleep(slice);
        slept = slept.saturating_add(slice);
    }
    cancel.load(Ordering::Acquire)
}

fn wait_job_with(
    cluster: &str,
    id: &str,
    spec: &WaitSpec,
    cancel: &AtomicBool,
    mut poll_job: impl FnMut() -> Result<Job>,
    mut poll_log_generation: impl FnMut() -> Option<String>,
    mut poll_log_bytes: impl FnMut(Option<u64>) -> Option<(String, u64, String)>,
) -> Result<Value> {
    let initial = poll_job()?;
    let mut last_generation = if spec.until.log_change {
        poll_log_generation()
    } else {
        None
    };
    let mut log_offset: Option<u64> = None;
    let started = Instant::now();
    let mut transitions = vec![json!({"at": 0, "state": initial.state.clone()})];
    let mut current = initial.clone();
    let mut changed = false;
    let mut completed = !current.active();
    let mut signal: Option<&'static str> = None;
    let mut matched_state: Option<String> = None;
    let mut matched_pattern: Option<String> = None;
    let mut warnings = Vec::<String>::new();

    if spec.until.completion && completed {
        signal = Some("completion");
    }
    if signal.is_none()
        && spec.until.target_state
        && let Some(target) = matching_target_state(&current.state, &spec.target_states)
    {
        matched_state = Some(target.to_string());
        signal = Some("target_state");
    }
    if signal.is_none()
        && spec.until.log_pattern
        && let Some(pattern) = spec.log_pattern.as_deref()
        && let Some((text, next_offset, generation)) = poll_log_bytes(None)
    {
        log_offset = Some(next_offset);
        if spec.until.log_change {
            last_generation = Some(generation);
        }
        if text.contains(pattern) {
            changed = true;
            matched_pattern = Some(pattern.to_string());
            signal = Some("log_pattern");
        }
    }

    let mut cancelled = cancel.load(Ordering::Acquire);
    while signal.is_none()
        && !cancelled
        && spec.timeout.is_none_or(|limit| started.elapsed() < limit)
    {
        if sleep_cancellable(spec.poll_interval, started, spec.timeout, cancel) {
            cancelled = true;
            break;
        }
        if spec.timeout.is_some_and(|limit| started.elapsed() >= limit) {
            break;
        }
        match poll_job() {
            Ok(job) => current = job,
            Err(error) => {
                if spec.until.completion
                    && matches!(
                        error.downcast_ref::<slurm::ExactJobError>(),
                        Some(slurm::ExactJobError::NotFound)
                    )
                {
                    completed = true;
                    signal = Some("completion");
                    warnings.push("job no longer in active queue (accounting disabled)".into());
                    break;
                }
            }
        }
        if spec.until.state_change {
            let last_state = transitions
                .last()
                .and_then(|value| value["state"].as_str())
                .unwrap_or_default();
            if current.state != last_state {
                changed = true;
                transitions.push(json!({
                    "at": started.elapsed().as_secs(),
                    "state": current.state
                }));
                if signal.is_none() {
                    signal = Some("state_change");
                }
            }
        }
        if spec.until.target_state
            && let Some(target) = matching_target_state(&current.state, &spec.target_states)
        {
            matched_state = Some(target.to_string());
            if current.state != initial.state {
                changed = true;
            }
            if signal.is_none() {
                signal = Some("target_state");
            }
        }
        if spec.until.log_change
            && let Some(generation) = poll_log_generation()
            && Some(&generation) != last_generation.as_ref()
        {
            changed = true;
            last_generation = Some(generation);
            if signal.is_none() {
                signal = Some("log_change");
            }
        }
        if spec.until.log_pattern
            && let Some(pattern) = spec.log_pattern.as_deref()
            && let Some((text, next_offset, generation)) = poll_log_bytes(log_offset)
        {
            log_offset = Some(next_offset);
            if spec.until.log_change && Some(&generation) != last_generation.as_ref() {
                changed = true;
                last_generation = Some(generation);
            }
            if text.contains(pattern) {
                changed = true;
                matched_pattern = Some(pattern.to_string());
                if signal.is_none() {
                    signal = Some("log_pattern");
                }
            }
        }
        if !current.active() {
            completed = true;
            if spec.until.completion {
                signal = Some("completion");
            }
        }
    }

    let timeout_hit = signal.is_none()
        && !cancelled
        && spec.timeout.is_some_and(|limit| started.elapsed() >= limit);
    let final_signal = signal.or({
        if cancelled {
            Some("cancelled")
        } else if timeout_hit {
            Some("timeout")
        } else {
            None
        }
    });
    Ok(json!({
        "ok": true,
        "cluster": cluster,
        "job_id": id,
        "job_name": current.name,
        "initial_state": initial.state,
        "final_state": current.state,
        "changed": changed,
        "completed": completed,
        "timeout": timeout_hit,
        "cancelled": cancelled,
        "signal": final_signal,
        "matched_state": matched_state,
        "matched_pattern": matched_pattern,
        "elapsed_seconds": started.elapsed().as_secs(),
        "poll_interval": spec.poll_interval.as_secs(),
        "transitions": transitions,
        "warnings": warnings
    }))
}

fn probe_status(result: &Result<bool>) -> String {
    match result {
        Ok(true) => "ok".into(),
        Ok(false) => "error".into(),
        Err(error) => format!("error: {}", bounded_line(&format!("{error:#}"), 120)),
    }
}

fn doctor_insight(
    severity: &str,
    category: &str,
    cluster: Option<&str>,
    message: &str,
    action: &str,
) -> Value {
    json!({
        "severity": severity,
        "category": category,
        "cluster": cluster,
        "message": message,
        "action": action
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SqueueSummary {
    total: usize,
    by_state: BTreeMap<String, usize>,
    pending_reasons: BTreeMap<String, usize>,
    partitions: BTreeMap<String, usize>,
}

impl SqueueSummary {
    fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "by_state": self.by_state,
            "pending_reasons": self.pending_reasons,
            "partitions": self.partitions
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SacctSummary {
    total: usize,
    by_state: BTreeMap<String, usize>,
}

impl SacctSummary {
    fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "by_state": self.by_state
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SinfoSummary {
    partitions: usize,
    default_partition: Option<String>,
    down_partitions: Vec<String>,
    node_states: BTreeMap<String, usize>,
    cpus_allocated: u64,
    cpus_idle: u64,
    cpus_other: u64,
    cpus_total: u64,
    gres_types: Vec<String>,
}

impl SinfoSummary {
    fn to_json(&self) -> Value {
        json!({
            "partitions": self.partitions,
            "default_partition": self.default_partition,
            "down_partitions": self.down_partitions,
            "node_states": self.node_states,
            "cpus": {
                "allocated": self.cpus_allocated,
                "idle": self.cpus_idle,
                "other": self.cpus_other,
                "total": self.cpus_total
            },
            "gres": self.gres_types
        })
    }
}

fn parse_squeue_summary(output: &str) -> SqueueSummary {
    let mut summary = SqueueSummary::default();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let fields: Vec<_> = trimmed.split('|').map(str::trim).collect();
        let state = fields
            .get(1)
            .filter(|s| !s.is_empty())
            .copied()
            .unwrap_or("UNKNOWN")
            .to_ascii_uppercase();
        summary.total += 1;
        *summary.by_state.entry(state.clone()).or_insert(0) += 1;
        if let Some(partition) = fields.get(2).filter(|s| !s.is_empty()) {
            *summary
                .partitions
                .entry((*partition).to_string())
                .or_insert(0) += 1;
        }
        if state == "PENDING"
            && let Some(reason) = fields.get(3).filter(|s| !s.is_empty() && **s != "None")
        {
            *summary
                .pending_reasons
                .entry((*reason).to_string())
                .or_insert(0) += 1;
        }
    }
    summary
}

fn parse_sacct_summary(output: &str) -> SacctSummary {
    let mut summary = SacctSummary::default();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let fields: Vec<_> = trimmed.split('|').map(str::trim).collect();
        let raw_state = fields.get(1).copied().unwrap_or("UNKNOWN");
        let state = raw_state
            .split_whitespace()
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("UNKNOWN")
            .to_ascii_uppercase();
        summary.total += 1;
        *summary.by_state.entry(state).or_insert(0) += 1;
    }
    summary
}

fn parse_sinfo_summary(output: &str) -> SinfoSummary {
    let mut summary = SinfoSummary::default();
    let mut seen_partitions = std::collections::BTreeSet::new();
    let mut down_partitions = std::collections::BTreeSet::new();
    let mut gres_types = std::collections::BTreeSet::new();
    for line in output.lines() {
        let fields: Vec<_> = line.split('|').map(str::trim).collect();
        if fields.len() != 5 {
            continue;
        }
        let raw_partition = fields[0];
        let is_default = raw_partition.ends_with('*');
        let partition = raw_partition.trim_end_matches('*');
        if !partition.is_empty() {
            seen_partitions.insert(partition.to_string());
            if is_default {
                summary.default_partition = Some(partition.to_string());
            }
            let avail = fields[1].to_ascii_lowercase();
            if !avail.is_empty() && avail != "up" {
                down_partitions.insert(partition.to_string());
            }
        }
        let state = fields[2].to_ascii_lowercase();
        if !state.is_empty() {
            *summary.node_states.entry(state).or_insert(0) += 1;
        }
        let cpu_parts: Vec<u64> = fields[3]
            .split('/')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        if cpu_parts.len() == 4 {
            summary.cpus_allocated += cpu_parts[0];
            summary.cpus_idle += cpu_parts[1];
            summary.cpus_other += cpu_parts[2];
            summary.cpus_total += cpu_parts[3];
        }
        let gres = fields[4];
        if !gres.is_empty() && gres != "(null)" {
            for item in gres.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                gres_types.insert(item.to_string());
            }
        }
    }
    summary.partitions = seen_partitions.len();
    summary.down_partitions = down_partitions.into_iter().collect();
    summary.gres_types = gres_types.into_iter().collect();
    summary
}

fn check_squeue(config: &Config, cluster: &crate::config::ClusterConfig) -> Result<String> {
    slurm::scheduler_text(
        config,
        &cluster.name,
        "squeue",
        &["-h", "-u", cluster.user.as_str(), "-o", "%i|%T|%P|%r"],
    )
}

fn check_sacct(config: &Config, cluster: &crate::config::ClusterConfig) -> Result<String> {
    let cluster_option = slurm::accounting_cluster_option(config, &cluster.name)?;
    let command = format!(
        "sacct -X{cluster_option} -S now-1hour -u {} -n -P --format=JobID,State 2>/dev/null",
        crate::command::shell_quote(&cluster.user)
    );
    slurm::scheduler_text(config, &cluster.name, "sh", &["-c", &command])
}

fn check_sinfo(config: &Config, cluster: &crate::config::ClusterConfig) -> Result<String> {
    slurm::scheduler_text(
        config,
        &cluster.name,
        "sinfo",
        &["-h", "-o", "%P|%a|%T|%C|%G"],
    )
}

fn partitions(config: &Config, cluster: &str) -> Result<Vec<Value>> {
    let value = slurm::scheduler_text(config, cluster, "sinfo", &["-h", "-o", "%P|%a|%T|%C|%G"])?;
    let mut rows = Vec::new();
    for line in value.lines() {
        if rows.len() == PARTITION_ROWS_LIMIT {
            break;
        }
        let fields: Vec<_> = line.split('|').map(str::trim).collect();
        if fields.len() != 5 {
            continue;
        }
        rows.push(json!({
            "partition": fields[0].trim_end_matches('*'),
            "availability": fields[1],
            "state": fields[2],
            "cpus": fields[3],
            "gres": fields[4]
        }));
    }
    Ok(rows)
}

#[cfg(test)]
#[path = "ops/tests.rs"]
mod tests;
