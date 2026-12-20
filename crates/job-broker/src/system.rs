use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::Options;
use crate::request::{self, Request};

const DELEGATED: [&str; 3] = ["cgroup.procs", "cgroup.subtree_control", "cgroup.threads"];
const BROKER_FD: libc::c_int = 4;
const GATE_FD: libc::c_int = 3;
const RECORD_FD: libc::c_int = 5;
const VERIFIER: &str = "job-auth";
const HASH_GROUP: &str = "shadow";
const TPM_GROUP: &str = "tpm";
const SHADOW: &str = "/etc/shadow";

const CHILD_LIMIT_MS: libc::c_int = 30_000;

struct User {
    uid: libc::uid_t,
    gid: libc::gid_t,
}

fn errno() -> std::io::Error {
    std::io::Error::last_os_error()
}

fn user(name: &str) -> Result<User, String> {
    let wanted = CString::new(name).map_err(|_| format!("a NUL byte in {name}"))?;
    // SAFETY: wanted is a NUL-terminated CString that lives until the call returns.
    let entry = unsafe { libc::getpwnam(wanted.as_ptr()) };
    if entry.is_null() {
        return Err(format!("the user {name} does not exist"));
    }
    // SAFETY: getpwnam returned a pointer to its own entry, not null, and no other passwd call runs before it is read here.
    let entry = unsafe { &*entry };
    let (uid, gid) = (entry.pw_uid, entry.pw_gid);
    if uid == 0 {
        return Err(format!(
            "{name} is root; jobd must run as a user of its own"
        ));
    }
    Ok(User { uid, gid })
}

fn group(name: &str) -> Result<libc::gid_t, String> {
    let wanted = CString::new(name).map_err(|_| format!("a NUL byte in {name}"))?;
    // SAFETY: wanted is a NUL-terminated CString that lives until the call returns.
    let entry = unsafe { libc::getgrnam(wanted.as_ptr()) };
    if entry.is_null() {
        return Err(format!("the group {name} does not exist"));
    }
    // SAFETY: getgrnam returned a pointer to its own entry, not null, and no other group call runs before it is read here.
    Ok(unsafe { (*entry).gr_gid })
}

fn own(path: &Path, user: &User) -> Result<(), String> {
    std::os::unix::fs::lchown(path, Some(user.uid), Some(user.gid))
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn own_directory(path: &Path, user: &User, mode: Option<libc::mode_t>) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let fail = |what: &str, error: std::io::Error| format!("{}: {what}: {error}", path.display());
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            fail(
                "not a directory that can be opened without following a link",
                error,
            )
        })?;
    std::os::unix::fs::fchown(&directory, Some(user.uid), Some(user.gid))
        .map_err(|error| fail("fchown", error))?;
    if let Some(mode) = mode {
        directory
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|error| fail("fchmod", error))?;
    }
    Ok(())
}

fn hand_over(options: &Options, user: &User) -> Result<(), String> {
    for directory in [&options.state, &options.runtime] {
        std::fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    }
    own_directory(&options.state, user, Some(0o711))?;
    own_directory(&options.runtime, user, None)?;
    delegate(&options.cgroup, user)
}

fn delegate(directory: &Path, user: &User) -> Result<(), String> {
    own(directory, user)?;
    for file in DELEGATED {
        let path = directory.join(file);
        if path.exists() {
            own(&path, user)?;
        }
    }
    for entry in
        std::fs::read_dir(directory).map_err(|e| format!("{}: {e}", directory.display()))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            delegate(&entry.path(), user)?;
        }
    }
    Ok(())
}

fn blocked() -> libc::sigset_t {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: set is room for one sigset_t, which sigemptyset fills.
    unsafe { libc::sigemptyset(set.as_mut_ptr()) };
    // SAFETY: sigemptyset cannot fail for a valid pointer, so it filled set.
    let mut set = unsafe { set.assume_init() };
    for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: set is a filled signal set, and signal is a valid signal number.
        unsafe { libc::sigaddset(&mut set, signal) };
    }
    set
}

fn environment(extra: &str) -> Vec<CString> {
    let mut all: Vec<CString> = std::env::vars()
        .filter(|(key, _)| key != "JOB_BROKER_FD")
        .filter_map(|(key, value)| CString::new(format!("{key}={value}")).ok())
        .collect();
    if let Ok(entry) = CString::new(extra) {
        all.push(entry);
    }
    all
}

fn pointers(strings: &[CString]) -> Vec<*const libc::c_char> {
    let mut list: Vec<*const libc::c_char> = strings.iter().map(|s| s.as_ptr()).collect();
    list.push(std::ptr::null());
    list
}

fn start_jobd(options: &Options, user: &User, theirs: libc::c_int) -> Result<libc::pid_t, String> {
    let argv = pointers(&options.program);
    let env_strings = environment(&format!("JOB_BROKER_FD={BROKER_FD}"));
    let envp = pointers(&env_strings);
    // SAFETY: the broker runs one thread, so no lock in the child's copy of memory is held by another thread.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        return Ok(pid);
    }
    let _ = job_sys::process::unblock_signals();
    let ok = placed(theirs, BROKER_FD)
        && job_sys::process::become_user(user.uid, user.gid, &[]).is_ok()
        && job_sys::process::no_new_privileges().is_ok()
        && dies_with_parent()
        && std::os::unix::process::parent_id() != 1;
    if ok {
        // SAFETY: argv and envp are arrays of NUL-terminated strings that live in this frame, each ending with a null pointer.
        unsafe { libc::execve(argv[0], argv.as_ptr(), envp.as_ptr()) };
    }
    job_sys::process::exit_now(127)
}

