use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::alloc::System;

use crate::say::say;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Freeze,
    Reboot,
}

static ACTION: AtomicU8 = AtomicU8::new(0);
static REBOOT_DELAY_S: AtomicU32 = AtomicU32::new(10);
static SEALED: AtomicBool = AtomicBool::new(false);
static CRASHING: AtomicBool = AtomicBool::new(false);
static FAULTS: AtomicU8 = AtomicU8::new(0);
const FAULTS_TAKEN: u8 = 3;
#[cfg(test)]
static FAULT_AGAIN: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static STACK_USE: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static HOG: AtomicU8 = AtomicU8::new(0);
#[cfg(test)]
const HOG_BYTES: usize = 73728;

#[cfg(test)]
#[inline(never)]
fn hog() -> u8 {
    let mut big = [0u8; HOG_BYTES];
    for byte in big.iter_mut().step_by(4096) {
        // SAFETY: byte is a valid, aligned reference to one u8 of big.
        unsafe { core::ptr::write_volatile(byte, 1) };
    }
    let done = b"the hog finished\n";
    // SAFETY: done is a static buffer of done.len() bytes.
    unsafe { libc::write(2, done.as_ptr().cast(), done.len()) };
    core::hint::black_box(&big).first().copied().unwrap_or(0)
}

pub fn declare(action: Action, reboot_delay_s: u32) {
    ACTION.store(
        match action {
            Action::Freeze => 0,
            Action::Reboot => 1,
        },
        Ordering::Relaxed,
    );
    REBOOT_DELAY_S.store(reboot_delay_s, Ordering::Relaxed);
}

pub fn seal() {
    SEALED.store(true, Ordering::SeqCst);
}

pub fn sealed() -> bool {
    SEALED.load(Ordering::SeqCst)
}

fn freeze() -> ! {
    loop {
        if job_sys::process::wait(-1, 0).is_err() {
            // SAFETY: pause takes nothing and touches no memory.
            unsafe { libc::pause() };
        }
    }
}

fn in_child(work: &mut dyn FnMut()) -> libc::pid_t {
    // SAFETY: process 1 runs one thread, so no lock in the child's copy of memory is held by another thread.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        work();
        job_sys::process::exit_now(0);
    }
    pid
}

fn restart(
    delay_s: u32,
    start_sync: &mut dyn FnMut() -> bool,
    wait: &mut dyn FnMut(u32),
    reboot: &mut dyn FnMut() -> Result<(), i32>,
) -> (bool, i32) {
    let syncing = start_sync();
    wait(delay_s);
    (syncing, reboot().err().unwrap_or(0))
}

fn reboot_now() -> ! {
    let (syncing, refused) = restart(
        REBOOT_DELAY_S.load(Ordering::Relaxed),
        &mut || {
            in_child(&mut || {
                // SAFETY: sync takes nothing and touches no memory.
                unsafe { libc::sync() };
            }) > 0
        },
        &mut |delay_s| {
            // SAFETY: sleep takes a number only.
            unsafe { libc::sleep(delay_s) };
        },
        &mut || {
            // SAFETY: reboot takes a number only.
            if unsafe { libc::reboot(libc::RB_AUTOBOOT) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
            }
        },
    );
    if !syncing {
        say!("no process could be started to sync the disks before the reboot");
    }
    say!("reboot() was refused: errno {refused}; the machine stays up, frozen");
    freeze()
}

pub fn act(reason: &str) -> ! {
    let action = ACTION.load(Ordering::Relaxed);
    if CRASHING.swap(true, Ordering::SeqCst) {
        if std::process::id() != 1 {
            job_sys::process::exit_now(70);
        }
        if action == 1 {
            // SAFETY: reboot takes a number only.
            unsafe { libc::reboot(libc::RB_AUTOBOOT) };
        }
        freeze();
    }
    #[cfg(test)]
    if FAULT_AGAIN.swap(false, Ordering::SeqCst) {
        // SAFETY: none: the write to address 8 is meant to raise SIGSEGV, and the handler ends the process before anything relies on it.
        unsafe { core::ptr::write_volatile(8 as *mut u8, 1) };
    }
    say!(
        "fatal: {reason}; crash action {}",
        if action == 1 { "reboot" } else { "freeze" }
    );
    if std::process::id() != 1 {
        #[cfg(test)]
        if STACK_USE.load(Ordering::SeqCst) {
            let lowest =
                core::ptr::with_exposed_provenance::<u8>(FAULT_STACK_AT.load(Ordering::SeqCst));
            // SAFETY: lowest is the start of the FAULT_STACK bytes fault_stack mapped, which stay mapped and are only read here.
            let bytes = unsafe { core::slice::from_raw_parts(lowest, FAULT_STACK) };
            let untouched = bytes.iter().take_while(|byte| **byte == 0xaa).count();
            let mut line = crate::say::Line::new();
            let _ = core::fmt::Write::write_fmt(
                &mut line,
                format_args!("stack used {}\n", FAULT_STACK.saturating_sub(untouched)),
            );
            let bytes = line.as_bytes();
            // SAFETY: bytes is a readable buffer of bytes.len() bytes that lives until the call returns.
            unsafe { libc::write(2, bytes.as_ptr().cast(), bytes.len()) };
        }
        job_sys::process::exit_now(70);
    }
    crate::say::say_again();
    if action == 1 {
        reboot_now()
    }
    freeze()
}

