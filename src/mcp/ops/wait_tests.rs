use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::*;
use crate::model::Job;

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
