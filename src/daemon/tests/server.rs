use super::*;

fn config(state_path: std::path::PathBuf) -> Config {
    Config {
        local_user: "local".into(),
        remote_user: "remote".into(),
        ssh_host: "cluster.example".into(),
        state_path,
        executable: std::path::PathBuf::from("slurm-log"),
        sbatch_banks: Vec::new(),
        clusters: Vec::new(),
    }
}

#[test]
fn detail_resolution_caches_success_and_preserves_failures_offline() {
    let cache: DetailCache = Arc::new(Mutex::new(HashMap::new()));
    let key = format!("cispa\0{}", 42);
    let reply = resolve_detail_reply(&cache, key.clone(), false, |_| {
        Ok(JobDetails {
            cluster: "cispa".into(),
            id: "42".into(),
            state: "RUNNING".into(),
            ..JobDetails::default()
        })
    });
    assert_eq!(reply.details.unwrap().state, "RUNNING");

    cache.lock().unwrap().get_mut(&key).unwrap().created =
        Instant::now() - FORCED_DETAIL_MINIMUM - Duration::from_secs(1);
    let stale = resolve_detail_reply(&cache, key, true, |previous| {
        assert_eq!(previous.unwrap().id, "42");
        Err(anyhow::anyhow!("temporary accounting outage"))
    });
    let stale = stale.details.unwrap();
    assert_eq!(stale.state, "RUNNING");
    assert!(stale.stale_error.contains("temporary accounting outage"));

    let empty: DetailCache = Arc::new(Mutex::new(HashMap::new()));
    let failure = resolve_detail_reply(&empty, format!("cispa\0{}", 99), false, |_| {
        Err(anyhow::anyhow!("not found"))
    });
    assert!(failure.error.unwrap().contains("not found"));
}

#[test]
fn query_error_does_not_overwrite_valid_cached_snapshot_and_clears_refreshing() {
    let key = cache_key("cispa", false);
    let now = Instant::now();
    let cache: SharedCache = Arc::new(Mutex::new(HashMap::from([(
        key.clone(),
        CachedReply {
            created: now - Duration::from_secs(30),
            last_access: now,
            refreshing: true,
            last_force: None,
            reply: Arc::new(Reply {
                jobs: vec![Job {
                    cluster: "cispa".into(),
                    id: "keep-me".into(),
                    state: "RUNNING".into(),
                    ..Job::default()
                }],
                ..empty_reply()
            }),
        },
    )])));
    let reply = apply_query_result(
        &cache,
        key.clone(),
        "cispa",
        false,
        true,
        Err(anyhow::anyhow!("transient ssh outage")),
    );
    assert!(reply.error.unwrap().contains("transient ssh outage"));
    let entries = cache.lock().unwrap();
    let entry = entries.get(&key).unwrap();
    assert!(!entry.refreshing);
    assert!(entry.last_force.is_some());
    assert!(entry.reply.error.is_none());
    assert_eq!(entry.reply.jobs[0].id, "keep-me");
}

#[test]
fn query_error_on_empty_cache_is_not_cached() {
    let key = cache_key("cispa", false);
    let cache: SharedCache = Arc::new(Mutex::new(HashMap::new()));
    let reply = apply_query_result(
        &cache,
        key.clone(),
        "cispa",
        false,
        false,
        Err(anyhow::anyhow!("controller unreachable")),
    );
    assert!(reply.error.unwrap().contains("controller unreachable"));
    assert!(!cache.lock().unwrap().contains_key(&key));
}

#[test]
fn inflight_force_query_is_throttled_without_scheduler_access() {
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path().join("state.json"));
    let now = Instant::now();
    let cache = Arc::new(Mutex::new(HashMap::from([(
        cache_key("both", false),
        CachedReply {
            created: now - Duration::from_secs(60),
            last_access: now,
            refreshing: true,
            last_force: None,
            reply: Arc::new(Reply {
                jobs: vec![Job {
                    id: "in-flight".into(),
                    ..Job::default()
                }],
                ..empty_reply()
            }),
        },
    )])));
    let details = Arc::new(Mutex::new(HashMap::new()));
    let (mut client, mut server) = UnixStream::pair().unwrap();
    write_frame(
        &mut client,
        &Request::Query {
            cluster: "both".into(),
            filter: "all".into(),
            archive: false,
            force: true,
        },
    )
    .unwrap();
    assert!(!handle_stream(&config, &cache, &details, &mut server).unwrap());
    let reply: Reply = read_frame(&mut client).unwrap();
    assert_eq!(reply.jobs[0].id, "in-flight");
}
