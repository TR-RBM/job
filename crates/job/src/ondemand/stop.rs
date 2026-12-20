use std::process::ExitCode;
use std::time::Duration;

use super::message;
use crate::model::{Request, Response};
use crate::service::record;

const STOP_WAIT: Duration = Duration::from_secs(30);

fn running(socket: &std::path::Path) -> Vec<String> {
    match crate::client::call(socket, &Request::Queue) {
        Ok(Response::Queue { view }) => view
            .jobs
            .iter()
            .filter(|entry| entry.job.state.active())
            .map(|entry| format!("{} ({})", entry.job.id, entry.job.spec.argv.join(" ")))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    if rest != ["stop"] {
        return Err(message("usage: job service stop", &[]));
    }
    crate::store::Store::validate_default_selection().map_err(|error| error.to_string())?;
    let state = crate::store::Store::default_root();
    let Some(named) = record::read(&state) else {
        println!(
            "{}",
            message(
                "no service runs on {state}; there is nothing to stop",
                &[("state", state.display().to_string())],
            )
        );
        return Ok(ExitCode::SUCCESS);
    };
    let handle = crate::process::Handle::open(named.pid, Some(named.start_ticks))
        .ok()
        .filter(|handle| handle.alive().unwrap_or(false));
    let Some(handle) = handle else {
        println!(
            "{}",
            message(
                "the service that service.json names (pid {pid}) has already ended without stopping on purpose; the next client starts it again, and a supervisor of a running Job restarts it",
                &[("pid", named.pid.to_string())],
            )
        );
        return Ok(ExitCode::SUCCESS);
    };
    if matches!(
        named.level,
        crate::service::level::Level::User | crate::service::level::Level::System
    ) {
        eprintln!(
            "job: {}",
            message(
                "the service (pid {pid}) runs at {level} and was started by a service manager, which would start it again; stop it there, for example with systemctl --user stop jobd, systemctl stop jobd or sv down job",
                &[
                    ("pid", named.pid.to_string()),
                    ("level", named.level.describe()),
                ],
            )
        );
        return Ok(ExitCode::from(2));
    }
    let jobs = running(&named.socket);
    if jobs.is_empty() {
        println!(
            "{}",
            message(
                "stopping the service (pid {pid}); no Job runs",
                &[("pid", named.pid.to_string())],
            )
        );
    } else {
        println!(
            "{}",
            message(
                "stopping the service (pid {pid}); these Jobs go on running, without time limits or watching, until a client starts the service again: {jobs}",
                &[("pid", named.pid.to_string()), ("jobs", jobs.join(", ")),],
            )
        );
    }
    handle.signal(libc::SIGTERM).map_err(|error| {
        message(
            "cannot stop the service (pid {pid}): {error}; stop it through the service manager that started it",
            &[("pid", named.pid.to_string()), ("error", error.to_string())],
        )
    })?;
    let mut poll = [libc::pollfd {
        fd: handle.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    let ended = job_sys::process::poll(&mut poll, STOP_WAIT.as_millis() as i32)
        .is_ok_and(|ready| ready > 0);
    if !ended {
        return Err(message(
            "the service (pid {pid}) did not end within {seconds} s after SIGTERM; its log says why",
            &[
                ("pid", named.pid.to_string()),
                ("seconds", STOP_WAIT.as_secs().to_string()),
            ],
        ));
    }
    println!("{}", message("the service stopped", &[]));
    Ok(ExitCode::SUCCESS)
}