fn dies_with_parent() -> bool {
    // SAFETY: PR_SET_PDEATHSIG takes numbers only.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == 0 }
}

pub const SUPERVISOR_BASE: u32 = 3_000_000_000;

pub fn supervisor_uid(id: u64) -> Result<u32, String> {
    u32::try_from(id)
        .ok()
        .and_then(|id| SUPERVISOR_BASE.checked_add(id))
        .filter(|uid| *uid < u32::MAX - 1)
        .ok_or_else(|| format!("Job {id} is beyond the supervisors' range of uids"))
}

fn open_beneath(directory: libc::c_int, name: &str) -> Result<libc::c_int, String> {
    let wanted = CString::new(name).map_err(|_| format!("a NUL byte in {name}"))?;
    // SAFETY: wanted is a NUL-terminated CString that lives until the call returns; a bad directory only makes the call fail.
    let fd = unsafe {
        libc::openat(
            directory,
            wanted.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!("{name}: {}", errno()));
    }
    Ok(fd)
}

fn close_all(fds: &[libc::c_int]) {
    for fd in fds {
        // SAFETY: the caller owns each descriptor and uses none of them after this.
        unsafe { libc::close(*fd) };
    }
}

fn ready_within(fd: libc::c_int, limit_ms: libc::c_int) -> bool {
    let mut polled = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    job_sys::process::poll(&mut polled, limit_ms).is_ok_and(|ready| ready > 0)
}

fn wait_child(child: libc::pid_t, limit_ms: libc::c_int) -> Option<libc::c_int> {
    if let Ok(pidfd) = request::Pidfd::open(child)
        && !ready_within(pidfd.raw(), limit_ms)
    {
        let _ = pidfd.send(libc::SIGKILL);
        return None;
    }
    match job_sys::process::wait(child, 0) {
        Ok((found, status)) if found == child => Some(status),
        _ => None,
    }
}

fn placed(from: libc::c_int, to: libc::c_int) -> bool {
    if from == to {
        // SAFETY: F_SETFD takes numbers only and changes a flag of to, which stays open.
        unsafe { libc::fcntl(to, libc::F_SETFD, 0) == 0 }
    } else {
        // SAFETY: the caller hands over to, so whatever was open there may be closed by dup2.
        unsafe { libc::dup2(from, to) == to }
    }
}