extern "C" fn on_fault(signal: libc::c_int) {
    if FAULTS.fetch_add(1, Ordering::SeqCst) >= FAULTS_TAKEN {
        // SAFETY: SIG_DFL installs no handler of this program, and signal is the number the kernel passed in.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
        return;
    }
    #[cfg(test)]
    match HOG.load(Ordering::SeqCst) {
        1 => {
            HOG.store(0, Ordering::SeqCst);
            hog();
        }
        2 => {
            hog();
        }
        _ => {}
    }
    let reason = match signal {
        libc::SIGSEGV => "segmentation fault",
        libc::SIGBUS => "bus error",
        libc::SIGILL => "illegal instruction",
        libc::SIGFPE => "arithmetic fault",
        libc::SIGABRT => "abort",
        _ => "fault signal",
    };
    act(reason)
}

const FAULT_STACK: usize = 65536;
const FAULT_NEED: usize = 16384;

static FAULT_STACK_AT: AtomicUsize = AtomicUsize::new(0);

fn fault_stack() -> Result<(), i32> {
    let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    // SAFETY: sysconf takes a number only.
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    // SAFETY: a null address with MAP_ANONYMOUS asks for new memory and touches none that exists.
    let mapped = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            FAULT_STACK.saturating_add(page),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(errno());
    }
    // SAFETY: mapped is the start of the mapping made above, which is longer than page.
    if unsafe { libc::mprotect(mapped, page, libc::PROT_NONE) } != 0 {
        return Err(errno());
    }
    let lowest = mapped.cast::<u8>().wrapping_add(page);
    let stack = libc::stack_t {
        ss_sp: lowest.cast(),
        ss_flags: 0,
        ss_size: FAULT_STACK,
    };
    // SAFETY: stack names FAULT_STACK bytes of the mapping above, which is never unmapped.
    if unsafe { libc::sigaltstack(&stack, core::ptr::null_mut()) } != 0 {
        return Err(errno());
    }
    FAULT_STACK_AT.store(lowest.expose_provenance(), Ordering::SeqCst);
    Ok(())
}

pub fn install() {
    std::panic::set_hook(Box::new(|info| {
        let mut line = crate::say::Line::new();
        let _ = core::fmt::Write::write_fmt(&mut line, format_args!("panic: {info}"));
        crate::say::emit(&line);
        act("panic")
    }));
    // SAFETY: getauxval takes a number only.
    let frame = usize::try_from(unsafe { libc::getauxval(libc::AT_MINSIGSTKSZ) }).unwrap_or(0);
    if let Err(error) = fault_stack() {
        say!(
            "no stack of its own could be set up for the fault handlers: errno {error}; they run on the runtime's, which may be too small"
        );
    } else if frame.saturating_add(FAULT_NEED) > FAULT_STACK {
        say!(
            "the stack of the fault handlers, {FAULT_STACK} bytes, is smaller than this processor's signal frame of {frame} bytes and the {FAULT_NEED} the handlers need"
        );
    }
    for signal in [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGABRT,
    ] {
        // SAFETY: sigaction holds numbers, a mask and a handler address, for which all zero bytes are a valid value.
        let mut action: libc::sigaction = unsafe { core::mem::zeroed() };
        action.sa_sigaction = on_fault as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_NODEFER | libc::SA_ONSTACK;
        // SAFETY: sa_mask is a signal set inside action, which sigemptyset fills.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: action names on_fault, an extern "C" fn that lives for the whole program, and a null old action asks for nothing back.
        unsafe { libc::sigaction(signal, &action, core::ptr::null_mut()) };
    }
}

fn sealed_reason() -> &'static str {
    if std::thread::panicking() {
        "a panic whose message could not be formatted without allocating"
    } else {
        "allocation after the first child was started"
    }
}

