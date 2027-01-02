//! Sandbox self-tests, spawned by the integration suite (never by the demo).
//!
//! Each probe applies the renderer lockdown and then attempts one operation,
//! letting the test harness observe the outcome from the *outside*: a forbidden
//! syscall is a fatal `SIGSYS` (seccomp `KillProcess`), while an allowed program
//! exits cleanly. We can't assert this from inside a `#[cfg(test)]` unit test
//! because the filter is irreversible and would kill the test runner itself -
//! so enforcement is checked here, in a throwaway child process.

// Probe code, compiled into the throwaway `sandbox-probe` binary and never into
// an engine process. Here a panic is the *reporting channel*: a probe whose
// precondition fails must die loudly so the harness sees a non-zero status,
// rather than degrade into a pass that verifies nothing. The engine's
// no-panic rule still governs everything the engine itself links.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

/// Clear `CAP_SYS_PTRACE` from this process's *effective* set, so a probe run as
/// root (a privileged container, CI as root) attaches the way a compromised
/// sibling would: a tracer holding the capability is let past the dumpable
/// check, which would make `no-ptrace` fail on the very hosts it matters least.
/// The permitted set is left alone - commoncap requires the tracer's permitted
/// set to cover the tracee's, and dropping it there would refuse the unprotected
/// control too, for a reason that has nothing to do with the dumpable flag.
#[cfg(all(feature = "multi-process", target_os = "linux"))]
fn drop_effective_ptrace_capability() {
    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: libc::c_int,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
    const CAP_SYS_PTRACE: u32 = 19;

    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    // SAFETY: a v3 header and the two data words v3 reads and writes.
    let rc = unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) };
    assert_eq!(rc, 0, "capget: {}", std::io::Error::last_os_error());
    data[0].effective &= !(1 << CAP_SYS_PTRACE);
    // SAFETY: as above; only ever lowers the effective set.
    let rc = unsafe { libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) };
    assert_eq!(rc, 0, "capset: {}", std::io::Error::last_os_error());
}

