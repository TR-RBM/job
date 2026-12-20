use super::{Deny, message};

pub const NAMES: &[&str] = &[
    "getppid",
    "getuid",
    "getgid",
    "uname",
    "getcwd",
    "ptrace",
    "process_vm_readv",
    "process_vm_writev",
    "kcmp",
    "bpf",
    "userfaultfd",
    "perf_event_open",
    "keyctl",
    "add_key",
    "request_key",
    "mount",
    "umount2",
    "pivot_root",
    "chroot",
    "unshare",
    "setns",
    "clone",
    "clone3",
    "socket",
    "socketpair",
    "connect",
    "accept",
    "accept4",
    "bind",
    "listen",
    "sendto",
    "recvfrom",
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
    "reboot",
    "kexec_load",
    "init_module",
    "finit_module",
    "delete_module",
    "open_by_handle_at",
    "name_to_handle_at",
    "sethostname",
    "setdomainname",
    "syslog",
    "acct",
    "swapon",
    "swapoff",
    "fsopen",
    "fsconfig",
    "fsmount",
    "fspick",
    "move_mount",
    "open_tree",
    "mount_setattr",
    "kexec_file_load",
    "sendmsg",
    "recvmsg",
    "sendmmsg",
    "recvmmsg",
    "user_namespaces",
    "suid_sgid",
];

#[cfg(all(target_arch = "aarch64", target_env = "musl"))]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;
#[cfg(not(all(target_arch = "aarch64", target_env = "musl")))]
const SYS_KEXEC_FILE_LOAD: libc::c_long = libc::SYS_kexec_file_load;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn number(name: &str) -> u32 {
    (match name {
        "getppid" => libc::SYS_getppid,
        "getuid" => libc::SYS_getuid,
        "getgid" => libc::SYS_getgid,
        "uname" => libc::SYS_uname,
        "getcwd" => libc::SYS_getcwd,
        "ptrace" => libc::SYS_ptrace,
        "process_vm_readv" => libc::SYS_process_vm_readv,
        "process_vm_writev" => libc::SYS_process_vm_writev,
        "kcmp" => libc::SYS_kcmp,
        "bpf" => libc::SYS_bpf,
        "userfaultfd" => libc::SYS_userfaultfd,
        "perf_event_open" => libc::SYS_perf_event_open,
        "keyctl" => libc::SYS_keyctl,
        "add_key" => libc::SYS_add_key,
        "request_key" => libc::SYS_request_key,
        "mount" => libc::SYS_mount,
        "umount2" => libc::SYS_umount2,
        "pivot_root" => libc::SYS_pivot_root,
        "chroot" => libc::SYS_chroot,
        "unshare" => libc::SYS_unshare,
        "setns" => libc::SYS_setns,
        "clone" => libc::SYS_clone,
        "clone3" => libc::SYS_clone3,
        "socket" => libc::SYS_socket,
        "socketpair" => libc::SYS_socketpair,
        "connect" => libc::SYS_connect,
        "accept" => libc::SYS_accept,
        "accept4" => libc::SYS_accept4,
        "bind" => libc::SYS_bind,
        "listen" => libc::SYS_listen,
        "sendto" => libc::SYS_sendto,
        "recvfrom" => libc::SYS_recvfrom,
        "io_uring_setup" => libc::SYS_io_uring_setup,
        "io_uring_enter" => libc::SYS_io_uring_enter,
        "io_uring_register" => libc::SYS_io_uring_register,
        "reboot" => libc::SYS_reboot,
        "kexec_load" => libc::SYS_kexec_load,
        "init_module" => libc::SYS_init_module,
        "finit_module" => libc::SYS_finit_module,
        "delete_module" => libc::SYS_delete_module,
        "open_by_handle_at" => libc::SYS_open_by_handle_at,
        "name_to_handle_at" => libc::SYS_name_to_handle_at,
        "sethostname" => libc::SYS_sethostname,
        "setdomainname" => libc::SYS_setdomainname,
        "syslog" => libc::SYS_syslog,
        "acct" => libc::SYS_acct,
        "swapon" => libc::SYS_swapon,
        "swapoff" => libc::SYS_swapoff,
        "fsopen" => libc::SYS_fsopen,
        "fsconfig" => libc::SYS_fsconfig,
        "fsmount" => libc::SYS_fsmount,
        "fspick" => libc::SYS_fspick,
        "move_mount" => libc::SYS_move_mount,
        "open_tree" => libc::SYS_open_tree,
        "mount_setattr" => libc::SYS_mount_setattr,
        "kexec_file_load" => SYS_KEXEC_FILE_LOAD,
        "sendmsg" => libc::SYS_sendmsg,
        "recvmsg" => libc::SYS_recvmsg,
        "sendmmsg" => libc::SYS_sendmmsg,
        "recvmmsg" => libc::SYS_recvmmsg,
        _ => unreachable!(),
    }) as u32
}

