fn run(config: &Config) -> Result<()> {
    let (socket, lock_path) = paths(config);
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(lock_path)?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(());
    }
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    // A blocking accept thread gives immediate wakeups without the old 10 ms
    // polling quantum. recv_timeout provides idle shutdown independently.
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            if sender.send(stream).is_err() {
                break;
            }
        }
    });
    let cache: SharedCache = Arc::new(Mutex::new(HashMap::new()));
    let detail_cache: DetailCache = Arc::new(Mutex::new(HashMap::new()));
    let log_cache: LogCache = Arc::new(Mutex::new(HashMap::new()));
    start_refresh_loop(config.clone(), Arc::clone(&cache));
    while let Ok(mut stream) = receiver.recv_timeout(IDLE_TIMEOUT) {
        if let Err(error) = validate_peer_credentials(&stream) {
            let _ = write_reply(
                &mut stream,
                &Reply {
                    error: Some(format!("unauthorized daemon connection: {error:#}")),
                    ..empty_reply()
                },
            );
            continue;
        }
        let _ = stream.set_read_timeout(Some(CLIENT_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_TIMEOUT));
        let request: Request = match read_frame(&mut stream) {
            Ok(req) => req,
            Err(error) => {
                let _ = write_reply(
                    &mut stream,
                    &Reply {
                        error: Some(format!("invalid daemon request: {error:#}")),
                        ..empty_reply()
                    },
                );
                continue;
            }
        };
        if matches!(request, Request::Stop) {
            let _ = write_reply(&mut stream, &empty_reply());
            break;
        }
        let config = config.clone();
        let cache = Arc::clone(&cache);
        let detail_cache = Arc::clone(&detail_cache);
        let log_cache = Arc::clone(&log_cache);
        thread::spawn(move || {
            if let Err(error) = dispatch_request(
                &config,
                &cache,
                &detail_cache,
                &log_cache,
                &mut stream,
                request,
            ) {
                let _ = write_reply(
                    &mut stream,
                    &Reply {
                        error: Some(format!("invalid daemon request: {error:#}")),
                        ..empty_reply()
                    },
                );
            }
        });
    }
    let _ = fs::remove_file(socket);
    Ok(())
}

#[cfg(test)]
fn handle_stream_with_logs(
    config: &Config,
    cache: &SharedCache,
    detail_cache: &DetailCache,
    log_cache: &LogCache,
    stream: &mut UnixStream,
) -> Result<bool> {
    let request: Request = read_frame(stream)?;
    if matches!(request, Request::Stop) {
        write_reply(stream, &empty_reply())?;
        return Ok(true);
    }
    dispatch_request(config, cache, detail_cache, log_cache, stream, request)?;
    Ok(false)
}

