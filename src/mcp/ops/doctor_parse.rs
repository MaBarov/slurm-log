//! Pure probe parsers and structured insight helpers for `slurm_doctor`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::{config::Config, mcp::helpers::bounded_line, slurm};

pub(in crate::mcp::ops) fn probe_status(result: &Result<bool>) -> String {
    match result {
        Ok(true) => "ok".into(),
        Ok(false) => "error".into(),
        Err(error) => format!("error: {}", bounded_line(&format!("{error:#}"), 120)),
    }
}

pub(in crate::mcp::ops) fn doctor_insight(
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
pub(in crate::mcp::ops) struct SqueueSummary {
    pub(in crate::mcp::ops) total: usize,
    pub(in crate::mcp::ops) by_state: BTreeMap<String, usize>,
    pub(in crate::mcp::ops) pending_reasons: BTreeMap<String, usize>,
    pub(in crate::mcp::ops) partitions: BTreeMap<String, usize>,
}

impl SqueueSummary {
    pub(in crate::mcp::ops) fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "by_state": self.by_state,
            "pending_reasons": self.pending_reasons,
            "partitions": self.partitions
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::mcp::ops) struct SacctSummary {
    pub(in crate::mcp::ops) total: usize,
    pub(in crate::mcp::ops) by_state: BTreeMap<String, usize>,
}

impl SacctSummary {
    pub(in crate::mcp::ops) fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "by_state": self.by_state
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::mcp::ops) struct SinfoSummary {
    pub(in crate::mcp::ops) partitions: usize,
    pub(in crate::mcp::ops) default_partition: Option<String>,
    pub(in crate::mcp::ops) down_partitions: Vec<String>,
    pub(in crate::mcp::ops) node_states: BTreeMap<String, usize>,
    pub(in crate::mcp::ops) cpus_allocated: u64,
    pub(in crate::mcp::ops) cpus_idle: u64,
    pub(in crate::mcp::ops) cpus_other: u64,
    pub(in crate::mcp::ops) cpus_total: u64,
    pub(in crate::mcp::ops) gres_types: Vec<String>,
}

impl SinfoSummary {
    pub(in crate::mcp::ops) fn to_json(&self) -> Value {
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

pub(in crate::mcp::ops) fn parse_squeue_summary(output: &str) -> SqueueSummary {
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

pub(in crate::mcp::ops) fn parse_sacct_summary(output: &str) -> SacctSummary {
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

pub(in crate::mcp::ops) fn parse_sinfo_summary(output: &str) -> SinfoSummary {
    let mut summary = SinfoSummary::default();
    let mut seen_partitions = BTreeSet::new();
    let mut down_partitions = BTreeSet::new();
    let mut gres_types = BTreeSet::new();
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

pub(in crate::mcp::ops) fn check_squeue(
    config: &Config,
    cluster: &crate::config::ClusterConfig,
) -> Result<String> {
    slurm::scheduler_text(
        config,
        &cluster.name,
        "squeue",
        &["-h", "-u", cluster.user.as_str(), "-o", "%i|%T|%P|%r"],
    )
}

pub(in crate::mcp::ops) fn check_sacct(
    config: &Config,
    cluster: &crate::config::ClusterConfig,
) -> Result<String> {
    let cluster_option = slurm::accounting_cluster_option(config, &cluster.name)?;
    let command = format!(
        "sacct -X{cluster_option} -S now-1hour -u {} -n -P --format=JobID,State 2>/dev/null",
        crate::command::shell_quote(&cluster.user)
    );
    slurm::scheduler_text(config, &cluster.name, "sh", &["-c", &command])
}

pub(in crate::mcp::ops) fn check_sinfo(
    config: &Config,
    cluster: &crate::config::ClusterConfig,
) -> Result<String> {
    slurm::scheduler_text(
        config,
        &cluster.name,
        "sinfo",
        &["-h", "-o", "%P|%a|%T|%C|%G"],
    )
}
