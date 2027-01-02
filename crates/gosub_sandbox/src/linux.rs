//! Linux backend: seccomp-BPF confinement, network namespaces, rlimits, and
//! `prctl(PR_SET_DUMPABLE)`. Only compiled on `target_os = "linux"`, so items
//! carry no `target_os` guards. Each child installs a seccomp-BPF filter after
//! connecting its IPC link (the same mechanism Chromium uses for renderers).

// Syscall numbers are `c_long` (i64 on 64-bit, i32 on 32-bit). The casts to
// i64 (seccompiler's rule key) are redundant only on 64-bit; dropping them
// breaks 32-bit builds.
#![allow(clippy::unnecessary_cast)]

// The seccomp filters name each architecture's syscalls and target them by
// `seccompiler::TargetArch`; only these two have been written and audited. A
// build for any other would otherwise fail on an unbound `arch` deep in a
// filter builder, or worse, compile against a syscall table nobody checked.
#[cfg(all(feature = "multi-process", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
compile_error!(
    "gosub_sandbox's Linux confinement supports x86_64 and aarch64 only; \
     build without the `multi-process` feature on other architectures"
);

/// Syscalls any confined child needs after startup: I/O on already-open fds
/// (its IPC socket + stderr), memory management, synchronization, signals,
/// time, teardown. Deliberately ABSENT: `socket`/`connect` (no new network),
/// `openat` (no file opens), `execve`/`clone` (no new programs/processes),
/// `io_uring_*` (no async-submission network bypass), `ptrace`.
#[cfg(feature = "multi-process")]
const BASELINE: &[libc::c_long] = &[
    // I/O on existing fds only - a new socket/file fd cannot be obtained
    // because socket()/openat() are not on this list.
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_recvfrom,
    libc::SYS_sendto,
    libc::SYS_recvmsg,
    libc::SYS_sendmsg,
    libc::SYS_close,
    // `fstat` on an fd the process holds. glibc 2.36 (Debian bookworm)
    // spells it `newfstatat(fd, "", AT_EMPTY_PATH)` and Rust's std tries
    // `statx` first; neither is allowed here, because with a path they stat
    // any file on the host by name (Landlock does not mediate stat, and this
    // tier has none). Both trap instead, and `sigsys_handler` emulates the
    // fd-only form with `fstat` and refuses the rest with an errno - see
    // `emulate_fd_stat`. File roles get the real calls through `FS_EXTRA`.
    libc::SYS_fstat,
    libc::SYS_lseek,
    // memory - mmap/mprotect are argument-filtered in `install` to forbid
    // PROT_EXEC (mremap preserves an existing mapping's protection, so it can't
    // introduce exec).
    libc::SYS_mmap,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_mprotect,
    libc::SYS_madvise,
    libc::SYS_brk,
    // shared-memory tile transport: create an anonymous sealable buffer, size
    // it, seal it. fcntl is argument-filtered in `install` to the two seal
    // commands only - its other commands (F_DUPFD, F_SETFD/F_SETFL, locks)
    // stay fatal. memfd_create yields a plain memory fd: it opens no path on
    // the filesystem, so this adds no reach `openat`'s absence was denying.
    libc::SYS_memfd_create,
    libc::SYS_ftruncate,
    libc::SYS_fcntl,
    // runtime / synchronization
    libc::SYS_futex,
    // glibc registers an rseq area per thread at thread startup. A thread
    // spawned after lockdown (tokio grows its blocking pool lazily; DNS lands
    // on one) otherwise dies silently: glibc blocks signals during thread
    // setup, so the SIGSYS kills the process before the reporter runs.
    // Grants no reach; Chromium's baseline allows it too.
    libc::SYS_rseq,
    libc::SYS_getrandom,
    libc::SYS_sched_yield,
    libc::SYS_sched_getaffinity,
    libc::SYS_membarrier,
    // signals (Rust installs runtime handlers)
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigaction,
    libc::SYS_sigaltstack,
    // time
    libc::SYS_clock_gettime,
    libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep,
    libc::SYS_gettimeofday,
    // identity (cheap, non-escalating)
    libc::SYS_getpid,
    libc::SYS_gettid,
    // A renderer's bound on itself (`arm_deadline`): a resident one arms it
    // per request, after its lockdown. A process's timers reach no other.
    libc::SYS_setitimer,
    // teardown
    libc::SYS_exit,
    libc::SYS_exit_group,
];

/// The network syscalls the net component additionally needs. A real net
/// daemon would also need `openat` (resolv.conf/hosts) and DNS plumbing; the
/// PoC synthesizes responses so the socket family alone models the intent.
#[cfg(feature = "multi-process")]
const NET_EXTRA: &[libc::c_long] = &[
    libc::SYS_socket,
    libc::SYS_socketpair,
    libc::SYS_connect,
    libc::SYS_getsockopt,
    libc::SYS_setsockopt,
    libc::SYS_getsockname,
    libc::SYS_getpeername,
];

/// What a real network stack needs on top of [`NET_EXTRA`]. Every entry was
/// added because a request died on it (the SIGSYS handler names the call);
/// expected to grow as more libc/TLS-backend combinations are exercised.
#[cfg(feature = "multi-process")]
const NET_RUNTIME_EXTRA: &[libc::c_long] = &[
    // Async I/O readiness: tokio's reactor. aarch64 has only the `p` forms.
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_epoll_wait,
    libc::SYS_epoll_pwait,
    libc::SYS_eventfd2,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_poll,
    libc::SYS_ppoll,
    // Blocking-pool threads: DNS resolution runs on one.
    libc::SYS_clone,
    libc::SYS_clone3,
    libc::SYS_set_robust_list,
    libc::SYS_rt_sigtimedwait,
    libc::SYS_tgkill,
    // Enumerating the trust store directory, and following its symlinks.
    libc::SYS_getdents64,
    libc::SYS_readlinkat,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_readlink,
    // glibc's resolver sends the A and AAAA queries in one `sendmmsg` and
    // collects them with `recvmmsg` - batched spellings of the single-datagram
    // calls above, no extra reach.
    libc::SYS_sendmmsg,
    libc::SYS_recvmmsg,
    // Socket options and non-blocking flags the client sets per connection;
    // `install_net_ioctl_filter` narrows it to those requests.
    libc::SYS_ioctl,
    libc::SYS_shutdown,
    libc::SYS_bind,
    libc::SYS_getpeername,
    // Host and limit queries made while the stack initialises.
    libc::SYS_uname,
    libc::SYS_prlimit64,
    libc::SYS_getuid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getegid,
];

/// Refused with an errno in the net role, by [`install_access_refusal`]. They are also
/// on the net allowlist: a trap there takes precedence over the errno.
#[cfg(feature = "multi-process")]
const NET_REFUSED: &[libc::c_long] = &[
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_access,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
];

/// What a script engine (V8, interpreter only) asks of the kernel in a renderer, on top
/// of the baseline. Both are queries about this process: `uname` at startup, and
/// `prlimit64` (argument-filtered to "self" in `install_with`) for the stack limit.
///
/// The rest of what V8 reaches for is not granted but answered with an error it has a
/// fallback for - see [`refuse_script_probe`].
#[cfg(feature = "multi-process")]
const SCRIPT_EXTRA: &[libc::c_long] = &[libc::SYS_uname, libc::SYS_prlimit64];

/// Extra syscalls the fork server needs on top of the baseline: making
/// renderers, and reaping them.
#[cfg(feature = "multi-process")]
const FORK_SERVER_EXTRA: &[libc::c_long] = &[
    // All three spellings of "make a process": glibc issues `clone3` (new) or
    // `clone` (older), musl issues legacy `SYS_fork`. Allowing only the glibc
    // pair kills the fork server on musl.
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_fork,
    libc::SYS_clone,
    libc::SYS_clone3,
    libc::SYS_wait4,
    // `prctl` is argument-filtered in `install_with` to the three commands a
    // forked renderer's own lockdown issues; `seccomp` installs its filter.
    libc::SYS_seccomp,
    // Libc post-fork housekeeping in the child, before our code runs: glibc
    // resets the robust-futex list, musl registers a TID address. Both only
    // register a pointer for the kernel to clear on exit; neither escalates.
    libc::SYS_set_robust_list,
    libc::SYS_set_tid_address,
    // The fork server creates each renderer's private link after its own
    // lockdown, one pair per fork. A socketpair reaches no network.
    libc::SYS_socketpair,
];

/// Prove, on *this* machine, that the fork-server filter actually permits what
/// a forked renderer needs - before any renderer depends on it.
#[cfg(feature = "multi-process")]
pub fn verify_fork_server_filter() {
    // SAFETY: the fork server is single-threaded, so the child may run normal
    // code (the async-signal-safe-only rule applies to multithreaded fork).
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        fail_canary(&format!("could not fork: {}", std::io::Error::last_os_error()));
    }

    if pid == 0 {
        // The child: do what a renderer does before it is confined.
        // SAFETY: fd 2 is open; F_DUPFD_CLOEXEC returns a new descriptor.
        let duped = unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 0) };
        if duped < 0 {
            unsafe { libc::_exit(EXIT_CANARY_DUP) };
        }
        unsafe { libc::close(duped) };
        // Installing a filter is `prctl` + `seccomp`, both issued *under* the
        // filter we inherited. Silent: `enforce` would print a second lockdown
        // banner and this is a probe, not a component starting up.
        if install(BASELINE.to_vec()).is_err() {
            unsafe { libc::_exit(EXIT_CANARY_SECCOMP) };
        }
        unsafe { libc::_exit(0) };
    }

    let mut status: libc::c_int = 0;
    // SAFETY: `status` is a valid out-param for our own child.
    if unsafe { libc::waitpid(pid, &mut status, 0) } != pid {
        fail_canary("could not reap the canary child (is wait4 allowed?)");
    }

    if libc::WIFSIGNALED(status) {
        let sig = libc::WTERMSIG(status);
        fail_canary(&format!(
            "canary child killed by signal {sig}{} — the allowlist is missing a \
             syscall this C library needs (glibc issues clone3 on newer versions, \
             clone on older; musl differs again)",
            if sig == libc::SIGSYS { " (SIGSYS)" } else { "" }
        ));
    }
    match libc::WEXITSTATUS(status) {
        0 => {}
        EXIT_CANARY_DUP => fail_canary(
            "fcntl(F_DUPFD_CLOEXEC) refused — a forked \
             renderer could not split its endpoint",
        ),
        EXIT_CANARY_SECCOMP => fail_canary(
            "the child could not install its own \
             seccomp filter — are prctl and seccomp on the allowlist?",
        ),
        other => fail_canary(&format!("canary child exited {other}")),
    }
}

/// Install a deliberately incomplete fork-server filter and run the canary
/// against it, so the *detection* is tested and not merely the happy path.
#[cfg(feature = "multi-process")]
pub fn canary_must_detect_a_missing_syscall() -> ! {
    // The deliberate gap is the `F_DUPFD_CLOEXEC` permission, not a missing
    // syscall: which syscalls a forked child issues is libc-dependent, so
    // removing one tests nothing on a libc that does not use it (dropping
    // `set_robust_list` was a no-op on musl). Every libc needs to clone a
    // descriptor here, so denying that is a gap everywhere.
    let full: Vec<libc::c_long> = BASELINE.iter().chain(FORK_SERVER_EXTRA).copied().collect();
    // `fork_server: false` here: the gap under test is the missing
    // `F_DUPFD_CLOEXEC`, and the `clone` argument-filter is orthogonal to it.
    if install_with(full, false, false, false, false).is_err() {
        eprintln!("could not install the crippled filter");
        std::process::exit(2);
    }
    // Must not return: the canary is expected to abort the process.
    verify_fork_server_filter();
    eprintln!("canary did NOT detect the missing syscall");
    std::process::exit(3);
}

/// Distinct child exit codes, so a canary failure names the operation rather
/// than just reporting "the child died".
#[cfg(feature = "multi-process")]
const EXIT_CANARY_DUP: libc::c_int = 91;
#[cfg(feature = "multi-process")]
const EXIT_CANARY_SECCOMP: libc::c_int = 92;

/// Fail closed, matching the rest of this module: a sandbox that cannot be
/// shown to work is treated exactly like one that failed to install.
#[cfg(feature = "multi-process")]
fn fail_canary(detail: &str) -> ! {
    eprintln!("[fork-server] FATAL: sandbox self-check failed: {detail}");
    eprintln!(
        "[fork-server] renderers would crash on spawn; refusing to continue. \
               Use --single-process on this host."
    );
    std::process::exit(1);
}

/// Cap the fork server: the baseline, plus forking, reaping, and the one
/// `fcntl` command a freshly-forked renderer needs before its own lockdown.
#[cfg(feature = "multi-process")]
pub fn lock_down_fork_server() {
    deny_debugger_attach();
    // clone3 -> ENOSYS pre-filter must stack first, so glibc's `fork()` falls
    // back to register-based `clone`, which the main filter can constrain.
    // `clone3` cannot be argument-filtered (its flags live in a struct seccomp
    // can't read), so without this pre-filter it stays allowed and
    // unconstrained, reopening the CLONE_NEWUSER/CLONE_VM/namespace vectors
    // the `clone` rule blocks - hence fail-closed on install failure. A libc
    // that doesn't honour the fallback is caught by `verify_fork_server_filter`.
    if let Err(e) = install_clone3_enosys() {
        eprintln!(
            "[fork-server] FATAL: could not install clone3->ENOSYS pre-filter ({e}); \
             refusing to run with clone3 unconstrained"
        );
        std::process::exit(1);
    }
    let allowed: Vec<libc::c_long> = BASELINE
        .iter()
        .chain(FORK_SERVER_EXTRA)
        .chain(SCRIPT_EXTRA)
        .copied()
        .collect();
    enforce("fork-server", install_fork_server(allowed));
}

/// Cap the fork server for a font system that answered
/// `Confinement::FontPathsReadable`: [`lock_down_fork_server`] plus the
/// file-reading syscalls, with Landlock granting exactly `fs_allow`.
#[cfg(feature = "multi-process")]
pub fn lock_down_fork_server_with_font_access(fs_allow: &[(&std::path::Path, bool)]) {
    deny_debugger_attach();
    // Inherited by every forked renderer, like the filters below.
    scope_font_filesystem("fork-server+fonts", fs_allow);

    // Same fail-closed clone3 story as `lock_down_fork_server` - see there.
    if let Err(e) = install_clone3_enosys() {
        eprintln!(
            "[fork-server+fonts] FATAL: could not install clone3->ENOSYS pre-filter ({e}); \
             refusing to run with clone3 unconstrained"
        );
        std::process::exit(1);
    }
    let allowed: Vec<libc::c_long> = BASELINE
        .iter()
        .chain(FORK_SERVER_EXTRA)
        .chain(SCRIPT_EXTRA)
        .chain(FS_EXTRA)
        .chain(FONT_READ_EXTRA)
        .copied()
        .collect();
    enforce("fork-server+fonts", install_fork_server(allowed));
}

/// Cap a renderer that was forked from the fork server, to the tier its
/// font system answered: the plain renderer baseline, or - with `font_access`
/// - the baseline plus the file-reading syscalls.
#[cfg(feature = "multi-process")]
pub fn lock_down_forked_renderer(font_access: bool) {
    let mut allowed = BASELINE.to_vec();
    allowed.extend_from_slice(SCRIPT_EXTRA);
    if font_access {
        allowed.extend_from_slice(FS_EXTRA);
        allowed.extend_from_slice(FONT_READ_EXTRA);
    }
    let role = if font_access {
        "renderer+fonts (forked)"
    } else {
        "renderer (forked)"
    };
    enforce(role, install(allowed));
}

/// Which side of a [`fork_process`] call this process is.
#[cfg(feature = "multi-process")]
pub enum Forked {
    /// The original process; `pid` is the child to eventually [`reap_child`].
    Parent { pid: i32 },
    /// The new process. It must do its work and leave via [`exit_now`] - never
    /// return into the caller's stack, which belongs to the parent's logic.
    Child,
}