fn entered(procs: &std::ffi::CStr) -> bool {
    // SAFETY: procs is a NUL-terminated string that lives until the call returns.
    let fd = unsafe { libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    // SAFETY: the byte string is one byte long and static.
    let written = unsafe { libc::write(fd, b"0".as_ptr().cast(), 1) } == 1;
    // SAFETY: fd was opened above, is owned here, and is not used after this.
    unsafe { libc::close(fd) };
    written
}

fn prepare_run(options: &Options, id: u64, jobd: &User, uid: u32) -> Result<(), String> {
    let root = CString::new(options.state.as_os_str().as_bytes())
        .map_err(|_| "a NUL byte in the state path".to_owned())?;
    // SAFETY: root is a NUL-terminated CString that lives until the call returns.
    let state = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if state < 0 {
        return Err(format!("{}: {}", options.state.display(), errno()));
    }
    let jobs = open_beneath(state, "jobs").inspect_err(|_| close_all(&[state]))?;
    let job = open_beneath(jobs, &id.to_string()).inspect_err(|_| close_all(&[state, jobs]))?;
    let run = open_beneath(job, "run").inspect_err(|_| close_all(&[state, jobs, job]))?;
    let opened = [state, jobs, job, run];
    let checked = (|| {
        for (fd, supervised) in [(jobs, false), (job, false), (run, true)] {
            // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
            let mut found: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: found is a stat the call fills, and fd is a descriptor opened above.
            let read = unsafe { libc::fstat(fd, &mut found) };
            if read != 0 || !owned_for_run(found.st_uid, supervised, jobd.uid, uid) {
                return Err(format!(
                    "a directory of Job {id} does not belong to the service's user"
                ));
            }
        }
        for fd in [jobs, job] {
            // SAFETY: fchmod takes numbers only, and fd is a descriptor opened above.
            if unsafe { libc::fchmod(fd, 0o711) } != 0 {
                return Err(format!("fchmod: {}", errno()));
            }
        }
        // SAFETY: fchown takes numbers only, and run is a descriptor opened above.
        let given = unsafe { libc::fchown(run, uid, jobd.gid) };
        // SAFETY: fchmod takes numbers only, and run is a descriptor opened above.
        if given != 0 || unsafe { libc::fchmod(run, 0o2770) } != 0 {
            return Err(format!("the run directory of Job {id}: {}", errno()));
        }
        Ok(())
    })();
    close_all(&opened);
    checked
}

fn owned_for_run(owner: u32, supervised: bool, jobd: u32, supervisor: u32) -> bool {
    owner == jobd || (supervised && owner == supervisor)
}

fn give_kill(cgroup: &Path, uid: u32) -> Result<(), String> {
    let path = CString::new(cgroup.as_os_str().as_bytes())
        .map_err(|_| "a NUL byte in the cgroup path".to_owned())?;
    // SAFETY: path is a NUL-terminated CString that lives until the call returns.
    let directory = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if directory < 0 {
        return Err(format!("{}: {}", cgroup.display(), errno()));
    }
    // SAFETY: the name is a static NUL-terminated string, and directory was opened above.
    let given = unsafe {
        libc::fchownat(
            directory,
            c"cgroup.kill".as_ptr(),
            uid,
            u32::MAX,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    let error = errno();
    // SAFETY: directory was opened above, is owned here, and is not used after this.
    unsafe { libc::close(directory) };
    if given != 0 {
        return Err(format!("{}/cgroup.kill: {error}", cgroup.display()));
    }
    Ok(())
}

fn spawn_supervisor(
    options: &Options,
    request: &Request,
    fds: &[libc::c_int],
) -> Result<libc::pid_t, String> {
    let Request::Spawn {
        id,
        cgroup,
        terminal,
        socket_group,
    } = request
    else {
        return Err("not a spawn".to_owned());
    };
    let [gate, errors, record] = fds else {
        return Err("a spawn needs the gate, the error file and the record".to_owned());
    };
    // SAFETY: F_GET_SEALS takes numbers only; a descriptor that is not open only makes the call fail.
    let seals = unsafe { libc::fcntl(*record, libc::F_GET_SEALS) };
    if seals < 0 || seals & libc::F_SEAL_WRITE == 0 {
        return Err("the record is not sealed against writing".to_owned());
    }
    let uid = supervisor_uid(*id)?;
    let jobd = user(&options.user)?;
    prepare_run(options, *id, &jobd, uid)?;
    if let Some(path) = cgroup {
        give_kill(path, uid)?;
    }
    let mut arguments: Vec<CString> = Vec::new();
    let mut push = |text: &[u8]| -> Result<(), String> {
        arguments.push(CString::new(text).map_err(|_| "a NUL byte".to_owned())?);
        Ok(())
    };
    push(options.image.as_os_str().as_bytes())?;
    push(b"shim")?;
    push(b"--state")?;
    push(options.state.as_os_str().as_bytes())?;
    push(b"--id")?;
    push(id.to_string().as_bytes())?;
    push(b"--supervisor-uid")?;
    push(uid.to_string().as_bytes())?;
    if let Some(group) = socket_group {
        push(b"--socket-group")?;
        push(group.as_bytes())?;
    }
    if let Some(path) = cgroup {
        push(b"--cgroup")?;
        push(path.as_os_str().as_bytes())?;
    }
    if let Some(path) = terminal {
        push(b"--terminal-socket")?;
        push(path.as_os_str().as_bytes())?;
    }
    push(b"--gate")?;
    push(GATE_FD.to_string().as_bytes())?;
    push(b"--record")?;
    push(RECORD_FD.to_string().as_bytes())?;
    let argv = pointers(&arguments);
    let env_strings = environment("JOB_BROKERED=1");
    let envp = pointers(&env_strings);
    let shims = CString::new(
        options
            .cgroup
            .join("shims/cgroup.procs")
            .as_os_str()
            .as_bytes(),
    )
    .map_err(|_| "a NUL byte in the cgroup path".to_owned())?;
    let null = c"/dev/null";
    let (gate, errors, record) = (*gate, *errors, *record);
    // SAFETY: the broker runs one thread, so no lock in the child's copy of memory is held by another thread.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        return Ok(pid);
    }
    let _ = job_sys::process::unblock_signals();
    let _ = job_sys::process::new_session();
    // SAFETY: null is a static NUL-terminated string.
    let input = unsafe { libc::open(null.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    let errors = copied_high(errors);
    let gate = copied_high(gate);
    let record = copied_high(record);
    let ready = entered(&shims)
        && input >= 0
        && errors >= 0
        && gate >= 0
        && record >= 0
        && placed(input, 0)
        && placed(input, 1)
        && placed(errors, 2)
        && placed(gate, GATE_FD)
        && placed(record, RECORD_FD);
    if ready {
        // SAFETY: argv and envp are arrays of NUL-terminated strings that live in this frame, each ending with a null pointer.
        unsafe { libc::execve(argv[0], argv.as_ptr(), envp.as_ptr()) };
    }
    job_sys::process::exit_now(127)
}

fn copied_high(fd: libc::c_int) -> libc::c_int {
    // SAFETY: F_DUPFD_CLOEXEC takes numbers only and leaves fd as it is.
    unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) }
}

fn write_line(fd: libc::c_int, text: &str) {
    // SAFETY: text is a readable buffer of text.len() bytes that lives until the call returns.
    unsafe { libc::write(fd, text.as_ptr().cast(), text.len()) };
}

fn read_line(fd: libc::c_int) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    // SAFETY: byte is a writable buffer of one byte that lives until the call returns.
    while line.len() < 4096 && unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) } == 1 {
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    String::from_utf8_lossy(&line).into_owned()
}

fn spawn_password(
    options: &Options,
    request: &Request,
    fds: &[libc::c_int],
) -> Result<libc::pid_t, String> {
    let Request::Auth { user, .. } = request else {
        return Err("not a verification".to_owned());
    };
    let [secret, verdict] = fds else {
        return Err("a password change needs the client's socket and the verdict pipe".to_owned());
    };
    let mut ends = [0; 2];
    // SAFETY: ends is room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe: {}", errno()));
    }
    // SAFETY: the broker runs one thread, so no lock in the child's copy of memory is held by another thread.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        close_all(&ends);
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        close_all(&ends);
        return Ok(pid);
    }
    let answer = match spawn_verifier(options, request, &[*secret, ends[1]]) {
        Err(message) => {
            crate::say(&format!("passwd for {user}: {message}"));
            format!("denied {user} verifier\n")
        }
        Ok(verifier) => {
            close_all(&ends[1..]);
            let line = read_line(ends[0]);
            let _ = job_sys::process::wait(verifier, 0);
            match line.strip_prefix(&format!("hash {user} ")) {
                Some(hash) => match crate::shadow::write(Path::new(SHADOW), user, hash.trim()) {
                    Ok(()) => {
                        crate::say(&format!("passwd for {user}: the shadow file was written"));
                        format!("ok {user}\n")
                    }
                    Err(message) => {
                        crate::say(&format!("passwd for {user}: {message}"));
                        format!("denied {user} shadow\n")
                    }
                },
                None if line.starts_with(&format!("denied {user} ")) => format!("{line}\n"),
                None => format!("denied {user} verifier\n"),
            }
        }
    };
    write_line(*verdict, &answer);
    job_sys::process::exit_now(0)
}