pub struct Sealable;

// SAFETY: every method hands its arguments to System unchanged, or ends the process before it returns.
unsafe impl GlobalAlloc for Sealable {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if sealed() {
            act(sealed_reason());
        }
        // SAFETY: the caller of alloc vouches for layout, which is passed on unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if sealed() {
            act(sealed_reason());
        }
        // SAFETY: the caller of alloc_zeroed vouches for layout, which is passed on unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if sealed() {
            act(sealed_reason());
        }
        // SAFETY: the caller of realloc vouches for ptr, layout and new_size, which are passed on unchanged, and ptr came from System.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller of dealloc vouches for ptr and layout, and ptr came from System.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PART: &str = "JOB_INIT_CRASH_TEST_PART";

    fn part() -> Option<String> {
        let part = std::env::var(PART).ok();
        if part.is_some() {
            // SAFETY: alarm takes a number only.
            unsafe { libc::alarm(5) };
        }
        part
    }

    fn in_a_process_of_its_own(test: &str, part: &str) -> (bool, i32, String) {
        use std::os::unix::process::ExitStatusExt;
        let Ok(program) = std::env::current_exe() else {
            return (false, 0, "the test program was not found".to_owned());
        };
        let name = format!("crash::tests::{test}");
        let run = std::process::Command::new(program)
            .args([
                name.as_str(),
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(PART, part)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .output();
        match run {
            Err(error) => (false, 0, error.to_string()),
            Ok(output) => {
                let said = String::from_utf8_lossy(&output.stderr).into_owned();
                match (output.status.code(), output.status.signal()) {
                    (Some(code), _) => (true, code, said),
                    (None, signal) => (false, signal.unwrap_or(0), said),
                }
            }
        }
    }

    fn fault() {
        // SAFETY: none: the write to address 8 is meant to raise SIGSEGV, and the handler ends the process before anything relies on it.
        unsafe { core::ptr::write_volatile(8 as *mut u8, 1) };
    }

    #[test]
    fn a_child_that_crashes_does_not_repeat_what_process_1_kept() {
        if part().is_some() {
            crate::say::mute_console(true);
            say!("a line that process 1 kept");
            let mut kept = [crate::text::Text::<200>::new(); 1];
            if crate::say::said_while_muted(&mut kept) != 1 {
                job_sys::process::exit_now(71);
            }
            act("a fault in a child")
        }
        let (exited, code, said) = in_a_process_of_its_own(
            "a_child_that_crashes_does_not_repeat_what_process_1_kept",
            "child",
        );
        assert_eq!((exited, code), (true, 70), "{said}");
        assert!(!said.contains("a line that process 1 kept"), "{said}");
    }

    #[test]
    fn the_restart_follows_the_delay_whatever_the_sync_does() {
        let mut order: Vec<String> = Vec::new();
        let order_of = std::cell::RefCell::new(&mut order);
        let answer = restart(
            7,
            &mut || {
                order_of.borrow_mut().push("sync started".to_owned());
                true
            },
            &mut |delay_s| order_of.borrow_mut().push(format!("waited {delay_s}")),
            &mut || {
                order_of.borrow_mut().push("reboot".to_owned());
                Err(libc::EPERM)
            },
        );
        assert_eq!(answer, (true, libc::EPERM));
        assert_eq!(order, ["sync started", "waited 7", "reboot"]);
    }

    #[test]
    fn a_child_is_started_after_the_seal_without_an_allocation() {
        if part().is_some() {
            seal();
            let pid = in_child(&mut || {});
            let status = job_sys::process::wait(pid, 0).map_or(-1, |(_, status)| status);
            let clean = pid > 0 && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
            job_sys::process::exit_now(if clean { 0 } else { 72 });
        }
        let (exited, code, said) = in_a_process_of_its_own(
            "a_child_is_started_after_the_seal_without_an_allocation",
            "child",
        );
        assert_eq!((exited, code), (true, 0), "{said}");
    }

    #[test]
    fn work_given_to_a_child_does_not_hold_the_caller() {
        if part().is_some() {
            let started = std::time::Instant::now();
            let pid = in_child(&mut || {
                // SAFETY: sleep takes a number only.
                unsafe { libc::sleep(20) };
            });
            let held = started.elapsed();
            let _ = job_sys::process::kill(pid, libc::SIGKILL);
            let _ = job_sys::process::wait(pid, 0);
            job_sys::process::exit_now(if pid > 0 && held.as_millis() < 1000 {
                0
            } else {
                73
            });
        }
        let (exited, code, said) =
            in_a_process_of_its_own("work_given_to_a_child_does_not_hold_the_caller", "child");
        assert_eq!((exited, code), (true, 0), "{said}");
    }

    #[test]
    fn the_fault_handler_completes_on_its_own_stack() {
        if part().is_some() {
            install();
            fault();
        }
        let (exited, code, said) =
            in_a_process_of_its_own("the_fault_handler_completes_on_its_own_stack", "child");
        assert_eq!((exited, code), (true, 70), "{said}");
    }

    #[test]
    fn a_formatted_panic_after_the_seal_is_called_a_panic() {
        if part().is_some() {
            install();
            let count = std::env::args().count();
            seal();
            assert_eq!(count, usize::MAX, "a message with a value, {count}");
        }
        let (exited, code, said) = in_a_process_of_its_own(
            "a_formatted_panic_after_the_seal_is_called_a_panic",
            "child",
        );
        assert_eq!((exited, code), (true, 70), "{said}");
        assert!(
            said.contains("could not be formatted without allocating"),
            "{said}"
        );
        assert!(!said.contains("allocation after"), "{said}");
    }

    #[test]
    fn a_second_fault_takes_the_declared_action() {
        if part().is_some() {
            install();
            FAULT_AGAIN.store(true, Ordering::SeqCst);
            fault();
        }
        let (exited, code, said) =
            in_a_process_of_its_own("a_second_fault_takes_the_declared_action", "child");
        assert_eq!((exited, code), (true, 70), "{said}");
        assert!(!said.contains("fatal"), "{said}");
    }

    #[test]
    fn an_abort_takes_the_crash_action() {
        if part().is_some() {
            install();
            // SAFETY: abort takes nothing and ends the process by SIGABRT.
            unsafe { libc::abort() };
        }
        let (exited, code, said) =
            in_a_process_of_its_own("an_abort_takes_the_crash_action", "child");
        assert_eq!((exited, code), (true, 70), "{said}");
        assert!(said.contains("fatal: abort"), "{said}");
    }

    fn stack_used(console: &str) -> usize {
        let (exited, code, said) = in_a_process_of_its_own(
            "the_handler_uses_no_more_stack_than_is_declared_for_it",
            console,
        );
        assert_eq!((exited, code), (true, 70), "{said}");
        said.split("stack used ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|number| number.parse().ok())
            .unwrap_or(usize::MAX)
    }

    #[test]
    fn the_handler_uses_no_more_stack_than_is_declared_for_it() {
        if let Some(console) = part() {
            install();
            let lowest =
                core::ptr::with_exposed_provenance_mut::<u8>(FAULT_STACK_AT.load(Ordering::SeqCst));
            // SAFETY: lowest is the start of the FAULT_STACK bytes install mapped, and no handler runs on them yet.
            unsafe { core::slice::from_raw_parts_mut(lowest, FAULT_STACK) }.fill(0xaa);
            STACK_USE.store(true, Ordering::SeqCst);
            crate::say::mute_console(console == "muted");
            fault();
        }
        // SAFETY: getauxval takes a number only.
        let frame = usize::try_from(unsafe { libc::getauxval(libc::AT_MINSIGSTKSZ) }).unwrap_or(0);
        let (loud, muted) = (stack_used("loud"), stack_used("muted"));
        eprintln!("frame {frame}, used with a loud console {loud}, with a muted one {muted}");
        assert!(loud.max(muted) <= frame.saturating_add(FAULT_NEED));
        assert!(frame.saturating_add(FAULT_NEED) <= FAULT_STACK);
    }

    #[test]
    fn an_overflow_of_the_handlers_stack_is_caught_and_the_action_runs() {
        if part().is_some() {
            install();
            HOG.store(1, Ordering::SeqCst);
            fault();
        }
        let (exited, code, said) = in_a_process_of_its_own(
            "an_overflow_of_the_handlers_stack_is_caught_and_the_action_runs",
            "child",
        );
        assert!(!said.contains("the hog finished"), "{said}");
        assert!(said.contains("fatal: segmentation fault"), "{said}");
        assert_eq!((exited, code), (true, 70), "{said}");
    }

    #[test]
    fn a_handler_that_always_overflows_ends_by_the_signal() {
        if part().is_some() {
            install();
            HOG.store(2, Ordering::SeqCst);
            fault();
        }
        let (exited, code, said) = in_a_process_of_its_own(
            "a_handler_that_always_overflows_ends_by_the_signal",
            "child",
        );
        assert!(!said.contains("the hog finished"), "{said}");
        assert_eq!((exited, code), (false, libc::SIGSEGV), "{said}");
    }
}