/// Fork the calling process.
#[cfg(feature = "multi-process")]
pub fn fork_process() -> std::io::Result<Forked> {
    // SAFETY: fork itself is always safe to *call*; the single-threaded-caller
    // requirement above is what makes the child side usable, and the one
    // caller (the fork server) upholds it.
    let pid = unsafe { libc::fork() };
    match pid {
        p if p < 0 => Err(std::io::Error::last_os_error()),
        0 => Ok(Forked::Child),
        p => Ok(Forked::Parent { pid: p }),
    }
}

/// End this process with `SIGALRM` after `after`; see the public wrapper.
#[cfg(feature = "multi-process")]
pub fn arm_deadline(after: std::time::Duration) -> std::io::Result<()> {
    // A timer still running is stopped first: it is not to expire under the new disposition.
    disarm_deadline();
    // SAFETY: a zeroed sigaction with SIG_DFL is a valid disposition, set for a
    // signal this process never handles itself.
    unsafe {
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        if libc::sigaction(libc::SIGALRM, &dfl, std::ptr::null_mut()) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let timer = libc::itimerval {
        it_interval: libc::timeval { tv_sec: 0, tv_usec: 0 },
        it_value: libc::timeval {
            tv_sec: after.as_secs().min(i64::MAX as u64) as libc::time_t,
            tv_usec: after.subsec_micros() as libc::suseconds_t,
        },
    };
    // SAFETY: a valid itimerval in, no old value requested.
    if unsafe { libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// What [`arm_soft_deadline`] calls when the time is up: a `fn()`, as an address.
#[cfg(feature = "multi-process")]
static SOFT_DEADLINE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "multi-process")]
extern "C" fn soft_deadline_handler(_sig: libc::c_int) {
    let expired = SOFT_DEADLINE.load(std::sync::atomic::Ordering::Acquire);
    if expired != 0 {
        // SAFETY: only `arm_soft_deadline` stores here, and it stores a `fn()`.
        let expired: fn() = unsafe { std::mem::transmute::<usize, fn()>(expired) };
        expired();
    }
}

/// See [`crate::arm_soft_deadline`].
#[cfg(feature = "multi-process")]
pub fn arm_soft_deadline(after: std::time::Duration, grace: std::time::Duration, expired: fn()) -> std::io::Result<()> {
    // A timer still running is stopped first, or its expiry would use up the handler.
    disarm_deadline();
    SOFT_DEADLINE.store(expired as usize, std::sync::atomic::Ordering::Release);
    // One call of the handler only (`SA_RESETHAND`), and `SIGALRM` not held back while it
    // runs (`SA_NODEFER`): the second expiry ends the process whatever the first one is
    // doing, a handler that never returns included.
    // SAFETY: a zeroed sigaction with the handler, flags and an empty mask filled in.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = soft_deadline_handler as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_NODEFER | libc::SA_RESETHAND;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGALRM, &action, std::ptr::null_mut()) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // a zero value would disarm the timer, a zero interval would leave no second expiry
    let timeval = |d: std::time::Duration| {
        let d = d.max(std::time::Duration::from_millis(1));
        libc::timeval {
            tv_sec: d.as_secs().min(i64::MAX as u64) as libc::time_t,
            tv_usec: d.subsec_micros() as libc::suseconds_t,
        }
    };
    let timer = libc::itimerval {
        it_interval: timeval(grace),
        it_value: timeval(after),
    };
    // SAFETY: a valid itimerval in, no old value requested.
    if unsafe { libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A pidfd for `pid`, which must be a child of `parent`: opened first, so a
/// pid reused after the check is pinned to the dead process (a signal through
/// the fd then finds nothing) rather than to whatever took the number. The
/// pid is a child's claim; `/proc/<pid>/status` is the kernel's word on whose
/// child it is. Refuses pid 0/1 and this process, which a hostile claimant
/// would name to have the caller act on itself.
#[cfg(feature = "multi-process")]
pub fn open_child_pidfd(pid: u32, parent: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd as _;
    // SAFETY: getpid has no preconditions.
    if pid <= 1 || pid == unsafe { libc::getpid() } as u32 {
        return Err(std::io::Error::other(format!("pid {pid} cannot be a child")));
    }
    // SAFETY: pidfd_open takes a pid and flags; the result is a new fd we own.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a descriptor pidfd_open just returned.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as libc::c_int) };
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let ppid = status
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .and_then(|v| v.trim().parse::<u32>().ok());
    match ppid {
        Some(p) if p == parent => Ok(fd),
        Some(p) => Err(std::io::Error::other(format!(
            "pid {pid} is a child of {p}, not of {parent}"
        ))),
        None => Err(std::io::Error::other(format!("no parent recorded for pid {pid}"))),
    }
}

/// `SIGKILL` through a pidfd: exactly the process the fd was opened on, or
/// nothing if it is gone (never a reused pid).
#[cfg(feature = "multi-process")]
pub fn pidfd_kill(fd: &std::os::fd::OwnedFd) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: a signal to a pidfd we own, no siginfo, no flags.
    let r = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), libc::SIGKILL, 0usize, 0u32) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Cancel the deadline [`arm_deadline`] set: the request finished in time.
#[cfg(feature = "multi-process")]
pub fn disarm_deadline() {
    let off = libc::itimerval {
        it_interval: libc::timeval { tv_sec: 0, tv_usec: 0 },
        it_value: libc::timeval { tv_sec: 0, tv_usec: 0 },
    };
    // SAFETY: a zero itimerval disarms the timer; no old value requested.
    unsafe { libc::setitimer(libc::ITIMER_REAL, &off, std::ptr::null_mut()) };
}

/// Wait for a forked child and return its raw wait status.
#[cfg(feature = "multi-process")]
pub fn reap_child(pid: i32) -> std::io::Result<i32> {
    let mut status: libc::c_int = 0;
    // SAFETY: `status` is a valid out-parameter; `pid` is our own child.
    if unsafe { libc::waitpid(pid, &mut status, 0) } != pid {
        return Err(std::io::Error::last_os_error());
    }
    Ok(status)
}

/// Reap every forked child that has already exited, without blocking; returns
/// `(pid, raw wait status)` per child collected.
#[cfg(feature = "multi-process")]
pub fn reap_exited_children() -> Vec<(i32, i32)> {
    let mut reaped = Vec::new();
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: `status` is a valid out-parameter; WNOHANG never blocks.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return reaped;
        }
        reaped.push((pid, status));
    }
}

/// Exit immediately, without running destructors or `atexit` handlers.
#[cfg(feature = "multi-process")]
pub fn exit_now(code: i32) -> ! {
    // SAFETY: `_exit` is async-signal-safe and takes no pointers.
    unsafe { libc::_exit(code) }
}

/// The argv area of this process (`arg_start`..`arg_end` from
/// `/proc/self/stat`), captured before any lockdown so [`set_process_title`]
/// can rewrite it without a syscall. Forked children inherit the capture.
/// FreeType 2.14 no longer links HarfBuzz: on first use it looks for
/// `hb_version_atleast` and, when that is missing, `dlopen`s
/// `libharfbuzz.so.0`. In a locked-down renderer that open is a SIGSYS.
/// Loaded `RTLD_GLOBAL` here, FreeType's lookup finds it without touching the
/// filesystem. A host without HarfBuzz just keeps FreeType's own fallback.
#[cfg(feature = "multi-process")]
pub fn prime_time_zone() {
    const LOCALTIME: &str = "/etc/localtime";
    if std::env::var_os("TZ").is_none() {
        let target = std::fs::read_link(LOCALTIME).ok();
        let zone = target
            .as_deref()
            .and_then(std::path::Path::to_str)
            .and_then(|path| path.split_once("zoneinfo/"))
            .and_then(|(_, zone)| std::ffi::CString::new(zone).ok());
        if let Some(zone) = zone {
            // SAFETY: both are NUL-terminated; called while the process has one thread.
            unsafe { libc::setenv(c"TZ".as_ptr(), zone.as_ptr(), 1) };
        }
    }
    extern "C" {
        fn tzset();
    }
    // SAFETY: no preconditions. Reads the zone's rules now; libc keeps them for as long
    // as `TZ` does not change.
    unsafe { tzset() };
}

#[cfg(feature = "multi-process")]
pub fn preload_lazy_libraries() {
    // SAFETY: a NUL-terminated constant; the handle is never closed, so the
    // library stays mapped for the life of the process.
    let _ = unsafe { libc::dlopen(c"libharfbuzz.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
}

/// `getaddrinfo` `dlopen`s one NSS module for each service on the `hosts` line of
/// `nsswitch.conf`, on first use. After the net lockdown it cannot: Landlock
/// refuses the file, and glibc goes on without that service. Loaded here, glibc
/// finds them by name. By `dlopen` and not by a lookup, which would send a query
/// to the nameserver. A module that is not installed is skipped, as glibc does.
#[cfg(feature = "multi-process")]
pub fn preload_resolver() {
    preload_resolver_in(std::path::Path::new("/"));
}

/// [`preload_resolver`] with the `nsswitch.conf` of a system rooted at `root`.
#[cfg(feature = "multi-process")]
fn preload_resolver_in(root: &std::path::Path) {
    let conf = std::fs::read(nsswitch_conf(root)).unwrap_or_default();
    for module in resolver_modules(&String::from_utf8_lossy(&conf)) {
        // SAFETY: NUL-terminated; the handle is never closed, so the module
        // stays mapped for the life of the process.
        let _ = unsafe { libc::dlopen(module.as_ptr(), libc::RTLD_NOW) };
    }
}

/// The `nsswitch.conf` glibc reads, for a system rooted at `root`. openSUSE ships it in
/// `/usr/etc`, and its glibc reads that one when the one in `/etc` cannot be opened.
/// Other glibcs never read it.
#[cfg(feature = "multi-process")]
fn nsswitch_conf(root: &std::path::Path) -> std::path::PathBuf {
    let etc = root.join("etc/nsswitch.conf");
    if std::fs::File::open(&etc).is_ok() {
        etc
    } else {
        root.join("usr/etc/nsswitch.conf")
    }
}

/// The modules to load for an `nsswitch.conf`. `myhostname` only when no other service
/// comes after it: without netlink, which the net role does not have, it answers
/// 127.0.0.2 for the machine's own name, where `dns` may know the real address.
#[cfg(feature = "multi-process")]
fn resolver_modules(conf: &str) -> Vec<std::ffi::CString> {
    let services = host_services(conf);
    let myhostname_is_last = services
        .iter()
        .skip_while(|service| *service != "myhostname")
        .all(|service| service == "myhostname");
    services
        .iter()
        .filter(|service| *service != "myhostname" || myhostname_is_last)
        .filter_map(|service| std::ffi::CString::new(format!("libnss_{service}.so.2")).ok())
        .collect()
}

/// The services on the `hosts` line of an `nsswitch.conf`, without the actions
/// in brackets between them; those of glibc's default when there is no such line.
#[cfg(feature = "multi-process")]
fn host_services(conf: &str) -> Vec<String> {
    // As glibc reads it: the name ends at a space or a colon, the last line wins,
    // and a `#` further on starts no comment.
    let ends_name = |c: char| c.is_ascii_whitespace() || c == ':';
    let line = conf.lines().rev().find_map(|line| {
        let services = line.trim_start().strip_prefix("hosts")?;
        services
            .starts_with(ends_name)
            .then(|| services.trim_start_matches(ends_name))
    });
    let mut services = String::new();
    let mut in_action = false;
    for c in line.unwrap_or("files dns").chars() {
        match c {
            '[' => in_action = true,
            ']' => {
                in_action = false;
                services.push(' ');
            }
            c if !in_action => services.push(c),
            _ => {}
        }
    }
    services.split_whitespace().map(str::to_string).collect()
}

#[cfg(feature = "multi-process")]
static PROCESS_TITLE_REGION: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();

/// Record where this process's argv lives. Reads `/proc`, so it must run
/// before any filter or Landlock ruleset takes file opens away; after
/// lockdown it quietly captures nothing and [`set_process_title`] falls back
/// to renaming the comm only.
#[cfg(feature = "multi-process")]
pub fn capture_process_title_region() {
    if PROCESS_TITLE_REGION.get().is_some() {
        return;
    }
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return;
    };
    // Fields are positional after the parenthesized comm (which may contain
    // spaces): the slice after ')' starts at field 3, so arg_start/arg_end
    // (fields 48/49, proc(5)) sit at indices 45/46.
    let Some(close) = stat.rfind(')') else { return };
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    let (Some(start), Some(end)) = (
        fields.get(45).and_then(|s| s.parse::<usize>().ok()),
        fields.get(46).and_then(|s| s.parse::<usize>().ok()),
    ) else {
        return;
    };
    if start == 0 || end <= start {
        return;
    }
    let _ = PROCESS_TITLE_REGION.set((start, end));
}

/// Rename this process in `ps`/`pstree`: `comm` (at most 15 bytes, what
/// `pstree` prints by default) via `prctl(PR_SET_NAME)`, and the cmdline by
/// overwriting the captured argv area in place - plain memory writes, so it
/// works under every filter here (`PR_SET_NAME` is on each allowlist too).
/// Built for the fork-without-exec children, which otherwise show their
/// parent's cmdline.
#[cfg(feature = "multi-process")]
pub fn set_process_title(comm: &str, cmdline: &str) {
    let mut name = [0u8; 16];
    let n = comm.len().min(15);
    name[..n].copy_from_slice(&comm.as_bytes()[..n]);
    // SAFETY: PR_SET_NAME reads a NUL-terminated buffer of at most 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };

    let Some(&(start, end)) = PROCESS_TITLE_REGION.get() else {
        return;
    };
    let len = end - start;
    let bytes = cmdline.as_bytes();
    let n = bytes.len().min(len.saturating_sub(1));
    // SAFETY: arg_start..arg_end is this process's own writable argv memory
    // (initial stack); writing within it is the standard setproctitle move.
    // The remainder is zeroed so readers see exactly the new title.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), start as *mut u8, n);
        std::ptr::write_bytes((start + n) as *mut u8, 0, len - n);
    }
}

/// The write end of the pipe the PID-namespace anchor blocks on. Dropping it
/// (or exiting) is what releases the anchor: the read gets EOF and PID 1
/// exits, tearing the namespace down with the fork server.
#[cfg(feature = "multi-process")]
pub struct PidNamespaceAnchor {
    write_fd: libc::c_int,
}

#[cfg(feature = "multi-process")]
impl PidNamespaceAnchor {
    /// The pipe end a forked renderer must close: one byte written to it
    /// releases the anchor and kills every sibling.
    pub fn raw_fd(&self) -> libc::c_int {
        self.write_fd
    }
}

/// Close descriptors a forked child inherited but must not carry (the fork
/// server's broker link, the anchor pipe). `pipe2(O_CLOEXEC)` and friends only
/// cover `exec`; a fork keeps everything.
#[cfg(feature = "multi-process")]
pub fn close_inherited(fds: &[libc::c_int]) {
    for &fd in fds {
        // SAFETY: closing descriptors the caller named as its own.
        unsafe { libc::close(fd) };
    }
}

#[cfg(feature = "multi-process")]
impl Drop for PidNamespaceAnchor {
    fn drop(&mut self) {
        // SAFETY: closing a descriptor this struct exclusively owns.
        unsafe { libc::close(self.write_fd) };
    }
}