fn spawn_verifier(
    options: &Options,
    request: &Request,
    fds: &[libc::c_int],
) -> Result<libc::pid_t, String> {
    let Request::Auth {
        mode,
        user: name,
        values,
    } = request
    else {
        return Err("not a verification".to_owned());
    };
    let [secret, verdict] = fds else {
        return Err("a verification needs the client's socket and the verdict pipe".to_owned());
    };
    let program = options
        .auth
        .as_ref()
        .ok_or_else(|| "no verifier was named with --auth".to_owned())?;
    let verifier = user(VERIFIER)?;
    let mut groups = vec![group(HASH_GROUP)?];
    if let Ok(device) = group(TPM_GROUP) {
        groups.push(device);
    }
    let nul = |_| "a NUL byte".to_owned();
    let mut arguments = vec![
        CString::new(program.as_os_str().as_bytes()).map_err(nul)?,
        CString::new(format!("--{mode}")).map_err(nul)?,
        CString::new(name.as_str()).map_err(nul)?,
    ];
    for value in values {
        arguments.push(CString::new(value.as_str()).map_err(nul)?);
    }
    let argv = pointers(&arguments);
    let env_strings = [c"PATH=/usr/bin".to_owned(), c"LC_ALL=C".to_owned()];
    let envp = pointers(&env_strings);
    let null = c"/dev/null";
    let (secret, verdict) = (*secret, *verdict);
    // SAFETY: the broker runs one thread, so no lock in the child's copy of memory is held by another thread.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        return Ok(pid);
    }
    let _ = job_sys::process::unblock_signals();
    let _ = job_sys::process::new_session();
    // SAFETY: null is a static NUL-terminated string.
    let quiet = unsafe { libc::open(null.as_ptr(), libc::O_WRONLY) };
    let ok = moved(secret, 0)
        && moved(verdict, 1)
        && moved(quiet, 2)
        && alone()
        && crate::request::drop_bounding_set()
        && job_sys::process::become_user(verifier.uid, verifier.gid, &groups).is_ok()
        && job_sys::process::no_new_privileges().is_ok();
    if ok {
        // SAFETY: argv and envp are arrays of NUL-terminated strings that live in this frame, each ending with a null pointer.
        unsafe { libc::execve(argv[0], argv.as_ptr(), envp.as_ptr()) };
    }
    job_sys::process::exit_now(127)
}

fn moved(from: libc::c_int, to: libc::c_int) -> bool {
    // SAFETY: the child hands over to, so whatever was open there may be closed by dup2.
    unsafe { libc::dup2(from, to) == to }
}

fn alone() -> bool {
    // SAFETY: unshare takes flags only and touches no memory.
    unsafe { libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWIPC) == 0 }
}

#[derive(Debug, PartialEq, Eq)]
enum Received {
    Message(usize),
    Cut,
    Closed,
}

const READ_DESCRIPTORS: usize = 28;

fn receive(socket: libc::c_int, buffer: &mut [u8], fds: &mut Vec<libc::c_int>) -> Received {
    use std::os::fd::{BorrowedFd, IntoRawFd};
    // SAFETY: socket is the open connection the caller serves, and it stays open while this borrow lives.
    let borrowed = unsafe { BorrowedFd::borrow_raw(socket) };
    match job_sys::socket::receive(borrowed, buffer, READ_DESCRIPTORS) {
        Ok((0, _)) => Received::Closed,
        Ok((got, received)) => {
            fds.extend(received.into_iter().map(IntoRawFd::into_raw_fd));
            Received::Message(got)
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Received::Cut,
        Err(_) => Received::Closed,
    }
}

fn reply(socket: libc::c_int, text: &str, fd: Option<libc::c_int>) {
    use std::os::fd::BorrowedFd;
    // SAFETY: socket is the open connection the caller serves, and it stays open while this borrow lives.
    let borrowed = unsafe { BorrowedFd::borrow_raw(socket) };
    let attached: Vec<BorrowedFd<'_>> = fd
        .into_iter()
        // SAFETY: the caller passes a descriptor it holds open until reply returns.
        .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) })
        .collect();
    let _ = job_sys::socket::send(borrowed, text.as_bytes(), &attached);
}

