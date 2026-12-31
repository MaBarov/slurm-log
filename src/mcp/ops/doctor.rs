//! End-to-end cluster, daemon, and bank health diagnostics for `slurm_doctor`.

use std::time::Instant;

use anyhow::Result;
use serde_json::{Value, json};

use crate::{
    bank,
    mcp::{McpServer, helpers::*},
};

#[path = "doctor_parse.rs"]
mod parse;
pub(in crate::mcp::ops) use parse::*;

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
}