/// Park a child as PID 1 of the fork server's PID namespace, for as long as
/// the returned anchor lives. `parent_only` names the fork server's own
/// descriptors (its broker link) the anchor must not keep: it is forked
/// before the lockdown, and fork ignores `FD_CLOEXEC`.
#[cfg(feature = "multi-process")]
pub fn hold_pid_namespace_anchor(parent_only: &[libc::c_int]) -> std::io::Result<PidNamespaceAnchor> {
    let mut fds: [libc::c_int; 2] = [0; 2];
    // SAFETY: `fds` is a valid two-slot out-array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);

    match fork_process()? {
        Forked::Child => {
            // SAFETY: closing the inherited copy of the parent's end.
            unsafe { libc::close(write_fd) };
            close_inherited(parent_only);
            set_process_title("pidns-anchor", "gosub: pid-namespace anchor");
            // Confine quietly (no lockdown banner - this is plumbing, not a
            // component). PID 1 of the renderers' namespace with the fork
            // server's pre-lockdown fds: unconfined is not an option.
            if install(BASELINE.to_vec()).is_err() {
                exit_now(1);
            }
            loop {
                let mut byte = 0u8;
                // SAFETY: reading one byte into a valid buffer from an fd we own.
                let n = unsafe { libc::read(read_fd, std::ptr::addr_of_mut!(byte).cast(), 1) };
                let interrupted = n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
                if !interrupted {
                    break;
                }
            }
            exit_now(0);
        }
        Forked::Parent { pid: _ } => {
            // The anchor is reaped by namespace teardown, not by us: it outlives
            // every renderer and exits only as the fork server does.
            // SAFETY: closing the inherited copy of the child's end.
            unsafe { libc::close(read_fd) };
            Ok(PidNamespaceAnchor { write_fd })
        }
    }
}

/// Cap a renderer: pixels only - the baseline, no network, files, or exec.
#[cfg(feature = "multi-process")]
pub fn lock_down_renderer() {
    deny_debugger_attach();
    let mut allowed = BASELINE.to_vec();
    allowed.extend_from_slice(SCRIPT_EXTRA);
    enforce("renderer", install(allowed));
}

/// The image decoder's confinement: the renderer's pixels-only baseline -
/// it needs exactly as little - under its own banner name.
#[cfg(feature = "multi-process")]
pub fn lock_down_decoder() {
    deny_debugger_attach();
    enforce("decoder", install(BASELINE.to_vec()));
}

/// What a fontconfig-backed font stack does at match time, beyond opening the
/// font file: probes cache freshness (`access`, or `faccessat` on
/// architectures without it), lists font directories, follows their symlinks.
/// Empirically derived against Pango and Skia (a missing entry surfaces as
/// SIGSYS naming the syscall); expected to grow per libc like
/// [`NET_RUNTIME_EXTRA`].
#[cfg(feature = "multi-process")]
const FONT_READ_EXTRA: &[libc::c_long] = &[
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_access,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_getdents64,
    libc::SYS_readlinkat,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_readlink,
    // Skia's fontconfig wrapper resolves relative font paths against the
    // working directory. Reads a string the process already owns.
    libc::SYS_getcwd,
    // Skia probes the filesystem a font lives on before mapping it (fstatfs on
    // the open fd, statfs on the path). Filesystem metadata only.
    libc::SYS_fstatfs,
    libc::SYS_statfs,
    // Readahead hint on the font file before mapping it. Advisory only.
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_fadvise64,
    // The same call on aarch64 (asm-generic `__NR3264_fadvise64`, what glibc's
    // `posix_fadvise` issues there); `libc` exports no constant for it.
    #[cfg(target_arch = "aarch64")]
    223,
];

/// The filesystem half of an exec'd font-readable renderer's confinement:
/// Landlock scoping to `fs_allow` (pass [`font_filesystem_paths`], read-only,
/// plus the scratch, writable). Separate from the seccomp half because
/// Landlock restricts the calling thread only: it must be applied before the
/// font system, which may start a worker thread, while
/// [`lock_down_renderer_with_font_access`] follows with TSYNC over them all.
#[cfg(feature = "multi-process")]
pub fn scope_renderer_font_filesystem(fs_allow: &[(&std::path::Path, bool)]) {
    scope_font_filesystem("renderer+fonts", fs_allow);
}

/// Cap a renderer whose font system must read font files: the renderer
/// baseline plus the file-reading syscalls. Pair with
/// [`scope_renderer_font_filesystem`], applied first, which decides the paths.
#[cfg(feature = "multi-process")]
pub fn lock_down_renderer_with_font_access() {
    deny_debugger_attach();
    let mut allowed = BASELINE.to_vec();
    allowed.extend_from_slice(SCRIPT_EXTRA);
    allowed.extend_from_slice(FS_EXTRA);
    allowed.extend_from_slice(FONT_READ_EXTRA);
    enforce("renderer+fonts", install(allowed));
}

/// Scope a font role's filesystem to `fs_allow`. Landlock before seccomp, as
/// everywhere: its own syscalls and the O_PATH anchor opens must run
/// unfiltered. Fail-closed like the net role: this role parses page content
/// and its filter allows `openat`, so without Landlock nothing would bound
/// which files it reads - read-only opens over the whole filesystem are not
/// a confinement. A role granted nothing writable additionally gets its opens
/// made read-only at the syscall layer ([`install_read_only_opens`]).
#[cfg(feature = "multi-process")]
fn scope_font_filesystem(role: &str, fs_allow: &[(&std::path::Path, bool)]) {
    match landlock::restrict(fs_allow) {
        Ok(true) => eprintln!("[{role}] landlock active (filesystem scoped to font paths)"),
        Ok(false) => {
            eprintln!("[{role}] landlock unavailable on this kernel; refusing to run with an unscoped filesystem");
            exit_now(1);
        }
        Err(e) => {
            eprintln!("[{role}] landlock could not be applied ({e}); refusing to run with an unscoped filesystem");
            exit_now(1);
        }
    }
    let writes = fs_allow.iter().any(|(_, writable)| *writable);
    if !writes {
        enforce_read_only_opens(role);
    }
}

/// The test hook behind `crate::make_opens_read_only`.
#[cfg(feature = "multi-process")]
pub fn make_opens_read_only() {
    enforce_read_only_opens("probe");
}

/// [`install_read_only_opens`], failing closed like [`enforce`].
#[cfg(feature = "multi-process")]
fn enforce_read_only_opens(role: &str) {
    match install_read_only_opens() {
        Ok(()) => eprintln!("[{role}] opens read-only (write, create and truncate refused)"),
        Err(e) => {
            eprintln!("[{role}] FATAL: could not make opens read-only: {e}");
            std::process::exit(1);
        }
    }
}

/// The read-only paths a fontconfig-backed font stack needs on a typical Linux
/// system: the font directories, the fontconfig configuration, and its caches.
/// Only paths that exist are returned, like [`net_filesystem_paths`], and the
/// list is expected to grow per distribution the same way.
#[cfg(feature = "multi-process")]
pub fn font_filesystem_paths() -> Vec<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = [
        // Font files, as the major distributions arrange them.
        "/usr/share/fonts",
        "/usr/local/share/fonts",
        // fontconfig's configuration tree and system-wide cache.
        "/etc/fonts",
        "/usr/share/fontconfig",
        "/var/cache/fontconfig",
    ]
    .iter()
    .map(std::path::PathBuf::from)
    .collect();

    // Per-user fonts and the per-user fontconfig cache. `HOME` rather than a
    // full XDG resolution: this list only needs to cover what fontconfig will
    // actually probe, and missing entries surface as a Landlock denial naming
    // the path.
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        candidates.push(home.join(".fonts"));
        candidates.push(home.join(".local/share/fonts"));
        candidates.push(home.join(".cache/fontconfig"));
    }
    if let Some(xdg_cache) = std::env::var_os("XDG_CACHE_HOME").map(std::path::PathBuf::from) {
        candidates.push(xdg_cache.join("fontconfig"));
    }

    candidates.retain(|p| p.exists());
    candidates.dedup();
    candidates
}

/// Cap the vault (cookie store): the same bare baseline as a renderer - no
/// network, `openat`, `ioctl`, or exec. It only moves bytes on its inherited
/// IPC fd and touches its own memory.
#[cfg(feature = "multi-process")]
pub fn lock_down_vault() {
    deny_debugger_attach();
    enforce("vault", install(BASELINE.to_vec()));
}

/// The filesystem half of the net component's confinement: Landlock scoping to
/// `fs_allow` (pass [`net_filesystem_paths`], read-only), and opens made
/// read-only at the syscall layer. Separate from the seccomp half
/// ([`lock_down_net`]) because Landlock binds the calling thread and the threads
/// created after it, never the ones that already exist: call it while the
/// process is still one thread, before the async runtime starts its workers -
/// those are where every request, and so every hostile response, is handled.
///
/// TLS needs the system root certificates and DNS the resolver config; denying
/// `openat` outright killed the process on its first HTTPS request. So `openat`
/// is allowed and Landlock decides which paths it may reach: seccomp bounds the
/// operation, Landlock bounds the target. Fail-closed: this role has `openat`
/// and the network, and without Landlock nothing bounds what it could read and
/// send. The engine then falls back to in-process networking, and says so. An
/// empty list is a ruleset that grants nothing, not the absence of one.
#[cfg(feature = "multi-process")]
pub fn scope_net_filesystem(fs_allow: &[(&std::path::Path, bool)]) {
    match landlock::restrict(fs_allow) {
        Ok(true) => eprintln!("[net] landlock active (filesystem scoped to resolver and CA paths)"),
        Ok(false) => {
            eprintln!("[net] landlock unavailable on this kernel; refusing to run with an unscoped filesystem");
            exit_now(1);
        }
        Err(e) => {
            eprintln!("[net] landlock could not be applied ({e}); refusing to run with an unscoped filesystem");
            exit_now(1);
        }
    }
    if !fs_allow.iter().any(|(_, writable)| *writable) {
        enforce_read_only_opens("net");
    }
}

/// Cap the net component: the baseline plus the socket family, over every
/// thread. Pair with [`scope_net_filesystem`], applied first, which decides the
/// paths `openat` reaches.
#[cfg(feature = "multi-process")]
pub fn lock_down_net() {
    deny_debugger_attach();

    let allowed: Vec<libc::c_long> = BASELINE
        .iter()
        .chain(NET_EXTRA)
        .chain(NET_RUNTIME_EXTRA)
        .chain(NET_REFUSED)
        .chain(FS_EXTRA)
        .copied()
        .collect();
    // Socket-mode fcntls permitted: the runtime toggles O_NONBLOCK per socket.
    enforce("net", install_socket_family_filter());
    enforce("net", install_net_ioctl_filter());
    enforce("net", install_access_refusal());
    // `clone3` → ENOSYS so thread creation reaches the kernel as `clone`,
    // where its flags can be checked (glibc and musl both fall back).
    enforce("net", install_clone3_enosys());
    enforce("net", install_with(allowed, false, false, true, true));
}

/// Before the net allowlist: `ioctl` for anything but the socket requests the
/// stack makes fails with `ENOTTY`, as on a descriptor that does not know the
/// request. Measured across the network scenarios, glibc's resolver issues
/// `FIONREAD` and nothing else issues any; `FIONBIO` and `FIOCLEX` are what std
/// uses for non-blocking mode and close-on-exec. What this keeps out is every
/// terminal request but those three numbers - `TIOCSTI` queueing input into a
/// shell above all - and every device one. `FIONREAD` is also the terminal's
/// `TIOCINQ`, which only reports how many bytes are waiting. An errno rather
/// than a trap, so a library asking whether a descriptor is a terminal hears
/// "no".
#[cfg(feature = "multi-process")]
fn install_net_ioctl_filter() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{
        apply_filter_all_threads, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
        SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    let request_ne =
        |request: libc::c_ulong| SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, request as u64);
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    // Conditions within a rule AND together: matched = none of the allowed requests.
    rules.insert(
        libc::SYS_ioctl as i64,
        vec![SeccompRule::new(vec![
            request_ne(libc::FIONREAD as libc::c_ulong)?,
            request_ne(libc::FIONBIO as libc::c_ulong)?,
            request_ne(libc::FIOCLEX as libc::c_ulong)?,
        ])?],
    );
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,                      // an allowed request: on to the main filter
        SeccompAction::Errno(libc::ENOTTY as u32), // anything else
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// Before the net allowlist: `socket()` for any family but `AF_INET`/`AF_INET6`
/// fails with `EAFNOSUPPORT`, and `socketpair()` for anything but `AF_UNIX`.
/// This process keeps the host network namespace, where `AF_UNIX` (abstract
/// names, D-Bus, agents) and `AF_NETLINK` are reachable and out of scope. An
/// errno rather than a trap because glibc's resolver probes nscd's socket.
#[cfg(feature = "multi-process")]
fn install_socket_family_filter() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{
        apply_filter_all_threads, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
        SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    let family_ne =
        |family: libc::c_int| SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, family as u64);
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    // Conditions within a rule AND together: matched = neither internet family.
    rules.insert(
        libc::SYS_socket as i64,
        vec![SeccompRule::new(vec![
            family_ne(libc::AF_INET)?,
            family_ne(libc::AF_INET6)?,
        ])?],
    );
    rules.insert(
        libc::SYS_socketpair as i64,
        vec![SeccompRule::new(vec![family_ne(libc::AF_UNIX)?])?],
    );
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow, // mismatch: defer to the main filter
        SeccompAction::Errno(libc::EAFNOSUPPORT as u32),
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// Before the net allowlist: `access` and its `at` forms fail with `EACCES`, for
/// every path. An errno rather than a trap because `nss-myhostname`, which gets no
/// netlink socket here, asks for `/proc/net/if_inet6` and goes on without it.
#[cfg(feature = "multi-process")]
fn install_access_refusal() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{apply_filter_all_threads, BpfProgram, SeccompAction, SeccompFilter, SeccompRule};
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    let rules: BTreeMap<i64, Vec<SeccompRule>> = NET_REFUSED.iter().map(|&nr| (nr as i64, Vec::new())).collect();
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow, // mismatch: defer to the main filter
        SeccompAction::Errno(libc::EACCES as u32),
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// The read-only paths a network stack needs on a typical Linux system:
/// resolver configuration and the system trust store. Only existing paths are
/// returned (Landlock rules name real objects; distributions differ). A
/// missing entry surfaces as SIGSYS on `openat` or a failing TLS handshake;
/// expected to grow per distribution.
#[cfg(feature = "multi-process")]
pub fn net_filesystem_paths() -> Vec<std::path::PathBuf> {
    net_filesystem_paths_in(std::path::Path::new("/"))
}

/// [`net_filesystem_paths`] for a system rooted at `root`.
#[cfg(feature = "multi-process")]
fn net_filesystem_paths_in(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    const CANDIDATES: &[&str] = &[
        // Resolver configuration.
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/gai.conf",
        "/etc/host.conf",
        "/etc/services",
        // System trust stores, as the major distributions arrange them.
        "/etc/ssl/certs",
        "/etc/ssl/cert.pem",
        "/etc/ssl/openssl.cnf",
        "/etc/pki",
        "/etc/ca-certificates",
        "/usr/share/ca-certificates",
        "/usr/local/share/ca-certificates",
        "/etc/ssl/certs/ca-certificates.crt",
    ];

    CANDIDATES
        .iter()
        .map(|path| root.join(path.trim_start_matches('/')))
        .chain([nsswitch_conf(root)])
        .filter(|p| p.exists())
        .collect()
}

/// The syscalls a filesystem-capable service needs beyond the baseline to open
/// a file. Renderers deny these outright; font/storage services need them.
#[cfg(feature = "multi-process")]
const FS_EXTRA: &[libc::c_long] = &[
    libc::SYS_openat,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_open,
    // Path stat for the roles that read files: the resolver checks
    // `/etc/resolv.conf` for changes and fontconfig validates its caches
    // this way. Landlock bounds what they may *open*; metadata of any path
    // stays readable, which is these roles' design (see `audit`).
    libc::SYS_newfstatat,
    libc::SYS_statx,
];

/// What a service that *writes* needs on top: replacing a file atomically, and
/// making the new file and its directory entry durable before saying so.
/// Landlock still decides where; with a read-only grant these fail with EACCES.
#[cfg(feature = "multi-process")]
const FS_WRITE_EXTRA: &[libc::c_long] = &[
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_rename,
];