fn dispatch_request(
    config: &Config,
    cache: &SharedCache,
    detail_cache: &DetailCache,
    log_cache: &LogCache,
    stream: &mut UnixStream,
    request: Request,
) -> Result<()> {
    let reply = match request {
        Request::Ping => empty_reply(),
        Request::Stop => {
            write_reply(stream, &empty_reply())?;
            return Ok(());
        }
        Request::Details { cluster, id, force } => {
            crate::details::validate_cluster(config, &cluster)?;
            if !crate::model::valid_job_id(&id) {
                bail!("invalid job ID {id}");
            }
            // Do this before serving the detail cache as well as before a
            // live fetch: Unix-socket callers must not inherit a prior job
            // instance merely because its id still has a cache entry.
            crate::slurm::authorize_exact_job(config, &cluster, &id)?;
            let key = format!("{cluster}\0{id}");
            let reply = resolve_detail_reply(detail_cache, key, force, |previous| {
                crate::details::fetch(config, &cluster, &id, previous)
            });
            write_reply(stream, &reply)?;
            return Ok(());
        }
        Request::LogMetadata { cluster, id } => {
            let data = resolve_log_request(config, log_cache, &cluster, &id, LogRead::Metadata)?;
            write_frame(stream, &data)?;
            return Ok(());
        }
        Request::LogWindow {
            cluster,
            id,
            max_bytes,
        } => {
            let data = resolve_log_request(
                config,
                log_cache,
                &cluster,
                &id,
                LogRead::Window(max_bytes),
            )?;
            write_frame(stream, &data)?;
            return Ok(());
        }
        Request::LogRead {
            cluster,
            id,
            start,
            max_bytes,
        } => {
            let data = resolve_log_request(
                config,
                log_cache,
                &cluster,
                &id,
                LogRead::Range(start, max_bytes),
            )?;
            write_frame(stream, &data)?;
            return Ok(());
        }
        Request::Query {
            cluster,
            filter,
            archive,
            force,
        } => {
            crate::slurm::validate_query(&cluster, &filter)?;
            let key = cache_key(&cluster, archive);
            if force {
                let now = Instant::now();
                let throttled = {
                    let mut entries = cache.lock().unwrap_or_else(|error| error.into_inner());
                    if let Some(entry) = entries.get_mut(&key) {
                        entry.last_access = now;
                        if entry.refreshing
                            || entry
                                .last_force
                                .is_some_and(|last| last.elapsed() < FORCED_DETAIL_MINIMUM)
                        {
                            Some(Arc::clone(&entry.reply))
                        } else {
                            entry.last_force = Some(now);
                            entry.refreshing = true;
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(snapshot) = throttled {
                    write_filtered_reply(config, stream, &snapshot, &cluster, &filter)?;
                    return Ok(());
                }
            }
            if !force {
                let cached = {
                    let mut entries = cache.lock().unwrap_or_else(|error| error.into_inner());
                    entries.get_mut(&key).map(|entry| {
                        entry.last_access = Instant::now();
                        Arc::clone(&entry.reply)
                    })
                };
                if let Some(snapshot) = cached {
                    // A stale snapshot is deliberately returned immediately.
                    // The refresh loop updates it in the background, so opening
                    // another picker never waits for SSH or scheduler RPCs.
                    write_filtered_reply(config, stream, &snapshot, &cluster, &filter)?;
                    return Ok(());
                }
            }
            if force {
                crate::slurm::invalidate_caches(config);
            }
            let result = crate::slurm::all_jobs_direct(config, &cluster, "all", archive);
            let canonical = apply_query_result(cache, key, &cluster, archive, force, result);
            write_filtered_reply(config, stream, &canonical, &cluster, &filter)?;
            return Ok(());
        }
    };
    write_reply(stream, &reply)?;
    Ok(())
}
fn apply_query_result(
    cache: &SharedCache,
    key: String,
    cluster: &str,
    archive: bool,
    force: bool,
    result: Result<(Vec<Job>, Ledger, Vec<String>)>,
) -> Reply {
    let now = Instant::now();
    let mut entries = cache.lock().unwrap_or_else(|error| error.into_inner());
    match result {
        Ok((jobs, ledger, warnings)) => {
            let reply = Reply {
                jobs,
                ledger,
                warnings,
                error: None,
                details: None,
            };
            let last_force = force
                .then_some(now)
                .or_else(|| entries.get(&key).and_then(|entry| entry.last_force));
            entries.insert(
                key,
                CachedReply {
                    created: now,
                    last_access: now,
                    refreshing: false,
                    last_force,
                    reply: Arc::new(reply.clone()),
                },
            );
            invalidate_older_combined(&mut entries, cluster, archive, now);
            reply
        }
        Err(error) => {
            if let Some(entry) = entries.get_mut(&key) {
                entry.refreshing = false;
                if force {
                    entry.last_force = Some(now);
                }
            }
            Reply {
                error: Some(format!("{error:#}")),
                ..empty_reply()
            }
        }
    }
}

fn validate_peer_credentials(stream: &UnixStream) -> Result<()> {
    let peer = rustix::net::sockopt::get_socket_peercred(stream)?;
    if peer.uid != rustix::process::getuid() {
        bail!("unauthorized peer UID: {:?}", peer.uid);
    }
    Ok(())
}

#[cfg(test)]
fn handle_stream(
    config: &Config,
    cache: &SharedCache,
    detail_cache: &DetailCache,
    stream: &mut UnixStream,
) -> Result<bool> {
    let log_cache: LogCache = Arc::new(Mutex::new(HashMap::new()));
    handle_stream_with_logs(config, cache, detail_cache, &log_cache, stream)
}

fn resolve_detail_reply(
    detail_cache: &DetailCache,
    key: String,
    force: bool,
    fetch: impl FnOnce(Option<&JobDetails>) -> Result<JobDetails>,
) -> Reply {
    let (cached, previous) = {
        let mut entries = detail_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        cached_detail(&mut entries, &key, force)
    };
    let result = cached.map_or_else(|| fetch(previous.as_ref()), Ok);
    let mut entries = detail_cache
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    match result {
        Ok(details) => store_detail(&mut entries, key, details),
        Err(error) => failed_detail(&mut entries, &key, &error),
    }
}

fn cached_detail(
    entries: &mut HashMap<String, DetailEntry>,
    key: &str,
    force: bool,
) -> (Option<JobDetails>, Option<JobDetails>) {
    entries.retain(|_, entry| entry.last_access.elapsed() < Duration::from_secs(60));
    let mut previous = None;
    let cached = entries.get_mut(key).and_then(|entry| {
        entry.last_access = Instant::now();
        previous = Some(entry.details.clone());
        let base = if entry.details.terminal {
            DETAIL_TTL
        } else {
            ACTIVE_DETAIL_TTL
        };
        let normal = base.saturating_mul(1_u32 << entry.failures.min(2));
        let minimum = if force { FORCED_DETAIL_MINIMUM } else { normal };
        (entry.details.terminal || entry.created.elapsed() < minimum)
            .then(|| entry.details.clone())
    });
    (cached, previous)
}

fn store_detail(
    entries: &mut HashMap<String, DetailEntry>,
    key: String,
    details: JobDetails,
) -> Reply {
    if entries.len() >= 64
        && !entries.contains_key(&key)
        && let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, value)| value.last_access)
            .map(|(key, _)| key.clone())
    {
        entries.remove(&oldest);
    }
    let now = Instant::now();
    entries.insert(
        key,
        DetailEntry {
            created: now,
            last_access: now,
            failures: 0,
            details: details.clone(),
        },
    );
    Reply {
        details: Some(details),
        ..empty_reply()
    }
}

fn failed_detail(
    entries: &mut HashMap<String, DetailEntry>,
    key: &str,
    error: &anyhow::Error,
) -> Reply {
    if let Some(entry) = entries.get_mut(key) {
        entry.failures = entry.failures.saturating_add(1);
        entry.created = Instant::now();
        let mut stale = entry.details.clone();
        stale.stale_error = format!("{error:#}");
        Reply {
            details: Some(stale),
            ..empty_reply()
        }
    } else {
        Reply {
            error: Some(format!("{error:#}")),
            ..empty_reply()
        }
    }
}
