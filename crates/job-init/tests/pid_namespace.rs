use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const STAND_IN: &str = "echo READY=1 >&3; sleep 0.5; (sleep 2 &); exec sleep 600";

fn namespaces_refused() -> Option<String> {
    match Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--pid",
            "--fork",
            "--mount",
            "--mount-proc",
            "true",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!(
            "unshare of a user and process namespace ended with {status}"
        )),
        Err(error) => Some(format!("unshare cannot be run: {error}")),
    }
}

fn configured(base: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(base)?;
    std::fs::write(
        base.join("init.toml"),
        format!(
            "jobd = [\"/bin/sh\", \"-c\", \"{STAND_IN}\"]\ngrace = \"2s\"\nlog = \"{}\"\nscreen = \"\"\nservices = \"\"\n",
            base.join("boot.log").display()
        ),
    )?;
    std::fs::write(base.join("boot.toml"), "")
}

fn children(pid: u32) -> Vec<u32> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|text| {
            text.split_whitespace()
                .filter_map(|word| word.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

fn state_and_name(pid: u32) -> Option<(char, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (head, tail) = stat.rsplit_once(')')?;
    let name = head.split_once('(')?.1.to_owned();
    let state = tail.split_whitespace().next()?.chars().next()?;
    Some((state, name))
}

fn waited(child: &mut Child, bound: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < bound {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

struct Cleanup(PathBuf, Option<Child>, Option<u32>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(init) = self.2 {
            let _ = Command::new("kill")
                .args(["-KILL", &init.to_string()])
                .status();
        }
        if let Some(child) = self.1.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn as_process_one_it_reaps_orphans_and_ends_on_sigterm_with_status_zero() {
    if let Some(reason) = namespaces_refused() {
        assert!(
            std::env::var_os("JOB_REQUIRE_NAMESPACES").is_none_or(|value| value != "1"),
            "JOB_REQUIRE_NAMESPACES=1 and {reason}"
        );
        // Written to the descriptor itself: the test harness hides what print macros write in a passing test.
        let _ = writeln!(std::io::stderr(), "skipped: {reason}");
        return;
    }
    let base = std::env::temp_dir().join(format!("job-init-pid1-{}", std::process::id()));
    configured(&base).unwrap();
    let mut unshare = Command::new("unshare");
    unshare
        .args([
            "--user",
            "--map-root-user",
            "--pid",
            "--fork",
            "--kill-child",
            "--mount",
            "--mount-proc",
        ])
        .arg(env!("CARGO_BIN_EXE_job-init"))
        .args(["--no-system", "--config"])
        .arg(&base)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let close_inherited = || {
        // SAFETY: close_range takes numbers only. With CLOSE_RANGE_CLOEXEC it closes nothing now and marks every descriptor from 3 up to close at exec, so a lock or pipe the test inherited (cargo's flock among them) never reaches job-init, while the pipe through which the standard library reports a failed exec stays open until the exec.
        let marked = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        // A kernel before 5.11 knows neither the call nor the flag; the test then runs with what it inherited.
        if marked < 0
            && !matches!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL)
            )
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the closure makes one system call and touches no memory of the parent, which is all a child may do between fork and exec.
    unsafe { unshare.pre_exec(close_inherited) };
    let unshare = unshare.spawn().unwrap();
    let mut cleanup = Cleanup(base.clone(), Some(unshare), None);
    let unshare_pid = cleanup.1.as_ref().unwrap().id();

    let start = Instant::now();
    let init = loop {
        if let Some(&pid) = children(unshare_pid).first() {
            cleanup.2 = Some(pid);
            break pid;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "job-init did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let start = Instant::now();
    loop {
        let log = std::fs::read_to_string(base.join("boot.log")).unwrap_or_default();
        if log.contains("jobd is ready") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the stand-in never became ready: {log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let start = Instant::now();
    let mut adopted = false;
    let mut zombie = true;
    while start.elapsed() < Duration::from_secs(10) {
        let found: Vec<(char, String)> = children(init)
            .into_iter()
            .filter_map(state_and_name)
            .collect();
        let sleeps = found.iter().filter(|(_, name)| name == "sleep").count();
        adopted |= sleeps >= 2;
        zombie = found.iter().any(|(state, _)| *state == 'Z');
        if adopted && sleeps == 1 && !zombie {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        adopted,
        "the orphaned sleep never became a child of process 1"
    );
    assert!(
        !zombie,
        "process 1 left a zombie: {:?}",
        children(init)
            .into_iter()
            .filter_map(state_and_name)
            .collect::<Vec<_>>()
    );

    let killed = Command::new("kill")
        .args(["-TERM", &init.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = waited(cleanup.1.as_mut().unwrap(), Duration::from_secs(30));
    let log = std::fs::read_to_string(base.join("boot.log")).unwrap_or_default();
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{log}");
    assert!(log.contains("stopping jobd and every process"), "{log}");
    cleanup.1 = None;
    cleanup.2 = None;
}