/// Landlock: path-based filesystem access control (which seccomp cannot do).
#[cfg(feature = "multi-process")]
mod landlock {
    use std::os::fd::RawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    // Access-right bits (ABI v1 unless noted). From the Landlock uapi.
    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    const REMOVE_DIR: u64 = 1 << 4;
    const REMOVE_FILE: u64 = 1 << 5;
    const MAKE_CHAR: u64 = 1 << 6;
    const MAKE_DIR: u64 = 1 << 7;
    const MAKE_REG: u64 = 1 << 8;
    const MAKE_SOCK: u64 = 1 << 9;
    const MAKE_FIFO: u64 = 1 << 10;
    const MAKE_BLOCK: u64 = 1 << 11;
    const MAKE_SYM: u64 = 1 << 12;
    const REFER: u64 = 1 << 13; // ABI v2
    const TRUNCATE: u64 = 1 << 14; // ABI v3

    const CREATE_RULESET_VERSION: u32 = 1 << 0;
    const RULE_PATH_BENEATH: libc::c_int = 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: RawFd,
    }

    /// The supported ABI version, or `-1`/`0` when Landlock is unavailable.
    fn abi() -> i32 {
        // SAFETY: create_ruleset(NULL, 0, VERSION) is the documented probe; it
        // returns the ABI version and creates nothing.
        unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            ) as i32
        }
    }

    /// Whether Landlock is usable on this kernel.
    pub fn available() -> bool {
        abi() >= 1
    }

    /// Every fs right this ABI knows - the set the ruleset *handles* (anything
    /// handled but not granted by a rule is denied). Masked to the ABI so an
    /// unsupported bit does not make `create_ruleset` fail.
    fn handled(abi: i32) -> u64 {
        let mut h = EXECUTE
            | WRITE_FILE
            | READ_FILE
            | READ_DIR
            | REMOVE_DIR
            | REMOVE_FILE
            | MAKE_CHAR
            | MAKE_DIR
            | MAKE_REG
            | MAKE_SOCK
            | MAKE_FIFO
            | MAKE_BLOCK
            | MAKE_SYM;
        if abi >= 2 {
            h |= REFER;
        }
        if abi >= 3 {
            h |= TRUNCATE;
        }
        h
    }

    /// Rights to grant one *service* path. Directory-only rights (`READ_DIR`,
    /// `MAKE_REG`, `REMOVE_FILE`) must not be set on a *file* path or `add_rule`
    /// rejects the ruleset with `EINVAL` - so the grant depends on `is_dir`.
    /// `TRUNCATE` (ABI v3) is included unconditionally; [`apply`] masks it off on
    /// older kernels.
    fn grant(is_dir: bool, writable: bool) -> u64 {
        let mut a = READ_FILE;
        if is_dir {
            a |= READ_DIR;
        }
        if writable {
            a |= WRITE_FILE | TRUNCATE;
            if is_dir {
                // Create and remove entries under the directory.
                a |= MAKE_REG | REMOVE_FILE;
            }
        }
        a
    }

    /// Directory-only rights - invalid on a *file* path, so [`apply`] strips them
    /// there rather than let one file rule `EINVAL` the whole ruleset.
    const DIR_ONLY: u64 = READ_DIR
        | MAKE_REG
        | MAKE_DIR
        | REMOVE_FILE
        | REMOVE_DIR
        | MAKE_CHAR
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM;

    /// Create a ruleset handling all fs access, add each `(path, rights)` rule
    /// (rights masked to this ABI, and to what the path - file vs directory -
    /// can carry), then enforce it on the calling thread and everything it later
    /// spawns. `Ok(true)` = applied, `Ok(false)` = Landlock unavailable (caller
    /// degrades), `Err` = a real failure.
    fn apply(rules: &[(&Path, u64)]) -> std::io::Result<bool> {
        let abi = abi();
        if abi < 1 {
            return Ok(false);
        }
        let attr = RulesetAttr {
            handled_access_fs: handled(abi),
        };
        // SAFETY: valid attr pointer with its size; flags 0.
        let rs = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if rs < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rs = rs as RawFd;

        for (path, rights) in rules {
            let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
            // SAFETY: NUL-terminated path; O_PATH just anchors the rule.
            let pfd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if pfd < 0 {
                let e = std::io::Error::last_os_error();
                unsafe { libc::close(rs) };
                return Err(e);
            }
            // Decide dir-ness from the *opened inode* (`fstat` on the `O_PATH`
            // fd), not a second by-name `is_dir()` lookup: a path swapped
            // (file↔dir↔symlink) between the `open` above and the check would
            // otherwise mask `DIR_ONLY` against a different inode than the rule is
            // anchored to. `fstat` on the O_PATH fd is TOCTOU-free. Falls back to
            // "not a dir" (strips `DIR_ONLY`) on any stat error, as before.
            let mut allowed = *rights & handled(abi);
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let is_dir = unsafe { libc::fstat(pfd, &mut st) } == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            if !is_dir {
                allowed &= !DIR_ONLY;
            }
            let rule = PathBeneathAttr {
                allowed_access: allowed,
                parent_fd: pfd,
            };
            // SAFETY: valid ruleset fd, rule pointer, and rule type.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    rs,
                    RULE_PATH_BENEATH,
                    &rule as *const PathBeneathAttr,
                    0u32,
                )
            };
            unsafe { libc::close(pfd) };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                unsafe { libc::close(rs) };
                return Err(e);
            }
        }

        // restrict_self requires NO_NEW_PRIVS (the seccomp install would set it
        // too, but that runs later - and the broker never installs seccomp).
        // SAFETY: a one-way prctl switch.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(rs) };
            return Err(e);
        }
        // SAFETY: valid ruleset fd; flags 0.
        let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rs, 0u32) };
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(rs) };
        if rc < 0 {
            return Err(e);
        }
        Ok(true)
    }

    /// Restrict this thread's filesystem access to exactly `rules`
    /// `(path, writable)` - the *service* confinement (read, plus write on a
    /// `writable` path).
    pub fn restrict(rules: &[(&Path, bool)]) -> std::io::Result<bool> {
        let mapped: Vec<(&Path, u64)> = rules.iter().map(|(p, w)| (*p, grant(p.is_dir(), *w))).collect();
        apply(&mapped)
    }

    /// The *broker* confinement - a loose sandbox for the engine process.
    ///
    /// Writes reach only the temp dir, `/dev/null` and the cgroup subtree. No
    /// engine code calls [`super::lock_down_broker`] yet; whoever wires it in
    /// must add the paths the broker still writes after lockdown (the profile
    /// directory, anything else it persists), or those writes fail with EACCES.
    pub fn restrict_broker(temp: &Path, cgroup: Option<&Path>, writable: &[&Path]) -> std::io::Result<bool> {
        // Read + traverse + execute everything, so the loader can `execve` the
        // child binary and mmap its shared libraries PROT_EXEC wherever they are.
        let root = READ_FILE | READ_DIR | EXECUTE;
        // Full write beneath the temp dir: create/remove the storage dir and the
        // font file, and write/truncate them.
        let temp_rw = READ_FILE | READ_DIR | WRITE_FILE | TRUNCATE | MAKE_REG | MAKE_DIR | REMOVE_FILE | REMOVE_DIR;
        // A child spawned with `Stdio::null()` gets `/dev/null` opened
        // read-write by the broker.
        let dev_null = READ_FILE | WRITE_FILE;
        let mut rules: Vec<(&Path, u64)> = vec![
            (Path::new("/"), root),
            (temp, temp_rw),
            (Path::new("/dev/null"), dev_null),
        ];
        // When cgroup memory bounding is active, the broker must keep writing
        // under its `workers` subtree to place each child: make per-child cgroup
        // dirs and write their `memory.*` / `cgroup.procs` interface files. No
        // `MAKE_REG` - the kernel materialises those files when the dir is made.
        if let Some(cg) = cgroup {
            let cg_rw = READ_FILE | READ_DIR | WRITE_FILE | MAKE_DIR | REMOVE_DIR;
            rules.push((cg, cg_rw));
        }
        // What the embedder writes: its profile directory (cookie store,
        // localStorage files, places), downloads, logs - its to name.
        for dir in writable {
            rules.push((dir, temp_rw));
        }
        apply(&rules)
    }
}

/// Whether Landlock is usable on this host (for probes and diagnostics).
#[cfg(feature = "multi-process")]
pub fn landlock_available() -> bool {
    landlock::available()
}

/// cgroup v2 per-child memory bounding - the physical-memory limit
/// `RLIMIT_AS`/`RLIMIT_DATA` cannot give.
#[cfg(feature = "multi-process")]
mod cgroup {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    /// The `…/workers` cgroup per-child limits live under, set once by
    /// [`prepare`]. `Some(None)` ⇒ tried and unavailable; unset ⇒ never prepared.
    /// Either way [`place_child`] degrades to a no-op.
    static WORKERS: OnceLock<Option<PathBuf>> = OnceLock::new();

    /// The reference ceiling: a role's `memory.high` is its data limit, no
    /// lower than an eighth of this, and `memory.max` adds 25% headroom.
    const HIGH_BYTES: u64 = 1024 * 1024 * 1024;

    /// This process's cgroup-v2 directory, from the sole `0::<path>` line of
    /// `/proc/self/cgroup`. `None` if the host is cgroup v1 / hybrid.
    fn my_dir() -> Option<PathBuf> {
        let content = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let rel = content.lines().find_map(|l| l.strip_prefix("0::"))?;
        Some(Path::new("/sys/fs/cgroup").join(rel.trim().trim_start_matches('/')))
    }

    fn write_file(path: &Path, val: &str) -> std::io::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .write_all(val.as_bytes())
    }

    /// Best-effort leader-pattern setup, run on the broker's main thread before
    /// its Landlock/seccomp go on. Returns the `workers` dir if the memory
    /// controller could be delegated to our own subtree, else `None`. Also
    /// records the result for [`place_child`].
    pub fn prepare() -> Option<PathBuf> {
        let workers = try_prepare();
        let _ = WORKERS.set(workers.clone());
        workers
    }

    fn try_prepare() -> Option<PathBuf> {
        let base = my_dir()?;
        // The memory controller must have been delegated down to our leaf.
        let controllers = std::fs::read_to_string(base.join("cgroup.controllers")).ok()?;
        if !controllers.split_whitespace().any(|c| c == "memory") {
            return None;
        }
        // Unique per broker pid, so parallel binaries in a shared scope don't
        // collide on the same directory names.
        let pid = std::process::id();
        let leader = base.join(format!("gosub.{pid}.leader"));
        let workers = base.join(format!("gosub.{pid}.workers"));
        let _ = std::fs::create_dir(&leader);
        let _ = std::fs::create_dir(&workers);
        // Move the whole thread group into the leader leaf, emptying our own
        // cgroup so it may delegate controllers.
        if write_file(&leader.join("cgroup.procs"), &pid.to_string()).is_err() {
            undo(&base, &leader, &workers, pid);
            return None;
        }
        // Delegate memory down to `workers`. The first write fails `EBUSY` if our
        // leaf still has other processes (a shared scope) - the fallback trigger.
        if write_file(&base.join("cgroup.subtree_control"), "+memory").is_err()
            || write_file(&workers.join("cgroup.subtree_control"), "+memory").is_err()
        {
            undo(&base, &leader, &workers, pid);
            return None;
        }
        // The task bound (`pids.max`) needs the pids controller delegated the same
        // way. Best-effort: memory is what the confinement stands on, and a scope
        // without `pids` still gets it; `place_child` says so when a bound is lost.
        if controllers.split_whitespace().any(|c| c == "pids") {
            let _ = write_file(&base.join("cgroup.subtree_control"), "+pids")
                .and_then(|()| write_file(&workers.join("cgroup.subtree_control"), "+pids"));
        }
        Some(workers)
    }

    /// Move back to our original cgroup and remove the (empty) leaves, so a
    /// fallback leaves no trace in a shared scope.
    fn undo(base: &Path, leader: &Path, workers: &Path, pid: u32) {
        let _ = write_file(&base.join("cgroup.procs"), &pid.to_string());
        let _ = std::fs::remove_dir(workers);
        let _ = std::fs::remove_dir(leader);
    }

    /// Tear the subtree down at broker shutdown, symmetric to [`prepare`]. Called
    /// once the broker has reaped every child, so the per-child cgroups are empty
    /// and removable.
    pub fn cleanup() {
        let Some(Some(workers)) = WORKERS.get() else { return };
        // Per-child leaves (and any self-test `probe` leaf) - Landlock-permitted.
        let mut removed = 0usize;
        if let Ok(entries) = std::fs::read_dir(workers) {
            for entry in entries.flatten() {
                if std::fs::remove_dir(entry.path()).is_ok() {
                    removed += 1;
                }
            }
        }
        if std::env::var_os("GOSUB_DEBUG_CGROUP").is_some() {
            eprintln!("[broker] cgroup: cleanup removed {removed} per-child leaf cgroup(s)");
        }
        // Best-effort full teardown; the parent-cgroup steps no-op under Landlock.
        if let Some(base) = workers.parent() {
            let pid = std::process::id();
            let leader = base.join(format!("gosub.{pid}.leader"));
            let _ = write_file(&base.join("cgroup.procs"), &pid.to_string());
            let _ = std::fs::remove_dir(workers);
            let _ = std::fs::remove_dir(&leader);
        }
    }

    /// Place a freshly-spawned child into its own memory-limited cgroup. A no-op
    /// where the subtree was never set up, and only logged (never fatal) on error
    /// - the child still runs, just rlimit-bounded, exactly as before cgroups.
    pub fn place_child(pid: u32, data_limit: u64, max_tasks: u32) {
        let Some(Some(workers)) = WORKERS.get() else { return };
        let dir = workers.join(format!("c-{pid}"));
        // The role's committed-memory limit, with the same headroom the
        // defaults carry, so a small service is not given a renderer's ceiling.
        let high = data_limit.max(HIGH_BYTES / 8);
        let max = high + high / 4;
        if let Err(e) = (|| -> std::io::Result<()> {
            let _ = std::fs::create_dir(&dir);
            write_file(&dir.join("memory.max"), &max.to_string())?;
            // Graceful reclaim before the hard cap; best-effort (old kernels).
            let _ = write_file(&dir.join("memory.high"), &high.to_string());
            // Processes and threads together: the fork-bomb bound. Zero is "no
            // bound" (see `ContainerProfile::max_tasks`): `pids.max = 0` would
            // refuse the child even its own threads.
            if max_tasks > 0 {
                if let Err(e) = write_file(&dir.join("pids.max"), &max_tasks.to_string()) {
                    eprintln!("[broker] cgroup: no task bound for child {pid} (pids controller not delegated: {e})");
                }
            }
            // Writing the pid moves the child out of the inherited leader cgroup
            // into its own bounded one.
            write_file(&dir.join("cgroup.procs"), &pid.to_string())
        })() {
            eprintln!("[broker] cgroup: could not confine child {pid} ({e}); it runs rlimit-bounded only");
        } else if std::env::var_os("GOSUB_DEBUG_CGROUP").is_some() {
            eprintln!(
                "[broker] cgroup: child {pid} confined to {} (memory.max={max}, pids.max={max_tasks})",
                dir.display()
            );
        }
    }

    /// Test hook: set up the subtree (best-effort) and place *this* process in a
    /// child cgroup limited to `limit`, returning the value read back from
    /// `memory.max` - or `None` if cgroup v2 memory delegation is unavailable, so
    /// the probe skips cleanly like the Landlock one.
    pub fn confine_self(limit: u64) -> Option<std::io::Result<u64>> {
        let workers = prepare()?;
        Some((|| {
            let dir = workers.join("probe");
            let _ = std::fs::create_dir(&dir);
            write_file(&dir.join("memory.max"), &limit.to_string())?;
            write_file(&dir.join("cgroup.procs"), &std::process::id().to_string())?;
            std::fs::read_to_string(dir.join("memory.max"))?
                .trim()
                .parse::<u64>()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })())
    }
}

/// Place a just-spawned child into its own cgroup memory limit (best-effort; see
/// [`cgroup`]). The Linux half of the parent-side [`crate::confine_spawned_child`]
/// seam - the analogue of the Windows job-object memory cap.
#[cfg(feature = "multi-process")]
pub fn confine_spawned_child(pid: u32, data_limit: u64, max_tasks: u32) -> std::io::Result<()> {
    cgroup::place_child(pid, data_limit, max_tasks);
    Ok(())
}