/// Fork a child that optionally marks itself non-dumpable, then try to
/// `PTRACE_ATTACH` to it from here (its parent, so Yama permits the attempt).
#[cfg(all(feature = "multi-process", target_os = "linux"))]
fn attach_refused(protect: bool) -> Option<i32> {
    let mut ready = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0, "pipe");
    let (rd, wr) = (ready[0], ready[1]);

    // SAFETY: single-threaded at this point, so the child may run normal code.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork");
    if pid == 0 {
        unsafe { libc::close(rd) };
        if protect {
            crate::deny_debugger_attach();
        }
        // Signal that the flag is set *before* parking, so the parent never
        // races ahead and attaches to a child that hasn't protected itself yet.
        unsafe {
            libc::write(wr, [1u8].as_ptr().cast(), 1);
            loop {
                libc::pause();
            }
        }
    }

    unsafe { libc::close(wr) };
    let mut byte = [0u8; 1];
    assert_eq!(
        unsafe { libc::read(rd, byte.as_mut_ptr().cast(), 1) },
        1,
        "child never signalled"
    );
    unsafe { libc::close(rd) };

    // SAFETY: PTRACE_ATTACH takes the target pid; the addr/data args are unused.
    let rc = unsafe {
        libc::ptrace(
            libc::PTRACE_ATTACH,
            pid,
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    let outcome = if rc == -1 {
        Some(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        // A successful attach stops the tracee; reap that stop before killing.
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        None
    };

    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
    outcome
}

/// Every probe compiled into *this* binary, for this platform.
pub const PROBES: &[&str] = &[
    #[cfg(target_os = "linux")]
    "baseline",
    #[cfg(target_os = "linux")]
    "mprotect-exec",
    #[cfg(target_os = "linux")]
    "socket",
    #[cfg(target_os = "linux")]
    "memfd-seal",
    #[cfg(target_os = "linux")]
    "fcntl-dupfd",
    #[cfg(target_os = "linux")]
    "path-stat",
    #[cfg(target_os = "linux")]
    "path-stat-control",
    #[cfg(target_os = "linux")]
    "script-probes",
    #[cfg(target_os = "linux")]
    "script-probe-other-path",
    #[cfg(target_os = "linux")]
    "soft-deadline",
    #[cfg(target_os = "linux")]
    "soft-deadline-ignored",
    #[cfg(target_os = "linux")]
    "ring",
    #[cfg(target_os = "linux")]
    "netns",
    #[cfg(target_os = "linux")]
    "pidns",
    #[cfg(target_os = "linux")]
    "no-ptrace",
    #[cfg(target_os = "linux")]
    "forkserver-can-fork",
    #[cfg(target_os = "linux")]
    "forkserver-canary-gap",
    #[cfg(target_os = "linux")]
    "forkserver-no-exec",
    #[cfg(target_os = "linux")]
    "forkserver-no-socket",
    #[cfg(target_os = "linux")]
    "forkserver-no-newuser-clone",
    #[cfg(target_os = "linux")]
    "read-only-opens",
    #[cfg(target_os = "linux")]
    "nicer-than-target",
    #[cfg(target_os = "linux")]
    "forkserver-no-tgkill-other",
    #[cfg(target_os = "linux")]
    "forkserver-child-sigsys",
    #[cfg(target_os = "linux")]
    "tgkill-other-process",
    #[cfg(target_os = "linux")]
    "net-socket-af-unix",
    #[cfg(target_os = "linux")]
    "net-socket-inet",
    #[cfg(target_os = "linux")]
    "net-access",
    #[cfg(target_os = "linux")]
    "net-namespaces",
    #[cfg(target_os = "linux")]
    "net-clone-newuser",
    #[cfg(target_os = "linux")]
    "net-thread",
    #[cfg(target_os = "linux")]
    "net-thread-landlock",
    #[cfg(target_os = "linux")]
    "net-ioctl-terminal",
    #[cfg(target_os = "linux")]
    "audit-renderer",
    #[cfg(target_os = "linux")]
    "audit-net",
    #[cfg(target_os = "linux")]
    "audit-service",
    #[cfg(target_os = "linux")]
    "service-fs-openat",
    #[cfg(target_os = "linux")]
    "service-fs-no-socket",
    #[cfg(target_os = "linux")]
    "service-device-ioctl",
    #[cfg(target_os = "linux")]
    "service-landlock",
    #[cfg(target_os = "linux")]
    "broker-landlock",
    #[cfg(target_os = "linux")]
    "broker-seccomp",
    #[cfg(target_os = "linux")]
    "broker-seccomp-mount",
    #[cfg(target_os = "linux")]
    "broker-seccomp-io-uring",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "broker-seccomp-x32",
    #[cfg(target_os = "linux")]
    "service-fs-unscoped",
    #[cfg(target_os = "linux")]
    "service-device-unscoped",
    #[cfg(target_os = "linux")]
    "cgroup-memory-limit",
    #[cfg(target_os = "linux")]
    "crash-report",
    #[cfg(target_os = "macos")]
    "seatbelt-file",
    #[cfg(target_os = "macos")]
    "seatbelt-network",
    #[cfg(target_os = "macos")]
    "seatbelt-exec",
    #[cfg(target_os = "macos")]
    "seatbelt-net-role-keeps-network",
    #[cfg(target_os = "macos")]
    "seatbelt-baseline",
    #[cfg(target_os = "macos")]
    "seatbelt-file-write",
    #[cfg(target_os = "macos")]
    "seatbelt-fork",
    #[cfg(target_os = "macos")]
    "seatbelt-signal-other",
    #[cfg(target_os = "macos")]
    "seatbelt-sysctl",
    #[cfg(target_os = "macos")]
    "seatbelt-mach-lookup",
    #[cfg(target_os = "macos")]
    "seatbelt-service-scope",
    #[cfg(target_os = "macos")]
    "seatbelt-net-listen",
    #[cfg(target_os = "macos")]
    "seatbelt-net-file",
    #[cfg(target_os = "macos")]
    "seatbelt-net-exec",
    #[cfg(target_os = "macos")]
    "seatbelt-net-fork",
    #[cfg(target_os = "macos")]
    "seatbelt-net-mach-lookup",
    #[cfg(target_os = "macos")]
    "rlimits",
    #[cfg(target_os = "macos")]
    "ptrace-deny-accepted",
    #[cfg(target_os = "windows")]
    "mitigation-baseline",
    #[cfg(target_os = "windows")]
    "mitigation-dynamic-code",
    #[cfg(target_os = "windows")]
    "mitigation-child-process",
    #[cfg(target_os = "windows")]
    "mitigation-policies-readback",
    #[cfg(target_os = "windows")]
    "low-integrity",
    #[cfg(target_os = "windows")]
    "job-memory-limit",
    #[cfg(target_os = "windows")]
    "restricted-token",
];

/// Outcome codes for the Windows probes, mirroring the macOS set.
///
/// Windows mitigation policies behave like Seatbelt rather than seccomp: a
/// denied operation returns an error and the process keeps running, so these
/// probes must report what they observed instead of dying in a way the harness
/// could read from outside.
#[cfg(target_os = "windows")]
mod wcode {
    pub const CONTROL_FAILED: i32 = 90;
    pub const NOT_DENIED: i32 = 91;
    pub const WRONG_VALUE: i32 = 93;
}

/// How many privileges a token carries. The first `DWORD` of
/// `TOKEN_PRIVILEGES` is the count, so a modest buffer reads it even when the
/// full list would not fit.
#[cfg(target_os = "windows")]
fn privilege_count(token: windows_sys::Win32::Foundation::HANDLE) -> Option<u32> {
    use windows_sys::Win32::Security::{GetTokenInformation, TokenPrivileges};
    let mut buf = [0u8; 4096];
    let mut needed = 0u32;
    // SAFETY: correctly sized buffer with its length and an out-param.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    Some(u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]))
}

/// Try to allocate memory that is writable *and* executable - the allocation a
/// memory-corruption exploit needs in order to run injected code, and exactly
/// what `ProhibitDynamicCode` exists to refuse.
#[cfg(target_os = "windows")]
fn try_alloc_executable() -> bool {
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
    };
    // SAFETY: a standard anonymous reserve+commit; the pointer is freed below.
    unsafe {
        let p = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
        if p.is_null() {
            return false;
        }
        VirtualFree(p, 0, MEM_RELEASE);
        true
    }
}

/// The Windows probe set: process mitigation policy enforcement.
#[cfg(target_os = "windows")]
fn run_windows_probe(probe: &str) {
    use windows_sys::Win32::System::Threading::{
        ProcessChildProcessPolicy, ProcessDynamicCodePolicy, ProcessExtensionPointDisablePolicy,
    };

    match probe {
        // The control for every denial below: ordinary work must still run.
        // A policy set that broke the component would satisfy each negative
        // probe while shipping a renderer that cannot render.
        "mitigation-baseline" => {
            crate::lock_down_renderer();
            let buf: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
            let sum: u64 = buf.iter().map(|b| *b as u64).sum();
            eprintln!("[selftest] baseline computed {sum} under the policies");
            std::process::exit(0);
        }

        // W^X. The direct counterpart of the seccomp `PROT_EXEC` argument
        // filter, and the step most exploit chains need in order to execute
        // injected code.
        "mitigation-dynamic-code" => {
            if !try_alloc_executable() {
                std::process::exit(wcode::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            if try_alloc_executable() {
                std::process::exit(wcode::NOT_DENIED);
            }
            std::process::exit(0);
        }

        // No new programs - the analogue of `execve`/`clone` being absent from
        // the seccomp allowlist.
        "mitigation-child-process" => {
            if std::process::Command::new("cmd.exe")
                .args(["/C", "exit"])
                .status()
                .is_err()
            {
                std::process::exit(wcode::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match std::process::Command::new("cmd.exe").args(["/C", "exit"]).status() {
                Ok(_) => std::process::exit(wcode::NOT_DENIED),
                Err(_) => std::process::exit(0),
            }
        }

        // Behaviour is the real test, but the kernel also reports what it
        // recorded - and the two can disagree if a policy word is assembled
        // wrongly. This checks the flags actually took, including the one
        // mitigation with no convenient behavioural probe (extension points,
        // which needs a third party to attempt an injection).
        "mitigation-policies-readback" => {
            crate::lock_down_renderer();
            let expect: [(_, u32, &str); 3] = [
                (ProcessDynamicCodePolicy, 1, "dynamic-code"),
                (ProcessChildProcessPolicy, 1, "child-process"),
                (ProcessExtensionPointDisablePolicy, 1, "extension-points"),
            ];
            for (policy, bit, name) in expect {
                match crate::get_mitigation_policy(policy) {
                    Ok(flags) if flags & bit == bit => {}
                    Ok(flags) => {
                        eprintln!("[selftest] {name}: expected bit {bit}, read {flags:#x}");
                        std::process::exit(wcode::WRONG_VALUE);
                    }
                    Err(e) => {
                        eprintln!("[selftest] {name}: could not read policy: {e}");
                        std::process::exit(wcode::WRONG_VALUE);
                    }
                }
            }
            std::process::exit(0);
        }

        // Integrity is mandatory access control: a low-integrity process
        // cannot write to objects labelled medium or above, which is most of
        // the user's profile. Tested behaviourally rather than by reading the
        // token back - what matters is that a write is actually refused, and
        // the checkout directory the test runs from is medium integrity.
        "low-integrity" => {
            let path = std::env::current_dir()
                .unwrap_or_else(|_| ".".into())
                .join("gosub-integrity-probe.tmp");
            if std::fs::write(&path, b"control").is_err() {
                std::process::exit(wcode::CONTROL_FAILED);
            }
            let _ = std::fs::remove_file(&path);

            crate::lock_down_renderer();

            match std::fs::write(&path, b"after") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&path);
                    std::process::exit(wcode::NOT_DENIED)
                }
                Err(_) => std::process::exit(0),
            }
        }

        // The job object's memory ceiling - the `RLIMIT_AS` analogue Windows
        // otherwise lacks. Uses its own small limit rather than the engine's
        // 512 MiB so the probe stays quick; what is under test is that a job
        // memory cap binds at all, not the specific number.
        "job-memory-limit" => {
            use windows_sys::Win32::System::Memory::{
                VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
            };
            const LIMIT: usize = 64 * 1024 * 1024;
            const ASK: usize = 192 * 1024 * 1024;

            // SAFETY: plain anonymous commit; freed immediately.
            let control = unsafe {
                let p = VirtualAlloc(std::ptr::null(), ASK, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
                if p.is_null() {
                    false
                } else {
                    VirtualFree(p, 0, MEM_RELEASE);
                    true
                }
            };
            if !control {
                std::process::exit(wcode::CONTROL_FAILED);
            }

            // SAFETY: pseudo-handle for the current process.
            let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
            if crate::apply_job_limits(me, LIMIT).is_err() {
                std::process::exit(wcode::WRONG_VALUE);
            }

            // SAFETY: as above; the allocation is expected to be refused now.
            let after = unsafe {
                let p = VirtualAlloc(std::ptr::null(), ASK, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
                if p.is_null() {
                    false
                } else {
                    VirtualFree(p, 0, MEM_RELEASE);
                    true
                }
            };
            if after {
                std::process::exit(wcode::NOT_DENIED);
            }
            std::process::exit(0);
        }

        // Privileges are the ambient "may override an ACL" rights - debug
        // other processes, load drivers, take ownership. A renderer needs
        // none, and `DISABLE_MAX_PRIVILEGE` leaves exactly one
        // (SeChangeNotifyPrivilege).
        "restricted-token" => {
            // SAFETY: pseudo-handle for self; token handle out.
            let mut mine = std::ptr::null_mut();
            let opened = unsafe {
                windows_sys::Win32::System::Threading::OpenProcessToken(
                    windows_sys::Win32::System::Threading::GetCurrentProcess(),
                    windows_sys::Win32::Security::TOKEN_QUERY,
                    &mut mine,
                )
            };
            if opened == 0 {
                std::process::exit(wcode::WRONG_VALUE);
            }
            let Some(before) = privilege_count(mine) else {
                std::process::exit(wcode::WRONG_VALUE);
            };
            if before <= 1 {
                // Already privilege-free: restricting further would prove
                // nothing, so report a broken control rather than a pass.
                std::process::exit(wcode::CONTROL_FAILED);
            }

            let Some(restricted) = crate::restricted_token() else {
                std::process::exit(wcode::WRONG_VALUE);
            };
            let Some(after) = privilege_count(restricted) else {
                std::process::exit(wcode::WRONG_VALUE);
            };

            eprintln!("[selftest] privileges: {before} -> {after}");
            if after >= before {
                std::process::exit(wcode::NOT_DENIED);
            }
            std::process::exit(0);
        }

        other => {
            eprintln!("unknown Windows probe: {other}");
            std::process::exit(2);
        }
    }
}

/// From here on a UDP socket opened by this process, or by one it spawns, ends
/// it. A test that must see that nothing is sent to a nameserver runs under
/// this: glibc asks over UDP. A service that asks another way, as `resolve` does
/// over a Unix socket, is not seen.
#[cfg(all(feature = "multi-process", target_os = "linux"))]
pub fn kill_on_udp_socket() {
    use seccompiler::{SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule};

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    let family = |family: libc::c_int| {
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, family as u64).expect("family")
    };
    // The type shares its argument with SOCK_CLOEXEC and SOCK_NONBLOCK.
    let datagram = SeccompCondition::new(
        1,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(0xf),
        libc::SOCK_DGRAM as u64,
    )
    .expect("type");
    let rules = [libc::AF_INET, libc::AF_INET6]
        .map(|af| SeccompRule::new(vec![family(af), datagram.clone()]).expect("rule"))
        .to_vec();
    let filter = SeccompFilter::new(
        [(libc::SYS_socket, rules)].into(),
        SeccompAction::Allow,
        SeccompAction::KillProcess,
        arch,
    )
    .expect("filter");
    let program: seccompiler::BpfProgram = filter.try_into().expect("program");
    seccompiler::apply_filter_all_threads(&program).expect("install");
}

/// Entry point for the `selftest <probe>` role.
pub fn run(probe: &str) {
    if probe == "list" {
        for name in PROBES {
            println!("{name}");
        }
        std::process::exit(0);
    }
    #[cfg(target_os = "linux")]
    run_platform_probe(probe);
    #[cfg(target_os = "macos")]
    run_macos_probe(probe);
    #[cfg(target_os = "windows")]
    run_windows_probe(probe);
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        eprintln!("no sandbox probes are compiled in for this platform: {probe}");
        std::process::exit(2);
    }
}

/// Outcome codes shared by the macOS probes. They exist because a Seatbelt
/// denial is *not* fatal: unlike seccomp's `KillProcess`, the call simply
/// returns `EPERM` and the process runs on. So the harness cannot read a signal
/// from outside - the probe has to report what it observed, and distinguishing
/// "correctly denied" from "the operation never worked anyway" is the whole
/// point.
#[cfg(target_os = "macos")]
mod code {
    /// The operation failed *before* lockdown, so the probe proves nothing:
    /// a denial afterwards would have happened regardless of the profile.
    pub const CONTROL_FAILED: i32 = 90;
    /// The operation still succeeded after lockdown - the profile is not
    /// enforcing what it claims to.
    pub const NOT_DENIED: i32 = 91;
    /// Denied, but not by the sandbox (some other errno) - reported separately
    /// so a misleading pass cannot come from an unrelated failure.
    pub const WRONG_ERROR: i32 = 92;
    /// A cap was applied but did not take the value it claims to.
    pub const WRONG_VALUE: i32 = 93;
}

/// Read back one rlimit's soft value.
#[cfg(target_os = "macos")]
fn rlimit_soft(resource: libc::c_int) -> libc::rlim_t {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid resource id and a valid out-pointer.
    if unsafe { libc::getrlimit(resource, &mut rl) } < 0 {
        return libc::rlim_t::MAX;
    }
    rl.rlim_cur
}

/// Can this process signal another one? Uses the target's own parent and
/// signal 0 (an existence check that still counts as a `signal` operation to
/// Seatbelt), so nothing is actually delivered.
#[cfg(target_os = "macos")]
fn try_signal_parent() -> i32 {
    // SAFETY: getppid is infallible; kill with signal 0 sends nothing.
    unsafe {
        let ppid = libc::getppid();
        if libc::kill(ppid, 0) == 0 {
            0
        } else {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
        }
    }
}

/// Can this process read a sysctl? `hw.memsize` is a plain read-only value.
#[cfg(target_os = "macos")]
fn try_sysctl() -> i32 {
    let name = c"hw.memsize";
    let mut out: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: NUL-terminated name, correctly sized out-buffer and length.
    unsafe {
        if libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::addr_of_mut!(out).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0
        {
            0
        } else {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
        }
    }
}

/// Fork a child that immediately exits. Returns `Ok` if the fork was permitted.
#[cfg(target_os = "macos")]
fn try_fork() -> Result<(), i32> {
    // SAFETY: the child does nothing but _exit, which is async-signal-safe.
    unsafe {
        match libc::fork() {
            -1 => Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)),
            0 => libc::_exit(0),
            pid => {
                libc::waitpid(pid, std::ptr::null_mut(), 0);
                Ok(())
            }
        }
    }
}