fn serve_one(options: &Options, socket: libc::c_int) -> bool {
    let mut buffer = [0u8; request::REQUEST_BYTES];
    let mut fds = Vec::new();
    let length = match receive(socket, &mut buffer, &mut fds) {
        Received::Message(length) => length,
        Received::Closed => return false,
        Received::Cut => {
            let message = format!(
                "a request longer than {} bytes or with more descriptors than are read",
                request::REQUEST_BYTES
            );
            crate::say(&format!("refused: {message}"));
            reply(socket, &format!("error {message}"), None);
            return true;
        }
    };
    let text = String::from_utf8_lossy(buffer.get(..length).unwrap_or(&[]))
        .trim()
        .to_owned();
    let outcome = request::parse(&text).and_then(|request| {
        crate::answer(options, &request)?;
        match &request {
            Request::Spawn { .. } => {
                let pid = spawn_supervisor(options, &request, &fds)?;
                // SAFETY: pidfd_open takes numbers only.
                let pidfd =
                    unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) } as libc::c_int;
                Ok((format!("ok {pid}"), (pidfd >= 0).then_some(pidfd)))
            }
            Request::Signal {
                pid,
                start_ticks,
                signal,
            } => {
                let pidfd = request::Pidfd::open(*pid)?;
                request::signal_allowed(options, &pidfd, *start_ticks)?;
                pidfd.send(*signal)?;
                Ok(("ok".to_owned(), None))
            }
            Request::CgroupJoin {
                pid,
                start_ticks,
                cgroup,
            } => {
                let pidfd = request::Pidfd::open(*pid)?;
                request::join_allowed(&pidfd, *start_ticks)?;
                join_cgroup(*pid, cgroup)?;
                request::join_confirmed(&pidfd, cgroup)?;
                crate::say(&format!("moved pid {pid} into {}", cgroup.display()));
                Ok(("ok".to_owned(), None))
            }
            Request::Portal { pid, start_ticks } => {
                let pidfd = request::Pidfd::open(*pid)?;
                Ok((request::portal_facts(options, &pidfd, *start_ticks)?, None))
            }
            Request::OpenAs { uid, flags, path } => {
                let base = match fds.as_slice() {
                    [] => None,
                    [base] => Some(*base),
                    _ => return Err("open-as takes at most one directory".to_owned()),
                };
                let fd = open_as(*uid, *flags, path, base)?;
                Ok(("ok".to_owned(), Some(fd)))
            }
            Request::RemoveRuntime { uid } => {
                remove_runtime(*uid)?;
                crate::say(&format!("removed the runtime directory of uid {uid}"));
                Ok(("ok".to_owned(), None))
            }
            Request::Auth { mode, user, .. } if mode == "passwd" => {
                let pid = spawn_password(options, &request, &fds)?;
                crate::say(&format!("passwd for {user} (pid {pid})"));
                Ok((format!("ok {pid}"), None))
            }
            Request::Auth { mode, user, .. } => {
                let pid = spawn_verifier(options, &request, &fds)?;
                crate::say(&format!("{mode} for {user} (pid {pid})"));
                Ok((format!("ok {pid}"), None))
            }
        }
    });
    close_all(&fds);
    match outcome {
        Ok((text, fd)) => {
            reply(socket, &text, fd);
            if let Some(fd) = fd {
                close_all(&[fd]);
            }
        }
        Err(message) => {
            crate::say(&format!("refused: {message}"));
            reply(socket, &format!("error {message}"), None);
        }
    }
    true
}

fn join_cgroup(pid: i32, cgroup: &Path) -> Result<(), String> {
    let directory = CString::new(cgroup.as_os_str().as_bytes())
        .map_err(|_| "a NUL byte in the cgroup path".to_owned())?;
    // SAFETY: directory is a NUL-terminated CString that lives until the call returns.
    let base = unsafe {
        libc::open(
            directory.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if base < 0 {
        return Err(format!("{}: {}", cgroup.display(), errno()));
    }
    // SAFETY: the name is a static NUL-terminated string, and base was opened above.
    let procs = unsafe {
        libc::openat(
            base,
            c"cgroup.procs".as_ptr(),
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    let opened = errno();
    close_all(&[base]);
    if procs < 0 {
        return Err(format!("{}/cgroup.procs: {opened}", cgroup.display()));
    }
    let text = pid.to_string();
    // SAFETY: text is a readable buffer of text.len() bytes that lives until the call returns.
    let written = unsafe { libc::write(procs, text.as_ptr().cast(), text.len()) };
    let failed = errno();
    close_all(&[procs]);
    if written < 0 {
        return Err(format!("pid {pid} into {}: {failed}", cgroup.display()));
    }
    Ok(())
}

fn identity_of(uid: u32) -> Result<(libc::gid_t, Vec<libc::gid_t>), String> {
    // SAFETY: getpwuid takes a number only.
    let entry = unsafe { libc::getpwuid(uid) };
    if entry.is_null() {
        return Err(format!("uid {uid} is not a user"));
    }
    // SAFETY: getpwuid returned a pointer to its own entry, not null, and no other passwd call runs before it is read here.
    let entry = unsafe { &*entry };
    let (name, gid) = (entry.pw_name, entry.pw_gid);
    let mut groups = vec![0 as libc::gid_t; 256];
    let mut count = groups.len() as libc::c_int;
    // SAFETY: name is the NUL-terminated name in the entry, still unchanged, and groups has room for count ids.
    if unsafe { libc::getgrouplist(name, gid, groups.as_mut_ptr(), &mut count) } < 0 {
        return Err(format!("uid {uid} is in more than 256 groups"));
    }
    groups.truncate(usize::try_from(count).unwrap_or(0));
    Ok((gid, groups))
}

fn opened_by_child(path: &Path, flags: i32, base: Option<libc::c_int>) -> libc::c_int {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return -libc::EINVAL;
    };
    let flags = flags | libc::O_CLOEXEC | libc::O_NOCTTY;
    let fd = match base {
        Some(base) => {
            // SAFETY: open_how holds only numbers, for which all zero bytes are a valid value.
            let mut how: libc::open_how = unsafe { std::mem::zeroed() };
            how.flags = flags as u64;
            how.resolve =
                libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
            // SAFETY: name is a NUL-terminated CString and how an open_how of the size passed, both living until the call returns.
            unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    base,
                    name.as_ptr(),
                    &how,
                    std::mem::size_of::<libc::open_how>(),
                ) as libc::c_int
            }
        }
        // SAFETY: name is a NUL-terminated CString that lives until the call returns.
        None if path.is_absolute() => unsafe { libc::open(name.as_ptr(), flags) },
        None => return -libc::EINVAL,
    };
    if fd < 0 {
        -errno().raw_os_error().unwrap_or(libc::EIO)
    } else {
        fd
    }
}

fn open_as(
    uid: u32,
    flags: i32,
    path: &Path,
    base: Option<libc::c_int>,
) -> Result<libc::c_int, String> {
    let (gid, groups) = identity_of(uid)?;
    let mut pair = [0 as libc::c_int; 2];
    // SAFETY: pair is room for the two descriptors socketpair writes.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            0,
            pair.as_mut_ptr(),
        )
    } != 0
    {
        return Err(format!("socketpair: {}", errno()));
    }
    let [ours, theirs] = pair;
    // SAFETY: the broker runs one thread, so no lock in the child's copy of memory is held by another thread.
    let child = unsafe { libc::fork() };
    if child < 0 {
        close_all(&[ours, theirs]);
        return Err(format!("fork: {}", errno()));
    }
    if child == 0 {
        close_all(&[ours]);
        let dropped = job_sys::process::become_user(uid, gid, &groups).is_ok();
        let result = if dropped {
            opened_by_child(path, flags, base)
        } else {
            -libc::EPERM
        };
        if result >= 0 {
            reply(theirs, "ok", Some(result));
        } else {
            reply(theirs, &format!("errno {}", -result), None);
        }
        job_sys::process::exit_now(0);
    }
    close_all(&[theirs]);
    let mut buffer = [0u8; 4096];
    let mut received = Vec::new();
    let answered = ready_within(ours, CHILD_LIMIT_MS);
    let got = match answered.then(|| receive(ours, &mut buffer, &mut received)) {
        Some(Received::Message(length)) => Some(length),
        _ => None,
    };
    close_all(&[ours]);
    let _ = wait_child(child, if answered { CHILD_LIMIT_MS } else { 0 });
    if !answered {
        return Err(format!(
            "{} as uid {uid}: no answer within {} ms; the opening was stopped",
            path.display(),
            CHILD_LIMIT_MS
        ));
    }
    let text = got
        .and_then(|length| buffer.get(..length))
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .unwrap_or_default();
    match (text.as_str(), received.as_slice()) {
        ("ok", [fd]) => Ok(*fd),
        _ => {
            close_all(&received);
            let code = text
                .strip_prefix("errno ")
                .and_then(|number| number.parse::<i32>().ok())
                .unwrap_or(libc::EIO);
            Err(format!(
                "{} as uid {uid}: {}",
                path.display(),
                std::io::Error::from_raw_os_error(code)
            ))
        }
    }
}