pub fn architecture() -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    {
        Some(0xc000003e)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some(0xc00000b7)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        None
    }
}

const USER_NAMESPACES: &str = "user_namespaces";
const SUID_SGID: &str = "suid_sgid";
const SYS_FCHMODAT2: u32 = 452;
const SYS_OPENAT2: u32 = 437;
const SET_ID_MODES: u32 = libc::S_ISUID | libc::S_ISGID;

fn mode_arguments() -> Vec<(u32, u32)> {
    let mut calls = vec![
        (libc::SYS_fchmod as u32, 1),
        (libc::SYS_fchmodat as u32, 2),
        (SYS_FCHMODAT2, 2),
        (libc::SYS_openat as u32, 3),
        (libc::SYS_mkdirat as u32, 2),
        (libc::SYS_mknodat as u32, 2),
    ];
    #[cfg(target_arch = "x86_64")]
    calls.extend([
        (libc::SYS_chmod as u32, 1),
        (libc::SYS_open as u32, 2),
        (libc::SYS_creat as u32, 1),
        (libc::SYS_mkdir as u32, 1),
        (libc::SYS_mknod as u32, 1),
    ]);
    calls
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn suid_sgid(jeq: u16, ld: u16, ret: u16) -> Vec<libc::sock_filter> {
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    let jset = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
    let args = std::mem::offset_of!(libc::seccomp_data, args) as u32;
    let nr = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let mut program = Vec::new();
    for (call, index) in mode_arguments() {
        program.extend([
            jump(jeq, call, 0, 4),
            stmt(ld, args + 8 * index),
            jump(jset, SET_ID_MODES, 0, 1),
            stmt(ret, refused),
            stmt(ld, nr),
        ]);
    }
    program.extend([
        jump(jeq, SYS_OPENAT2, 0, 1),
        stmt(ret, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
    ]);
    program
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn user_namespaces(jeq: u16, ld: u16, ret: u16) -> Vec<libc::sock_filter> {
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    let jset = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
    let flags = std::mem::offset_of!(libc::seccomp_data, args) as u32;
    let nr = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let mut program = Vec::new();
    for call in [libc::SYS_clone, libc::SYS_unshare] {
        program.extend([
            jump(jeq, call as u32, 0, 4),
            stmt(ld, flags),
            jump(jset, libc::CLONE_NEWUSER as u32, 0, 1),
            stmt(ret, refused),
            stmt(ld, nr),
        ]);
    }
    program.extend([
        jump(jeq, libc::SYS_clone3 as u32, 0, 1),
        stmt(ret, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
    ]);
    program
}

pub fn compile(policy: &Deny) -> Result<Vec<libc::sock_filter>, String> {
    let arch =
        architecture().ok_or_else(|| message("seccomp native architecture is unsupported"))?;
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    let ld = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let jeq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = libc::BPF_RET as u16;
    let mut program = vec![
        stmt(ld, std::mem::offset_of!(libc::seccomp_data, arch) as u32),
        jump(jeq, arch, 1, 0),
        stmt(ret, libc::SECCOMP_RET_KILL_PROCESS),
        stmt(ld, std::mem::offset_of!(libc::seccomp_data, nr) as u32),
    ];
    #[cfg(target_arch = "x86_64")]
    program.extend([
        jump(
            (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16,
            0x40000000,
            0,
            1,
        ),
        stmt(ret, libc::SECCOMP_RET_KILL_PROCESS),
    ]);
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    for name in policy.names() {
        if name == USER_NAMESPACES {
            program.extend(user_namespaces(jeq, ld, ret));
            continue;
        }
        if name == SUID_SGID {
            program.extend(suid_sgid(jeq, ld, ret));
            continue;
        }
        program.push(jump(jeq, number(name), 0, 1));
        let error = if name == "clone3" {
            libc::ENOSYS
        } else {
            libc::EPERM
        };
        program.push(stmt(ret, libc::SECCOMP_RET_ERRNO | error as u32));
    }
    program.push(stmt(ret, libc::SECCOMP_RET_ALLOW));
    Ok(program)
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;

    fn in_child(check: impl FnOnce() -> bool) -> bool {
        // SAFETY: the test child may take a lock another test thread held at the fork; it then hangs and the test fails, without touching the parent's memory.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let passed = check();
            job_sys::process::exit_now(if passed { 0 } else { 1 });
        }
        let status = job_sys::process::wait(pid, 0).map_or(-1, |(_, status)| status);
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    fn installed(program: &[libc::sock_filter]) -> bool {
        let fprog = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_ptr() as *mut libc::sock_filter,
        };
        job_sys::process::no_new_privileges().is_ok()
            // SAFETY: fprog points at program, which lives until the call returns, and len is its length.
            && unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &fprog as *const libc::sock_fprog,
                    0,
                    0,
                )
            } == 0
    }

    #[test]
    fn user_namespaces_are_refused_and_other_children_still_start() {
        let deny = Deny::try_from("user_namespaces".to_owned()).unwrap();
        let program = compile(&deny).unwrap();
        assert!(in_child(|| {
            installed(&program)
                // SAFETY: unshare takes flags only and touches no memory.
                && unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
                && std::process::Command::new("/usr/bin/true")
                    .status()
                    .is_ok_and(|status| status.success())
        }));
    }

    #[test]
    fn set_id_modes_are_refused_and_plain_modes_still_set() {
        let deny = Deny::try_from("suid_sgid".to_owned()).unwrap();
        let program = compile(&deny).unwrap();
        let place = std::env::temp_dir().join(format!("job-suid-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&place);
        let file = place.join("file");
        std::fs::write(&file, b"").unwrap();
        let path = |name: &str| {
            std::ffi::CString::new(place.join(name).as_os_str().as_encoded_bytes()).unwrap()
        };
        let (existing, created, plain, directory) = (
            path("file"),
            path("created"),
            path("plain"),
            path("directory"),
        );
        let refused = |result: libc::c_int| {
            result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        };
        let passed = in_child(|| {
            if !installed(&program) {
                return false;
            }
            // SAFETY: existing is a NUL-terminated CString that lives until the call returns.
            if !refused(unsafe { libc::chmod(existing.as_ptr(), 0o4755) }) {
                return false;
            }
            // SAFETY: existing is a NUL-terminated CString that lives until the call returns.
            if !refused(unsafe { libc::fchmodat(libc::AT_FDCWD, existing.as_ptr(), 0o2755, 0) }) {
                return false;
            }
            // SAFETY: existing is a NUL-terminated CString that lives until the call returns.
            if unsafe { libc::chmod(existing.as_ptr(), 0o755) } != 0 {
                return false;
            }
            // SAFETY: created is a NUL-terminated CString that lives until the call returns.
            let opened =
                unsafe { libc::open(created.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o4755) };
            if !refused(opened) {
                return false;
            }
            // SAFETY: plain is a NUL-terminated CString that lives until the call returns.
            if unsafe { libc::open(plain.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o644) } < 0 {
                return false;
            }
            // SAFETY: directory is a NUL-terminated CString that lives until the call returns.
            if !refused(unsafe { libc::mkdir(directory.as_ptr(), 0o2755) }) {
                return false;
            }
            // SAFETY: existing is a NUL-terminated CString that lives until the call returns. and the other arguments are numbers.
            let changed =
                unsafe { libc::syscall(437, libc::AT_FDCWD, existing.as_ptr(), 0usize, 0usize) };
            changed < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
        });
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(place.join("plain"));
        let _ = std::fs::remove_file(place.join("created"));
        let _ = std::fs::remove_dir(place.join("directory"));
        let _ = std::fs::remove_dir(&place);
        assert!(passed);
    }

    #[test]
    fn keyring_calls_are_refused() {
        let deny = Deny::try_from("keyctl,add_key,request_key".to_owned()).unwrap();
        let program = compile(&deny).unwrap();
        let refused = |result: libc::c_long| {
            result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        };
        let (kind, description, payload) = (c"user", c"job-keyring-test", b"secret");
        assert!(in_child(|| {
            if !installed(&program) {
                return false;
            }
            // SAFETY: KEYCTL_GET_KEYRING_ID takes numbers only.
            let got = unsafe {
                libc::syscall(
                    libc::SYS_keyctl,
                    libc::KEYCTL_GET_KEYRING_ID,
                    libc::KEY_SPEC_USER_KEYRING,
                    0,
                )
            };
            if !refused(got) {
                return false;
            }
            // SAFETY: kind and description are static NUL-terminated strings, and payload is a static buffer of payload.len() bytes.
            let added = unsafe {
                libc::syscall(
                    libc::SYS_add_key,
                    kind.as_ptr(),
                    description.as_ptr(),
                    payload.as_ptr(),
                    payload.len(),
                    libc::KEY_SPEC_USER_KEYRING,
                )
            };
            if !refused(added) {
                return false;
            }
            // SAFETY: kind and description are static NUL-terminated strings, and the callout is null.
            let requested = unsafe {
                libc::syscall(
                    libc::SYS_request_key,
                    kind.as_ptr(),
                    description.as_ptr(),
                    std::ptr::null::<libc::c_char>(),
                    0,
                )
            };
            refused(requested)
        }));
    }

    #[test]
    fn without_the_entry_a_user_namespace_is_not_refused_by_the_filter() {
        let deny = Deny::try_from("bpf".to_owned()).unwrap();
        let program = compile(&deny).unwrap();
        assert!(in_child(|| {
            // SAFETY: unshare takes flags only and touches no memory.
            installed(&program) && unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0
        }));
    }
}
