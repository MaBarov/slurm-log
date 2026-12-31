//! Diagnostic and lifecycle tools: doctor, refresh, wait, pending
//! explanation, and scheduler probes.

use std::{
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

impl McpServer {
    /// End-to-end health: configured clusters are checked with real `squeue`,
    /// `sacct`, and `sinfo` calls; bank health is reported separately from
    /// scheduler health so a catalog failure can never masquerade as
    /// scheduler health and vice versa.
    pub(crate) fn doctor(&self) -> Result<Value> {
        let mut cluster_checks = Vec::new();
        let mut warnings = Vec::new();
        let mut scheduler_ok = true;
        for cluster in &self.config.clusters {
            let squeue = check_squeue(&self.config, cluster);
            let sacct = cluster
                .accounting
                .then(|| check_sacct(&self.config, cluster));
            let sinfo = check_sinfo(&self.config, cluster);
            let mut cluster_warnings = Vec::new();
            if squeue.is_err() {
                cluster_warnings.push("squeue".to_string());
            }
            if sinfo.is_err() {
                cluster_warnings.push("sinfo".to_string());
            }
            if sacct.as_ref().is_some_and(Result::is_err) {
                cluster_warnings.push("sacct".to_string());
            }
            if cluster.remote() && cluster.controller.is_none() {
                cluster_warnings.push(
                    "cluster alias doubles as the Slurm federation name (no explicit controller)"
                        .to_string(),
                );
            }
            if !cluster_warnings.is_empty() {
                scheduler_ok = false;
                for probe in &cluster_warnings {
                    warnings.push(format!("{}: {} probe failed", cluster.name, probe));
                }
            }
            cluster_checks.push(json!({
                "name": cluster.name,
                "transport": if cluster.remote() { "ssh" } else { "local" },
                "controller": cluster.controller(),
                "explicit_controller": cluster.controller,
                "accounting": cluster.accounting,
                "squeue": probe_status(&squeue),
                "sacct": sacct.as_ref().map(probe_status).unwrap_or_else(|| "disabled".into()),
                "sinfo": probe_status(&sinfo),
                "warnings": cluster_warnings
            }));
        }
        let daemon_ok = crate::daemon::ensure_running(&self.config).is_ok();
        if !daemon_ok {
            warnings
                .push("private daemon access failed; log resolution is unavailable".to_string());
        }
        let bank_health = match bank::catalog(&self.config) {
            Ok(catalog) => json!({
                "ok": catalog.catalog_ok,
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
            }),
            Err(error) => {
                warnings.push(format!("sbatch bank catalog unavailable: {error:#}"));
                json!({
                    "ok": false,
                    "banks": [],
                    "warnings": [format!("catalog unavailable: {error:#}")]
                })
            }
        };
        Ok(json!({
            "ok": true,
            "scheduler_health": {
                "ok": scheduler_ok,
                "clusters": cluster_checks
            },
            "bank_health": bank_health,
            "daemon_health": {
                "ok": daemon_ok,
                "error": (!daemon_ok).then_some(json!("daemon did not answer"))
            },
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
                    Some(start) => {
                        crate::daemon::log_range(&self.config, cluster, id, start, WAIT_LOG_WINDOW_BYTES)
                    }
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
            let seconds = value
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("timeout_seconds must be null or a non-negative integer"))?;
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
    if values.is_empty()
        && args.get("target_states").is_none()
        && args.get("log_pattern").is_none()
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
        && spec
            .timeout
            .is_none_or(|limit| started.elapsed() < limit)
    {
        if sleep_cancellable(spec.poll_interval, started, spec.timeout, cancel) {
            cancelled = true;
            break;
        }
        if spec
            .timeout
            .is_some_and(|limit| started.elapsed() >= limit)
        {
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
        && spec
            .timeout
            .is_some_and(|limit| started.elapsed() >= limit);
    let final_signal = signal.or_else(|| {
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

fn check_squeue(config: &Config, cluster: &crate::config::ClusterConfig) -> Result<bool> {
    slurm::scheduler_text(
        config,
        &cluster.name,
        "squeue",
        &["-h", "-u", cluster.user.as_str(), "-o", "%i"],
    )
    .map(|_| true)
}

fn check_sacct(config: &Config, cluster: &crate::config::ClusterConfig) -> Result<bool> {
    let cluster_option = slurm::accounting_cluster_option(config, &cluster.name)?;
    let command = format!(
        "sacct -X{cluster_option} -S now-1hour -u {} -n -P --format=JobID 2>/dev/null",
        crate::command::shell_quote(&cluster.user)
    );
    slurm::scheduler_text(config, &cluster.name, "sh", &["-c", &command]).map(|_| true)
}

fn check_sinfo(config: &Config, cluster: &crate::config::ClusterConfig) -> Result<bool> {
    slurm::scheduler_text(
        config,
        &cluster.name,
        "sinfo",
        &["-h", "-o", "%P|%a|%T|%C|%G"],
    )
    .map(|_| true)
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