fn remove_runtime(uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let place = request::runtime_directory(uid);
    let gid = std::fs::symlink_metadata(&place)
        .map_err(|error| format!("{}: {error}", place.display()))?
        .gid();
    // SAFETY: the broker runs one thread, so no lock in the child's copy of memory is held by another thread.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if child == 0 {
        let emptied = job_sys::process::become_user(uid, gid, &[]).is_ok()
            && std::fs::read_dir(&place).is_ok_and(|entries| {
                entries.flatten().all(|entry| {
                    let path = entry.path();
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path).is_ok(),
                        Ok(_) => std::fs::remove_file(&path).is_ok(),
                        Err(_) => false,
                    }
                })
            });
        job_sys::process::exit_now(i32::from(!emptied));
    }
    match wait_child(child, CHILD_LIMIT_MS) {
        None => {
            return Err(format!(
                "{} was not emptied as uid {uid} within {} ms; the removal was stopped",
                place.display(),
                CHILD_LIMIT_MS
            ));
        }
        Some(status) if wait_status(status) != 0 => {
            return Err(format!(
                "{} could not be emptied as uid {uid}",
                place.display()
            ));
        }
        Some(_) => {}
    }
    std::fs::remove_dir(&place).map_err(|error| format!("{}: {error}", place.display()))
}

fn wait_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        128 + libc::WTERMSIG(status)
    }
}

fn poll_set(signals: libc::c_int, socket: libc::c_int, serving: bool) -> [libc::pollfd; 2] {
    [
        libc::pollfd {
            fd: signals,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: if serving { socket } else { -1 },
            events: libc::POLLIN,
            revents: 0,
        },
    ]
}

pub fn run(options: &Options) -> Result<i32, String> {
    // SAFETY: umask takes a number only.
    unsafe { libc::umask(0o077) };
    let user = user(&options.user)?;
    hand_over(options, &user)?;
    let set = blocked();
    // SAFETY: set is a filled signal set, and a null old set asks for nothing back.
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    // SAFETY: set is a filled signal set that lives until the call returns.
    let signals = unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
    let mut pair = [0; 2];
    // SAFETY: pair is room for the two descriptors socketpair writes.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            pair.as_mut_ptr(),
        )
    } != 0
    {
        return Err(format!("socketpair: {}", errno()));
    }
    let [mine, theirs] = pair;
    let jobd = start_jobd(options, &user, theirs)?;
    close_all(&[theirs]);
    crate::say(&format!(
        "jobd started as {} (pid {jobd}, uid {}); the broker serves its requests",
        options.user, user.uid
    ));
    let mut serving = true;
    loop {
        let mut polled = poll_set(signals, mine, serving);
        if job_sys::process::poll(&mut polled, -1).is_err() {
            continue;
        }
        if polled[1].revents != 0 && !serve_one(options, mine) {
            serving = false;
        }
        if polled[0].revents != 0 {
            // SAFETY: signalfd_siginfo holds only numbers, for which all zero bytes are a valid value.
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::signalfd_siginfo>();
            // SAFETY: info is a writable signalfd_siginfo of size bytes that lives until the call returns.
            while unsafe { libc::read(signals, (&raw mut info).cast(), size) } == size as isize {
                let signal = info.ssi_signo as libc::c_int;
                if signal != libc::SIGCHLD {
                    let _ = job_sys::process::kill(jobd, signal);
                }
            }
            while let Ok((reaped, status)) = job_sys::process::wait(-1, libc::WNOHANG) {
                if reaped == 0 {
                    break;
                }
                if reaped == jobd {
                    crate::say(&format!(
                        "jobd ended; the broker ends with its status {}",
                        wait_status(status)
                    ));
                    return Ok(wait_status(status));
                }
            }
        }
    }
}

