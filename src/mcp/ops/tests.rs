use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::*;

#[path = "wait_tests.rs"]
mod wait_tests;

fn object(value: Value) -> JsonObject {
    value.as_object().unwrap().clone()
}

#[test]
fn catalog_generation_uses_real_newline_separator() {
    let banks = vec![bank::BankHealth {
        name: "b".into(),
        path: std::path::PathBuf::from("/tmp/b"),
        scripts: 1,
        indexed_at: 42,
        repo_commit: None,
        fingerprint: 0x1234,
        error: None,
    }];
    let expected = sha256(b"b:0000000000001234:42\n");
    assert_eq!(catalog_generation(&banks), expected);
}

#[test]
fn resource_directives_never_confuse_similar_flags() {
    let resources = script_resources(&[
        "--gres=gpu:1".into(),
        "--mem=32G".into(),
        "--cpus-per-task=4".into(),
        "--time=01:00:00".into(),
    ]);
    assert_eq!(resources["gres"], "gpu:1");
    assert_eq!(resources["mem"], "32G");
    assert_eq!(resources["cpus-per-task"], "4");
    assert_eq!(resources["time"], "01:00:00");

    let resources = script_resources(&["--mem-per-cpu=8G".into(), "--gpus 2".into()]);
    assert!(resources.get("mem").is_none());
    assert_eq!(resources["gpus"], "2");

    assert_eq!(script_resources(&[]), json!({}));
    assert_eq!(directive_value("--mem", "--mem"), Some(""));
    assert_eq!(directive_value("--nodes=2", "--nodes"), Some("2"));
    assert_eq!(directive_value("--nodes 2", "--nodes"), Some("2"));
    assert_eq!(directive_value("--nodelist=x", "--nodes"), None);
}

#[test]
fn probe_status_formats_expected_strings() {
    assert_eq!(probe_status(&Ok(true)), "ok");
    assert_eq!(probe_status(&Ok(false)), "error");
    assert_eq!(
        probe_status(&Err(anyhow::anyhow!("timeout expired"))),
        "error: timeout expired"
    );
}

#[test]
fn mcp_ops_doctor_and_refresh_bank_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let bank = directory.path().join("bank");
    std::fs::create_dir(&bank).unwrap();
    std::fs::write(
        bank.join("train.sbatch"),
        "#!/bin/sh\n#SBATCH --job-name=train\n",
    )
    .unwrap();
    let config = Config {
        local_user: "offline".into(),
        remote_user: "offline".into(),
        ssh_host: "offline.invalid".into(),
        state_path: directory.path().join("state.json"),
        executable: std::path::PathBuf::from("slurm-log"),
        sbatch_banks: vec![crate::config::SbatchBankConfig {
            path: bank,
            name: None,
        }],
        clusters: vec![crate::config::ClusterConfig {
            name: "local".into(),
            controller: None,
            transport: "local".into(),
            user: "offline".into(),
            ssh_host: String::new(),
            working_directory: directory.path().to_path_buf(),
            accounting: false,
        }],
    };
    let server = McpServer::new(config);
    let doctor_result = server.doctor().unwrap();
    assert!(doctor_result["ok"].as_bool().unwrap());
    assert!(doctor_result["healthy"].is_boolean());
    assert!(doctor_result["status"].is_string());
    assert!(doctor_result["summary"].is_string());
    assert_eq!(
        doctor_result["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        doctor_result["capabilities"]["wait_job_unbounded"].as_bool(),
        Some(true)
    );
    assert!(doctor_result["insights"].is_array());
    assert!(doctor_result["scheduler_health"]["clusters"].is_array());
    let cluster_entry = &doctor_result["scheduler_health"]["clusters"][0];
    assert!(cluster_entry["latency_ms"]["squeue"].is_u64());
    assert!(cluster_entry["latency_ms"]["sinfo"].is_u64());
    assert!(cluster_entry["config_notes"].is_array());
    assert!(doctor_result["bank_health"].is_object());
    assert!(doctor_result["bank_health"]["total_scripts"].is_u64());

    let refresh_result = server.refresh_bank().unwrap();
    assert!(refresh_result["ok"].as_bool().unwrap());
    assert!(refresh_result["total"].as_u64().is_some());
}

