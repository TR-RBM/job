use std::ffi::CString;
use std::path::Path;

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_REG: u64 = 1 << 8;
const EVERY_V1: u64 = (1 << 13) - 1;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;

const READABLE: [&str; 7] = ["/usr", "/etc", "/bin", "/sbin", "/lib", "/lib64", "/proc"];
const DEVICES_READ: [&str; 2] = ["/dev/urandom", "/dev/random"];
const DEVICES_READ_WRITE: [&str; 2] = ["/dev/null", "/dev/tpmrm0"];

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

pub fn handled(abi: i64) -> u64 {
    let mut access = EVERY_V1;
    if abi >= 2 {
        access |= REFER;
    }
    if abi >= 3 {
        access |= TRUNCATE;
    }
    access
}

fn abi_version() -> i64 {
    // SAFETY: a null attribute pointer with size 0 and the version flag only asks for the Landlock version.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    }
}

fn add(ruleset: i64, place: &Path, allowed: u64) -> Result<(), String> {
    let Ok(path) = CString::new(place.as_os_str().as_encoded_bytes()) else {
        return Err(format!("a NUL byte in {}", place.display()));
    };
    // SAFETY: path is a NUL-terminated CString that lives until the call returns.
    let parent = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if parent < 0 {
        return Ok(());
    }
    let is_dir = std::fs::metadata(place).is_ok_and(|meta| meta.is_dir());
    let rule = PathBeneathAttr {
        allowed_access: if is_dir {
            allowed
        } else {
            allowed & (EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE)
        },
        parent_fd: parent,
    };
    // SAFETY: rule is a path_beneath attribute that lives until the call returns, and parent is an open descriptor.
    let added = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset,
            RULE_PATH_BENEATH,
            &rule as *const PathBeneathAttr,
            0u32,
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: parent was opened above, is owned here, and is not used after this.
    unsafe { libc::close(parent) };
    if added < 0 {
        return Err(format!("{}: {error}", place.display()));
    }
    Ok(())
}

fn landlock(scratch: Option<&Path>) -> Result<(), String> {
    let abi = abi_version();
    if abi < 1 {
        return Err("Landlock is not available on this kernel".to_owned());
    }
    let handled = handled(abi);
    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    // SAFETY: attr is a ruleset attribute of the size passed, and it lives until the call returns.
    let ruleset = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if ruleset < 0 {
        return Err(format!("landlock: {}", std::io::Error::last_os_error()));
    }
    let truncate = handled & TRUNCATE;
    let rules = READABLE
        .iter()
        .map(|place| (Path::new(place), EXECUTE | READ_FILE | READ_DIR))
        .chain(
            DEVICES_READ
                .iter()
                .map(|place| (Path::new(place), READ_FILE)),
        )
        .chain(
            DEVICES_READ_WRITE
                .iter()
                .map(|place| (Path::new(place), READ_FILE | WRITE_FILE | truncate)),
        )
        .chain(scratch.into_iter().flat_map(|scratch| {
            [
                (
                    scratch,
                    READ_FILE | READ_DIR | WRITE_FILE | MAKE_REG | REMOVE_FILE | truncate,
                ),
                (scratch.parent().unwrap_or(scratch), REMOVE_DIR),
            ]
        }));
    let mut result = Ok(());
    for (place, allowed) in rules {
        result = result.and_then(|()| add(ruleset, place, allowed));
    }
    result = result.and_then(|()| {
        // SAFETY: ruleset is the descriptor made above, and the call takes no address.
        if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) } == 0 {
            Ok(())
        } else {
            Err(format!("landlock: {}", std::io::Error::last_os_error()))
        }
    });
    // SAFETY: ruleset was made above, is owned here, and is not used after this.
    unsafe { libc::close(ruleset as i32) };
    result
}