#[cfg(test)]
mod hand_over_tests {
    use super::*;

    fn me() -> User {
        User {
            uid: job_sys::ids::euid(),
            gid: job_sys::ids::egid(),
        }
    }

    #[test]
    fn a_directory_is_owned_and_made_private_through_its_descriptor() -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        let place = std::env::temp_dir().join(format!("broker-own-{}", std::process::id()));
        std::fs::create_dir_all(&place).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&place, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        own_directory(&place, &me(), Some(0o700))?;
        let mode = std::fs::metadata(&place)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        std::fs::remove_dir(&place).map_err(|e| e.to_string())?;
        if mode == 0o700 {
            Ok(())
        } else {
            Err(format!("mode {mode:o}"))
        }
    }

    #[test]
    fn a_link_in_place_of_the_directory_is_not_followed() -> Result<(), String> {
        let place = std::env::temp_dir().join(format!("broker-link-{}", std::process::id()));
        let target = place.with_extension("target");
        std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&place);
        std::os::unix::fs::symlink(&target, &place).map_err(|e| e.to_string())?;
        let refused = own_directory(&place, &me(), Some(0o700)).is_err();
        std::fs::remove_file(&place).map_err(|e| e.to_string())?;
        std::fs::remove_dir(&target).map_err(|e| e.to_string())?;
        if refused {
            Ok(())
        } else {
            Err("the link was followed".to_owned())
        }
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use std::path::PathBuf;

    fn options() -> Options {
        Options {
            user: "jobd".to_owned(),
            state: std::env::temp_dir(),
            runtime: PathBuf::from("/run/job"),
            cgroup: PathBuf::from("/sys/fs/cgroup/job"),
            image: PathBuf::from("/nonexistent/job"),
            auth: None,
            program: Vec::new(),
        }
    }

    fn spawn() -> Request {
        Request::Spawn {
            id: 1,
            cgroup: None,
            terminal: None,
            socket_group: None,
        }
    }

    #[test]
    fn a_spawn_without_a_record_is_refused() -> Result<(), String> {
        match spawn_supervisor(&options(), &spawn(), &[0, 2]) {
            Err(message) if message.contains("the record") => Ok(()),
            other => Err(format!("{other:?}")),
        }
    }

    #[test]
    fn a_record_that_can_still_be_written_is_refused() -> Result<(), String> {
        // SAFETY: the name is a static NUL-terminated string.
        let record = unsafe {
            libc::memfd_create(
                c"unsealed".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if record < 0 {
            return Err(errno().to_string());
        }
        let refused = spawn_supervisor(&options(), &spawn(), &[0, 2, record]);
        close_all(&[record]);
        match refused {
            Err(message) if message.contains("not sealed") => Ok(()),
            other => Err(format!("{other:?}")),
        }
    }

    #[test]
    fn each_job_has_a_supervisor_uid_of_its_own_within_the_range() -> Result<(), String> {
        if supervisor_uid(1)? != SUPERVISOR_BASE + 1 || supervisor_uid(2)? == supervisor_uid(1)? {
            return Err("uids are not distinct".to_owned());
        }
        if supervisor_uid(1 << 40).is_ok() {
            return Err("an ID beyond the range got a uid".to_owned());
        }
        Ok(())
    }

    #[test]
    fn a_run_directory_its_supervisor_already_owns_is_taken_again() {
        let supervisor = SUPERVISOR_BASE + 7;
        assert!(owned_for_run(979, true, 979, supervisor));
        assert!(owned_for_run(supervisor, true, 979, supervisor));
        assert!(!owned_for_run(supervisor + 1, true, 979, supervisor));
        assert!(!owned_for_run(supervisor, false, 979, supervisor));
        assert!(!owned_for_run(0, true, 979, supervisor));
    }

    #[test]
    fn a_run_directory_that_is_a_link_is_refused() -> Result<(), String> {
        let state = std::env::temp_dir().join(format!("broker-run-{}", std::process::id()));
        let job = state.join("jobs").join("7");
        std::fs::create_dir_all(&job).map_err(|e| e.to_string())?;
        let elsewhere = state.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&elsewhere, job.join("run")).map_err(|e| e.to_string())?;
        let options = Options {
            user: "nobody".to_owned(),
            state: state.clone(),
            runtime: state.join("runtime"),
            cgroup: state.join("cgroup"),
            image: state.join("image"),
            auth: None,
            program: Vec::new(),
        };
        let refused = prepare_run(
            &options,
            7,
            &User {
                uid: job_sys::ids::euid(),
                gid: job_sys::ids::egid(),
            },
            SUPERVISOR_BASE + 7,
        )
        .is_err();
        std::fs::remove_file(job.join("run")).map_err(|e| e.to_string())?;
        for directory in [&job, &state.join("jobs"), &elsewhere, &state] {
            std::fs::remove_dir(directory).map_err(|e| e.to_string())?;
        }
        if refused {
            Ok(())
        } else {
            Err("the link was followed".to_owned())
        }
    }
}