#[test]
fn doctor_parsers_summarize_squeue_sacct_and_sinfo() {
    let squeue = parse_squeue_summary(
        "101|RUNNING|gpu|None\n\
         102|PENDING|gpu|Resources\n\
         103|PENDING|gpu|Resources\n\
         104|PENDING|cpu|Priority\n",
    );
    assert_eq!(squeue.total, 4);
    assert_eq!(squeue.by_state.get("RUNNING"), Some(&1));
    assert_eq!(squeue.by_state.get("PENDING"), Some(&3));
    assert_eq!(squeue.pending_reasons.get("Resources"), Some(&2));
    assert_eq!(squeue.pending_reasons.get("Priority"), Some(&1));
    assert_eq!(squeue.partitions.get("gpu"), Some(&3));

    let sacct = parse_sacct_summary(
        "90|COMPLETED\n\
         91|FAILED\n\
         92|CANCELLED by 1000\n",
    );
    assert_eq!(sacct.total, 3);
    assert_eq!(sacct.by_state.get("COMPLETED"), Some(&1));
    assert_eq!(sacct.by_state.get("FAILED"), Some(&1));
    assert_eq!(sacct.by_state.get("CANCELLED"), Some(&1));

    let sinfo = parse_sinfo_summary(
        "gpu*|up|mixed|8/8/0/16|gpu:a100:2\n\
         cpu|drain|drained|0/0/32/32|(null)\n",
    );
    assert_eq!(sinfo.partitions, 2);
    assert_eq!(sinfo.default_partition.as_deref(), Some("gpu"));
    assert_eq!(sinfo.down_partitions, vec!["cpu"]);
    assert_eq!(sinfo.cpus_allocated, 8);
    assert_eq!(sinfo.cpus_idle, 8);
    assert_eq!(sinfo.cpus_other, 32);
    assert_eq!(sinfo.cpus_total, 48);
    assert_eq!(sinfo.gres_types, vec!["gpu:a100:2"]);
}

#[test]
fn adopt_job_validates_hash_and_matching_name() {
    let directory = tempfile::tempdir().unwrap();
    let config = Config {
        local_user: "offline".into(),
        remote_user: "offline".into(),
        ssh_host: "offline.invalid".into(),
        state_path: directory.path().join("state.json"),
        executable: std::path::PathBuf::from("slurm-log"),
        sbatch_banks: Vec::new(),
        clusters: vec![crate::config::ClusterConfig {
            name: "local".into(),
            controller: None,
            transport: "local".into(),
            user: "offline".into(),
            ssh_host: String::new(),
            working_directory: directory.path().to_path_buf(),
            accounting: false,
        }],
    };
    let server = McpServer::new(config);
    let invalid_sha = object(json!({
        "cluster": "local",
        "job_id": "42",
        "expected_job_name": "train",
        "batch_script_sha256": "bad_hex"
    }));
    assert!(server.adopt_job(&invalid_sha, "test-client").is_err());
}

#[test]
fn mcp_ops_tools_handle_arguments_and_fallbacks() {
    let directory = tempfile::tempdir().unwrap();
    let config = Config {
        local_user: "offline".into(),
        remote_user: "offline".into(),
        ssh_host: "offline.invalid".into(),
        state_path: directory.path().join("state.json"),
        executable: std::path::PathBuf::from("slurm-log"),
        sbatch_banks: Vec::new(),
        clusters: vec![
            crate::config::ClusterConfig {
                name: "local".into(),
                controller: None,
                transport: "local".into(),
                user: "offline".into(),
                ssh_host: String::new(),
                working_directory: directory.path().to_path_buf(),
                accounting: true,
            },
            crate::config::ClusterConfig {
                name: "remote".into(),
                controller: None,
                transport: "ssh".into(),
                user: "offline".into(),
                ssh_host: "remote.invalid".into(),
                working_directory: directory.path().to_path_buf(),
                accounting: false,
            },
        ],
    };
    let server = McpServer::new(config.clone());

    // Missing / invalid job arguments
    assert!(
        server
            .explain_pending(&object(json!({"cluster":"local"})))
            .is_err()
    );
    assert!(
        server
            .explain_pending(&object(json!({"cluster":"nonexistent","job_id":"1"})))
            .is_err()
    );

    assert!(
        server
            .wait_job(&object(json!({"cluster":"local"})))
            .is_err()
    );
    assert!(
        server
            .wait_job(&object(
                json!({"cluster":"local","job_id":"999","timeout_seconds":1})
            ))
            .is_err()
    );

    let adopt_missing = object(json!({
        "cluster": "local",
        "job_id": "999",
        "expected_job_name": "train"
    }));
    assert!(server.adopt_job(&adopt_missing, "test-client").is_err());

    let adopt_with_sha = object(json!({
        "cluster": "local",
        "job_id": "999",
        "expected_job_name": "train",
        "batch_script_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    }));
    assert!(server.adopt_job(&adopt_with_sha, "test-client").is_err());

    // Partitions parsing
    let _ = partitions(&config, "local");
    let _ = check_squeue(&config, &config.clusters[0]);
    let _ = check_sacct(&config, &config.clusters[0]);
    let _ = check_sinfo(&config, &config.clusters[0]);
}