/// Tear down the broker's cgroup subtree at shutdown (best-effort), symmetric to
/// the per-child placement in [`confine_spawned_child`]. Call once every child
/// has been reaped. See [`cgroup::cleanup`].
#[cfg(feature = "multi-process")]
pub fn cleanup_spawned_cgroups() {
    cgroup::cleanup();
}

/// Test hook for the `cgroup-memory-limit` probe: bound this process's memory via
/// cgroup v2 and read the ceiling back, or `None` where delegation is
/// unavailable. See [`cgroup::confine_self`].
#[cfg(feature = "multi-process")]
pub fn cgroup_confine_self(limit: u64) -> Option<std::io::Result<u64>> {
    cgroup::confine_self(limit)
}

/// Syscalls denied to the broker (engine). The broker execs helpers, spawns
/// threads, and opens files and sockets, so an allowlist does not fit
/// (Chromium's browser process is likewise not seccomp-allowlisted); instead
/// it is denied the post-compromise escalation primitives it never needs -
/// see the per-group comments below.
#[cfg(feature = "multi-process")]
const BROKER_DENY: &[libc::c_long] = &[
    // Attach to / read / write another process - injection and secret theft.
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    // Copy a descriptor out of another process, or act on its memory.
    libc::SYS_pidfd_getfd,
    libc::SYS_process_madvise,
    // Load kernel code - the shortest path from a broker compromise to ring 0.
    libc::SYS_kexec_load,
    libc::SYS_kexec_file_load,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_bpf,
    // Classic LPE / exploit-primitive surfaces.
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    // io_uring: a second syscall surface that bypasses per-syscall filtering
    // of the operations it queues, and a steady source of kernel bugs.
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_keyctl,
    // Not `kcmp`: Mesa compares DRM descriptors with it when an embedder
    // composites on GL (`os_same_file_description`), and under `Trap` that
    // kills a GTK/EGL broker at its first frame. It only answers "same kernel
    // object?" for processes the caller could ptrace anyway, and ptrace is
    // denied above; Docker's default profile allows it for the same reason.
    // Namespace / mount escapes (the broker uses `unshare`, never these).
    libc::SYS_setns,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_reboot,
    // The newer *fd-based* mount API (Linux 5.1+) - the same capability as
    // `mount`/`pivot_root` reached a different way, so denying only the classic
    // calls would leave the escape open via `fsopen`+`fsconfig`+`fsmount`+
    // `move_mount` (or `open_tree` for a detached mount, `mount_setattr` to
    // remount). Denied together so the mount surface is closed as a whole.
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_move_mount,
    libc::SYS_open_tree,
    libc::SYS_fspick,
    libc::SYS_mount_setattr,
    // Open a file straight from a handle, bypassing the path-based access checks
    // (and the broker's Landlock, which sees paths, not handles). No child needs
    // it; the broker never does.
    libc::SYS_open_by_handle_at,
];

/// Confine the broker (engine) process. Two best-effort layers, applied on
/// the main thread before it spawns anything so every thread and child
/// inherits both: Landlock (read/execute anywhere, write only beneath the
/// temp dir - see [`landlock::restrict_broker`]) and a deny-list seccomp
/// filter (allow by default, `Trap` the [`BROKER_DENY`] escalation syscalls).
#[cfg(feature = "multi-process")]
pub fn lock_down_broker(writable: &[&std::path::Path]) {
    // cgroup memory bounding first (best-effort): it moves the broker into a
    // leader cgroup and writes to `/sys/fs/cgroup`, so it must run *before*
    // Landlock/seccomp go on. The `workers` path it returns, if any, is handed to
    // Landlock so the later per-child placement writes stay allowed.
    let workers = cgroup::prepare();
    match &workers {
        Some(w) => {
            eprintln!(
                "[broker] cgroup memory limits active (children capped under {})",
                w.display()
            )
        }
        None => {
            eprintln!("[broker] cgroup v2 memory delegation unavailable; children fall back to rlimits")
        }
    }

    let temp = std::env::temp_dir();
    // A path that does not exist cannot be anchored in the ruleset, and one
    // that cannot would otherwise fail the ruleset whole, leaving the
    // filesystem unconfined for the sake of a downloads directory made
    // later. Such a path is named and left out; the embedder creates what
    // it writes to before it locks down.
    let (writable, missing): (Vec<&std::path::Path>, Vec<&std::path::Path>) =
        writable.iter().copied().partition(|p| p.is_dir());
    for path in &missing {
        eprintln!(
            "[broker] writable path {} does not exist and is not granted; create it before lock_down_broker",
            path.display()
        );
    }
    match landlock::restrict_broker(&temp, workers.as_deref(), &writable) {
        Ok(true) => {
            let named: Vec<String> = writable.iter().map(|p| p.display().to_string()).collect();
            eprintln!(
                "[broker] landlock active (writes confined to {}{}{})",
                temp.display(),
                if named.is_empty() { "" } else { ", " },
                named.join(", ")
            )
        }
        Ok(false) => {
            eprintln!("[broker] landlock unavailable on this kernel; broker filesystem unconfined")
        }
        Err(e) => {
            eprintln!("[broker] landlock could not be applied ({e}); broker filesystem unconfined")
        }
    }

    // Seccomp after Landlock: the deny-list is default-allow, so it never
    // blocks Landlock's own setup syscalls; same order as the services.
    match install_broker_seccomp() {
        Ok(()) => eprintln!("[broker] seccomp deny-list active (escalation syscalls denied, SIGSYS + report)"),
        Err(e) => eprintln!("[broker] seccomp deny-list could not be applied ({e}); broker syscall surface unconfined"),
    }
}

/// Install the broker's deny-list seccomp filter: allow by default, `Trap`
/// (→ SIGSYS, named by [`install_sigsys_reporter`], then re-raised) on any
/// [`BROKER_DENY`] syscall. The inverse polarity of [`install_with`]'s
/// allowlist - default action `Allow`, matched action `Trap` - so listing a
/// syscall *denies* it and everything unlisted passes.
#[cfg(feature = "multi-process")]
fn install_broker_seccomp() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{apply_filter_all_threads, BpfProgram, SeccompAction, SeccompFilter, SeccompRule};
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    // Each denied syscall matches unconditionally (an empty rule vec); every
    // other syscall falls through to the default `Allow`.
    let rules: BTreeMap<i64, Vec<SeccompRule>> = BROKER_DENY.iter().map(|&nr| (nr as i64, Vec::new())).collect();

    // Name a denied syscall on stderr before it kills us, exactly as the
    // allowlist path does - "broker tried ptrace (#101), killed" rather than a
    // bare SIGSYS. Its own syscalls are all on the default-allow side here.
    install_sigsys_reporter();
    // …and the crash reporter: on SIGSEGV/ABRT/BUS/ILL/FPE, self-capture a
    // scrubbed, core-less crash report (see `install_crash_reporter`).
    install_crash_reporter();

    // A deny-list names syscall numbers, and on x86_64 every one has a twin
    // with the x32 bit set that the filter sees under the same architecture.
    #[cfg(target_arch = "x86_64")]
    install_x32_refusal()?;

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow, // default & argument-mismatch: allow (the broker needs breadth)
        SeccompAction::Trap,  // matched (a BROKER_DENY syscall): SIGSYS → report → re-raise
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    // `apply_filter_all` (TSYNC) rather than per-thread: a role's library may
    // have created a thread before its lockdown (measured: Pango's GLib
    // worker), and a filter that missed it would leave one unconfined thread.
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// Refuse every x32 syscall: a stacked pre-filter that traps a number with
/// `__X32_SYSCALL_BIT` set and defers everything else to the main filter. On a
/// kernel built with `CONFIG_X86_X32_ABI`, `ptrace | 0x4000_0000` reaches the
/// same kernel code as `ptrace`, but the filter sees `AUDIT_ARCH_X86_64` and a
/// number no deny-list names, so the broker's `Allow` default would let it
/// through. An allowlist is safe without this (an x32 number is on no list);
/// a deny-list is not. Nothing the broker runs uses the x32 ABI. Hand-written
/// BPF because seccompiler's rules match a number exactly, not a range.
#[cfg(all(feature = "multi-process", target_arch = "x86_64"))]
fn install_x32_refusal() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{apply_filter_all_threads, sock_filter};
    // <linux/bpf_common.h>, <linux/seccomp.h>, <linux/audit.h>. BPF_LD and
    // BPF_W are 0, so a word load from the data is BPF_ABS alone.
    const LD_W_ABS: u16 = 0x20;
    const JMP_JEQ_K: u16 = 0x05 | 0x10;
    const JMP_JGE_K: u16 = 0x05 | 0x30;
    const RET_K: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
    const AUDIT_ARCH_X86_64: u32 = 62 | 0x8000_0000 | 0x4000_0000;
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;
    // struct seccomp_data: int nr; __u32 arch; ...
    const OFFSET_NR: u32 = 0;
    const OFFSET_ARCH: u32 = 4;
    let insn = |code, jt, jf, k| sock_filter { code, jt, jf, k };
    let program = vec![
        insn(LD_W_ABS, 0, 0, OFFSET_ARCH),
        // Another architecture is the main filter's to refuse.
        insn(JMP_JEQ_K, 0, 2, AUDIT_ARCH_X86_64),
        insn(LD_W_ABS, 0, 0, OFFSET_NR),
        insn(JMP_JGE_K, 1, 0, X32_SYSCALL_BIT),
        insn(RET_K, 0, 0, SECCOMP_RET_ALLOW),
        insn(RET_K, 0, 0, SECCOMP_RET_TRAP),
    ];
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// What a device-backed service (audio, GPU) needs: open a device node and
/// talk to it via `ioctl`. `ioctl` is a large, driver-defined surface seccomp
/// constrains poorly (request codes and pointer args are opaque to the
/// filter); the confinement is the process boundary plus the rest of the
/// baseline.
#[cfg(feature = "multi-process")]
const DEVICE_EXTRA: &[libc::c_long] = &[
    libc::SYS_openat,
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    libc::SYS_open,
    libc::SYS_ioctl,
];

/// Cap an engine-spawned service - a role that needs a privilege renderers do
/// not, so it lives outside the zygote and carries its own, wider filter. The
/// caps select the superset: `filesystem` adds `openat`, `device` adds
/// `openat` + `ioctl`. Everything else is the same default-deny baseline, so a
/// storage service still cannot open a socket and an audio service still cannot
/// spawn a program.
#[cfg(feature = "multi-process")]
pub fn lock_down_service(name: &str, filesystem: bool, device: bool, fs_allow: &[(&std::path::Path, bool)]) {
    deny_debugger_attach();

    // Landlock first (see the module doc): it runs before the seccomp filter so
    // its own syscalls and the O_PATH opens are unfiltered, and it confines
    // *which* paths the coming `openat` may reach. Required where the role can
    // write; a read-only filesystem role without it is made read-only at the
    // syscall layer instead (below).
    if (filesystem || device) && fs_allow.is_empty() {
        // `openat` (and renames) with no path to scope them to is a filesystem
        // grant with no bound at all.
        eprintln!("[{name}] filesystem access requested with no paths to scope it to; refusing to run");
        exit_now(1);
    }
    // A role that may *write* somewhere must not run unscoped: without
    // Landlock it could write anywhere `openat` reaches. A device role opens
    // its device read-write, so it can have no read-only fallback either.
    let writes = fs_allow.iter().any(|(_, writable)| *writable);
    let needs_landlock = writes || device;
    if !fs_allow.is_empty() {
        match landlock::restrict(fs_allow) {
            Ok(true) => eprintln!("[{name}] landlock active (filesystem scoped to its own paths)"),
            Ok(false) if needs_landlock => {
                eprintln!("[{name}] landlock unavailable on this kernel; refusing to run with write access unscoped");
                exit_now(1);
            }
            Err(e) if needs_landlock => {
                eprintln!("[{name}] landlock could not be applied ({e}); refusing to run with write access unscoped");
                exit_now(1);
            }
            Ok(false) => {
                eprintln!("[{name}] landlock unavailable on this kernel; seccomp + path scoping only")
            }
            Err(e) => eprintln!("[{name}] landlock could not be applied ({e}); seccomp + path scoping only"),
        }
    }

    // A read-only filesystem service is read-only at the syscall layer too, so
    // a kernel without Landlock leaves it no write path (a device service opens
    // its device read-write and keeps `openat` as it is, under Landlock).
    if filesystem && !writes && !device {
        enforce_read_only_opens(name);
    }

    let mut allowed = BASELINE.to_vec();
    if filesystem {
        allowed.extend_from_slice(FS_EXTRA);
        if writes {
            allowed.extend_from_slice(FS_WRITE_EXTRA);
        }
    }
    if device {
        allowed.extend_from_slice(DEVICE_EXTRA);
    }
    enforce(name, install(allowed));
}

#[cfg(feature = "multi-process")]
fn enforce(role: &str, result: Result<(), Box<dyn std::error::Error>>) {
    match result {
        Ok(()) => eprintln!("[{role}] seccomp allowlist active (default-deny, SIGSYS + report)"),
        Err(e) => {
            // Fail closed: never run a component that was meant to be confined
            // as if it were unconfined.
            eprintln!("[{role}] FATAL: could not install seccomp sandbox: {e}");
            std::process::exit(1);
        }
    }
}

/// Build and apply a default-deny allowlist: syscalls in `allowed` pass (subject
/// to any argument filter), every other syscall - and any allowed syscall whose
/// arguments fail its filter - is a fatal `SIGSYS`.
#[cfg(feature = "multi-process")]
fn install(allowed: Vec<libc::c_long>) -> Result<(), Box<dyn std::error::Error>> {
    install_with(allowed, false, false, false, false)
}

/// The fork server's main filter: as [`install`], but `F_DUPFD_CLOEXEC` is
/// permitted (its forked children clone a descriptor before their own lockdown)
/// and `clone` is argument-filtered to a plain fork (see [`install_with`]).
/// Pair with [`install_clone3_enosys`], installed first.
#[cfg(feature = "multi-process")]
fn install_fork_server(allowed: Vec<libc::c_long>) -> Result<(), Box<dyn std::error::Error>> {
    install_with(allowed, true, true, false, false)
}

