use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::*;

fn object(value: Value) -> JsonObject {
    value.as_object().unwrap().clone()
}

#[test]
fn wait_conditions_default_and_validate() {
    let flags = wait_until(&JsonObject::new()).unwrap();
    assert!(flags.state_change);
    assert!(!flags.completion);
    assert!(!flags.log_change);

    let flags = wait_until(&object(json!({"until":["completion","log_change"]}))).unwrap();
    assert!(!flags.state_change);
    assert!(flags.completion);
    assert!(flags.log_change);

    assert!(wait_until(&object(json!({"until":["fly"]}))).is_err());
    assert!(wait_until(&object(json!({"until":7}))).is_err());

    // Unbounded timeout by default, null, or 0; positive integer honored.
    assert_eq!(optional_wait_timeout(&JsonObject::new()).unwrap(), None);
    assert_eq!(
        optional_wait_timeout(&object(json!({"timeout_seconds": null}))).unwrap(),
        None
    );
    assert_eq!(
        optional_wait_timeout(&object(json!({"timeout_seconds": 0}))).unwrap(),
        None
    );
    assert_eq!(
        optional_wait_timeout(&object(json!({"timeout_seconds": 3600}))).unwrap(),
        Some(Duration::from_secs(3600))
    );

    // target_states and log_pattern implicitly enable their respective flags.
    let spec = wait_spec(&object(json!({"target_states": ["RUNNING"]}))).unwrap();
    assert!(spec.until.target_state);
    assert!(!spec.until.state_change);
    assert!(spec.timeout.is_none());

    let spec = wait_spec(&object(json!({"log_pattern": "READY"}))).unwrap();
    assert!(spec.until.log_pattern);
    assert!(!spec.until.state_change);
    assert!(wait_spec(&object(json!({"until": ["target_state"]}))).is_err());
    assert!(wait_spec(&object(json!({"until": ["log_pattern"]}))).is_err());
}

fn test_job(id: &str, state: &str) -> Job {
    Job {
        cluster: "local".into(),
        id: id.into(),
        name: "train".into(),
        state: state.into(),
        ..Job::default()
    }
}

#[test]
fn wait_job_stops_immediately_on_state_change_without_timeout() {
    let spec = WaitSpec {
        until: WaitFlags {
            state_change: true,
            completion: false,
            log_change: false,
            target_state: false,
            log_pattern: false,
        },
        target_states: Vec::new(),
        log_pattern: None,
        timeout: None,
        poll_interval: Duration::from_millis(10),
    };
    let cancel = AtomicBool::new(false);
    let mut polls = 0usize;
    let result = wait_job_with(
        "local",
        "42",
        &spec,
        &cancel,
        || {
            polls += 1;
            if polls == 1 {
                Ok(test_job("42", "PENDING"))
            } else {
                Ok(test_job("42", "RUNNING"))
            }
        },
        || None,
        |_| None,
    )
    .unwrap();
    assert_eq!(polls, 2);
    assert_eq!(result["initial_state"], "PENDING");
    assert_eq!(result["final_state"], "RUNNING");
    assert_eq!(result["changed"], true);
    assert_eq!(result["completed"], false);
    assert_eq!(result["timeout"], false);
    assert_eq!(result["cancelled"], false);
    assert_eq!(result["signal"], "state_change");
}

#[test]
fn wait_job_stops_on_log_pattern_and_target_state() {
    let cancel = AtomicBool::new(false);
    let spec = WaitSpec {
        until: WaitFlags {
            state_change: false,
            completion: false,
            log_change: false,
            target_state: false,
            log_pattern: true,
        },
        target_states: Vec::new(),
        log_pattern: Some("READY".into()),
        timeout: None,
        poll_interval: Duration::from_millis(10),
    };
    let mut log_polls = 0usize;
    let result = wait_job_with(
        "local",
        "43",
        &spec,
        &cancel,
        || Ok(test_job("43", "RUNNING")),
        || None,
        |_| {
            log_polls += 1;
            if log_polls == 1 {
                Some(("initializing\n".into(), 13, "g1".into()))
            } else {
                Some(("server READY\n".into(), 26, "g2".into()))
            }
        },
    )
    .unwrap();
    assert_eq!(log_polls, 2);
    assert_eq!(result["signal"], "log_pattern");
    assert_eq!(result["matched_pattern"], "READY");
    assert_eq!(result["changed"], true);

    let spec_state = WaitSpec {
        until: WaitFlags {
            state_change: false,
            completion: false,
            log_change: false,
            target_state: true,
            log_pattern: false,
        },
        target_states: vec!["COMPLETED".into(), "FAILED".into()],
        log_pattern: None,
        timeout: None,
        poll_interval: Duration::from_millis(10),
    };
    let mut state_polls = 0usize;
    let result = wait_job_with(
        "local",
        "44",
        &spec_state,
        &cancel,
        || {
            state_polls += 1;
            if state_polls < 3 {
                Ok(test_job("44", "RUNNING"))
            } else {
                Ok(test_job("44", "FAILED"))
            }
        },
        || None,
        |_| None,
    )
    .unwrap();
    assert_eq!(state_polls, 3);
    assert_eq!(result["signal"], "target_state");
    assert_eq!(result["matched_state"], "FAILED");
    assert_eq!(result["completed"], true);
}

#[test]
fn wait_job_treats_not_found_as_completion_and_honors_timeout_and_cancel() {
    let cancel = AtomicBool::new(false);
    let completion_spec = WaitSpec {
        until: WaitFlags {
            state_change: false,
            completion: true,
            log_change: false,
            target_state: false,
            log_pattern: false,
        },
        target_states: Vec::new(),
        log_pattern: None,
        timeout: None,
        poll_interval: Duration::from_millis(10),
    };
    let mut polls = 0usize;
    let result = wait_job_with(
        "local",
        "45",
        &completion_spec,
        &cancel,
        || {
            polls += 1;
            if polls == 1 {
                Ok(test_job("45", "RUNNING"))
            } else {
                Err(slurm::ExactJobError::NotFound.into())
            }
        },
        || None,
        |_| None,
    )
    .unwrap();
    assert_eq!(result["completed"], true);
    assert_eq!(result["signal"], "completion");
    assert!(!result["warnings"].as_array().unwrap().is_empty());

    let timeout_spec = WaitSpec {
        until: WaitFlags {
            state_change: true,
            completion: false,
            log_change: false,
            target_state: false,
            log_pattern: false,
        },
        target_states: Vec::new(),
        log_pattern: None,
        timeout: Some(Duration::from_millis(40)),
        poll_interval: Duration::from_millis(20),
    };
    let result = wait_job_with(
        "local",
        "46",
        &timeout_spec,
        &cancel,
        || Ok(test_job("46", "RUNNING")),
        || None,
        |_| None,
    )
    .unwrap();
    assert_eq!(result["timeout"], true);
    assert_eq!(result["signal"], "timeout");

    cancel.store(true, Ordering::Release);
    let result = wait_job_with(
        "local",
        "47",
        &completion_spec,
        &cancel,
        || Ok(test_job("47", "RUNNING")),
        || None,
        |_| None,
    )
    .unwrap();
    assert_eq!(result["cancelled"], true);
    assert_eq!(result["signal"], "cancelled");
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
