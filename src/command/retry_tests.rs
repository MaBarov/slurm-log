use super::*;

#[test]
fn ssh_retry_only_retries_and_cleans_socket_on_transport_errors() {
    let mut attempts = Vec::new();
    let mut cleanups = 0;
    let err = ssh_retry_with(
        "host",
        "cmd",
        None,
        |with_mux, _, _, _| {
            attempts.push(with_mux);
            Err(CommandExitError {
                code: Some(1),
                stderr: "squeue: invalid option".into(),
            }
            .into())
        },
        |_| cleanups += 1,
    )
    .unwrap_err();
    assert_eq!(attempts, vec![true]);
    assert_eq!(cleanups, 1);
    assert!(format!("{err:#}").contains("invalid option"));

    attempts.clear();
    cleanups = 0;
    let err = ssh_retry_with(
        "host",
        "cmd",
        None,
        |with_mux, _, _, _| {
            attempts.push(with_mux);
            Err(anyhow::anyhow!("ssh exceeded the 30s command deadline"))
        },
        |_| cleanups += 1,
    )
    .unwrap_err();
    assert_eq!(attempts, vec![true]);
    assert_eq!(cleanups, 1);
    assert!(format!("{err:#}").contains("deadline"));

    attempts.clear();
    cleanups = 0;
    let out = ssh_retry_with(
        "host",
        "cmd",
        None,
        |with_mux, _, _, _| {
            attempts.push(with_mux);
            if with_mux {
                Err(CommandExitError {
                    code: Some(255),
                    stderr: "ControlSocket dead".into(),
                }
                .into())
            } else {
                Ok("recovered".into())
            }
        },
        |_| cleanups += 1,
    )
    .unwrap();
    assert_eq!(out, "recovered");
    assert_eq!(attempts, vec![true, true, false]);
    assert_eq!(cleanups, 2);
}

#[test]
fn early_exit_stderr_is_not_masked_by_stdin_broken_pipe() {
    let big_input = vec![b'x'; 256 * 1024];
    let error = text_with_input_limit(
        "sh",
        &["-c", "printf 'real stderr error' >&2; exit 3"],
        &big_input,
        None,
        1024,
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("real stderr error"),
        "unexpected error: {error:#}"
    );
}