/// As [`install`], but `allow_dup_fd` additionally permits
/// `fcntl(F_DUPFD_CLOEXEC)` and `fork_server` argument-filters `clone` - both
/// needed only by the fork server.
#[cfg(feature = "multi-process")]
fn install_with(
    allowed: Vec<libc::c_long>,
    allow_dup_fd: bool,
    fork_server: bool,
    allow_socket_fcntl: bool,
    threads_only: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{
        apply_filter_all_threads, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
        SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    // Most syscalls match unconditionally: an empty rule vec = any arguments.
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = allowed.iter().map(|&nr| (nr as i64, Vec::new())).collect();

    // …except mmap/mprotect, which are allowed only when PROT_EXEC is clear.
    // `prot` is argument index 2 of both. `MaskedEq(PROT_EXEC)` against value 0
    // means "(prot & PROT_EXEC) == 0" - so a mapping can be made writable or
    // readable, but never executable (W^X). A request that sets PROT_EXEC
    // matches no rule and hits the KillProcess default.
    for nr in [libc::SYS_mmap, libc::SYS_mprotect] {
        let no_exec = SeccompCondition::new(
            2,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(libc::PROT_EXEC as u64),
            0,
        )?;
        rules.insert(nr as i64, vec![SeccompRule::new(vec![no_exec])?]);
    }

    // …and fcntl, allowed only for memfd sealing plus the read-only F_GETFD
    // (`cmd` is argument index 1; multiple rules OR together). A renderer must
    // be able to seal its tile buffers, and Rust's std *debug* builds probe
    // fds with fcntl(F_GETFD) when an OwnedFd drops (debug_assert_fd_is_open)
    // - a pure query with nothing to escalate. Every *mutating* fcntl command
    // - F_DUPFD (fd fabrication), F_SETFL, locks - hits KillProcess. F_SETFD
    // is a special case handled below: permitted only to *set* close-on-exec,
    // never to clear it.
    let mut fcntl_allowed = Vec::new();
    // `F_GETFL` joins the query-only set: it reads a descriptor's flags and
    // grants nothing. Surfaced by TSYNC - tokio's socket threads probe it -
    // having been silently unfiltered before the filter covered all threads.
    let mut cmds = vec![libc::F_ADD_SEALS, libc::F_GET_SEALS, libc::F_GETFD, libc::F_GETFL];
    if allow_dup_fd {
        cmds.push(libc::F_DUPFD_CLOEXEC);
    }
    if allow_socket_fcntl {
        // The net stack toggles O_NONBLOCK (and friends) on its sockets from
        // its runtime threads; `F_SETFL` cannot fabricate descriptors or
        // escalate, it only changes I/O modes on fds the process already has.
        cmds.push(libc::F_SETFL);
    }
    for cmd in cmds {
        let is_cmd = SeccompCondition::new(1, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, cmd as u64)?;
        fcntl_allowed.push(SeccompRule::new(vec![is_cmd])?);
    }
    // `fcntl(F_SETFD, FD_CLOEXEC)` - permitted for every filter, not just the
    // fork server. musl issues it after any file open (its `std::fs` opens
    // with `O_CLOEXEC`, then redundantly re-sets `FD_CLOEXEC`) and after
    // `F_DUPFD_CLOEXEC`; glibc does neither. Gating it behind `allow_dup_fd`
    // killed every file open in a filesystem/device service under musl
    // (SIGSYS on syscall #72). Found on the musl CI row.
    let is_setfd = SeccompCondition::new(1, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, libc::F_SETFD as u64)?;
    let sets_cloexec = SeccompCondition::new(2, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, libc::FD_CLOEXEC as u64)?;
    fcntl_allowed.push(SeccompRule::new(vec![is_setfd, sets_cloexec])?);

    rules.insert(libc::SYS_fcntl as i64, fcntl_allowed);

    // …and `prctl`, argument-filtered to naming a thread. Spawning a thread
    // sets its name (tokio names its runtime and blocking-pool threads), so a
    // role that spawns one after lockdown dies without this. `PR_SET_NAME`
    // writes a 16-byte label on the calling thread and grants nothing; every
    // other prctl command still hits the default action. The fork server's
    // forked renderers lock themselves down under its filter, which takes
    // two more: `PR_SET_NO_NEW_PRIVS` (Landlock and seccomp both require it)
    // and `PR_SET_DUMPABLE` to 0 - never to 1, which would reopen ptrace, and
    // nothing else (`PR_SET_PTRACER` included).
    let mut prctl_allowed = Vec::new();
    let mut cmds = vec![libc::PR_SET_NAME];
    if fork_server {
        cmds.push(libc::PR_SET_NO_NEW_PRIVS);
    }
    for cmd in cmds {
        let is_cmd = SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, cmd as u64)?;
        prctl_allowed.push(SeccompRule::new(vec![is_cmd])?);
    }
    if fork_server {
        let is_dumpable = SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::Eq,
            libc::PR_SET_DUMPABLE as u64,
        )?;
        let to_zero = SeccompCondition::new(1, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)?;
        prctl_allowed.push(SeccompRule::new(vec![is_dumpable, to_zero])?);
    }
    rules.insert(libc::SYS_prctl as i64, prctl_allowed);

    // `prlimit64` may query or lower limits of this process only (`pid`,
    // argument 0, is 0 for "self"); another process's limits are not its business.
    if allowed.contains(&libc::SYS_prlimit64) {
        let self_only = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, 0)?;
        rules.insert(libc::SYS_prlimit64 as i64, vec![SeccompRule::new(vec![self_only])?]);
    }

    // A role that threads but never forks (the net stack) gets `clone`
    // argument-filtered to "a thread, in no new namespace": `CLONE_NEW*` and
    // a plain fork hit the default action. Paired with `clone3` → ENOSYS by the caller,
    // so the flags are register-visible.
    if threads_only && !fork_server {
        const CLONE_VM: u64 = 0x0000_0100;
        const CLONE_THREAD: u64 = 0x0001_0000;
        const CLONE_NEWTIME: u64 = 0x0000_0080;
        const CLONE_NEWNS: u64 = 0x0002_0000;
        const CLONE_NEWCGROUP: u64 = 0x0200_0000;
        const CLONE_NEWUTS: u64 = 0x0400_0000;
        const CLONE_NEWIPC: u64 = 0x0800_0000;
        const CLONE_NEWUSER: u64 = 0x1000_0000;
        const CLONE_NEWPID: u64 = 0x2000_0000;
        const CLONE_NEWNET: u64 = 0x4000_0000;
        const NEW_NAMESPACE: u64 = CLONE_NEWTIME
            | CLONE_NEWNS
            | CLONE_NEWCGROUP
            | CLONE_NEWUTS
            | CLONE_NEWIPC
            | CLONE_NEWUSER
            | CLONE_NEWPID
            | CLONE_NEWNET;
        let no_namespace = SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(NEW_NAMESPACE), 0)?;
        // ...and it must *be* a thread: a plain fork (neither flag) traps.
        let is_thread = SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(CLONE_VM | CLONE_THREAD),
            CLONE_VM | CLONE_THREAD,
        )?;
        rules.insert(
            libc::SYS_clone as i64,
            vec![SeccompRule::new(vec![no_namespace, is_thread])?],
        );
    }

    // tgkill is permitted only to deliver SIGSYS to *this* process (what
    // `sigsys_handler` uses to re-raise after logging). `tgid` is argument 0,
    // `sig` argument 2; anything else hits the Trap default. Roles that share
    // the host PID namespace (the fork server included) could otherwise SIGSYS
    // the broker. Renderers inherit the fork server's filter, which then
    // refuses their own re-raise: that refusal traps once more, after the
    // handler has restored SIG_DFL, so the renderer still dies with SIGSYS.
    let sig_is_sigsys = SeccompCondition::new(2, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, libc::SIGSYS as u64)?;
    // SAFETY: getpid has no preconditions.
    let own = unsafe { libc::getpid() } as u64;
    let own_pid = SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, own)?;
    rules.insert(
        libc::SYS_tgkill as i64,
        vec![SeccompRule::new(vec![sig_is_sigsys, own_pid])?],
    );

    // …and, for the fork server only, `clone` - argument-filtered to a plain
    // fork. With `clone3` ENOSYS'd ([`install_clone3_enosys`]), glibc's
    // `fork()` reaches the kernel as `clone` with flags in a register
    // (argument index 0). `MaskedEq(DANGEROUS, 0)` = "(flags & DANGEROUS) == 0":
    // a plain fork sets only SIGCHLD | CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID
    // (glibc and musl alike) and passes; CLONE_NEW*/CLONE_THREAD/CLONE_VM hit
    // the default action. Replaces the empty `clone` allow `allowed` would
    // otherwise produce.
    if fork_server {
        // Kernel CLONE_* bits (stable UAPI). Declared locally rather than via
        // `libc` so the mask does not depend on which constants a given `libc`
        // version happens to export.
        const CLONE_VM: u64 = 0x0000_0100;
        const CLONE_THREAD: u64 = 0x0001_0000;
        const CLONE_NEWTIME: u64 = 0x0000_0080;
        const CLONE_NEWNS: u64 = 0x0002_0000;
        const CLONE_NEWCGROUP: u64 = 0x0200_0000;
        const CLONE_NEWUTS: u64 = 0x0400_0000;
        const CLONE_NEWIPC: u64 = 0x0800_0000;
        const CLONE_NEWUSER: u64 = 0x1000_0000;
        const CLONE_NEWPID: u64 = 0x2000_0000;
        const CLONE_NEWNET: u64 = 0x4000_0000;
        const DANGEROUS: u64 = CLONE_VM
            | CLONE_THREAD
            | CLONE_NEWTIME
            | CLONE_NEWNS
            | CLONE_NEWCGROUP
            | CLONE_NEWUTS
            | CLONE_NEWIPC
            | CLONE_NEWUSER
            | CLONE_NEWPID
            | CLONE_NEWNET;
        let plain_fork = SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(DANGEROUS), 0)?;
        rules.insert(libc::SYS_clone as i64, vec![SeccompRule::new(vec![plain_fork])?]);
    }

    // Default is `Trap` (SECCOMP_RET_TRAP -> SIGSYS) rather than `KillProcess`
    // so a handler can name the blocked syscall on stderr, then re-raise
    // SIGSYS - the process still dies with the same signal (the selftest
    // probes assert that). The handler is installed before the filter applies,
    // so its own sigaction/getpid/gettid/tgkill/write run unfiltered here and
    // are on the allowlist for when it runs.
    install_sigsys_reporter();
    // …and the crash reporter: on SIGSEGV/ABRT/BUS/ILL/FPE, self-capture a
    // scrubbed, core-less crash report (see `install_crash_reporter`).
    install_crash_reporter();

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Trap,  // default & argument-mismatch: SIGSYS → sigsys_handler → re-raised
        SeccompAction::Allow, // matched: allow
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    // `apply_filter_all` (TSYNC) rather than per-thread: a role's library may
    // have created a thread before its lockdown (measured: Pango's GLib
    // worker), and a filter that missed it would leave one unconfined thread.
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// Install a stacked pre-filter that turns `clone3` into `ENOSYS`, so glibc's
/// `fork()` retries with the register-based `clone` the main fork-server filter
/// argument-filters. `clone3` cannot be argument-filtered directly - it passes
/// its flags in a memory struct seccomp cannot dereference - so `ENOSYS`-ing it
/// is the only way to route fork onto a constrainable path. This is the standard
/// technique (Chromium, systemd) and relies on a fallback glibc has carried
/// since it started issuing `clone3`.
#[cfg(feature = "multi-process")]
fn install_clone3_enosys() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{apply_filter_all_threads, BpfProgram, SeccompAction, SeccompFilter, SeccompRule};
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    // One rule, any arguments: clone3 → the match action below.
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rules.insert(libc::SYS_clone3 as i64, Vec::new());

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,                      // mismatch: defer to the main filter
        SeccompAction::Errno(libc::ENOSYS as u32), // match (clone3): ENOSYS, triggering fork's fallback
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    // `apply_filter_all` (TSYNC) rather than per-thread: a role's library may
    // have created a thread before its lockdown (measured: Pango's GLib
    // worker), and a filter that missed it would leave one unconfined thread.
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// Install a stacked pre-filter that makes a read-only role's opens read-only
/// at the syscall layer: `openat`/`open` asking for write access, `O_CREAT` or
/// `O_TRUNC` fail with `EACCES`. Landlock scopes *which* paths a role reaches,
/// but where Landlock is unavailable the main filter allows `openat` with any
/// flags - without this, "read-only" would hold only on Landlock kernels.
/// `EACCES`, not `Trap`: a library probing a writable cache (fontconfig) gets
/// the same refusal Landlock would give instead of killing the process.
#[cfg(feature = "multi-process")]
fn install_read_only_opens() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{
        apply_filter_all_threads, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
        SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    // Rules OR together; seccomp has no masked "not equal", so each writing
    // form is its own rule: an access mode other than O_RDONLY (write-only,
    // read-write, and the ioctl-only 3), or O_CREAT, or O_TRUNC.
    let writing = |flags: u8| -> Result<Vec<SeccompRule>, Box<dyn std::error::Error>> {
        let accmode = libc::O_ACCMODE as u64;
        let forms = [
            (accmode, libc::O_WRONLY as u64),
            (accmode, libc::O_RDWR as u64),
            (accmode, accmode),
            (libc::O_CREAT as u64, libc::O_CREAT as u64),
            (libc::O_TRUNC as u64, libc::O_TRUNC as u64),
        ];
        let mut rules = Vec::new();
        for (mask, value) in forms {
            let cond = SeccompCondition::new(flags, SeccompCmpArgLen::Dword, SeccompCmpOp::MaskedEq(mask), value)?;
            rules.push(SeccompRule::new(vec![cond])?);
        }
        Ok(rules)
    };
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    // `flags` is argument 2 of `openat`, argument 1 of `open`.
    rules.insert(libc::SYS_openat as i64, writing(2)?);
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    rules.insert(libc::SYS_open as i64, writing(1)?);

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,                      // mismatch: defer to the main filter
        SeccompAction::Errno(libc::EACCES as u32), // match (a writing open): refused
        arch,
    )?;
    let program: BpfProgram = filter.try_into()?;
    apply_filter_all_threads(&program)?;
    Ok(())
}

/// Install the SIGSYS reporter (SA_SIGINFO so the handler sees which syscall
/// trapped; SA_NODEFER so the re-raised SIGSYS is delivered synchronously
/// against the restored default disposition). Best-effort: if it cannot be
/// installed the `Trap` default still terminates the process on a violation -
/// it just does so without the diagnostic line.
#[cfg(feature = "multi-process")]
fn install_sigsys_reporter() {
    // SAFETY: zeroed sigaction is a valid empty handler; we then set the two
    // fields we need and register it for SIGSYS only.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = sigsys_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGSYS, &sa, std::ptr::null_mut());
    }
}

/// Which argument of the blocked syscall is a pathname pointer, if any - so
/// the SIGSYS report can name the file, not just the call. Numbers are
/// per-arch (the same numbers the seccomp filter matched on).
#[cfg(feature = "multi-process")]
fn path_arg_index(nr: i32) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    match nr as i64 {
        libc::SYS_open
        | libc::SYS_stat
        | libc::SYS_lstat
        | libc::SYS_access
        | libc::SYS_readlink
        | libc::SYS_statfs
        | libc::SYS_truncate
        | libc::SYS_unlink
        | libc::SYS_chmod
        | libc::SYS_chown => Some(0),
        libc::SYS_openat
        | libc::SYS_openat2
        | libc::SYS_newfstatat
        | libc::SYS_readlinkat
        | libc::SYS_faccessat
        | libc::SYS_faccessat2
        | libc::SYS_unlinkat
        | libc::SYS_statx => Some(1),
        _ => None,
    }
    #[cfg(target_arch = "aarch64")]
    match nr as i64 {
        libc::SYS_openat
        | libc::SYS_openat2
        | libc::SYS_newfstatat
        | libc::SYS_readlinkat
        | libc::SYS_faccessat
        | libc::SYS_faccessat2
        | libc::SYS_unlinkat
        | libc::SYS_statx => Some(1),
        _ => None,
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = nr;
        None
    }
}

/// The `arg_index`-th syscall argument at the trap site, read from the signal
/// ucontext. `None` where the register layout is unknown.
#[cfg(feature = "multi-process")]
fn syscall_arg(ctx: *mut libc::c_void, arg_index: usize) -> Option<u64> {
    if ctx.is_null() {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: on a SIGSYS delivered with SA_SIGINFO the third handler
        // argument points at a kernel-filled ucontext_t.
        let uc = unsafe { &*(ctx as *const libc::ucontext_t) };
        let reg = match arg_index {
            0 => libc::REG_RDI,
            1 => libc::REG_RSI,
            2 => libc::REG_RDX,
            3 => libc::REG_R10,
            4 => libc::REG_R8,
            5 => libc::REG_R9,
            _ => return None,
        };
        Some(uc.uc_mcontext.gregs[reg as usize] as u64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: as above; aarch64 keeps syscall args in x0..x5.
        let uc = unsafe { &*(ctx as *const libc::ucontext_t) };
        if arg_index > 5 {
            return None;
        }
        Some(uc.uc_mcontext.regs[arg_index])
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = arg_index;
        None
    }
}

/// Write the trapped syscall's return value into the signal ucontext, so that
/// returning from the handler resumes the caller with that result instead of
/// the call. The audit uses the same mechanism to survive its own attempts.
#[cfg(feature = "multi-process")]
pub(crate) fn set_syscall_return(ctx: *mut libc::c_void, value: i64) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: the kernel hands a SA_SIGINFO handler a `ucontext_t`; the
    // register written is the syscall return slot on this architecture.
    unsafe {
        let uc = ctx.cast::<libc::ucontext_t>();
        #[cfg(target_arch = "x86_64")]
        {
            (*uc).uc_mcontext.gregs[libc::REG_RAX as usize] = value;
        }
        #[cfg(target_arch = "aarch64")]
        {
            (*uc).uc_mcontext.regs[0] = value as u64;
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = (uc, value);
        }
    }
}

