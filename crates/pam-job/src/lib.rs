use std::ffi::{CStr, CString, c_char, c_int, c_void};

const PAM_SUCCESS: c_int = 0;
const PAM_SESSION_ERR: c_int = 14;
const PAM_USER: c_int = 2;
const PAM_RHOST: c_int = 4;
const HELPER: &CStr = c"/usr/bin/job";

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_get_item(pamh: *const c_void, item_type: c_int, item: *mut *const c_void) -> c_int;
}

fn user(pamh: *const c_void) -> Option<CString> {
    let mut item: *const c_void = std::ptr::null();
    // SAFETY: pamh is the handle libpam passed to this module, and item is a writable pointer slot.
    if unsafe { pam_get_item(pamh, PAM_USER, &mut item) } != PAM_SUCCESS || item.is_null() {
        return None;
    }
    // SAFETY: libpam keeps PAM_USER as a NUL-terminated string that lives as long as the handle, and item is not null.
    let name = unsafe { CStr::from_ptr(item.cast::<c_char>()) };
    plain_name(name.to_bytes()).then(|| name.to_owned())
}

fn peer(pamh: *const c_void) -> Option<CString> {
    let mut item: *const c_void = std::ptr::null();
    // SAFETY: pamh is the handle libpam passed to this module, and item is a writable pointer slot.
    if unsafe { pam_get_item(pamh, PAM_RHOST, &mut item) } != PAM_SUCCESS || item.is_null() {
        return None;
    }
    // SAFETY: libpam keeps PAM_RHOST as a NUL-terminated string that lives as long as the handle, and item is not null.
    let address = unsafe { CStr::from_ptr(item.cast::<c_char>()) };
    plain_address(address.to_bytes()).then(|| address.to_owned())
}

pub fn plain_address(address: &[u8]) -> bool {
    !address.is_empty()
        && address.len() <= 64
        && address[0] != b'-'
        && address
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'%' | b'-'))
}

pub fn plain_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name[0] != b'-'
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

const FILTER_LIMIT: usize = 4096;

pub fn filter(output: &[u8]) -> Option<Vec<libc::sock_filter>> {
    let text = std::str::from_utf8(output).ok()?;
    let hex = text
        .lines()
        .find_map(|line| line.strip_prefix("seccomp "))?;
    if hex.is_empty() || hex.len() % 16 != 0 || hex.len() / 16 > FILTER_LIMIT {
        return None;
    }
    let field = |at: usize, width: usize| u32::from_str_radix(hex.get(at..at + width)?, 16).ok();
    (0..hex.len() / 16)
        .map(|index| {
            let at = index * 16;
            Some(libc::sock_filter {
                code: u16::try_from(field(at, 4)?).ok()?,
                jt: u8::try_from(field(at + 4, 2)?).ok()?,
                jf: u8::try_from(field(at + 6, 2)?).ok()?,
                k: field(at + 8, 8)?,
            })
        })
        .collect()
}

fn install(program: &[libc::sock_filter]) -> bool {
    let Ok(len) = u16::try_from(program.len()) else {
        return false;
    };
    let fprog = libc::sock_fprog {
        len,
        filter: program.as_ptr() as *mut libc::sock_filter,
    };
    // SAFETY: fprog points at program, which lives until prctl returns, and len is its length.
    unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &fprog as *const _,
        ) == 0
    }
}

fn helper(user: &CStr, session: libc::pid_t, peer: Option<&CStr>) -> Option<Vec<u8>> {
    let Ok(pid) = CString::new(session.to_string()) else {
        return None;
    };
    let arguments = [
        c"job".as_ptr(),
        c"ssh-session".as_ptr(),
        user.as_ptr(),
        pid.as_ptr(),
        peer.map_or(std::ptr::null(), CStr::as_ptr),
        std::ptr::null(),
    ];
    let environment = [c"PATH=/usr/bin".as_ptr(), std::ptr::null()];
    run(HELPER, &arguments, &environment, HELPER_WAIT)
}

const HELPER_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn run(
    program: &CStr,
    arguments: &[*const c_char],
    environment: &[*const c_char],
    wait: std::time::Duration,
) -> Option<Vec<u8>> {
    let deadline = std::time::Instant::now() + wait;
    let mut pipe = [0 as libc::c_int; 2];
    // SAFETY: pipe points at an array of two integers that pipe2 fills.
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let [reading, writing] = pipe;
    // SAFETY: the child only calls dup2, execve and _exit, which are safe after fork in a process with threads.
    let child = unsafe { libc::fork() };
    if child < 0 {
        // SAFETY: reading is the read end pipe2 opened above, owned here and closed once.
        unsafe { libc::close(reading) };
        // SAFETY: writing is the write end pipe2 opened above, owned here and closed once.
        unsafe { libc::close(writing) };
        return None;
    }
    if child == 0 {
        // SAFETY: writing is the open write end of the pipe, and dup2 only takes two numbers.
        unsafe { libc::dup2(writing, 1) };
        // SAFETY: program, every argument and every environment entry are NUL-terminated strings the caller keeps alive, and both arrays end with a null pointer.
        unsafe { libc::execve(program.as_ptr(), arguments.as_ptr(), environment.as_ptr()) };
        job_sys::process::exit_now(127);
    }
    // SAFETY: writing is the write end pipe2 opened above; the child holds its own copy, and the parent closes its end once.
    unsafe { libc::close(writing) };
    let output = collect(reading, deadline);
    // SAFETY: reading is the read end pipe2 opened above, owned here and closed once.
    unsafe { libc::close(reading) };
    let status = reap(child, deadline)?;
    (libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0)
        .then_some(output)
        .flatten()
}

