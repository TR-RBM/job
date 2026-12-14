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
    let entry = unsafe { libc::getpwnam(wanted.as_ptr()) };
    if entry.is_null() {
        return Err(format!("the user {name} does not exist"));
    }
    let (uid, gid) = unsafe { ((*entry).pw_uid, (*entry).pw_gid) };
    if uid == 0 {
        return Err(format!(
            "{name} is root; jobd must run as a user of its own"
        ));
    }
    Ok(User { uid, gid })
}

fn group(name: &str) -> Result<libc::gid_t, String> {
    let wanted = CString::new(name).map_err(|_| format!("a NUL byte in {name}"))?;
    let entry = unsafe { libc::getgrnam(wanted.as_ptr()) };
    if entry.is_null() {
        return Err(format!("the group {name} does not exist"));
    }
    Ok(unsafe { (*entry).gr_gid })
}

fn own(path: &Path, user: &User) -> Result<(), String> {
    std::os::unix::fs::lchown(path, Some(user.uid), Some(user.gid))
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn own_directory(path: &Path, user: &User, mode: Option<libc::mode_t>) -> Result<(), String> {
    let fail = |what: &str| format!("{}: {what}: {}", path.display(), errno());
    let name = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("{}: a NUL byte in the path", path.display()))?;
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(fail(
            "not a directory that can be opened without following a link",
        ));
    }
    let result = (|| {
        if unsafe { libc::fchown(fd, user.uid, user.gid) } != 0 {
            return Err(fail("fchown"));
        }
        if let Some(mode) = mode
            && unsafe { libc::fchmod(fd, mode) } != 0
        {
            return Err(fail("fchmod"));
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    result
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
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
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
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        return Ok(pid);
    }
    unsafe {
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        if theirs != BROKER_FD {
            libc::dup2(theirs, BROKER_FD);
        } else {
            libc::fcntl(BROKER_FD, libc::F_SETFD, 0);
        }
        let ok = libc::setgroups(0, std::ptr::null()) == 0
            && libc::setresgid(user.gid, user.gid, user.gid) == 0
            && libc::setresuid(user.uid, user.uid, user.uid) == 0
            && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == 0
            && libc::getppid() != 1;
        if ok {
            libc::execve(argv[0], argv.as_ptr(), envp.as_ptr());
        }
        libc::_exit(127)
    }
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
        unsafe { libc::close(*fd) };
    }
}

fn ready_within(fd: libc::c_int, limit_ms: libc::c_int) -> bool {
    let mut polled = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    unsafe { libc::poll(polled.as_mut_ptr(), 1, limit_ms) > 0 }
}

fn wait_child(child: libc::pid_t, limit_ms: libc::c_int) -> Option<libc::c_int> {
    if let Ok(pidfd) = request::Pidfd::open(child)
        && !ready_within(pidfd.raw(), limit_ms)
    {
        let _ = pidfd.send(libc::SIGKILL);
        return None;
    }
    let mut status = 0;
    (unsafe { libc::waitpid(child, &mut status, 0) } == child).then_some(status)
}

fn placed(from: libc::c_int, to: libc::c_int) -> bool {
    if from == to {
        unsafe { libc::fcntl(to, libc::F_SETFD, 0) == 0 }
    } else {
        unsafe { libc::dup2(from, to) == to }
    }
}

fn entered(procs: &std::ffi::CStr) -> bool {
    let fd = unsafe { libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    let written = unsafe { libc::write(fd, b"0".as_ptr().cast(), 1) } == 1;
    unsafe { libc::close(fd) };
    written
}

fn prepare_run(options: &Options, id: u64, jobd: &User, uid: u32) -> Result<(), String> {
    let root = CString::new(options.state.as_os_str().as_bytes())
        .map_err(|_| "a NUL byte in the state path".to_owned())?;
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
            let mut found: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut found) } != 0
                || !owned_for_run(found.st_uid, supervised, jobd.uid, uid)
            {
                return Err(format!(
                    "a directory of Job {id} does not belong to the service's user"
                ));
            }
        }
        for fd in [jobs, job] {
            if unsafe { libc::fchmod(fd, 0o711) } != 0 {
                return Err(format!("fchmod: {}", errno()));
            }
        }
        if unsafe { libc::fchown(run, uid, jobd.gid) } != 0
            || unsafe { libc::fchmod(run, 0o2770) } != 0
        {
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
    let directory = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if directory < 0 {
        return Err(format!("{}: {}", cgroup.display(), errno()));
    }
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
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        return Ok(pid);
    }
    unsafe {
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        libc::setsid();
        let input = libc::open(null.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        let errors = libc::fcntl(errors, libc::F_DUPFD_CLOEXEC, 10);
        let gate = libc::fcntl(gate, libc::F_DUPFD_CLOEXEC, 10);
        let record = libc::fcntl(record, libc::F_DUPFD_CLOEXEC, 10);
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
        if !ready {
            libc::_exit(127);
        }
        libc::execve(argv[0], argv.as_ptr(), envp.as_ptr());
        libc::_exit(127)
    }
}