/// The one trap that does not end the process: `newfstatat`/`statx`, which
/// are off the baseline because with a path they stat any host file by name.
/// Their fd-only form - an empty path with `AT_EMPTY_PATH`, how glibc 2.36
/// spells `fstat` and how Rust's std queries a `File` - is served here with
/// `fstat` on that fd (`newfstatat`), or answered `ENOSYS` so the caller takes
/// its `fstat` fallback (`statx`: Rust's std and glibc both do). A path form
/// gets `EPERM`: metadata, not contents, and a page-controlled `exists()`
/// probe (an SVG `<image href>`) must not take a site's renderer down. Said
/// once per process. Returns what the caller should see, or `None` when the
/// trap is not one of these and must be fatal.
#[cfg(feature = "multi-process")]
pub(crate) fn emulate_fd_stat(nr: i32, ctx: *mut libc::c_void) -> Option<i64> {
    const AT_EMPTY_PATH: u64 = libc::AT_EMPTY_PATH as u64;
    static REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let (is_fstatat, is_statx) = (nr as i64 == libc::SYS_newfstatat, nr as i64 == libc::SYS_statx);
    if !is_fstatat && !is_statx {
        return None;
    }
    // newfstatat(dirfd, path, buf, flags); statx(dirfd, path, flags, mask, buf).
    let dirfd = syscall_arg(ctx, 0)? as i32;
    let path = syscall_arg(ctx, 1)?;
    let flags = syscall_arg(ctx, if is_fstatat { 3 } else { 2 })?;
    // SAFETY: the pointer is the caller's own argument, read one byte as the
    // kernel would have; a null pointer is not dereferenced.
    let empty_path = path != 0 && unsafe { std::ptr::read_volatile(path as *const u8) } == 0;
    if empty_path && flags & AT_EMPTY_PATH != 0 {
        if is_statx {
            return Some(-(libc::ENOSYS as i64));
        }
        let buf = syscall_arg(ctx, 2)?;
        // SAFETY: `fstat` on the caller's fd into the caller's buffer, the
        // write the trapped call was about to make; `fstat` is on every allowlist.
        let r = unsafe { libc::syscall(libc::SYS_fstat, dirfd, buf) };
        return Some(if r < 0 {
            -(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO) as i64)
        } else {
            r
        });
    }
    if !REFUSED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        const LINE: &[u8] = b"[sandbox] stat on a path refused (EPERM); this role reads no files\n";
        // SAFETY: fd 2 is open; the buffer is a static slice.
        unsafe { libc::write(2, LINE.as_ptr().cast(), LINE.len()) };
    }
    Some(-(libc::EPERM as i64))
}

/// The paths a script engine probes and has a fallback for: the stack bounds of the main
/// thread (glibc's `pthread_getattr_np`; V8 then takes `__libc_stack_end`), the system
/// time zone (set up before the lockdown by [`prime_time_zone`]) and the CPU frequency
/// (abseil in V8 since 158, when an isolate is created: the kernel's TSC frequency, then
/// on other than x86 the cpufreq maximum).
#[cfg(feature = "multi-process")]
const SCRIPT_PROBE_PATHS: &[&[u8]] = &[
    b"/proc/self/maps",
    b"/etc/localtime",
    b"/sys/devices/system/cpu/cpu0/tsc_freq_khz",
    b"/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq",
];

/// Traps of a script engine that do not end the process either: it gets an error it
/// can handle instead of the thing it asked for.
///
/// - `pkey_alloc`: `ENOSYS`, as on a kernel without protection keys. V8 then uses none.
/// - opening or reading the link of one of [`SCRIPT_PROBE_PATHS`]: `EACCES`. Any other
///   path stays fatal.
#[cfg(feature = "multi-process")]
pub(crate) fn refuse_script_probe(nr: i32, ctx: *mut libc::c_void) -> Option<i64> {
    if nr as i64 == libc::SYS_pkey_alloc {
        return Some(-(libc::ENOSYS as i64));
    }

    let opens = nr as i64 == libc::SYS_openat || nr as i64 == libc::SYS_readlinkat;
    #[cfg(target_arch = "x86_64")]
    let opens = opens || nr as i64 == libc::SYS_open || nr as i64 == libc::SYS_readlink;
    if !opens {
        return None;
    }
    let path = syscall_arg(ctx, path_arg_index(nr)?)?;
    if path == 0 {
        return None;
    }
    let is_path = |expected: &[u8]| {
        // SAFETY: the caller's own NUL-terminated argument, read as the kernel would
        // have; the comparison stops at the first byte that differs, so never past its end.
        expected
            .iter()
            .chain(std::iter::once(&0u8))
            .enumerate()
            .all(|(at, byte)| unsafe { std::ptr::read_volatile((path as *const u8).add(at)) } == *byte)
    };

    SCRIPT_PROBE_PATHS
        .iter()
        .any(|expected| is_path(expected))
        .then_some(-(libc::EACCES as i64))
}

/// SIGSYS handler for `SECCOMP_RET_TRAP`: name the blocked syscall (and, for
/// path-taking calls, the path it was given), then terminate with SIGSYS
/// exactly as `KillProcess` would have. The one exception is the fd-stat
/// family, answered in place - see [`emulate_fd_stat`].
/// The syscall number a SIGSYS was raised for, from its `siginfo_t`; -1 when
/// there is none.
#[cfg(feature = "multi-process")]
pub(crate) fn trapped_syscall_nr(info: *const libc::siginfo_t) -> i32 {
    // `si_syscall` sits at byte offset 24 of `siginfo_t` on LP64 Linux - after
    // {si_signo, si_errno, si_code, pad} (16 bytes) and the `_call_addr`
    // pointer (8). Same layout on x86_64 and aarch64, the two arches this
    // crate builds seccomp for. A wrong read only mislabels the log line; it
    // cannot affect the termination that follows.
    if info.is_null() {
        return -1;
    }
    // SAFETY: `info` points at a kernel-filled siginfo_t at least 32 bytes
    // long; the read is unaligned-safe and within that.
    unsafe { std::ptr::read_unaligned((info as *const u8).add(24).cast::<i32>()) }
}

#[cfg(feature = "multi-process")]
extern "C" fn sigsys_handler(_sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    let nr = trapped_syscall_nr(info);

    if let Some(ret) = emulate_fd_stat(nr, ctx).or_else(|| refuse_script_probe(nr, ctx)) {
        set_syscall_return(ctx, ret);
        return;
    }

    let mut buf = [0u8; 256];
    let mut len = 0usize;
    for &b in b"[sandbox] SIGSYS: blocked syscall #" {
        buf[len] = b;
        len += 1;
    }
    len += write_i32(&mut buf[len..], nr);

    // For a path-taking call, read the path the caller passed - the process is
    // dying anyway, and the pointer is the caller's own argument, so a plain
    // read is as safe as it gets in a handler. Bounded and sanitized.
    if let Some(ptr) = path_arg_index(nr).and_then(|idx| syscall_arg(ctx, idx)) {
        if ptr != 0 {
            for &b in b" (path \"" {
                buf[len] = b;
                len += 1;
            }
            let mut off = 0usize;
            while len < buf.len() - 20 && off < 160 {
                // SAFETY: reads the NUL-terminated string the trapped syscall
                // was about to consume, one byte at a time, bounded above.
                let byte = unsafe { std::ptr::read_volatile((ptr as *const u8).add(off)) };
                if byte == 0 {
                    break;
                }
                buf[len] = if (0x20..0x7f).contains(&byte) { byte } else { b'?' };
                len += 1;
                off += 1;
            }
            for &b in b"\")" {
                buf[len] = b;
                len += 1;
            }
        }
    }

    for &b in b" \xe2\x80\x94 terminating\n" {
        buf[len] = b;
        len += 1;
    }
    // SAFETY: fd 2 (stderr) is open; buf/len describe a valid initialized slice.
    unsafe {
        libc::write(2, buf.as_ptr().cast(), len);

        // Restore the default action and re-raise, so the process dies with
        // SIGSYS (the signal, and the exit semantics the probes check) rather
        // than returning from the trap and resuming the blocked call.
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(libc::SIGSYS, &dfl, std::ptr::null_mut());
        let pid = libc::getpid();
        let tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;
        libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGSYS);
        // Unreachable with SA_NODEFER (SIGSYS delivered synchronously above);
        // a belt-and-braces exit in case a future change masks it.
        libc::_exit(159);
    }
}

/// Crash reporting without a core dump and without `ptrace`.
#[cfg(feature = "multi-process")]
fn install_crash_reporter() {
    // Alternate signal stack, so a stack-overflow SIGSEGV can still run the
    // handler. `sigaltstack` is per-thread while `sigaction` is process-wide:
    // content processes are single-threaded so this thread suffices; broker
    // threads each call [`install_thread_crash_altstack`], else an overflow on
    // a worker thread runs the handler on the overflowed stack (process still
    // dies, but with no scrubbed report).
    static mut ALTSTACK: [u8; 16384] = [0; 16384];
    // SAFETY: a zeroed sigaction with the handler set; registered for the
    // synchronous crash signals only. `addr_of_mut!` avoids a reference to the
    // static. sigaltstack/sigaction are async-signal-safe and on every filter.
    unsafe {
        let ss = libc::stack_t {
            ss_sp: std::ptr::addr_of_mut!(ALTSTACK).cast(),
            ss_flags: 0,
            ss_size: 16384,
        };
        libc::sigaltstack(&ss, std::ptr::null_mut());

        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = crash_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGSEGV, libc::SIGABRT, libc::SIGBUS, libc::SIGILL, libc::SIGFPE] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Register an alternate signal stack for the current thread, so the
/// process-wide crash reporter can still run when *this* thread's own stack
/// overflows. [`install_crash_reporter`] arms the altstack only on the thread it
/// runs on; the broker is multithreaded, so each engine thread calls this at
/// startup. Backing storage lives in thread-local storage for the thread's
/// lifetime. A no-op-safe extra where the reporter was never installed.
#[cfg(feature = "multi-process")]
pub fn install_thread_crash_altstack() {
    thread_local! {
        static ALT: std::cell::UnsafeCell<[u8; 16384]> =
            const { std::cell::UnsafeCell::new([0u8; 16384]) };
    }
    ALT.with(|cell| {
        // SAFETY: the TLS buffer lives for this thread's lifetime and is handed
        // only to sigaltstack; we never otherwise alias it. sigaltstack is
        // async-signal-safe and on every filter.
        let ss = libc::stack_t {
            ss_sp: cell.get().cast(),
            ss_flags: 0,
            ss_size: 16384,
        };
        unsafe {
            libc::sigaltstack(&ss, std::ptr::null_mut());
        }
    });
}

/// Signal handler for the crash signals: emit a scrubbed one-line report, then
/// restore the default disposition and return so the fault re-triggers and kills
/// us with the original signal. Async-signal-safe: a stack buffer, hand-rolled
/// integer formatting, one `write`, one `sigaction`. No allocation, no locks.
#[cfg(feature = "multi-process")]
extern "C" fn crash_handler(sig: libc::c_int, info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    // The faulting address sits at byte offset 16 of `siginfo_t` on LP64 Linux
    // (`_sigfault.si_addr`, after {si_signo, si_errno, si_code, pad}). Same layout
    // on x86_64 and aarch64. Zero if the kernel gave us no siginfo.
    let addr: usize = if info.is_null() {
        0
    } else {
        // SAFETY: kernel-filled siginfo is at least 24 bytes; unaligned-safe read.
        unsafe { std::ptr::read_unaligned((info as *const u8).add(16).cast::<usize>()) }
    };

    let mut buf = [0u8; 128];
    let mut len = 0usize;
    // Inline byte copies (no closure, so the slice borrows below stay free), the
    // same shape as the SIGSYS reporter.
    for chunk in [b"[crash] ".as_slice(), signal_name(sig), b" (#".as_slice()] {
        for &b in chunk {
            buf[len] = b;
            len += 1;
        }
    }
    len += write_i32(&mut buf[len..], sig);
    for &b in b") at fault address " {
        buf[len] = b;
        len += 1;
    }
    len += write_hex_usize(&mut buf[len..], addr);
    // em-dash matches the SIGSYS reporter's style
    for &b in b" \xe2\x80\x94 terminating (no core, self-captured)\n" {
        buf[len] = b;
        len += 1;
    }

    // SAFETY: fd 2 is open; buf/len describe an initialized slice. Then restore
    // SIG_DFL and return - the fault re-executes and the default action kills us.
    unsafe {
        libc::write(2, buf.as_ptr().cast(), len);
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &dfl, std::ptr::null_mut());
    }
}

/// The crash signals' names as static bytes (async-signal-safe: no formatting).
#[cfg(feature = "multi-process")]
fn signal_name(sig: libc::c_int) -> &'static [u8] {
    match sig {
        libc::SIGSEGV => b"SIGSEGV",
        libc::SIGABRT => b"SIGABRT",
        libc::SIGBUS => b"SIGBUS",
        libc::SIGILL => b"SIGILL",
        libc::SIGFPE => b"SIGFPE",
        _ => b"signal",
    }
}

/// Async-signal-safe `0x`-prefixed hex formatter for a pointer-sized value.
/// Writes into `out` and returns the byte count. No allocation.
#[cfg(feature = "multi-process")]
fn write_hex_usize(out: &mut [u8], mut v: usize) -> usize {
    out[0] = b'0';
    out[1] = b'x';
    let mut len = 2usize;
    if v == 0 {
        out[len] = b'0';
        return len + 1;
    }
    let mut digits = [0u8; 16];
    let mut d = 0usize;
    while v > 0 {
        let nybble = (v & 0xf) as u8;
        digits[d] = if nybble < 10 {
            b'0' + nybble
        } else {
            b'a' + (nybble - 10)
        };
        v >>= 4;
        d += 1;
    }
    while d > 0 {
        d -= 1;
        out[len] = digits[d];
        len += 1;
    }
    len
}

/// Async-signal-safe decimal formatter for the SIGSYS reporter: writes `v`
/// (handling a negative) into `out` and returns the byte count. No allocation.
#[cfg(feature = "multi-process")]
fn write_i32(out: &mut [u8], v: i32) -> usize {
    let mut n = v as i64;
    let neg = n < 0;
    if neg {
        n = -n;
    }
    let mut digits = [0u8; 10];
    let mut d = 0usize;
    if n == 0 {
        digits[d] = b'0';
        d += 1;
    }
    while n > 0 {
        digits[d] = b'0' + (n % 10) as u8;
        n /= 10;
        d += 1;
    }
    let mut len = 0usize;
    if neg {
        out[len] = b'-';
        len += 1;
    }
    while d > 0 {
        d -= 1;
        out[len] = digits[d];
        len += 1;
    }
    len
}

/// Resource ceilings the engine imposes on a child at spawn time. seccomp caps
/// *what* syscalls a child may run; this caps *how much* it may consume, so a
/// compromised child cannot exhaust host memory or fd tables. rlimits can only
/// ever be lowered, never raised, so the child cannot undo them.
#[cfg(feature = "multi-process")]
pub fn apply_child_rlimits_with(data_limit: u64) -> std::io::Result<()> {
    // Bound the heap, not the address space: `RLIMIT_DATA` caps committed
    // writable anonymous memory (brk + writable mmap) and since Linux 4.7 does
    // not count PROT_NONE reservations, so V8's virtual cage still fits while
    // a runaway allocation aborts only that process. `RLIMIT_AS` at the same
    // size would kill V8 at init for reserving space it never commits. A cgroup
    // `memory.max` bounds true RSS; this rlimit is the cheap approximation
    // (see the architecture doc).
    set_rlimit(libc::RLIMIT_DATA, data_limit as libc::rlim_t)?;
    // A generous virtual ceiling on top: high enough to clear what V8 reserves
    // at startup (tens of GiB, none of it committed), low enough
    // to catch a runaway reserving absurd address space.
    set_rlimit(libc::RLIMIT_AS, 64 * 1024 * 1024 * 1024)?;
    // A child needs only a handful of fds (its IPC socket + std streams).
    set_rlimit(libc::RLIMIT_NOFILE, 128)?;
    // No core dumps - a crash must not spill page contents (cookies, tokens).
    set_rlimit(libc::RLIMIT_CORE, 0)?;
    // Deprioritize: content processes should yield to the trusted engine/UI, so
    // a compromised child spinning in a busy loop can't starve them of CPU. A
    // hard RLIMIT_CPU is unusable here - it counts *cumulative* CPU time and
    // would eventually kill a legitimately long-lived renderer - so we lower
    // scheduling priority instead. Raising the nice value is always permitted
    // and needs no privilege, so a child can't undo it either.
    set_priority(10)?;
    Ok(())
}

