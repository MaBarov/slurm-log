//! Diagnostic and lifecycle tools: doctor, refresh, wait, pending
//! explanation, and scheduler probes.

use anyhow::{Result, bail};
use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::{
    McpServer,
    adoption::{AdoptionEntry, adoption_sha, append_adoption},
    audit,
    helpers::*,
};
use crate::{bank, config::Config, slurm};

#[path = "ops/doctor.rs"]
mod doctor;
#[path = "ops/wait.rs"]
mod wait;

#[cfg(test)]
use doctor::*;
#[cfg(test)]
use wait::*;

const PARTITION_ROWS_LIMIT: usize = 2_000;

impl McpServer {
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
