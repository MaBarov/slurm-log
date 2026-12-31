//! Unbounded, signal-driven `slurm_wait_job` implementation.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use rmcp::model::JsonObject;
use serde_json::{Value, json};

use crate::{
    mcp::{McpServer, helpers::*},
    model::Job,
    slurm,
};

const WAIT_SLEEP_SLICE: Duration = Duration::from_millis(200);
const WAIT_LOG_WINDOW_BYTES: usize = 256 * 1024;

impl McpServer {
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
}

pub(super) struct WaitFlags {
    pub(super) state_change: bool,
    pub(super) completion: bool,
    pub(super) log_change: bool,
    pub(super) target_state: bool,
    pub(super) log_pattern: bool,
}

pub(super) struct WaitSpec {
    pub(super) until: WaitFlags,
    pub(super) target_states: Vec<String>,
    pub(super) log_pattern: Option<String>,
    pub(super) timeout: Option<Duration>,
    pub(super) poll_interval: Duration,
}

pub(super) fn optional_wait_timeout(args: &JsonObject) -> Result<Option<Duration>> {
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

pub(super) fn wait_spec(args: &JsonObject) -> Result<WaitSpec> {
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

pub(super) fn wait_until(args: &JsonObject) -> Result<WaitFlags> {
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

pub(super) fn matching_target_state<'a>(state: &str, targets: &'a [String]) -> Option<&'a str> {
    let upper = state.to_uppercase();
    targets
        .iter()
        .find(|target| upper.starts_with(target.as_str()))
        .map(String::as_str)
}

pub(super) fn sleep_cancellable(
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

pub(super) fn wait_job_with(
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