#[cfg(feature = "multi-process")]
pub fn apply_child_file_size_limit(bytes: u64) -> std::io::Result<()> {
    set_rlimit(libc::RLIMIT_FSIZE, bytes as libc::rlim_t)
}

/// `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)`: flags rather than closes, so
/// the spawner can still pick the links that survive. Kernels before 5.11
/// lack the flag (and before 5.9 the call): there every descriptor is flagged
/// one at a time instead (see [`crate::spawn::sweep_close_on_exec`]).
#[cfg(feature = "multi-process")]
pub fn mark_all_fds_close_on_exec() {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // SAFETY: a plain syscall with integer arguments; affects only this process.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) } < 0 {
        crate::spawn::sweep_close_on_exec();
    }
}

/// Move the calling process into fresh, empty namespaces when `enable` is set
/// (content processes and the engine-spawned services); a no-op otherwise (the
/// net component, the one role that must keep the host network).
#[cfg(feature = "multi-process")]
pub fn isolate_namespaces(mode: crate::NamespaceIsolation) -> std::io::Result<()> {
    use crate::NamespaceIsolation;

    if matches!(mode, NamespaceIsolation::None) {
        return Ok(());
    }
    // `KeepNetwork` unshares everything but the network: the new user
    // namespace owns only the new IPC/UTS namespaces, so the process gains no
    // capability over the host network it keeps.
    if matches!(mode, NamespaceIsolation::KeepNetwork) {
        // SAFETY: unshare with valid flags; affects only the calling process.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        return Ok(());
    }
    let flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNET | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS;
    // `Full` also requests a PID namespace. `unshare(CLONE_NEWPID)` does not
    // move the caller - it places the caller's *future children* in a new PID
    // namespace - but it is NOT inert for a non-forking service: a process that
    // has unshared its PID namespace can no longer create *threads* (a thread
    // must share its creator's PID namespace, and new tasks now go to the new
    // one, so `pthread_create` fails `EINVAL` - GLib escalates that to a fatal
    // abort, measured with Pango). Roles whose libraries must thread use
    // `NoPidNamespace` and give up the PID isolation of anything they fork -
    // which such roles don't do. Best-effort and tried *first* as one combined
    // `unshare` (creating the PID namespace unprivileged requires pairing it
    // with the user namespace in the same call); a kernel that refuses
    // `CLONE_NEWPID` falls back to the network isolation alone rather than
    // failing the spawn.
    // SAFETY: unshare with valid flags; affects only the calling process.
    if matches!(mode, NamespaceIsolation::Full) && unsafe { libc::unshare(flags | libc::CLONE_NEWPID) } == 0 {
        return Ok(());
    }
    // NoPidNamespace, or the PID attempt was refused: the load-bearing network
    // isolation alone. `unshare` is all-or-nothing, so a failed attempt above
    // changed nothing.
    if unsafe { libc::unshare(flags) } < 0 {
        // The user namespace itself was refused (a host that blocks
        // unprivileged user namespaces): the spawn fails, and says so.
        return Err(std::io::Error::last_os_error());
    }
    // Only the PID namespace was refused. Said once, since nothing else
    // records the difference.
    if matches!(mode, NamespaceIsolation::Full) {
        // Async-signal-safe: a single write of a static line.
        const LINE: &[u8] = b"[sandbox] PID namespace refused by the kernel; renderers share the host PID namespace\n";
        // SAFETY: fd 2 is open; the buffer is a static slice.
        unsafe { libc::write(2, LINE.as_ptr().cast(), LINE.len()) };
    }
    Ok(())
}

/// Mark the calling process non-dumpable, closing the *inbound* debugging
/// surface.
pub fn deny_debugger_attach() {
    // SAFETY: PR_SET_DUMPABLE takes one value argument and affects only the
    // calling process.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) } < 0 {
        // Not fatal, unlike seccomp: hardening against other host software,
        // not the boundary containing a compromised renderer.
        eprintln!(
            "[sandbox] warning: could not clear dumpable flag: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Lower the calling process's scheduling priority to at most `nice` (higher
/// nice = lower priority). A process already nicer than that (the child of a
/// broker run under `nice -n 15`) is left alone: raising it back would need
/// privilege. Async-signal-safe (two syscalls and errno), so usable pre-exec.
#[cfg(feature = "multi-process")]
fn set_priority(nice: libc::c_int) -> std::io::Result<()> {
    // `getpriority` can return -1 as a real value; a cleared errno tells the
    // two apart.
    // SAFETY: errno is thread-local; PRIO_PROCESS with pid 0 targets the
    // calling process.
    let current = unsafe {
        *libc::__errno_location() = 0;
        libc::getpriority(libc::PRIO_PROCESS, 0)
    };
    // SAFETY: as above.
    if unsafe { *libc::__errno_location() } == 0 && current >= nice {
        return Ok(());
    }
    // SAFETY: PRIO_PROCESS with pid 0 targets the calling process.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The first argument of `setrlimit(2)` is libc-dependent: glibc exposes
/// `__rlimit_resource_t`, musl a plain `c_int`; naming either directly breaks
/// the build on the other libc.
#[cfg(all(feature = "multi-process", target_env = "gnu"))]
type RlimitResource = libc::__rlimit_resource_t;
#[cfg(all(feature = "multi-process", not(target_env = "gnu")))]
type RlimitResource = libc::c_int;

#[cfg(feature = "multi-process")]
fn set_rlimit(resource: RlimitResource, limit: libc::rlim_t) -> std::io::Result<()> {
    let rl = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };
    // SAFETY: valid resource id and a valid rlimit pointer.
    if unsafe { libc::setrlimit(resource, &rl) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(test, feature = "multi-process"))]
mod pidfd_tests {
    /// Only a process that /proc says is `parent`'s child gets a pidfd: not
    /// pid 1, not the caller, not a child of someone else.
    #[test]
    fn a_pidfd_is_opened_only_for_a_verified_child() {
        use std::os::fd::AsRawFd as _;
        // SAFETY: the child only sleeps and exits; the parent reaps it.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            // SAFETY: a plain sleep then _exit in the child.
            unsafe {
                libc::sleep(30);
                libc::_exit(0);
            }
        }
        let me = std::process::id();
        let fd = super::open_child_pidfd(child as u32, me).expect("our own child");
        assert!(fd.as_raw_fd() >= 0);
        assert!(super::open_child_pidfd(1, me).is_err(), "pid 1 is nobody's child here");
        assert!(super::open_child_pidfd(me, me).is_err(), "the caller itself");
        assert!(
            super::open_child_pidfd(child as u32, me + 1_000_000).is_err(),
            "a child of someone else"
        );
        super::pidfd_kill(&fd).expect("kill through the pidfd");
        let mut status = 0;
        // SAFETY: reaping the child we forked.
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL);
        // After the process is gone the fd still names it: a signal finds nothing.
        assert!(super::pidfd_kill(&fd).is_err());
    }
}

#[cfg(all(test, feature = "multi-process"))]
mod preload_tests {
    /// After the preload HarfBuzz is resident, so a later `dlopen` by name
    /// needs no file. Each nextest test is its own process, so nothing else
    /// loaded it first.
    #[test]
    fn harfbuzz_is_resident_after_the_preload() {
        let name = c"libharfbuzz.so.0";
        super::preload_lazy_libraries();
        // SAFETY: NUL-terminated constant; RTLD_NOLOAD only looks up what is loaded.
        let resident = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
        if resident.is_null() {
            // SAFETY: as above, without NOLOAD.
            let loadable = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
            assert!(
                loadable.is_null(),
                "libharfbuzz.so.0 is loadable but the preload did not load it"
            );
            eprintln!("skipping: no libharfbuzz.so.0 on this host");
        }
    }

    /// Every module to load for this host that can be loaded is resident
    /// after the preload.
    #[test]
    fn resolver_modules_are_resident_after_the_preload() {
        let conf = std::fs::read_to_string(super::nsswitch_conf(std::path::Path::new("/"))).unwrap_or_default();
        super::preload_resolver();
        for name in super::resolver_modules(&conf) {
            // SAFETY: NUL-terminated; RTLD_NOLOAD only looks up what is loaded.
            let resident = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
            if resident.is_null() {
                // SAFETY: as above, without NOLOAD.
                let loadable = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
                assert!(
                    loadable.is_null(),
                    "{name:?} is loadable but the preload did not load it"
                );
            }
        }
    }

    /// A module named only in `/usr/etc/nsswitch.conf` is resident after the preload.
    #[test]
    fn the_preload_reads_nsswitch_conf_from_usr_etc() {
        let root = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(root.path().join("usr/etc")).expect("usr/etc");
        std::fs::write(root.path().join("usr/etc/nsswitch.conf"), "hosts: compat\n").expect("write");
        let name = c"libnss_compat.so.2";
        super::preload_resolver_in(root.path());
        // SAFETY: NUL-terminated constant; RTLD_NOLOAD only looks up what is loaded.
        let resident = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
        if resident.is_null() {
            // SAFETY: as above, without NOLOAD.
            let loadable = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
            assert!(
                loadable.is_null(),
                "libnss_compat.so.2 is loadable but the preload did not load it"
            );
            eprintln!("skipping: no libnss_compat.so.2 on this host");
        }
    }

    /// The sandbox lets the `nsswitch.conf` be read that openSUSE's glibc opens, and
    /// no other.
    #[test]
    fn nsswitch_conf_is_the_one_glibc_reads() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};
        use std::path::Path;

        const ETC: &str = "etc/nsswitch.conf";
        const USR_ETC: &str = "usr/etc/nsswitch.conf";
        let check = |case: &str, setup: &dyn Fn(&Path, &Path), expected: Option<&str>| {
            let root = tempfile::tempdir().expect("temp dir");
            let (etc, usr_etc) = (root.path().join(ETC), root.path().join(USR_ETC));
            std::fs::create_dir_all(root.path().join("etc")).expect("etc");
            std::fs::create_dir_all(root.path().join("usr/etc")).expect("usr/etc");
            setup(&etc, &usr_etc);

            let expected: Vec<_> = expected.iter().map(|path| root.path().join(path)).collect();
            assert_eq!(super::net_filesystem_paths_in(root.path()), expected, "{case}");
            if let [path] = &expected[..] {
                assert_eq!(&super::nsswitch_conf(root.path()), path, "{case}");
            }
        };
        let write = |path: &Path| std::fs::write(path, "hosts: files\n").expect("write");
        let unreadable = |path: &Path| {
            write(path);
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        };

        check("neither", &|_, _| {}, None);
        check("only /etc", &|etc, _| write(etc), Some(ETC));
        check("only /usr/etc", &|_, usr_etc| write(usr_etc), Some(USR_ETC));
        let both = |etc: &Path, usr_etc: &Path| {
            write(etc);
            write(usr_etc);
        };
        check("both", &both, Some(ETC));
        let link_to_file = |etc: &Path, usr_etc: &Path| {
            write(&etc.with_file_name("real"));
            symlink("real", etc).expect("symlink");
            write(usr_etc);
        };
        check("/etc links to a file", &link_to_file, Some(ETC));
        let link_into_usr_etc = |etc: &Path, usr_etc: &Path| {
            symlink(usr_etc, etc).expect("symlink");
            write(usr_etc);
        };
        check("/etc links into /usr/etc", &link_into_usr_etc, Some(ETC));
        let dangling = |etc: &Path, usr_etc: &Path| {
            symlink("missing", etc).expect("symlink");
            write(usr_etc);
        };
        check("/etc dangles", &dangling, Some(USR_ETC));
        let link_loop = |etc: &Path, usr_etc: &Path| {
            symlink("nsswitch.conf", etc).expect("symlink");
            write(usr_etc);
        };
        check("/etc links to itself", &link_loop, Some(USR_ETC));
        // These open, so glibc looks no further.
        let empty = |etc: &Path, usr_etc: &Path| {
            std::fs::write(etc, "").expect("write");
            write(usr_etc);
        };
        check("/etc empty", &empty, Some(ETC));
        let directory = |etc: &Path, usr_etc: &Path| {
            std::fs::create_dir(etc).expect("dir");
            write(usr_etc);
        };
        check("/etc a directory", &directory, Some(ETC));

        // Root opens it whatever its mode.
        // SAFETY: no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let etc_unreadable = |etc: &Path, usr_etc: &Path| {
                unreadable(etc);
                write(usr_etc);
            };
            check("/etc unreadable", &etc_unreadable, Some(USR_ETC));
            check("only /etc, unreadable", &|etc, _| unreadable(etc), None);
            check(
                "only /usr/etc, unreadable",
                &|_, usr_etc| unreadable(usr_etc),
                Some(USR_ETC),
            );
        }
    }

    #[test]
    fn myhostname_is_loaded_only_as_the_last_service() {
        let loaded = |services: &str| {
            super::resolver_modules(&format!("hosts: {services}\n")).contains(&c"libnss_myhostname.so.2".to_owned())
        };
        assert!(loaded("files dns myhostname"));
        assert!(loaded("myhostname"));
        assert!(loaded("files dns myhostname [NOTFOUND=return]"));
        assert!(loaded("files resolve [!UNAVAIL=return] myhostname"));
        assert!(loaded("files dns myhostname \t"));
        assert!(loaded("files dns myhostname myhostname"));

        assert!(!loaded("files myhostname dns"));
        assert!(!loaded("files myhostname resolve [!UNAVAIL=return] dns"));
        assert!(!loaded("myhostname [NOTFOUND=return] dns"));
        // glibc has one module for both places.
        assert!(!loaded("files myhostname dns myhostname"));
        // A `#` here is a service to glibc, not a comment.
        assert!(!loaded("files dns myhostname # last"));
        assert!(!loaded("files dns"));

        assert_eq!(
            super::resolver_modules("hosts: files myhostname resolve [!UNAVAIL=return] dns\n"),
            [c"libnss_files.so.2", c"libnss_resolve.so.2", c"libnss_dns.so.2"]
        );
        assert_eq!(
            super::resolver_modules("hosts: files dns myhostname\n"),
            [c"libnss_files.so.2", c"libnss_dns.so.2", c"libnss_myhostname.so.2"]
        );
    }

    #[test]
    fn host_services_reads_the_hosts_line() {
        let services = |conf: &str| super::host_services(conf).join(" ");
        assert_eq!(
            services("passwd: files systemd\nhosts:\t\tfiles mdns4_minimal [NOTFOUND=return] dns mymachines\n"),
            "files mdns4_minimal dns mymachines"
        );
        assert_eq!(
            services("hosts: mymachines resolve [ !UNAVAIL = return ] files[SUCCESS=return]dns\n"),
            "mymachines resolve files dns"
        );
        assert_eq!(services("  hosts : files\n"), "files");
        assert_eq!(services("hosts files mdns4_minimal\n"), "files mdns4_minimal");
        assert_eq!(
            services("hosts: mdns4_minimal\nhosts: mdns6_minimal\n"),
            "mdns6_minimal"
        );
        assert_eq!(services("hosts: files # nis\n"), "files # nis");
        assert_eq!(services("# hosts: nis\nhostsfile: nis\n"), "files dns");
        assert_eq!(services(""), "files dns");
    }
}