#[cfg(test)]
mod message_tests {
    use super::*;

    fn pair() -> [libc::c_int; 2] {
        let mut pair = [0 as libc::c_int; 2];
        // SAFETY: pair is room for the two descriptors socketpair writes.
        let made = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                pair.as_mut_ptr(),
            )
        };
        assert_eq!(made, 0);
        pair
    }

    #[test]
    fn a_request_longer_than_the_buffer_is_not_taken_as_a_request() {
        let [ours, theirs] = pair();
        let line = vec![b'a'; 4097];
        // SAFETY: line is a readable buffer of line.len() bytes that lives until the call returns.
        let sent = unsafe { libc::send(ours, line.as_ptr().cast(), line.len(), 0) };
        assert_eq!(sent, 4097);
        let mut buffer = [0u8; 4096];
        let mut fds = Vec::new();
        let got = receive(theirs, &mut buffer, &mut fds);
        close_all(&[ours, theirs]);
        assert_eq!(got, Received::Cut);
    }

    #[test]
    fn a_request_of_the_whole_buffer_is_taken() {
        let [ours, theirs] = pair();
        let line = vec![b'a'; 4096];
        // SAFETY: line is a readable buffer of line.len() bytes that lives until the call returns.
        let sent = unsafe { libc::send(ours, line.as_ptr().cast(), line.len(), 0) };
        assert_eq!(sent, 4096);
        let mut buffer = [0u8; 4096];
        let mut fds = Vec::new();
        let got = receive(theirs, &mut buffer, &mut fds);
        close_all(&[ours, theirs]);
        assert_eq!(got, Received::Message(4096));
    }

    #[test]
    fn more_descriptors_than_are_read_refuse_the_request() {
        let [ours, theirs] = pair();
        let null = std::fs::File::open("/dev/null").unwrap();
        // SAFETY: ours is one end of the pair made above, open until close_all below.
        let socket = unsafe { std::os::fd::BorrowedFd::borrow_raw(ours) };
        let many = vec![std::os::fd::AsFd::as_fd(&null); 40];
        job_sys::socket::send(socket, b"spawn", &many).unwrap();
        let mut buffer = [0u8; 4096];
        let mut fds = Vec::new();
        let got = receive(theirs, &mut buffer, &mut fds);
        close_all(&[ours, theirs]);
        assert_eq!(got, Received::Cut);
        assert!(fds.is_empty());
    }
}

#[cfg(test)]
mod child_tests {
    use super::*;

    fn forked(body: fn() -> !) -> libc::pid_t {
        // SAFETY: the child only waits or exits, without taking a lock another test thread could hold.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            body();
        }
        child
    }

    #[test]
    fn a_child_past_the_bound_is_killed_and_not_waited_for() {
        let child = forked(|| {
            loop {
                // SAFETY: pause takes nothing and touches no memory.
                unsafe { libc::pause() };
            }
        });
        let waited = wait_child(child, 50);
        let mut status = 0;
        let mut reaped = 0;
        for _ in 0..500 {
            (reaped, status) = job_sys::process::wait(child, libc::WNOHANG).unwrap_or((-1, 0));
            if reaped != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if reaped == 0 {
            let _ = job_sys::process::kill(child, libc::SIGKILL);
            let _ = job_sys::process::wait(child, 0);
        }
        assert_eq!(waited, None);
        assert_eq!(reaped, child);
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL);
    }

    #[test]
    fn a_child_that_ends_within_the_bound_gives_its_status() {
        let child = forked(|| job_sys::process::exit_now(3));
        let waited = wait_child(child, 5_000);
        assert!(
            waited.is_some_and(|status| libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 3)
        );
    }

    #[test]
    fn a_cgroup_that_cannot_be_entered_is_told() {
        assert!(!entered(c"/nonexistent/shims/cgroup.procs"));
        let path = std::env::temp_dir().join(format!("broker-procs-{}", std::process::id()));
        assert!(std::fs::write(&path, "").is_ok());
        let name = CString::new(path.as_os_str().as_bytes()).unwrap_or_default();
        let written = entered(&name);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        assert!(written);
        assert_eq!(text, "0");
    }

    #[test]
    fn a_descriptor_placed_on_itself_loses_close_on_exec() {
        // SAFETY: the path is a static NUL-terminated string.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert!(fd >= 0);
        let same = placed(fd, fd);
        // SAFETY: F_GETFD takes numbers only.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        // SAFETY: F_DUPFD_CLOEXEC takes numbers only.
        let other = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 100) };
        let copied = placed(fd, other);
        // SAFETY: F_GETFD takes numbers only.
        let copied_flags = unsafe { libc::fcntl(other, libc::F_GETFD) };
        close_all(&[fd, other]);
        assert!(same && flags & libc::FD_CLOEXEC == 0);
        assert!(copied && copied_flags & libc::FD_CLOEXEC == 0);
    }

    #[test]
    fn a_socket_no_longer_served_is_left_out_of_the_poll() {
        assert_eq!(poll_set(7, 9, true)[1].fd, 9);
        assert_eq!(poll_set(7, 9, false)[1].fd, -1);
        assert_eq!(poll_set(7, 9, false)[0].fd, 7);
    }
}