/// Can this process open a well-known readable file? `Ok` = yes.
#[cfg(target_os = "macos")]
fn try_open_file() -> std::io::Result<()> {
    std::fs::File::open("/etc/hosts").map(|_| ())
}

/// Attempt an outbound TCP connect, returning the raw errno (0 = connected).
///
/// The target is a closed port on loopback, so *unconfined* this fails fast
/// with `ECONNREFUSED` - a definite "the network stack let me try". Confined,
/// the socket or connect is refused with `EPERM` before any packet moves. The
/// two errnos are what separates "the sandbox blocked it" from "there was
/// nothing to connect to", which a bare success/failure check cannot do.
#[cfg(target_os = "macos")]
fn try_connect() -> i32 {
    // SAFETY: a plain AF_INET socket and a fully initialized sockaddr_in.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        }
        let addr = libc::sockaddr_in {
            sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 9u16.to_be(), // discard, expected closed
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
            },
            sin_zero: [0; 8],
        };
        let rc = libc::connect(
            fd,
            std::ptr::addr_of!(addr).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        let errno = if rc == 0 {
            0
        } else {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
        };
        libc::close(fd);
        errno
    }
}

/// Candidate Mach services the `seatbelt-mach-lookup` probe tries as its control:
/// at least one resolves in any user session's bootstrap namespace. A renderer
/// needs *none* of them; the point is to prove a lookup that works before
/// lockdown is refused after.
#[cfg(target_os = "macos")]
const MACH_CONTROL_SERVICES: &[&str] = &[
    "com.apple.system.notification_center",
    "com.apple.coreservices.launchservicesd",
    "com.apple.CoreServices.coreservicesd",
    "com.apple.system.opendirectoryd.api",
];

/// Look a Mach service up in the bootstrap namespace, returning the raw
/// `kern_return_t` (0 = a send right was handed back). `bootstrap_look_up` and
/// the `bootstrap_port` global live in libSystem but are absent from the `libc`
/// bindings, so they are declared here.
#[cfg(target_os = "macos")]
fn try_mach_lookup(name: &str) -> libc::kern_return_t {
    extern "C" {
        static mut bootstrap_port: libc::mach_port_t;
        fn bootstrap_look_up(
            bp: libc::mach_port_t,
            service_name: *const libc::c_char,
            sp: *mut libc::mach_port_t,
        ) -> libc::kern_return_t;
    }
    let cname = std::ffi::CString::new(name).expect("service name has no NUL");
    let mut port: libc::mach_port_t = 0;
    // SAFETY: valid (inherited) bootstrap port, NUL-terminated name, valid out-param.
    unsafe { bootstrap_look_up(bootstrap_port, cname.as_ptr(), &mut port) }
}

/// The answer to a Mach lookup the sandbox refuses. For a service that does not
/// exist it is 1102.
#[cfg(target_os = "macos")]
const BOOTSTRAP_NOT_PRIVILEGED: i32 = 1100;

/// The raw OS error of a failed call, -1 if it has none.
#[cfg(target_os = "macos")]
fn os_error(e: std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(-1)
}

/// Listen on TCP, on a free port of `addr` or without a bind, where the kernel
/// picks the port. Raw calls, because `TcpListener` also sets a socket option
/// and does not say which call failed.
#[cfg(target_os = "macos")]
fn try_tcp_listen(family: libc::c_int, addr: Option<std::net::IpAddr>) -> Result<(), i32> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let failed = |call: &str| {
        let errno = os_error(std::io::Error::last_os_error());
        eprintln!("[selftest] {call} failed, errno {errno}");
        errno
    };
    // SAFETY: a plain socket, owned by `fd` from here on.
    let fd = unsafe {
        let fd = libc::socket(family, libc::SOCK_STREAM, 0);
        if fd < 0 {
            // Not a refused listen, whatever the errno: the profile allows sockets.
            failed("socket");
            return Err(-1);
        }
        OwnedFd::from_raw_fd(fd)
    };
    // SAFETY: an open socket and fully initialized addresses with their sizes.
    unsafe {
        let bound = match addr {
            None => 0,
            Some(std::net::IpAddr::V4(ip)) => {
                let mut sin: libc::sockaddr_in = std::mem::zeroed();
                sin.sin_len = std::mem::size_of_val(&sin) as u8;
                sin.sin_family = libc::AF_INET as libc::sa_family_t;
                sin.sin_addr.s_addr = u32::from_ne_bytes(ip.octets());
                let len = std::mem::size_of_val(&sin) as libc::socklen_t;
                libc::bind(fd.as_raw_fd(), std::ptr::addr_of!(sin).cast(), len)
            }
            Some(std::net::IpAddr::V6(ip)) => {
                let mut sin6: libc::sockaddr_in6 = std::mem::zeroed();
                sin6.sin6_len = std::mem::size_of_val(&sin6) as u8;
                sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                sin6.sin6_addr.s6_addr = ip.octets();
                let len = std::mem::size_of_val(&sin6) as libc::socklen_t;
                libc::bind(fd.as_raw_fd(), std::ptr::addr_of!(sin6).cast(), len)
            }
        };
        if bound != 0 {
            return Err(failed("bind"));
        }
        if libc::listen(fd.as_raw_fd(), 1) != 0 {
            return Err(failed("listen"));
        }
    }
    Ok(())
}

/// Replace this process with a shell that exits with `NOT_DENIED`. Returns only
/// if that failed, with the errno.
#[cfg(target_os = "macos")]
fn try_exec() -> i32 {
    let script = format!("exit {}", code::NOT_DENIED);
    os_error(std::os::unix::process::CommandExt::exec(
        std::process::Command::new("/bin/sh").args(["-c", &script]),
    ))
}

/// Does `try_exec` start its shell in a forked child?
#[cfg(target_os = "macos")]
fn exec_works_in_a_child() -> bool {
    // SAFETY: this process has one thread, so the child may run normal code.
    unsafe {
        match libc::fork() {
            -1 => false,
            0 => {
                try_exec();
                libc::_exit(code::CONTROL_FAILED)
            }
            pid => {
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0) == pid
                    && libc::WIFEXITED(status)
                    && libc::WEXITSTATUS(status) == code::NOT_DENIED
            }
        }
    }
}

/// Something a net probe tries: its name in the log, and the call.
#[cfg(target_os = "macos")]
type Attempt<'a> = (&'a str, &'a dyn Fn() -> Result<(), i32>);

/// Make every attempt before the net lockdown, where it must work, and again
/// after, where it must fail with `denied`. Logs each result, returns the exit
/// code.
#[cfg(target_os = "macos")]
fn denied_in_net_role(denied: i32, attempts: &[Attempt]) -> i32 {
    for (what, attempt) in attempts {
        if let Err(e) = attempt() {
            eprintln!("[selftest] {what}: failed before lockdown, error {e}");
            return code::CONTROL_FAILED;
        }
    }
    crate::lock_down_net();
    let mut verdict = 0;
    for (what, attempt) in attempts {
        match attempt() {
            Ok(()) => {
                eprintln!("[selftest] {what}: NOT denied");
                verdict = code::NOT_DENIED;
            }
            Err(e) if e == denied => eprintln!("[selftest] {what}: denied, error {e}"),
            Err(e) => {
                eprintln!("[selftest] {what}: failed with error {e}, expected {denied}");
                if verdict == 0 {
                    verdict = code::WRONG_ERROR;
                }
            }
        }
    }
    verdict
}