fn left(deadline: std::time::Instant) -> Option<libc::c_int> {
    let rest = deadline.checked_duration_since(std::time::Instant::now())?;
    libc::c_int::try_from(rest.as_millis())
        .ok()
        .filter(|ms| *ms > 0)
}

fn collect(reading: libc::c_int, deadline: std::time::Instant) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let mut watched = [libc::pollfd {
            fd: reading,
            events: libc::POLLIN,
            revents: 0,
        }];
        match job_sys::process::poll(&mut watched, left(deadline)?) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        // SAFETY: the pointer and length describe buffer, which read may fill.
        let got = unsafe { libc::read(reading, buffer.as_mut_ptr().cast(), buffer.len()) };
        if got > 0 {
            let got = usize::try_from(got).unwrap_or(0);
            if output.len().saturating_add(got) > FILTER_LIMIT * 16 + 64 {
                return None;
            }
            output.extend_from_slice(buffer.get(..got).unwrap_or(&[]));
        } else if got == 0 {
            return Some(output);
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

fn reap(child: libc::pid_t, deadline: std::time::Instant) -> Option<libc::c_int> {
    loop {
        match job_sys::process::wait(child, libc::WNOHANG) {
            Ok((found, status)) if found == child => return Some(status),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        if left(deadline).is_none() {
            let _ = job_sys::process::kill(child, libc::SIGKILL);
            while let Err(error) = job_sys::process::wait(child, 0) {
                if error.kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// # Safety
/// Called by libpam with its own handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_open_session(
    pamh: *mut c_void,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const c_char,
) -> c_int {
    guarded(|| open_session(pamh))
}

pub fn guarded(body: impl FnOnce() -> c_int + std::panic::UnwindSafe) -> c_int {
    std::panic::catch_unwind(body).unwrap_or(PAM_SESSION_ERR)
}

fn open_session(pamh: *const c_void) -> c_int {
    let Some(name) = user(pamh) else {
        return PAM_SESSION_ERR;
    };
    // SAFETY: PR_SET_NO_NEW_PRIVS takes only integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return PAM_SESSION_ERR;
    }
    let address = peer(pamh);
    let Ok(session) = libc::pid_t::try_from(std::process::id()) else {
        return PAM_SESSION_ERR;
    };
    let Some(output) = helper(&name, session, address.as_deref()) else {
        return PAM_SESSION_ERR;
    };
    match filter(&output) {
        Some(program) if install(&program) => PAM_SUCCESS,
        _ => PAM_SESSION_ERR,
    }
}

/// # Safety
/// Called by libpam with its own handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_close_session(
    _pamh: *mut c_void,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_inside_the_module_is_a_session_error() {
        assert_eq!(guarded(|| PAM_SUCCESS), PAM_SUCCESS);
        assert_eq!(guarded(|| unreachable!("a panic")), PAM_SESSION_ERR);
    }

    #[test]
    fn a_helper_that_does_not_end_is_killed_at_the_bound() {
        let environment = [std::ptr::null()];
        let sleeping = [c"sleep".as_ptr(), c"30".as_ptr(), std::ptr::null()];
        let started = std::time::Instant::now();
        let wait = std::time::Duration::from_millis(200);
        assert!(run(c"/bin/sleep", &sleeping, &environment, wait).is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let echo = [c"echo".as_ptr(), c"seccomp".as_ptr(), std::ptr::null()];
        assert_eq!(
            run(
                c"/bin/echo",
                &echo,
                &environment,
                std::time::Duration::from_secs(5)
            )
            .as_deref(),
            Some(&b"seccomp\n"[..])
        );
    }

    #[test]
    fn the_helper_s_filter_line_reads_back_as_instructions() {
        let read = filter(b"session Job 7\nseccomp 0020000000000004001500010000003e\n");
        let Some(program) = read else {
            unreachable!("the filter line did not read");
        };
        assert_eq!(program.len(), 2);
        assert_eq!((program[0].code, program[0].k), (0x20, 4));
        assert_eq!(
            (program[1].code, program[1].jt, program[1].jf, program[1].k),
            (0x15, 0, 1, 0x3e)
        );
        assert!(filter(b"seccomp 00200000").is_none());
        assert!(filter(b"seccomp zz20000000000004").is_none());
        assert!(filter(b"no filter here").is_none());
    }

    #[test]
    fn only_a_plain_user_name_reaches_the_helper() {
        assert!(plain_name(b"alice"));
        assert!(plain_name(b"svc_build-2.x"));
        assert!(!plain_name(b""));
        assert!(!plain_name(b"-h"));
        assert!(!plain_name(b"a b"));
        assert!(!plain_name(b"../root"));
        assert!(!plain_name(&[b'a'; 33]));
    }
}