fn architecture() -> Option<u32> {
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

pub fn denied() -> Vec<libc::c_long> {
    vec![
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_bpf,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_perf_event_open,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_keyctl,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_reboot,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_acct,
    ]
}

pub fn filter() -> Result<Vec<libc::sock_filter>, String> {
    let arch = architecture().ok_or("seccomp: this architecture is not supported")?;
    let stmt = |code: u32, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code: u32, k, jt, jf| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let any_bit = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
    let ret = libc::BPF_RET;
    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let namespaces = (libc::CLONE_NEWUSER
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWCGROUP) as u32;
    let mut program = vec![
        stmt(load, std::mem::offset_of!(libc::seccomp_data, arch) as u32),
        jump(equal, arch, 1, 0),
        stmt(ret, libc::SECCOMP_RET_KILL_PROCESS),
        stmt(load, std::mem::offset_of!(libc::seccomp_data, nr) as u32),
    ];
    #[cfg(target_arch = "x86_64")]
    program.extend([
        jump(any_bit, 0x40000000, 0, 1),
        stmt(ret, libc::SECCOMP_RET_KILL_PROCESS),
    ]);
    program.extend([
        jump(equal, libc::SYS_clone3 as u32, 0, 1),
        stmt(ret, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
    ]);
    for number in denied() {
        program.extend([jump(equal, number as u32, 0, 1), stmt(ret, refused)]);
    }
    program.extend([
        jump(equal, libc::SYS_clone as u32, 0, 3),
        stmt(load, std::mem::offset_of!(libc::seccomp_data, args) as u32),
        jump(any_bit, namespaces, 0, 1),
        stmt(ret, refused),
        stmt(ret, libc::SECCOMP_RET_ALLOW),
    ]);
    Ok(program)
}

fn seccomp() -> Result<(), String> {
    let program = filter()?;
    let fprog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr() as *mut libc::sock_filter,
    };
    // SAFETY: fprog points at program, which lives until the call returns, and len is its length.
    let loaded = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &fprog as *const libc::sock_fprog,
            0,
            0,
        )
    };
    if loaded == 0 {
        Ok(())
    } else {
        Err(format!("seccomp: {}", std::io::Error::last_os_error()))
    }
}

pub fn confine(scratch: Option<&Path>) -> Result<(), String> {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: PR_SET_DUMPABLE takes numbers only.
    let undumpable = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    // SAFETY: none is an rlimit that lives until the call returns.
    let no_core = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
    if undumpable != 0 || no_core != 0 {
        return Err(format!("no core: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: PR_SET_NO_NEW_PRIVS takes numbers only.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(format!("no_new_privs: {}", std::io::Error::last_os_error()));
    }
    landlock(scratch)?;
    seccomp()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    fn in_child(check: impl FnOnce() -> bool) -> bool {
        // SAFETY: glibc keeps its allocator usable in the child, and the child only runs check and then _exit.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let passed = check();
            // SAFETY: _exit ends the child without running the parent's destructors or exit handlers twice.
            unsafe { libc::_exit(if passed { 0 } else { 1 }) };
        }
        let mut status = 0;
        // SAFETY: status is an int the call fills.
        unsafe { libc::waitpid(pid, &mut status, 0) };
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    fn opens(path: &Path) -> bool {
        std::fs::File::open(path).is_ok()
    }

    #[test]
    fn a_confined_verifier_reads_etc_and_nothing_outside_its_places() {
        let outside = std::env::temp_dir().join(format!("job-auth-outside-{}", std::process::id()));
        std::fs::write(&outside, b"secret").unwrap_or_default();
        let passwd = Path::new("/etc/passwd");
        let confined = in_child(|| confine(None).is_ok() && opens(passwd) && !opens(&outside));
        let _ = std::fs::remove_file(&outside);
        assert!(confined);
    }

    #[test]
    fn a_confined_verifier_is_not_dumpable_and_writes_no_core() {
        assert!(in_child(|| {
            let mut core = libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            };
            if confine(None).is_err() {
                return false;
            }
            // SAFETY: PR_GET_DUMPABLE takes numbers only.
            let dumpable = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
            // SAFETY: core is an rlimit the call fills.
            let read = unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut core) };
            dumpable == 0 && read == 0 && core.rlim_cur == 0 && core.rlim_max == 0
        }));
    }

    #[test]
    fn a_confined_verifier_cannot_make_namespaces_or_trace() {
        assert!(in_child(|| {
            if confine(None).is_err() {
                return false;
            }
            // SAFETY: unshare takes flags only, and the child ends right after.
            let unshared = unsafe { libc::unshare(libc::CLONE_NEWUSER) };
            // SAFETY: PTRACE_TRACEME uses no address.
            let traced = unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
            unshared != 0 && traced != 0
        }));
    }

    #[test]
    fn a_confined_verifier_writes_only_in_its_scratch_directory() {
        let scratch = std::env::temp_dir().join(format!("job-auth-scratch-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap_or_default();
        let inside = scratch.join("file");
        let beside = scratch.with_extension("beside");
        let creates = |path: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .is_ok()
        };
        let confined =
            in_child(|| confine(Some(&scratch)).is_ok() && creates(&inside) && !creates(&beside));
        let _ = std::fs::remove_file(&inside);
        let _ = std::fs::remove_file(&beside);
        let _ = std::fs::remove_dir(&scratch);
        assert!(confined);
    }

    #[test]
    fn a_confined_verifier_still_starts_a_program_from_usr() {
        assert!(in_child(|| {
            confine(None).is_ok()
                && std::process::Command::new("/usr/bin/true")
                    .status()
                    .is_ok_and(|status| status.success())
        }));
    }

    #[test]
    fn newer_landlock_versions_handle_more() {
        assert_eq!(handled(1) & REFER, 0);
        assert_ne!(handled(2) & REFER, 0);
        assert_ne!(handled(3) & TRUNCATE, 0);
    }
}