/// The macOS probe set: Seatbelt profile enforcement.
#[cfg(target_os = "macos")]
fn run_macos_probe(probe: &str) {
    match probe {
        // A renderer has no filesystem: `(deny default)` withholds `file-read*`,
        // the SBPL counterpart of `openat` being absent from the seccomp list.
        "seatbelt-file" => {
            if try_open_file().is_err() {
                std::process::exit(code::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match try_open_file() {
                Ok(()) => std::process::exit(code::NOT_DENIED),
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => std::process::exit(0),
                Err(_) => std::process::exit(code::WRONG_ERROR),
            }
        }

        // A renderer has no network. On Linux this is the empty netns plus the
        // missing socket syscalls; here it is the profile omitting
        // `network-outbound`, which is why it is worth testing separately.
        "seatbelt-network" => {
            if try_connect() != libc::ECONNREFUSED {
                std::process::exit(code::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match try_connect() {
                0 => std::process::exit(code::NOT_DENIED),
                e if e == libc::EPERM => std::process::exit(0),
                _ => std::process::exit(code::WRONG_ERROR),
            }
        }

        // No new programs: the analogue of `execve`/`clone` being off the
        // seccomp list. `(deny default)` covers process-fork and process-exec,
        // so spawning must fail rather than replace this process.
        "seatbelt-exec" => {
            if std::process::Command::new("/usr/bin/true").status().is_err() {
                std::process::exit(code::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match std::process::Command::new("/usr/bin/true").status() {
                Ok(_) => std::process::exit(code::NOT_DENIED),
                Err(_) => std::process::exit(0),
            }
        }

        // The positive half, and the one that keeps the others honest: the net
        // component's profile *does* grant `network-outbound`. Without this, a
        // green "renderer cannot reach the network" would be equally consistent
        // with the host having no network at all.
        "seatbelt-net-role-keeps-network" => {
            crate::lock_down_net();
            match try_connect() {
                e if e == libc::ECONNREFUSED => std::process::exit(0),
                e if e == libc::EPERM => std::process::exit(code::NOT_DENIED),
                _ => std::process::exit(code::WRONG_ERROR),
            }
        }

        // The control for every "denied" probe above: normal work must still
        // run under the profile. Without this, all the denials are equally
        // consistent with a profile so tight the component cannot function -
        // which would pass every negative test and ship a broken renderer.
        "seatbelt-baseline" => {
            crate::lock_down_renderer();
            // Allocate, compute, and write to an already-open fd: exactly what
            // a rasterizing renderer does between messages.
            let buf: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
            let sum: u64 = buf.iter().map(|b| *b as u64).sum();
            eprintln!("[selftest] baseline computed {sum} under the profile");
            std::process::exit(0);
        }

        // `file-read*` and `file-write*` are separate SBPL operations, so a
        // read-only denial does not imply a write denial. A renderer that could
        // create files could stage a payload even without being able to read.
        "seatbelt-file-write" => {
            let path = std::env::temp_dir().join("gosub-seatbelt-probe");
            if std::fs::write(&path, b"control").is_err() {
                std::process::exit(code::CONTROL_FAILED);
            }
            let _ = std::fs::remove_file(&path);
            crate::lock_down_renderer();
            match std::fs::write(&path, b"after") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&path);
                    std::process::exit(code::NOT_DENIED)
                }
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => std::process::exit(0),
                Err(_) => std::process::exit(code::WRONG_ERROR),
            }
        }

        // `process-fork` is distinct from `process-exec`: a renderer that can
        // fork can multiply itself even with exec denied.
        "seatbelt-fork" => {
            if try_fork().is_err() {
                std::process::exit(code::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match try_fork() {
                Ok(()) => std::process::exit(code::NOT_DENIED),
                Err(_) => std::process::exit(0),
            }
        }

        // Tests the *precision* of the profile, not just its existence. The
        // grant is `(allow signal (target self))` - scoped deliberately - so
        // signalling any other process must still be refused. If `(target
        // self)` were dropped or widened, every other probe here would still
        // pass and only this one would notice.
        "seatbelt-signal-other" => {
            if try_signal_parent() != 0 {
                std::process::exit(code::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match try_signal_parent() {
                0 => std::process::exit(code::NOT_DENIED),
                e if e == libc::EPERM => std::process::exit(0),
                _ => std::process::exit(code::WRONG_ERROR),
            }
        }

        // The module docs claim the profile grants no `sysctl-read`. Nothing
        // verified that claim; sysctls leak host details (memory size, CPU
        // count, boot time) useful for fingerprinting and exploit tuning.
        "seatbelt-sysctl" => {
            if try_sysctl() != 0 {
                std::process::exit(code::CONTROL_FAILED);
            }
            crate::lock_down_renderer();
            match try_sysctl() {
                0 => std::process::exit(code::NOT_DENIED),
                e if e == libc::EPERM => std::process::exit(0),
                _ => std::process::exit(code::WRONG_ERROR),
            }
        }

        // `mach-lookup` (the bootstrap namespace: WindowServer, launchd
        // services) is the classic macOS sandbox-escape surface; `(deny
        // default)` covers it. Control: a well-known service resolves before
        // lockdown, then the same lookup must be refused after. A Seatbelt
        // mach-lookup denial surfaces as a bootstrap error - observed
        // BOOTSTRAP_NOT_PRIVILEGED (1100) on an M1, not EPERM - so this checks
        // for any failure rather than pinning one errno.
        "seatbelt-mach-lookup" => {
            let control = MACH_CONTROL_SERVICES.iter().copied().find(|n| try_mach_lookup(n) == 0);
            let Some(name) = control else {
                eprintln!("[selftest] mach-lookup: no control service resolved pre-lockdown — probe proves nothing");
                std::process::exit(code::CONTROL_FAILED);
            };
            eprintln!("[selftest] mach-lookup: control service {name} resolved before lockdown");
            crate::lock_down_renderer();
            let kr = try_mach_lookup(name);
            if kr == 0 {
                eprintln!("[selftest] mach-lookup: {name} still resolved after lockdown — NOT denied");
                std::process::exit(code::NOT_DENIED);
            }
            eprintln!("[selftest] mach-lookup: denied after lockdown (kern_return {kr})");
            std::process::exit(0);
        }

        // The net profile allows inbound UDP for a nameserver's answer. TCP must
        // stay out of that: the net component connects, it never serves.
        "seatbelt-net-listen" => {
            use std::net::{Ipv4Addr, Ipv6Addr};
            std::process::exit(denied_in_net_role(
                libc::EPERM,
                &[
                    ("TCP listen on 127.0.0.1", &|| {
                        try_tcp_listen(libc::AF_INET, Some(Ipv4Addr::LOCALHOST.into()))
                    }),
                    ("TCP listen on ::1", &|| {
                        try_tcp_listen(libc::AF_INET6, Some(Ipv6Addr::LOCALHOST.into()))
                    }),
                    // Reaches `listen` also when it is the bind that is refused above.
                    ("TCP listen without a bind", &|| try_tcp_listen(libc::AF_INET, None)),
                ],
            ))
        }

        // The net profile has no file rule at all. The executable and its directory
        // are in here because CoreFoundation wants to read them, and `lock_down_net`
        // has it do so before the lockdown instead of allowing it.
        "seatbelt-net-file" => {
            let exe = std::env::current_exe().expect("path of this executable");
            let dir = exe.parent().expect("directory of this executable");
            std::process::exit(denied_in_net_role(
                libc::EPERM,
                &[
                    ("open /etc/hosts", &|| try_open_file().map_err(os_error)),
                    ("stat /etc/hosts", &|| {
                        std::fs::metadata("/etc/hosts").map(drop).map_err(os_error)
                    }),
                    ("open the executable", &|| {
                        std::fs::File::open(&exe).map(drop).map_err(os_error)
                    }),
                    ("stat the executable", &|| {
                        std::fs::metadata(&exe).map(drop).map_err(os_error)
                    }),
                    ("stat the executable's directory", &|| {
                        std::fs::metadata(dir).map(drop).map_err(os_error)
                    }),
                    ("list the executable's directory", &|| {
                        std::fs::read_dir(dir).map(drop).map_err(os_error)
                    }),
                ],
            ))
        }

        // Starting a program takes a fork as well, so a refused spawn says nothing
        // about `process-exec`. Replacing this process needs only that.
        "seatbelt-net-exec" => {
            if !exec_works_in_a_child() {
                eprintln!("[selftest] exec: failed before lockdown");
                std::process::exit(code::CONTROL_FAILED);
            }
            let spawn = || {
                std::process::Command::new("/usr/bin/true")
                    .status()
                    .map(drop)
                    .map_err(os_error)
            };
            let verdict = denied_in_net_role(libc::EPERM, &[("spawn /usr/bin/true", &spawn)]);
            if verdict != 0 {
                std::process::exit(verdict);
            }
            let errno = try_exec();
            eprintln!("[selftest] exec /bin/sh: failed, errno {errno}");
            std::process::exit(if errno == libc::EPERM { 0 } else { code::WRONG_ERROR });
        }

        "seatbelt-net-fork" => std::process::exit(denied_in_net_role(libc::EPERM, &[("fork", &try_fork)])),

        // The net profile names the one Mach service it allows, trustd's agent. Next
        // to the general list: the services a network process could come to ask for
        // (trustd's daemon, the keychain, the system's network settings).
        "seatbelt-net-mach-lookup" => {
            let lookup = |name: &str| match try_mach_lookup(name) {
                0 => Ok(()),
                kr => Err(kr),
            };
            let lookups: Vec<_> = MACH_CONTROL_SERVICES
                .iter()
                .copied()
                .chain([
                    "com.apple.trustd",
                    "com.apple.SecurityServer",
                    "com.apple.SystemConfiguration.configd",
                ])
                .filter(|name| {
                    lookup(name)
                        .inspect_err(|kr| eprintln!("[selftest] {name}: skipped, error {kr} before lockdown"))
                        .is_ok()
                })
                .map(|name| (name, move || lookup(name)))
                .collect();
            if lookups.is_empty() {
                eprintln!("[selftest] mach-lookup: no service resolved before lockdown");
                std::process::exit(code::CONTROL_FAILED);
            }
            let attempts: Vec<Attempt> = lookups.iter().map(|(name, f)| (*name, f as _)).collect();
            std::process::exit(denied_in_net_role(BOOTSTRAP_NOT_PRIVILEGED, &attempts))
        }

        // The rlimits are a mechanism entirely separate from Seatbelt and were
        // wholly unverified on macOS. Checks the two caps that actually change
        // a value here - note `RLIMIT_CORE` is deliberately not asserted,
        // because macOS already defaults it to 0 and proving a no-op proves
        // nothing. `RLIMIT_AS` is absent by design (see the backend docs).
        "rlimits" => {
            let nofile_before = rlimit_soft(libc::RLIMIT_NOFILE);
            // SAFETY: PRIO_PROCESS with pid 0 targets this process.
            let prio_before = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            if nofile_before == 128 || prio_before == 10 {
                // Already at the target value: the check below would pass
                // without the call having done anything.
                std::process::exit(code::CONTROL_FAILED);
            }
            if crate::apply_child_rlimits().is_err() {
                std::process::exit(code::WRONG_ERROR);
            }
            let prio_after = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            if rlimit_soft(libc::RLIMIT_NOFILE) != 128 || prio_after != 10 {
                std::process::exit(code::WRONG_VALUE);
            }
            std::process::exit(0);
        }

        // The inbound direction, and the one mechanism here that is not
        // Seatbelt. This verifies only that the kernel *accepts*
        // `PT_DENY_ATTACH` - deliberately a weaker claim than the Linux
        // `no-ptrace` probe makes, and named so it cannot be misread as more.
        "ptrace-deny-accepted" => {
            // SAFETY: PT_DENY_ATTACH takes no addr/data and affects only us.
            let rc = unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) };
            if rc < 0 {
                std::process::exit(code::NOT_DENIED);
            }
            std::process::exit(0);
        }

        // A filesystem service is path-scoped to *its own* directory - the SBPL
        // counterpart of the Linux services' Landlock ruleset. It may read+write
        // inside its declared path but is denied outside, even though the profile
        // is a filesystem-service profile. Mirrors the Linux `service-landlock`
        // probe. The control (both work pre-lockdown) keeps a broken path or a
        // read-only temp dir from passing this vacuously.
        "seatbelt-service-scope" => {
            let dir = std::env::temp_dir().join("gosub-seatbelt-scope");
            let _ = std::fs::create_dir_all(&dir);
            let inside = dir.join("inside.tmp");
            let outside = std::env::temp_dir().join("gosub-seatbelt-outside.tmp");
            let _ = std::fs::write(&outside, b"pre");
            if std::fs::write(&inside, b"x").is_err() || std::fs::read(&outside).is_err() {
                std::process::exit(code::CONTROL_FAILED);
            }

            crate::lock_down_service(
                "probe",
                crate::ServiceCaps {
                    filesystem: true,
                    device: false,
                },
                &[(dir.as_path(), true)],
            );

            // Inside the scope: writing must still work (the allow rule took).
            if let Err(e) = std::fs::write(&inside, b"after") {
                eprintln!(
                    "[selftest] seatbelt-service-scope: inside write DENIED errno={:?} path={}",
                    e.raw_os_error(),
                    inside.display()
                );
                std::process::exit(code::WRONG_VALUE);
            }
            // Outside the scope: reading must be refused with EPERM.
            match std::fs::read(&outside) {
                Ok(_) => std::process::exit(code::NOT_DENIED),
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => std::process::exit(0),
                Err(_) => std::process::exit(code::WRONG_ERROR),
            }
        }

        other => {
            eprintln!("unknown macOS probe: {other}");
            std::process::exit(2);
        }
    }
}

/// The Linux probe set. Each either exits 0 (property holds) or dies on
/// `SIGSYS` (the sandbox killed a forbidden operation), which the harness
/// observes from outside.
///
/// ## Shape note for other platforms
/// The three stat spellings the `path-stat` probes compare before and after
/// lockdown: `stat` by path, `fstat` as glibc 2.36 spells it
/// (`newfstatat(fd, "", AT_EMPTY_PATH)`), and `statx` on the same fd. Each is
/// `Ok` or the errno it failed with.
#[cfg(target_os = "linux")]
fn path_stat_attempts() -> (Result<(), i32>, Result<(), i32>, Result<(), i32>) {
    let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    let verdict = |r: libc::c_long| if r < 0 { Err(errno()) } else { Ok(()) };
    // SAFETY: valid paths and out-structs; fd 2 is open.
    let by_path = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        verdict(libc::stat(c"/etc/passwd".as_ptr(), &mut st) as libc::c_long)
    };
    let by_fd = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        verdict(libc::syscall(
            libc::SYS_newfstatat,
            2,
            c"".as_ptr(),
            &mut st as *mut libc::stat,
            libc::AT_EMPTY_PATH,
        ))
    };
    let by_statx = unsafe {
        let mut stx: libc::statx = std::mem::zeroed();
        verdict(libc::syscall(
            libc::SYS_statx,
            2,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_BASIC_STATS,
            &mut stx as *mut libc::statx,
        ))
    };
    (by_path, by_fd, by_statx)
}

#[cfg(target_os = "linux")]
fn run_platform_probe(probe: &str) {
    // The netns probe must run *before* the seccomp lockdown: verifying the
    // namespace is empty means enumerating interfaces, and a locked-down
    // renderer has no `openat`/`socket` with which to look. It asserts the
    // layer underneath the filter, so it is checked underneath it too.
    // The net role's mode: network kept, everything else fresh. Checked here
    // for the same reason as `netns` (needs files and sockets to look).
    if probe == "net-namespaces" {
        let ns_link = |kind: &str| std::fs::read_link(format!("/proc/self/ns/{kind}")).expect("read ns link");
        let (net0, ipc0, uts0, user0) = (ns_link("net"), ns_link("ipc"), ns_link("uts"), ns_link("user"));
        crate::isolate_namespaces(crate::NamespaceIsolation::KeepNetwork).expect("unshare namespaces");
        assert_eq!(net0, ns_link("net"), "the net role lost its network namespace");
        assert_ne!(ipc0, ns_link("ipc"), "still in the host IPC namespace");
        assert_ne!(uts0, ns_link("uts"), "still in the host UTS namespace");
        assert_ne!(user0, ns_link("user"), "still in the host user namespace");
        // And the network still works from there.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "AF_INET socket refused after unshare");
        std::process::exit(0);
    }

    if probe == "netns" {
        // Read the interface list from procfs, NOT `/sys/class/net`: sysfs
        // reports the namespace it was *mounted* in, so it keeps showing the
        // host's interfaces after an unshare and would make this probe pass
        // vacuously. `/proc/self/net` follows the calling task's netns.
        let interfaces = || -> Vec<String> {
            let dev = std::fs::read_to_string("/proc/self/net/dev").expect("read /proc/self/net/dev");
            let mut names: Vec<String> = dev
                .lines()
                .skip(2) // two header lines
                .filter_map(|l| l.split(':').next())
                .map(|n| n.trim().to_string())
                .collect();
            names.sort();
            names
        };

        let ns_link = |kind: &str| std::fs::read_link(format!("/proc/self/ns/{kind}")).expect("read ns link");
        // `isolate_network` unshares net + ipc + uts together, so all three
        // namespace ids must change - checking only net would miss a regression
        // that dropped ipc/uts from the flag set.
        let (net0, ipc0, uts0) = (ns_link("net"), ns_link("ipc"), ns_link("uts"));
        // A host with only loopback (`--network none`) makes "only lo after the
        // unshare" vacuous, so skip that comparison; the namespace ids still prove
        // the unshare happened.
        let host_has_network = interfaces().len() > 1;
        if !host_has_network {
            eprintln!("[selftest] netns: host has only loopback - skipping the interface comparison");
        }

        crate::isolate_namespaces(crate::NamespaceIsolation::Full).expect("unshare namespaces");

        // The network namespace must actually have changed, and the new one must
        // hold nothing but loopback: no route off this machine exists at all.
        assert_ne!(net0, ns_link("net"), "still in the host network namespace");
        if host_has_network {
            assert_eq!(interfaces(), vec!["lo".to_string()], "netns is not empty");
        }
        // ...and the IPC and UTS namespaces changed too (defense in depth).
        assert_ne!(ipc0, ns_link("ipc"), "still in the host IPC namespace");
        assert_ne!(uts0, ns_link("uts"), "still in the host UTS namespace");
        std::process::exit(0);
    }

    if probe == "pidns" {
        // `isolate_network` also requests a PID namespace, which (because
        // `unshare(CLONE_NEWPID)` is lazy) places the caller's *children* - not
        // the caller - in it. So prove it the way the fork server relies on:
        // after the unshare, a forked child must be PID 1 of a fresh namespace.
        // Best-effort like the real path - where the kernel refused CLONE_NEWPID
        // and it fell back, the child is not PID 1, and we skip (exit 0) rather
        // than fail a host that cannot make PID namespaces.
        crate::isolate_namespaces(crate::NamespaceIsolation::Full).expect("unshare namespaces");
        // SAFETY: single-threaded probe; child runs only getpid + _exit.
        match unsafe { libc::fork() } {
            -1 => {
                eprintln!("[selftest] pidns: fork failed: {}", std::io::Error::last_os_error());
                std::process::exit(1);
            }
            0 => {
                // Raw getpid (not glibc's possibly-cached wrapper): 1 ⇒ we are
                // init of a fresh PID namespace. Carry the answer in the code.
                let pid = unsafe { libc::syscall(libc::SYS_getpid) };
                unsafe { libc::_exit(if pid == 1 { 0 } else { 40 }) };
            }
            child => {
                let mut st = 0;
                if unsafe { libc::waitpid(child, &mut st, 0) } != child {
                    eprintln!("[selftest] pidns: could not reap the child");
                    std::process::exit(1);
                }
                match libc::WEXITSTATUS(st) {
                    0 => {
                        eprintln!("[selftest] pidns: child is PID 1 of a fresh namespace (ok)");
                        std::process::exit(0);
                    }
                    40 => {
                        eprintln!("[selftest] pidns: CLONE_NEWPID unavailable (fell back) — skipping");
                        std::process::exit(0);
                    }
                    other => {
                        eprintln!("[selftest] pidns: unexpected child exit {other}");
                        std::process::exit(1);
                    }
                }
            }
        }
    }

    // Also pre-lockdown, for the same reason: `prctl` is not on the allowlist,
    // so `PR_GET_DUMPABLE` after lockdown would itself be a fatal SIGSYS.
    if probe == "no-ptrace" {
        // Prove the property itself - that a `PTRACE_ATTACH` is refused -
        // rather than just reading back the flag we set. The attach has to run
        // parent→child: Yama's default `ptrace_scope=1` permits tracing only
        // descendants, so a child attaching to its parent would fail for
        // reasons that have nothing to do with the dumpable flag and the test
        // would pass vacuously.
        drop_effective_ptrace_capability();
        assert!(
            attach_refused(false).is_none(),
            "control: an unprotected child should be traceable"
        );
        let errno = attach_refused(true).expect("a non-dumpable child must refuse PTRACE_ATTACH");
        assert_eq!(errno, libc::EPERM, "expected EPERM, got errno {errno}");
        std::process::exit(0);
    }

    // The broker's *loose* Landlock: read/exec anywhere, write only beneath the
    // temp dir. Runs before any seccomp lockdown (it needs `openat` to test file
    // writes). Prove both halves - a write inside temp succeeds, a write outside
    // is denied (`EACCES`) - with a control that shows the outside write worked
    // *before* lockdown, so the denial is Landlock's and not a plain permission
    // error. Skips cleanly where Landlock is unavailable, like the service probe.
    if probe == "broker-landlock" {
        if !crate::landlock_available() {
            eprintln!("[selftest] landlock unavailable — skipping");
            std::process::exit(0);
        }
        let inside = std::env::temp_dir().join("gosub-broker-inside.tmp");
        // Outside temp: the cwd the probe was spawned from (the crate root),
        // which the user can normally write - a real control, not `/`.
        let outside = std::env::current_dir()
            .unwrap_or_else(|_| "/".into())
            .join("gosub-broker-outside.tmp");

        let control_ok = std::fs::write(&outside, b"pre").is_ok();
        let _ = std::fs::remove_file(&outside);

        crate::lock_down_broker(&[]);

        let inside_ok = std::fs::write(&inside, b"x").is_ok();
        let _ = std::fs::remove_file(&inside);
        let outside_denied = match std::fs::write(&outside, b"x") {
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => true,
            Ok(()) => {
                let _ = std::fs::remove_file(&outside); // Landlock didn't bind — clean up
                false
            }
            Err(_) => false,
        };
        eprintln!(
            "[selftest] broker-landlock: control_ok={control_ok} inside_ok={inside_ok} \
             outside_denied={outside_denied}"
        );
        std::process::exit(if control_ok && inside_ok && outside_denied {
            0
        } else {
            1
        });
    }

    // The broker's deny-list must bind: `ptrace` is on it, so any call is a
    // fatal SIGSYS. `PTRACE_TRACEME` needs no target and would ordinarily
    // succeed, so surviving the call means the deny-list did not bind. The
    // positive case is the multi-process demo itself (spawns, execs, opens).
    if probe == "broker-seccomp" {
        crate::lock_down_broker(&[]);
        // SAFETY: a plain ptrace request; the point is that the syscall is trapped
        // before it returns, not what it would have done.
        unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
        eprintln!("[selftest] broker-seccomp: ptrace was NOT denied — deny-list did not bind");
        std::process::exit(1);
    }

    // The deny-list must close the *fd-based* mount API too, not only the classic
    // `mount`/`pivot_root` - otherwise a compromised broker could `fsopen`+
    // `fsmount`+`move_mount` its way to the same escape. `fsopen` is on the list,
    // so a raw call to it is a fatal `SIGSYS`; reaching the line past it means the
    // new mount API was left open, and we exit non-zero to say so.
    if probe == "broker-seccomp-mount" {
        crate::lock_down_broker(&[]);
        // SAFETY: a raw `fsopen` with a dummy fs name; the point is that the
        // syscall traps before it returns, not what it would have opened.
        let name = b"tmpfs\0";
        unsafe { libc::syscall(libc::SYS_fsopen, name.as_ptr(), 0u32) };
        eprintln!(
            "[selftest] broker-seccomp-mount: fsopen was NOT denied — the fd-based mount API is not on the deny-list"
        );
        std::process::exit(1);
    }

    // io_uring queues operations the per-syscall filter never sees, so the
    // deny-list closes its setup call: a raw `io_uring_setup` is a fatal
    // `SIGSYS`, and reaching the line past it means the ring could be built.
    if probe == "broker-seccomp-io-uring" {
        crate::lock_down_broker(&[]);
        // SAFETY: a raw `io_uring_setup` with a null params pointer; the point
        // is that the syscall traps before it returns.
        unsafe { libc::syscall(libc::SYS_io_uring_setup, 1u32, std::ptr::null_mut::<libc::c_void>()) };
        eprintln!("[selftest] broker-seccomp-io-uring: io_uring_setup was NOT denied");
        std::process::exit(1);
    }

    // The x32 ABI is a second number for every syscall, which a deny-list does
    // not name: any call with the x32 bit is a fatal `SIGSYS`. `getpid` under
    // it would return (an x32 kernel) or fail with ENOSYS (none); reaching the
    // line past it either way means the x32 range is open.
    #[cfg(target_arch = "x86_64")]
    if probe == "broker-seccomp-x32" {
        crate::lock_down_broker(&[]);
        const X32_SYSCALL_BIT: libc::c_long = 0x4000_0000;
        // SAFETY: a raw `getpid` through the x32 table; no arguments, no effect.
        unsafe { libc::syscall(libc::SYS_getpid | X32_SYSCALL_BIT) };
        eprintln!("[selftest] broker-seccomp-x32: an x32 syscall was NOT denied");
        std::process::exit(1);
    }

    // cgroup v2 per-child memory bound: place this process in a child cgroup with
    // a known `memory.max` and read it back, proving the limit actually binds.
    // Best-effort like the Landlock probes - where cgroup v2 memory delegation is
    // unavailable (a shared login/tmux scope, no `Delegate=yes`), it skips (exit
    // 0) rather than failing an untestable host. Run under a delegated scope
    // (`systemd-run --user -p Delegate=yes --scope …`) to exercise the real path.
    // The self-capturing crash reporter must fire *and* still let the process
    // die with the original signal. Under the renderer lockdown (so this also
    // proves the handler works within the seccomp filter - it uses only `write`
    // + `sigaction`, and re-dies by restoring `SIG_DFL` and returning rather than
    // a filter-blocked `tgkill`), dereference a null pointer to raise SIGSEGV.
    // The handler writes a `[crash]` line, restores the default, and returns; the
    // faulting instruction re-executes and the process dies with SIGSEGV, which
    // the parent observes. Reaching the line below would mean the fault was
    // swallowed - a bug.
    if probe == "crash-report" {
        crate::lock_down_renderer();
        // SAFETY: an intentional wild read of address 0 to trigger SIGSEGV;
        // `read_volatile` is not optimized away.
        let _ = unsafe { std::ptr::read_volatile(std::ptr::null::<u8>()) };
        eprintln!("[selftest] crash-report: SIGSEGV did not terminate the process");
        std::process::exit(1);
    }

    if probe == "cgroup-memory-limit" {
        const WANT: u64 = 64 * 1024 * 1024;
        match crate::cgroup_confine_self(WANT) {
            None => {
                eprintln!("[selftest] cgroup v2 memory delegation unavailable — skipping");
                std::process::exit(0);
            }
            Some(Ok(got)) if got == WANT => {
                eprintln!("[selftest] cgroup-memory-limit: memory.max read back {got} (ok)");
                std::process::exit(0);
            }
            Some(Ok(got)) => {
                eprintln!("[selftest] cgroup-memory-limit: memory.max was {got}, wanted {WANT}");
                std::process::exit(1);
            }
            Some(Err(e)) => {
                eprintln!("[selftest] cgroup-memory-limit: could not apply the limit ({e})");
                std::process::exit(1);
            }
        }
    }

    // Fork-server probes: this role's filter is not the renderer's, and it is
    // inherited by every renderer forked under it - so it gets its own
    // lockdown here rather than falling through to `lock_down_renderer`.
    // Service-filter probes: each confines itself with a service filter, then
    // tests one syscall. They run before the renderer lockdown below because
    // they need a *different* filter (a superset of the baseline).
    if let Some(op) = probe.strip_prefix("service-") {
        use crate::ServiceCaps;
        match op {
            // The filesystem filter must permit `openat` - the whole reason a
            // storage/font service is a separate process. Allowed = the syscall
            // returns (fd or errno) rather than a fatal SIGSYS; clean exit.
            "fs-openat" => {
                crate::lock_down_service(
                    "probe",
                    ServiceCaps {
                        filesystem: true,
                        device: false,
                    },
                    &[(std::path::Path::new("/dev/null"), false)],
                );
                // SAFETY: a NUL-terminated path and standard open flags.
                let fd = unsafe { libc::openat(libc::AT_FDCWD, c"/dev/null".as_ptr(), libc::O_RDONLY) };
                if fd >= 0 {
                    unsafe { libc::close(fd) };
                }
                std::process::exit(0);
            }
            // ...but it is a *superset of the baseline*, not a blank cheque:
            // network is still denied. Reached (clean exit) only if the filter
            // wrongly allowed `socket`; otherwise SIGSYS.
            "fs-no-socket" => {
                crate::lock_down_service(
                    "probe",
                    ServiceCaps {
                        filesystem: true,
                        device: false,
                    },
                    &[(std::path::Path::new("/dev/null"), false)],
                );
                // SAFETY: obtaining a socket; expected to be fatal.
                let _ = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
                std::process::exit(0);
            }
            // The device filter must permit `ioctl` (how a real audio/GPU
            // service drives its device). An unsupported request returns ENOTTY
            // rather than being killed; clean exit = the syscall was allowed.
            // A device role needs Landlock (its device opens read-write), so
            // like the Landlock probes this skips where the kernel lacks it.
            "device-ioctl" => {
                if !crate::landlock_available() {
                    eprintln!("[selftest] landlock unavailable on this kernel — skipping");
                    std::process::exit(0);
                }
                crate::lock_down_service(
                    "probe",
                    ServiceCaps {
                        filesystem: false,
                        device: true,
                    },
                    &[(std::path::Path::new("/dev/null"), true)],
                );
                let mut winsz: libc::winsize = unsafe { std::mem::zeroed() };
                // SAFETY: TIOCGWINSZ with a valid out-struct; fd 2 may not be a
                // tty, in which case it errors - which is fine, we only need the
                // syscall to be permitted rather than killed.
                let _ = unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut winsz) };
                std::process::exit(0);
            }
            // `openat` with no path to scope it to must refuse to start (exit 1)
            // for a filesystem and for a device service alike; reaching the exit
            // below means the lockdown ran with an unbounded grant.
            "fs-unscoped" | "device-unscoped" => {
                crate::lock_down_service(
                    "probe",
                    ServiceCaps {
                        filesystem: op == "fs-unscoped",
                        device: op == "device-unscoped",
                    },
                    &[],
                );
                std::process::exit(0);
            }
            // Landlock: the path-level confinement seccomp cannot do. Scoped to
            // a temp dir, the service may open files *inside* it but is denied
            // (EACCES) *outside* - even though seccomp still permits `openat`.
            // Skips cleanly where Landlock is unavailable (kernel/config), like
            // the macOS ptrace probe, so it never fails for an untestable host.
            "landlock" => {
                if !crate::landlock_available() {
                    eprintln!("[selftest] landlock unavailable on this kernel — skipping");
                    std::process::exit(0);
                }
                let dir = std::env::temp_dir().join("gosub-ll-probe");
                let _ = std::fs::create_dir_all(&dir);
                let inside = dir.join("inside.tmp");
                // A file *outside* the ruleset, created before lockdown so it
                // certainly exists (an EACCES below is Landlock, not ENOENT).
                let outside = std::env::temp_dir().join("gosub-ll-outside.tmp");
                let _ = std::fs::write(&outside, b"pre");

                crate::lock_down_service(
                    "probe",
                    ServiceCaps {
                        filesystem: true,
                        device: false,
                    },
                    &[(dir.as_path(), true)],
                );

                // Inside the scope: creating/writing must work.
                let ok_inside = std::fs::write(&inside, b"x").is_ok();
                // Outside the scope: reading must be refused with EACCES.
                let denied_outside = matches!(
                    std::fs::read(&outside),
                    Err(e) if e.raw_os_error() == Some(libc::EACCES)
                );
                eprintln!("[selftest] landlock: inside_ok={ok_inside} outside_denied={denied_outside}");
                std::process::exit(if ok_inside && denied_outside { 0 } else { 1 });
            }
            other => {
                eprintln!("unknown service probe: {other}");
                std::process::exit(2);
            }
        }
    }

    // The read-only-opens pre-filter alone (no Landlock, no main filter): a
    // write-only, a read-write, a creating and a truncating open are refused
    // with EACCES, while a plain read still opens. Exit 0 = all four refused
    // and the read allowed; 1 = something got through.
    #[cfg(target_os = "linux")]
    if probe == "read-only-opens" {
        let target = std::env::temp_dir().join(format!("gosub-ro-probe-{}", std::process::id()));
        let _ = std::fs::write(&target, b"keep");
        crate::make_opens_read_only();
        let path = std::ffi::CString::new(target.as_os_str().as_encoded_bytes()).expect("no NUL in temp path");
        let refused = |flags: libc::c_int| -> bool {
            // SAFETY: a NUL-terminated path; an fd that opened is closed again.
            let fd = unsafe { libc::openat(libc::AT_FDCWD, path.as_ptr(), flags, 0o600) };
            if fd >= 0 {
                unsafe { libc::close(fd) };
                return false;
            }
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES)
        };
        let writes_refused = refused(libc::O_WRONLY)
            && refused(libc::O_RDWR)
            && refused(libc::O_RDONLY | libc::O_CREAT)
            && refused(libc::O_RDONLY | libc::O_TRUNC);
        let read_allowed = std::fs::read(&target).is_ok_and(|b| b == b"keep");
        std::process::exit(if writes_refused && read_allowed { 0 } else { 1 });
    }

    // A child of a broker run under `nice -n 15` starts nicer than the target
    // of 10: applying the child limits must succeed and leave it at 15, not
    // fail on the privileged step back down. Exit 0 = both hold.
    #[cfg(target_os = "linux")]
    if probe == "nicer-than-target" {
        // SAFETY: PRIO_PROCESS with pid 0 targets this process.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 15) };
        let applied = crate::apply_child_rlimits().is_ok();
        // SAFETY: as above.
        let now = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        std::process::exit(if applied && now == 15 { 0 } else { 1 });
    }

    if let Some(op) = probe.strip_prefix("forkserver-") {
        crate::lock_down_fork_server();
        match op {
            // The positive case, and the one that actually bites: this filter
            // is inherited across `fork`, so anything it forgets kills the
            // renderer instead of the fork server. Forking, reaping, and the
            // `F_DUPFD_CLOEXEC` a child needs to split its endpoint before its
            // own lockdown must all still work. Clean exit = pass.
            "can-fork" => unsafe {
                let pid = libc::fork();
                assert!(pid >= 0, "fork refused under the fork-server filter");
                if pid == 0 {
                    libc::_exit(0);
                }
                let mut status = 0;
                assert_eq!(libc::waitpid(pid, &mut status, 0), pid, "cannot reap");
                // What `Endpoint::from_channel` does in a freshly forked child.
                let dup = libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 0);
                assert!(dup >= 0, "endpoint split would fail in a forked child");
                std::process::exit(0);
            },

            // The canary must *detect*, not merely pass. Runs it against a
            // filter with one syscall deliberately removed; the canary is
            // expected to abort the process, so a clean exit here is a failure.
            "canary-gap" => crate::canary_must_detect_a_missing_syscall(),

            // The fork server forks; it never execs. Reached only if the
            // allowlist let `execve` through.
            "no-exec" => unsafe {
                let path = b"/bin/true\0";
                let argv = [path.as_ptr().cast::<libc::c_char>(), std::ptr::null()];
                let _ = libc::execve(
                    path.as_ptr().cast::<libc::c_char>(),
                    argv.as_ptr(),
                    [std::ptr::null()].as_ptr(),
                );
                std::process::exit(0);
            },

            // It talks only on the control fd it was handed. A new socket must
            // be fatal, exactly as for a renderer.
            "no-socket" => unsafe {
                let _ = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
                std::process::exit(0);
            },

            // A plain fork is allowed (see `can-fork`), but a `clone` that
            // unshares a namespace is not: with `clone3` ENOSYS'd, the
            // register-visible `clone` flags are masked against
            // CLONE_NEW*/CLONE_THREAD/CLONE_VM. A CLONE_NEWUSER clone must trap
            // with SIGSYS before the kernel checks userns permissions; a clean
            // exit means the mask let a dangerous flag through.
            "no-newuser-clone" => unsafe {
                // Raw `clone` with SIGCHLD (fork semantics) so a NULL stack is a
                // copy-on-write fork; `flags` is arg 0 on both x86_64 and
                // aarch64. If the filter works this never returns.
                let flags = (libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_long;
                let ret = libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0);
                if ret == 0 {
                    libc::_exit(0); // the child, if the clone wrongly succeeded
                }
                std::process::exit(0); // parent reached here → not denied
            },

            // The fork server shares the host PID namespace with the broker, so
            // its `tgkill` is pinned to its own pid like every other role's.
            // pid 1: EPERM if the filter let it through, never a real kill.
            "no-tgkill-other" => unsafe {
                let _ = libc::syscall(libc::SYS_tgkill, 1, 1, libc::SIGSYS);
                std::process::exit(0);
            },

            // The pin above also refuses a forked child's re-raise (the child
            // has another pid). That refusal must trap once more and still end
            // the child by SIGSYS, not let it resume. Exit 0 = died by SIGSYS.
            "child-sigsys" => unsafe {
                let pid = libc::fork();
                assert!(pid >= 0, "fork refused under the fork-server filter");
                if pid == 0 {
                    let _ = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
                    libc::_exit(0);
                }
                let mut status = 0;
                assert_eq!(libc::waitpid(pid, &mut status, 0), pid, "cannot reap");
                let by_sigsys = libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS;
                std::process::exit(if by_sigsys { 0 } else { 1 });
            },

            other => {
                eprintln!("unknown fork-server probe: {other}");
                std::process::exit(2);
            }
        }
    }

    // The whole escape audit under one role's real lockdown: prints the
    // report, exits 3 on any violated expectation. The renderer and net rows
    // run the audit exactly as an engine child would.
    if let Some(role) = probe.strip_prefix("audit-") {
        use crate::audit::{run, Role};
        // An engine child gets the spawner's allowlisted environment; this
        // probe was started by a test with the test's. Same reduction, done
        // here (single-threaded still), so the audit's environment row
        // measures the lockdown and not the test runner.
        let foreign: Vec<std::ffi::OsString> = std::env::vars_os()
            .filter(|(k, _)| !k.to_str().is_some_and(crate::spawn::env_kept))
            .map(|(k, _)| k)
            .collect();
        for key in foreign {
            // Sound here: no other thread exists yet to read the environment.
            std::env::remove_var(key);
        }
        // Likewise the descriptors: an engine child gets only the links its
        // spawner named (everything else is close-on-exec before the exec);
        // this probe inherits whatever the test runner had open - CI runners
        // leak pipes into every process they start. The probe holds no link,
        // so everything beyond 0-2 goes, and the audit's fd row measures the
        // lockdown and not the runner.
        {
            const CLOSE_RANGE_FIRST: u32 = 3;
            // SAFETY: close_range(3, ~0, 0) closes descriptors this process owns
            // and nothing else; a kernel without it (pre-5.9) answers ENOSYS,
            // and the loop below does the same by hand.
            if unsafe { libc::syscall(libc::SYS_close_range, CLOSE_RANGE_FIRST, u32::MAX, 0u32) } < 0 {
                for fd in CLOSE_RANGE_FIRST as libc::c_int..1024 {
                    // SAFETY: closing a descriptor number; a closed one is EBADF.
                    unsafe { libc::close(fd) };
                }
            }
        }
        let (role, own) = match role {
            "renderer" => {
                crate::lock_down_renderer();
                (Role::Renderer, Vec::new())
            }
            "net" => {
                // As the network process does: the resolver and trust-store paths.
                let paths = crate::net_filesystem_paths();
                let allow: Vec<(&std::path::Path, bool)> = paths.iter().map(|p| (p.as_path(), false)).collect();
                crate::scope_net_filesystem(&allow);
                crate::lock_down_net();
                (Role::Net, Vec::new())
            }
            "service" => {
                let dir = std::env::temp_dir().join(format!("gosub-audit-service-{}", std::process::id()));
                std::fs::create_dir_all(&dir).expect("service dir");
                let dir = std::fs::canonicalize(&dir).expect("canonical");
                crate::lock_down_service(
                    "storage",
                    crate::ServiceCaps {
                        filesystem: true,
                        device: false,
                    },
                    &[(dir.as_path(), true)],
                );
                (Role::Storage, vec![dir])
            }
            other => {
                eprintln!("unknown audit probe: {other}");
                std::process::exit(2);
            }
        };
        let report = run(role, &own);
        eprint!("{}", report.render());
        std::process::exit(if report.violations().is_empty() { 0 } else { 3 });
    }

    // The order the network process depends on: `scope_net_filesystem` binds
    // the thread that applies it and the threads created after it - the
    // runtime's workers, where every response is parsed - and never a thread
    // that already exists. Both halves are measured, from the threads
    // themselves: one started after the scope is refused a file outside it;
    // one started before, and kept waiting across the scope, still reads it.
    // The second half is the control: without it a pass could mean the
    // kernel binds every thread and the ordering was never what mattered.
    // Skips cleanly where Landlock is unavailable, like the service probe.
    if probe == "net-thread-landlock" {
        if !crate::landlock_available() {
            eprintln!("[selftest] landlock unavailable on this kernel — skipping");
            std::process::exit(0);
        }
        let open_passwd = || {
            std::fs::File::open("/etc/passwd")
                .map(drop)
                .map_err(|e| e.raw_os_error())
        };

        // Parked before the scope, released after it: an EACCES here would
        // mean the scope reached a thread it was never applied on.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (early_tx, early_rx) = std::sync::mpsc::channel();
        let early = std::thread::spawn(move || {
            let _ = release_rx.recv();
            let _ = early_tx.send(open_passwd());
        });

        crate::scope_net_filesystem(&[]);
        crate::lock_down_net();

        let late = std::thread::spawn(open_passwd)
            .join()
            .expect("thread creation failed under the net filter");
        let _ = release_tx.send(());
        let early_result = early_rx.recv().expect("the pre-scope thread sent no result");
        let _ = early.join();

        let late_denied = late == Err(Some(libc::EACCES));
        let early_ok = early_result.is_ok();
        eprintln!("[selftest] net-thread-landlock: after_scope={late:?} before_scope={early_result:?}");
        std::process::exit(match (late_denied, early_ok) {
            (true, true) => 0,
            // The hole the network process had: a thread created before the
            // scope would read anything, and the runtime's workers were such
            // threads.
            (false, _) => 1,
            // The control failed: the scope bound a thread that predates it.
            // Not a weaker sandbox, but a kernel whose Landlock no longer
            // behaves as this probe, and the ordering it checks, assume.
            (true, false) => 90,
        });
    }

    if let Some(probe) = probe.strip_prefix("net-") {
        // A terminal to aim at, opened while that is still allowed: a pty
        // master answers the terminal requests a tty does. Its control - the
        // request succeeds before the lockdown - is what makes the refusal
        // below the filter's and not the descriptor's.
        let pty = if probe == "ioctl-terminal" {
            // SAFETY: posix_openpt returns a new descriptor or -1; tcgetattr
            // writes into a valid termios.
            unsafe {
                let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(fd >= 0, "no pty to test with");
                let mut tio: libc::termios = std::mem::zeroed();
                assert_eq!(
                    libc::ioctl(fd, libc::TCGETS, &mut tio),
                    0,
                    "control: TCGETS failed before lockdown"
                );
                fd
            }
        } else {
            -1
        };
        crate::scope_net_filesystem(&[]);
        crate::lock_down_net();
        match probe {
            // Terminal requests are refused with ENOTTY - TIOCSTI above all,
            // which queues input into whatever shell owns the terminal - while
            // the socket requests std and the resolver make still work.
            "ioctl-terminal" => unsafe {
                let mut tio: libc::termios = std::mem::zeroed();
                assert_eq!(
                    libc::ioctl(pty, libc::TCGETS, &mut tio),
                    -1,
                    "TCGETS reached the terminal"
                );
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOTTY));
                let byte: libc::c_char = b'x' as libc::c_char;
                assert_eq!(
                    libc::ioctl(pty, libc::TIOCSTI, &byte),
                    -1,
                    "TIOCSTI reached the terminal"
                );
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOTTY));
                let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
                assert!(sock >= 0, "AF_INET refused");
                let mut pending: libc::c_int = -1;
                assert_eq!(libc::ioctl(sock, libc::FIONREAD, &mut pending), 0, "FIONREAD refused");
                let mut blocking: libc::c_int = 0;
                assert_eq!(libc::ioctl(sock, libc::FIONBIO, &mut blocking), 0, "FIONBIO refused");
                assert_eq!(libc::ioctl(sock, libc::FIOCLEX), 0, "FIOCLEX refused");
                std::process::exit(0);
            },
            // Threads yes (the runtime needs them)...
            "thread" => {
                let joined = std::thread::spawn(|| 40 + 2).join();
                assert_eq!(joined.ok(), Some(42), "thread creation failed under the net filter");
                std::process::exit(0);
            }
            // ...new namespaces no: `clone` is flag-filtered like the fork server's.
            "clone-newuser" => unsafe {
                let flags = (libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_long;
                let ret = libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0);
                if ret == 0 {
                    libc::_exit(0);
                }
                std::process::exit(0);
            },
            // Outside the internet families the call fails, quietly: the
            // resolver probes nscd's unix socket and must not die for it.
            "socket-af-unix" => unsafe {
                let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                assert_eq!(fd, -1, "AF_UNIX socket was created in the net role");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EAFNOSUPPORT),
                    "wrong errno"
                );
                let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, 0);
                assert_eq!(fd, -1, "AF_NETLINK socket was created in the net role");
                std::process::exit(0);
            },
            // `access` fails quietly too, for a path that is there and readable:
            // `nss-myhostname` calls it and must not die for it.
            "access" => unsafe {
                let root = c"/".as_ptr();
                let refused = |call: &str, ret: libc::c_long| {
                    let errno = std::io::Error::last_os_error().raw_os_error();
                    assert_eq!((ret, errno), (-1, Some(libc::EACCES)), "{call} was not refused");
                };
                #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
                refused("access", libc::syscall(libc::SYS_access, root, libc::F_OK));
                refused(
                    "faccessat",
                    libc::syscall(libc::SYS_faccessat, libc::AT_FDCWD, root, libc::F_OK),
                );
                refused(
                    "faccessat2",
                    libc::syscall(libc::SYS_faccessat2, libc::AT_FDCWD, root, libc::F_OK, 0),
                );
                std::process::exit(0);
            },
            // The positive half: the families it exists for still work.
            "socket-inet" => unsafe {
                assert!(
                    libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) >= 0,
                    "AF_INET refused"
                );
                assert!(
                    libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) >= 0,
                    "AF_INET6 refused"
                );
                std::process::exit(0);
            },
            other => {
                eprintln!("unknown net probe: {other}");
                std::process::exit(2);
            }
        }
    }

    // The control for `path-stat`: the same calls before any lockdown must
    // all succeed, or a refusal below would prove nothing.
    if probe == "path-stat-control" {
        let (by_path, by_fd, by_statx) = path_stat_attempts();
        assert_eq!(by_path, Ok(()), "stat by path failed before lockdown");
        assert_eq!(by_fd, Ok(()), "fstat spelled newfstatat failed before lockdown");
        assert!(by_statx.is_ok(), "statx failed before lockdown: {by_statx:?}");
        std::process::exit(0);
    }

    // Drop to the renderer's privileges, exactly as a real renderer does.
    crate::lock_down_renderer();

    match probe {
        // The sandbox must NOT kill an allowed program: only reads/writes on
        // existing fds, memory, and exit. Clean exit = pass.
        "baseline" => std::process::exit(0),

        // Metadata by path is refused with EPERM - not fatal, a library's
        // `exists()` probe on page input must not take the process down -
        // while `fstat` in glibc 2.36's `newfstatat(AT_EMPTY_PATH)` spelling
        // is served, and `statx` gets the ENOSYS that sends Rust's std and
        // glibc to their `fstat` fallbacks. Clean exit = pass.
        "path-stat" => {
            let (by_path, by_fd, by_statx) = path_stat_attempts();
            assert_eq!(by_path, Err(libc::EPERM), "stat by path was not refused with EPERM");
            assert_eq!(by_fd, Ok(()), "fstat spelled newfstatat(AT_EMPTY_PATH) was refused");
            assert_eq!(by_statx, Err(libc::ENOSYS), "statx did not get ENOSYS");
            // And the std path a renderer actually takes: a `File`'s metadata
            // (statx, then the fstat fallback) works; `Path::exists` is false.
            {
                use std::os::fd::FromRawFd as _;
                // SAFETY: fd 2 is open and outlives this borrow; never closed here.
                let own = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(2) });
                own.metadata().expect("File::metadata under the renderer filter");
            }
            assert!(
                !std::path::Path::new("/etc/passwd").exists(),
                "Path::exists reached the host"
            );
            std::process::exit(0);
        }

        // What a script engine reaches for in a renderer: `uname` answers,
        // `pkey_alloc` is ENOSYS as on a kernel without protection keys, and
        // the files it probes are refused with EACCES rather than a kill.
        // Clean exit = pass.
        "script-probes" => {
            let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            // SAFETY: plain syscalls on constants and a local buffer.
            unsafe {
                let mut name: libc::utsname = std::mem::zeroed();
                assert_eq!(libc::uname(&mut name), 0, "uname was refused");
                assert_eq!(libc::syscall(libc::SYS_pkey_alloc, 0, 0), -1, "pkey_alloc gave a key");
                assert_eq!(errno(), libc::ENOSYS, "pkey_alloc was not ENOSYS");
                for path in [
                    c"/proc/self/maps",
                    c"/etc/localtime",
                    c"/sys/devices/system/cpu/cpu0/tsc_freq_khz",
                    c"/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq",
                ] {
                    assert_eq!(libc::open(path.as_ptr(), libc::O_RDONLY), -1, "{path:?} was opened");
                    assert_eq!(errno(), libc::EACCES, "{path:?} was not refused with EACCES");
                }
            }
            std::process::exit(0);
        }

        // ...and only those: any other path is still fatal. We reach the
        // exit only if the open was let through or answered.
        "script-probe-other-path" => unsafe {
            libc::open(c"/proc/self/mapsx".as_ptr(), libc::O_RDONLY);
            std::process::exit(0);
        },

        // The two-step deadline, first step: the handler is called while the
        // work runs, and the work goes on. Clean exit = pass.
        "soft-deadline" => {
            static EXPIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            fn expired() {
                EXPIRED.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let grace = std::time::Duration::from_secs(30);
            crate::arm_soft_deadline(std::time::Duration::from_millis(50), grace, expired).expect("arm");
            let started = std::time::Instant::now();
            while !EXPIRED.load(std::sync::atomic::Ordering::SeqCst) {
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(10),
                    "the handler never ran"
                );
                std::hint::spin_loop();
            }
            crate::disarm_deadline();
            std::process::exit(0);
        }

        // Second step: a handler that never returns does not save the
        // process. Killed by SIGALRM = pass; the exit is never reached.
        "soft-deadline-ignored" => {
            fn expired() {
                loop {
                    std::hint::spin_loop();
                }
            }
            let grace = std::time::Duration::from_millis(200);
            crate::arm_soft_deadline(std::time::Duration::from_millis(50), grace, expired).expect("arm");
            loop {
                std::hint::spin_loop();
            }
        }

        // W^X: turning writable memory executable must be fatal. We reach the
        // exit only if the argument filter FAILED to trap the PROT_EXEC.
        "mprotect-exec" => unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            let _ = libc::mprotect(p, 4096, libc::PROT_READ | libc::PROT_EXEC);
            std::process::exit(0);
        },

        // Network: a renderer has no socket family, so obtaining a socket must
        // be fatal. Reached only if the allowlist let it through.
        "socket" => unsafe {
            let _ = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            std::process::exit(0);
        },

        // `tgkill` exists for the SIGSYS re-raise and nothing else: another
        // process as target must trap, even with the permitted signal.
        "tgkill-other-process" => unsafe {
            // pid 1: EPERM if the filter let it through, never a real kill.
            let _ = libc::syscall(libc::SYS_tgkill, 1, 1, libc::SIGSYS);
            std::process::exit(0);
        },

        // The full shared-memory tile producer dance (memfd_create, ftruncate,
        // mmap write, munmap, fcntl F_ADD_SEALS) must survive the sandbox -
        // it's how a confined renderer ships every frame. Clean exit = pass.
        "memfd-seal" => {
            gosub_ipc::shm::create_sealed_tile(64, 64, |buf| buf.fill(0xCD)).expect("sealed tile under sandbox");
            std::process::exit(0);
        }

        // fcntl is allowed *only* for the seal commands; any other command -
        // here F_DUPFD, an fd-fabrication primitive - must be fatal. Reached
        // only if the argument filter failed.
        "fcntl-dupfd" => unsafe {
            let _ = libc::fcntl(2, libc::F_DUPFD, 0);
            std::process::exit(0);
        },

        // The full ring-buffer dance (memfd + size seals, RW mapping, cursor
        // atomics, drain) must survive the sandbox - it's how a confined
        // renderer receives every large fetch body. Single-threaded (the
        // sandbox has no clone), so the body must fit the window: write it
        // all, finish, then consume. Clean exit = pass.
        "ring" => {
            let (mut producer, fd) =
                gosub_ipc::ring::RingProducer::create(64 * 1024).expect("ring create under sandbox");
            let body: Vec<u8> = (0..16 * 1024).map(|i| (i % 251) as u8).collect();
            producer.write_all(&body).expect("ring write under sandbox");
            producer.finish();
            let got = gosub_ipc::ring::consume(fd, body.len() as u64).expect("ring consume under sandbox");
            assert_eq!(got, body, "ring bytes corrupted under sandbox");
            std::process::exit(0);
        }

        other => {
            eprintln!("unknown selftest probe: {other}");
            std::process::exit(2);
        }
    }
}