fn write_line(fd: libc::c_int, text: &str) {
    unsafe { libc::write(fd, text.as_ptr().cast(), text.len()) };
}

fn read_line(fd: libc::c_int) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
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
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe: {}", errno()));
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        unsafe {
            libc::close(ends[0]);
            libc::close(ends[1]);
        }
        return Ok(pid);
    }
    let answer = match spawn_verifier(options, request, &[*secret, ends[1]]) {
        Err(message) => {
            crate::say(&format!("passwd for {user}: {message}"));
            format!("denied {user} verifier\n")
        }
        Ok(verifier) => {
            unsafe { libc::close(ends[1]) };
            let line = read_line(ends[0]);
            let mut status = 0;
            unsafe { libc::waitpid(verifier, &mut status, 0) };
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
    unsafe { libc::_exit(0) }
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
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if pid > 0 {
        return Ok(pid);
    }
    unsafe {
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        libc::setsid();
        let quiet = libc::open(null.as_ptr(), libc::O_WRONLY);
        let ok = libc::dup2(secret, 0) == 0
            && libc::dup2(verdict, 1) == 1
            && libc::dup2(quiet, 2) == 2
            && libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWIPC) == 0
            && crate::request::drop_bounding_set()
            && libc::setgroups(groups.len(), groups.as_ptr()) == 0
            && libc::setresgid(verifier.gid, verifier.gid, verifier.gid) == 0
            && libc::setresuid(verifier.uid, verifier.uid, verifier.uid) == 0
            && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0;
        if ok {
            libc::execve(argv[0], argv.as_ptr(), envp.as_ptr());
        }
        libc::_exit(127)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Received {
    Message(usize),
    Cut,
    Closed,
}

fn receive(socket: libc::c_int, buffer: &mut [u8], fds: &mut Vec<libc::c_int>) -> Received {
    let mut control = [0u8; 128];
    let mut vector = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut vector;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len();
    let got = unsafe { libc::recvmsg(socket, &mut message, libc::MSG_CMSG_CLOEXEC) };
    if got <= 0 {
        return Received::Closed;
    }
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header).cast::<libc::c_int>();
                let count = ((*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<libc::c_int>();
                for index in 0..count {
                    fds.push(std::ptr::read_unaligned(data.add(index)));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    if message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        close_all(fds);
        fds.clear();
        return Received::Cut;
    }
    usize::try_from(got).map_or(Received::Closed, Received::Message)
}

fn reply(socket: libc::c_int, text: &str, fd: Option<libc::c_int>) {
    let mut vector = libc::iovec {
        iov_base: text.as_ptr() as *mut libc::c_void,
        iov_len: text.len(),
    };
    let mut control = [0u8; 64];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut vector;
    message.msg_iovlen = 1;
    if let Some(fd) = fd {
        unsafe {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen =
                libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as usize;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize;
            std::ptr::write_unaligned(libc::CMSG_DATA(header).cast::<libc::c_int>(), fd);
        }
    }
    unsafe { libc::sendmsg(socket, &message, libc::MSG_NOSIGNAL) };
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
    for fd in fds {
        unsafe { libc::close(fd) };
    }
    match outcome {
        Ok((text, fd)) => {
            reply(socket, &text, fd);
            if let Some(fd) = fd {
                unsafe { libc::close(fd) };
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
    let base = unsafe {
        libc::open(
            directory.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if base < 0 {
        return Err(format!("{}: {}", cgroup.display(), errno()));
    }
    let procs = unsafe {
        libc::openat(
            base,
            c"cgroup.procs".as_ptr(),
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    let opened = errno();
    unsafe { libc::close(base) };
    if procs < 0 {
        return Err(format!("{}/cgroup.procs: {opened}", cgroup.display()));
    }
    let text = pid.to_string();
    let written = unsafe { libc::write(procs, text.as_ptr().cast(), text.len()) };
    let failed = errno();
    unsafe { libc::close(procs) };
    if written < 0 {
        return Err(format!("pid {pid} into {}: {failed}", cgroup.display()));
    }
    Ok(())
}

fn identity_of(uid: u32) -> Result<(libc::gid_t, Vec<libc::gid_t>), String> {
    let entry = unsafe { libc::getpwuid(uid) };
    if entry.is_null() {
        return Err(format!("uid {uid} is not a user"));
    }
    let (name, gid) = unsafe { ((*entry).pw_name, (*entry).pw_gid) };
    let mut groups = vec![0 as libc::gid_t; 256];
    let mut count = groups.len() as libc::c_int;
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
            let mut how: libc::open_how = unsafe { std::mem::zeroed() };
            how.flags = flags as u64;
            how.resolve =
                libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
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
    let child = unsafe { libc::fork() };
    if child < 0 {
        close_all(&[ours, theirs]);
        return Err(format!("fork: {}", errno()));
    }
    if child == 0 {
        unsafe { libc::close(ours) };
        let dropped = unsafe {
            libc::setgroups(groups.len(), groups.as_ptr()) == 0
                && libc::setresgid(gid, gid, gid) == 0
                && libc::setresuid(uid, uid, uid) == 0
        };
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
        unsafe { libc::_exit(0) };
    }
    unsafe { libc::close(theirs) };
    let mut buffer = [0u8; 4096];
    let mut received = Vec::new();
    let answered = ready_within(ours, CHILD_LIMIT_MS);
    let got = match answered.then(|| receive(ours, &mut buffer, &mut received)) {
        Some(Received::Message(length)) => Some(length),
        _ => None,
    };
    unsafe { libc::close(ours) };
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
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(format!("fork: {}", errno()));
    }
    if child == 0 {
        let emptied = unsafe {
            libc::setgroups(0, std::ptr::null()) == 0
                && libc::setresgid(gid, gid, gid) == 0
                && libc::setresuid(uid, uid, uid) == 0
        } && std::fs::read_dir(&place).is_ok_and(|entries| {
            entries.flatten().all(|entry| {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path).is_ok(),
                    Ok(_) => std::fs::remove_file(&path).is_ok(),
                    Err(_) => false,
                }
            })
        });
        unsafe { libc::_exit(i32::from(!emptied)) };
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
    unsafe { libc::umask(0o077) };
    let user = user(&options.user)?;
    hand_over(options, &user)?;
    let set = blocked();
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    let signals = unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
    let mut pair = [0; 2];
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
    unsafe { libc::close(theirs) };
    crate::say(&format!(
        "jobd started as {} (pid {jobd}, uid {}); the broker serves its requests",
        options.user, user.uid
    ));
    let mut serving = true;
    loop {
        let mut polled = poll_set(signals, mine, serving);
        if unsafe { libc::poll(polled.as_mut_ptr(), 2, -1) } < 0 {
            continue;
        }
        if polled[1].revents != 0 && !serve_one(options, mine) {
            serving = false;
        }
        if polled[0].revents != 0 {
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::signalfd_siginfo>();
            while unsafe { libc::read(signals, (&raw mut info).cast(), size) } == size as isize {
                let signal = info.ssi_signo as libc::c_int;
                if signal != libc::SIGCHLD {
                    unsafe { libc::kill(jobd, signal) };
                }
            }
            loop {
                let mut status = 0;
                let reaped = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                if reaped <= 0 {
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
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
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
        unsafe { libc::close(record) };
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
                uid: unsafe { libc::geteuid() },
                gid: unsafe { libc::getegid() },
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
        let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert!(null >= 0);
        let many = vec![null; 40];
        let bytes = std::mem::size_of_val(many.as_slice());
        let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(bytes as u32) } as usize];
        let mut text = *b"spawn";
        let mut vector = libc::iovec {
            iov_base: text.as_mut_ptr().cast(),
            iov_len: text.len(),
        };
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut vector;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = control.len();
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(bytes as u32) as usize;
            std::ptr::copy_nonoverlapping(
                many.as_ptr(),
                libc::CMSG_DATA(header).cast::<libc::c_int>(),
                many.len(),
            );
        }
        assert!(unsafe { libc::sendmsg(ours, &message, 0) } >= 0);
        let mut buffer = [0u8; 4096];
        let mut fds = Vec::new();
        let got = receive(theirs, &mut buffer, &mut fds);
        close_all(&[ours, theirs, null]);
        assert_eq!(got, Received::Cut);
        assert!(fds.is_empty());
    }
}

#[cfg(test)]
mod child_tests {
    use super::*;

    fn forked(body: fn() -> !) -> libc::pid_t {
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
                unsafe { libc::pause() };
            }
        });
        let waited = wait_child(child, 50);
        let mut status = 0;
        let mut reaped = 0;
        for _ in 0..500 {
            reaped = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
            if reaped != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if reaped == 0 {
            unsafe { libc::kill(child, libc::SIGKILL) };
            unsafe { libc::waitpid(child, &mut status, 0) };
        }
        assert_eq!(waited, None);
        assert_eq!(reaped, child);
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL);
    }

    #[test]
    fn a_child_that_ends_within_the_bound_gives_its_status() {
        let child = forked(|| unsafe { libc::_exit(3) });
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
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert!(fd >= 0);
        let same = placed(fd, fd);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        let other = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 100) };
        let copied = placed(fd, other);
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
