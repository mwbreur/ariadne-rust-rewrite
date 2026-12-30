//! Native OS sandbox for `run_terminal`-style child execution (Wave 7, issue #31).
//!
//! On Linux, [`spawn_sandboxed`] launches a child behind layered kernel
//! isolation and reports exactly what was enforced:
//!
//! - **namespaces** — user + mount (`unshare`, uid/gid mapped to the caller so
//!   file access keeps working, `MS_PRIVATE|MS_REC` on `/` so nothing
//!   propagates back to the host mount tree) **plus a dedicated empty network
//!   namespace when the policy denies network** (issue #44). When the network is
//!   allowed the child *shares the host net namespace* and the enforcement
//!   report says so (`network_isolated: false`) — isolation is never claimed
//!   for that case;
//! - **rlimits** — `RLIMIT_NPROC` / `RLIMIT_FSIZE` / `RLIMIT_CPU` (opt-in via
//!   policy), capped at the inherited hard limit and re-read to verify;
//! - **no-new-privs** — `prctl(PR_SET_NO_NEW_PRIVS)` before seccomp so setuid
//!   binaries cannot escalate inside the sandbox;
//! - **landlock** — default-deny filesystem: only policy directories (plus an
//!   opt-out read-only *system baseline* of `/bin`, `/lib`, … needed to exec
//!   anything at all) are reachable, writes confined to `write_dirs`;
//! - **seccomp-bpf** — hand-assembled classic-BPF filter killing process
//!   escapes (`ptrace`, `mount`, `unshare`, `setns`, `bpf`, `io_uring*`,
//!   module loading, …) and, when the policy forbids network, the socket
//!   syscalls; wrong-architecture syscalls are killed too;
//! - **env strip** — for Restricted/Sandboxed only the hygiene allow-list (+
//!   `PATH`/`HOME`/locale basics) reaches the child.
//!
//! The child writes its enforcement report over a CLOEXEC pipe before exec, so
//! the parent verifies what was *actually* enforced rather than what was asked.
//! **Fail-closed**: when a mechanism required by the profile cannot be
//! established and `policy.fail_closed` is set, the child refuses to exec and
//! the parent receives [`SandboxError::Refused`] — never a silent downgrade.
//!
//! Profile matrix:
//! - `Full` — behaves exactly as before: no namespaces, no landlock/seccomp,
//!   env inherited (only policy-configured rlimits apply if set).
//! - `Restricted` — namespaces + uid/gid map + mount-privacy + no-new-privs
//!   required; landlock & seccomp attempted and reported honestly.
//! - `Sandboxed` — all of the above plus landlock *and* seccomp required.
//!
//! Off Linux: `Full` spawns normally; Restricted/Sandboxed are refused with
//! [`SandboxError::Unsupported`] (fail-closed refusal, no silent passthrough).
//!
//! **Architecture support** (issue #42): seccomp syscall numbers are
//! architecture-specific and exist only as compiled data for architectures
//! whose tables are verified against uapi headers — `x86_64` today. On other
//! Linux ABIs a profile that *requires* seccomp (`Sandboxed`) is refused early,
//! before any spawn, with a user-visible reason; `Restricted` proceeds without
//! seccomp and reports `seccomp_table: "none"` honestly.
//! [`sandbox_capability_summary`] prints what this build can actually enforce.
//! prctl and mount go through libc bindings (ABI-correct on every Linux arch)
//! instead of hand-written syscall numbers.

use std::path::{Path, PathBuf};
use std::process::Child;

use serde::{Deserialize, Serialize};

use crate::graph::{CapabilityGrant, ExecutionProfile};

/// What was actually enforced for a spawned child. Reported over the pipe by
/// the child itself, so it reflects kernel reality, not intent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SandboxEnforcement {
    pub namespaces: bool,
    pub uid_gid_mapped: bool,
    pub mount_private: bool,
    /// `true` when the child got its own empty network namespace (policy denied
    /// network). `false` = the child shares the host net namespace — documented,
    /// never claimed as isolation (issue #44).
    #[serde(default)]
    pub network_isolated: bool,
    pub no_new_privs: bool,
    /// `"full"` = every requested Landlock access right is enforced.
    /// `"off"` = Landlock not applied (kernel lacks it, or profile does not
    /// require it and establishment failed best-effort).
    pub landlock: String,
    pub seccomp: bool,
    /// Name of the verified syscall table used (`"x86_64"`), or `"none"` when
    /// no seccomp filter is installed (issue #42).
    #[serde(default)]
    pub seccomp_table: String,
    /// `"<name>=<value>"` for each rlimit that was applied and re-read to verify.
    pub rlimits_applied: Vec<String>,
    pub env_stripped: bool,
}

/// Desired isolation for one child process. Pure data; the module docs map it
/// to layered enforcement on Linux.
#[derive(Debug, Clone, PartialEq)]
pub struct SandboxPolicy {
    pub profile: ExecutionProfile,
    /// Directories readable inside the sandbox (default-deny elsewhere).
    pub read_dirs: Vec<PathBuf>,
    /// Directories writable inside the sandbox; also readable.
    pub write_dirs: Vec<PathBuf>,
    /// Allow socket syscalls; when false they are seccomp-killed.
    pub allow_network: bool,
    pub rlimit_nproc: Option<u64>,
    pub rlimit_fsize: Option<u64>,
    pub rlimit_cpu_secs: Option<u64>,
    /// Env var names forwarded from the parent (PATH/HOME/locale basics are
    /// added by hygiene regardless). Only used when profile != Full.
    pub env_allow: Vec<String>,
    /// Refuse to spawn when a mechanism required by the profile is unavailable.
    pub fail_closed: bool,
    /// Grant read-only access to system binary/library paths (`/bin`, `/lib`,
    /// …). Required for *any* sandboxed exec to work, since landlock is applied
    /// before `execve`; disabling it means the caller must add those paths to
    /// `read_dirs` itself. Default true.
    pub system_read_baseline: bool,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            profile: ExecutionProfile::default(),
            read_dirs: Vec::new(),
            write_dirs: Vec::new(),
            allow_network: false,
            rlimit_nproc: None,
            rlimit_fsize: None,
            rlimit_cpu_secs: None,
            env_allow: Vec::new(),
            fail_closed: true,
            system_read_baseline: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// Platform cannot provide the requested isolation and the caller demanded
    /// it (fail-closed refusal rather than silent downgrade).
    #[error("sandbox unavailable on {os} for profile '{profile}'")]
    Unsupported { os: &'static str, profile: String },
    /// A required enforcement mechanism failed to establish in the child.
    #[error("sandbox refused closed: {reason}")]
    Refused { reason: String },
    #[error("spawn failed: {0}")]
    Spawn(#[from] std::io::Error),
}

/// A successfully sandboxed child plus its verified enforcement report.
pub struct SandboxedProcess {
    pub child: Child,
    pub enforcement: SandboxEnforcement,
}

impl SandboxedProcess {
    pub fn wait(&mut self) -> Result<std::process::ExitStatus, std::io::Error> {
        self.child.wait()
    }
}

fn push_dir(dirs: &mut Vec<PathBuf>, scope: &str, workspace: &Path) {
    let path = if scope == "*" || scope.trim().is_empty() {
        workspace.to_path_buf()
    } else {
        PathBuf::from(scope)
    };
    if !dirs.contains(&path) {
        dirs.push(path);
    }
}

/// Derive a conservative [`SandboxPolicy`] from an already-narrowed grant set.
/// `fs.read`/`fs.write` scopes become directory allow-lists (`*` = workspace),
/// a live `net.read` grant enables network syscalls.
pub fn sandbox_policy_from_grants(
    grants: &[CapabilityGrant],
    workspace: &Path,
    profile: ExecutionProfile,
) -> SandboxPolicy {
    let mut policy = SandboxPolicy {
        profile,
        ..Default::default()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for grant in grants {
        match grant.capability.as_str() {
            "fs.read" => push_dir(&mut policy.read_dirs, &grant.scope, workspace),
            "fs.write" => push_dir(&mut policy.write_dirs, &grant.scope, workspace),
            "net.read" => {
                let live =
                    grant.budget > 0 && (grant.expires_unix == 0 || grant.expires_unix > now);
                if live {
                    policy.allow_network = true;
                }
            }
            _ => {}
        }
    }
    policy
}

// ============================================================================
// Linux implementation
// ============================================================================

#[cfg(target_os = "linux")]
mod linux {
    use super::{SandboxEnforcement, SandboxError, SandboxPolicy, SandboxedProcess};
    use crate::graph::ExecutionProfile;
    use ariadne_tools::hygiene::filtered_child_env;
    use landlock::{AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr};
    use serde::{Deserialize, Serialize};
    use std::ffi::CString;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};

    // Kernel ABI constants, centralised (issue #42). Syscall *numbers* are
    // architecture-specific and exist only as compiled data for architectures
    // with a verified table; prctl options and mount/seccomp flags are
    // arch-independent UAPI and stay shared. prctl/mount go through libc
    // bindings (ABI-correct on every Linux arch) instead of raw numbers.
    #[cfg(target_arch = "x86_64")]
    const SYS_SECCOMP: libc::c_long = 317; // __NR_seccomp, verified asm/unistd_64.h
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e; // EM_X86_64 | __AUDIT_ARCH_LE | __AUDIT_ARCH_64BIT
    #[cfg(target_arch = "x86_64")]
    pub(crate) const SECCOMP_TABLE_ARCH: &str = "x86_64";
    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) const SECCOMP_TABLE_ARCH: &str = "none";

    /// Pure-data architecture selection (unit-testable on any host): the reason
    /// no seccomp filter can be installed for `arch`, or `None` when verified.
    pub(crate) fn seccomp_capability_gap(arch: &str) -> Option<&'static str> {
        match arch {
            "x86_64" => None, // table below verified against asm/unistd_64.h
            _ => Some("no verified seccomp syscall table for this architecture"),
        }
    }

    /// Early user-visible capability check (issue #42): `Sandboxed` *requires*
    /// seccomp, so on an unverified architecture it is refused before any spawn.
    /// `Restricted` treats seccomp as best-effort and reports the gap honestly.
    pub(crate) fn capability_refusal(arch: &str, profile: ExecutionProfile) -> Option<String> {
        if matches!(profile, ExecutionProfile::Sandboxed) {
            seccomp_capability_gap(arch)
                .map(|gap| format!("seccomp: {gap} ({arch}-linux)"))
        } else {
            None
        }
    }

    const PR_SET_NO_NEW_PRIVS: libc::c_int = 38; // uapi/linux/prctl.h (arch-independent)
    const SECCOMP_MODE_FILTER: libc::c_int = 1; // uapi/linux/seccomp.h
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    // 0o2000000 = Linux gnu O_CLOEXEC (single group: the lint demands equal digit groups).
    const O_CLOEXEC_LINUX: libc::c_int = 0o2000000;
    // rlimit resources on Linux (asm-generic/resource.h, stable per ABI).
    const RLIMIT_CPU: libc::c_uint = 0;
    const RLIMIT_FSIZE: libc::c_uint = 1;
    const RLIMIT_NPROC: libc::c_uint = 6;

    // Classic BPF instruction encodings for the seccomp filter.
    const BPF_LD_ABS_W: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const BPF_JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const BPF_RET_K: u16 = 0x06; // BPF_RET | BPF_K

    /// `struct sock_filter`, layout frozen by the kernel's seccomp ABI.
    #[repr(C)]
    pub(crate) struct SockFilter {
        pub code: u16,
        pub jt: u8,
        pub jf: u8,
        pub k: u32,
    }

    /// `struct sock_fprog`, layout frozen by the kernel's seccomp ABI.
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    /// Read-only system paths a sandboxed child needs merely to exist and exec
    /// (`/bin/sh` pulls in the dynamic loader under `/lib`, `/usr/lib`, …).
    const SYSTEM_READ_PATHS: &[&str] = &[
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/usr/bin",
        "/usr/lib",
        "/etc/ld.so.cache",
        "/dev/null",
        "/dev/urandom",
        "/dev/random",
    ];

    /// Syscalls that can never be legitimate inside a sandboxed child. Each
    /// number verified against asm/unistd_64.h **for x86_64 only** (compiled
    /// data gated by `target_arch`, issue #42); denials *kill the process*
    /// rather than returning errno, so userspace cannot turn probes into data.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn escape_syscalls(allow_network: bool) -> Vec<u32> {
        let mut v = vec![
            101, // ptrace
            155, // pivot_root
            161, // chroot
            163, // acct (process-accounting tampering)
            165, // mount
            166, // umount2
            167, // swapon
            168, // swapoff
            169, // reboot
            172, // iopl
            173, // ioperm
            175, // init_module
            176, // delete_module
            246, // kexec_load
            248, // add_key
            249, // request_key
            250, // keyctl
            272, // unshare (no nested namespaces)
            298, // perf_event_open
            304, // open_by_handle_at
            308, // setns (no re-entering host namespaces)
            310, // process_vm_readv
            311, // process_vm_writev
            313, // finit_module
            317, // seccomp (a filter can never be loosened)
            320, // kexec_file_load
            321, // bpf
            323, // userfaultfd
            425, // io_uring_setup
            426, // io_uring_enter
            427, // io_uring_register
            429, // move_mount
            430, // fsopen
            442, // mount_setattr
        ];
        if !allow_network {
            v.extend_from_slice(&[
                41, // socket
                42, // connect
                44, // sendto
                45, // recvfrom
                46, // sendmsg
                47, // recvmsg
                53, // socketpair
            ]);
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Assemble the deny filter: wrong-arch -> kill, denied nr -> kill, else allow.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn build_seccomp_filter(denied: &[u32]) -> Vec<SockFilter> {
        let mut prog: Vec<SockFilter> = Vec::with_capacity(denied.len() * 3 + 4);
        // Architecture guard: syscall-number reinterpretation across ABIs is an
        // escape technique, so a mismatched arch kills immediately.
        prog.push(SockFilter {
            code: BPF_LD_ABS_W,
            jt: 0,
            jf: 0,
            k: 4,
        }); // seccomp_data.arch
        prog.push(SockFilter {
            code: BPF_JEQ_K,
            jt: 1,
            jf: 0,
            k: AUDIT_ARCH_X86_64,
        });
        prog.push(SockFilter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        });
        for nr in denied {
            prog.push(SockFilter {
                code: BPF_LD_ABS_W,
                jt: 0,
                jf: 0,
                k: 0,
            }); // seccomp_data.nr
            prog.push(SockFilter {
                code: BPF_JEQ_K,
                jt: 1,
                jf: 0,
                k: *nr,
            });
            prog.push(SockFilter {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_KILL_PROCESS,
            });
        }
        prog.push(SockFilter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        });
        prog
    }

    fn install_seccomp(allow_network: bool) -> Result<(), String> {
        // Fail-closed by construction: only architectures with a verified table
        // (centralised above) get a filter; everything else refuses here rather
        // than compiling foreign syscall numbers into the program.
        if let Some(gap) = seccomp_capability_gap(std::env::consts::ARCH) {
            return Err(gap.to_owned());
        }
        #[cfg(target_arch = "x86_64")]
        {
            let prog = build_seccomp_filter(&escape_syscalls(allow_network));
            let fprog = SockFprog {
                len: prog.len() as u16,
                filter: prog.as_ptr(),
            };
            // seccomp(SECCOMP_SET_MODE_FILTER, 0, &prog)
            let rc = unsafe {
                libc::syscall(
                    SYS_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    0 as libc::c_uint,
                    &fprog as *const SockFprog,
                )
            };
            if rc != 0 {
                return Err(format!(
                    "seccomp(SET_MODE_FILTER) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            // Unreachable: seccomp_capability_gap refuses every non-x86_64 arch.
            Err("seccomp table missing but capability gap check passed".to_owned())
        }
    }

    fn apply_rlimits(
        policy: &SandboxPolicy,
        report: &mut SandboxEnforcement,
    ) -> Result<(), String> {
        let specs: [(&str, libc::c_uint, Option<u64>); 3] = [
            ("nproc", RLIMIT_NPROC, policy.rlimit_nproc),
            ("fsize", RLIMIT_FSIZE, policy.rlimit_fsize),
            ("cpu", RLIMIT_CPU, policy.rlimit_cpu_secs),
        ];
        for (name, resource, want) in specs {
            let Some(want) = want else { continue };
            let mut current = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if unsafe { libc::getrlimit(resource, &mut current) } != 0 {
                return Err(format!("getrlimit({name}) failed"));
            }
            // Never raise above the inherited hard limit; clamp and apply.
            let applied = want.min(current.rlim_max);
            let target = libc::rlimit {
                rlim_cur: applied,
                rlim_max: current.rlim_max,
            };
            if unsafe { libc::setrlimit(resource, &target) } != 0 {
                return Err(format!("setrlimit({name}) failed"));
            }
            // Verify the kernel accepted it before trusting the sandbox.
            let mut check = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if unsafe { libc::getrlimit(resource, &mut check) } != 0 || check.rlim_cur != applied {
                return Err(format!("rlimit({name}) verification failed"));
            }
            report.rlimits_applied.push(format!("{name}={applied}"));
        }
        Ok(())
    }

    fn establish_namespaces(
        policy: &SandboxPolicy,
        report: &mut SandboxEnforcement,
    ) -> Result<(), String> {
        // Issue #44: when the policy denies network the child additionally gets
        // its own *empty* network namespace — even if a syscall filter ever
        // slipped, there is no interface to reach through. When the network is
        // allowed the child shares the host net namespace and the report says
        // so; isolation is never claimed for that case.
        let deny_net = !policy.allow_network;
        let mut flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNS;
        if deny_net {
            flags |= libc::CLONE_NEWNET;
        }
        if unsafe { libc::unshare(flags) } != 0 {
            return Err(format!(
                "unshare(user+mount{}) failed: {} (unprivileged user namespaces may be disabled)",
                if deny_net { "+net" } else { "" },
                std::io::Error::last_os_error()
            ));
        }
        // Map the caller's uid/gid to root inside the namespace so ordinary
        // file access keeps working while privilege cannot escape.
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let _ = std::fs::write("/proc/self/setgroups", b"deny"); // ENOENT is fine on old kernels
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1"))
            .map_err(|e| format!("uid_map write failed: {e}"))?;
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1"))
            .map_err(|e| format!("gid_map write failed: {e}"))?;
        report.uid_gid_mapped = true;
        // Private mounts via the libc binding (ABI-correct on every arch):
        // nothing propagates back to the host mount tree.
        let root = CString::new("/").unwrap();
        if unsafe {
            libc::mount(
                root.as_ptr(),
                root.as_ptr(),
                std::ptr::null::<libc::c_char>(),
                libc::MS_PRIVATE | libc::MS_REC,
                std::ptr::null(),
            )
        } != 0 {
            return Err(format!(
                "mount(MS_PRIVATE|MS_REC) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        report.mount_private = true;
        report.namespaces = true;
        report.network_isolated = deny_net;
        Ok(())
    }

    fn establish_no_new_privs(report: &mut SandboxEnforcement) -> Result<(), String> {
        // libc binding (ABI-correct on every Linux arch); the option value is
        // arch-independent UAPI.
        if unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong) } != 0 {
            return Err(format!(
                "prctl(PR_SET_NO_NEW_PRIVS) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        report.no_new_privs = true;
        Ok(())
    }

    fn establish_landlock(
        policy: &SandboxPolicy,
        report: &mut SandboxEnforcement,
    ) -> Result<(), String> {
        // Baseline V1 rights exist on every Landlock kernel (5.13+); requesting
        // only those keeps enforcement deterministic across kernels — a
        // successful restriction therefore enforces *everything* we asked for.
        let abi = landlock::ABI::V1;
        let read_mask = AccessFs::from_read(abi);
        let write_mask = AccessFs::from_write(abi);
        let handled = read_mask | write_mask;

        // One rule per unique directory carrying the union of needed rights.
        let mut dirs: Vec<(PathBuf, landlock::BitFlags<AccessFs>)> = Vec::new();
        let mut push = |dir: PathBuf, mask: landlock::BitFlags<AccessFs>| match dirs
            .iter_mut()
            .find(|(d, _)| d == &dir)
        {
            Some((_, m)) => *m |= mask,
            None => dirs.push((dir, mask)),
        };
        if policy.system_read_baseline {
            for p in SYSTEM_READ_PATHS {
                let path = PathBuf::from(p);
                if path.exists() {
                    push(path, read_mask);
                }
            }
        }
        for dir in &policy.read_dirs {
            push(dir.clone(), read_mask);
        }
        for dir in &policy.write_dirs {
            push(dir.clone(), read_mask | write_mask);
        }

        let mut rules: Vec<PathBeneath<PathFd>> = Vec::new();
        for (dir, mask) in &dirs {
            let fd = PathFd::new(dir)
                .map_err(|e| format!("landlock open '{}' failed: {e}", dir.display()))?;
            rules.push(PathBeneath::new(fd, *mask));
        }

        let _status =
            Ruleset::default()
                .handle_access(handled)
                .map_err(|e| format!("landlock handle_access failed: {e}"))?
                .create()
                .map_err(|e| format!("landlock create failed: {e}"))?
                .add_rules(rules.into_iter().map(|r| {
                    Ok::<PathBeneath<PathFd>, Box<dyn std::error::Error + Send + Sync>>(r)
                }))
                .map_err(|e| format!("landlock add_rules failed: {e}"))?
                .restrict_self()
                .map_err(|e| format!("landlock restrict_self failed: {e}"))?;
        // Only baseline rights are requested, so success means full enforcement;
        // any downgrade path would have errored above instead.
        report.landlock = "full".to_owned();
        Ok(())
    }

    /// Wire payload the child writes over the enforcement pipe before exec.
    #[derive(Serialize, Deserialize)]
    struct WireReport {
        ok: bool,
        error: Option<String>,
        enforcement: SandboxEnforcement,
    }

    fn write_report(fd: libc::c_int, report: &WireReport) {
        if let Ok(bytes) = serde_json::to_vec(report) {
            let mut written = 0usize;
            while written < bytes.len() {
                let n = unsafe {
                    libc::write(
                        fd,
                        bytes[written..].as_ptr() as *const libc::c_void,
                        bytes.len() - written,
                    )
                };
                if n <= 0 {
                    break;
                }
                written += n as usize;
            }
        }
    }

    /// Parent/child half of the enforcement report pipe. The child's CLOEXEC copy
    /// vanishes at execve; the parent keeps both ends until it has read (or handed
    /// the pipe to a [`PipeCollector`] for the launcher path).
    struct EnforcementPipe {
        read_fd: libc::c_int,
        write_fd: libc::c_int,
    }

    /// Issue #39 (Wave 8.1 refactor): apply the kernel isolation `policy` demands to
    /// an arbitrary command — program, args, cwd and env are the caller's concern.
    /// Returns the parent end of the enforcement pipe for non-Full profiles, or
    /// `None` for Full (no pipe, no pre_exec, env untouched: exactly the historical
    /// spawn behavior). The capability check happens here, before any pipe or fork.
    fn attach_sandbox(
        cmd: &mut std::process::Command,
        policy: &SandboxPolicy,
    ) -> Result<Option<EnforcementPipe>, SandboxError> {
        // Issue #42: user-visible capability check BEFORE any pipe or spawn — a
        // profile requiring seccomp on an architecture without a verified table
        // is refused here with the reason, never silently downgraded.
        if let Some(reason) = capability_refusal(std::env::consts::ARCH, policy.profile) {
            return Err(SandboxError::Refused { reason });
        }
        if matches!(policy.profile, ExecutionProfile::Full) {
            return Ok(None); // explicit passthrough: no isolation demanded
        }

        // Enforcement pipe (CLOEXEC: vanishes in the child at execve, giving
        // the parent EOF as the readiness signal).
        let mut fds = [-1i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), O_CLOEXEC_LINUX) } != 0 {
            return Err(SandboxError::Spawn(std::io::Error::last_os_error()));
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);

        // Env strip for Restricted/Sandboxed: nothing reaches the child except
        // hygiene-filtered vars. Full keeps the parent environment untouched.
        cmd.env_clear();
        for (k, v) in filtered_child_env(&policy.env_allow) {
            cmd.env(&k, &v);
        }

        let child_policy = policy.clone();
        unsafe {
            cmd.pre_exec(move || {
                let mut report = SandboxEnforcement::default();
                let mut fatal: Option<String> = None;
                let fail_closed = child_policy.fail_closed;
                let require_landlock = matches!(child_policy.profile, ExecutionProfile::Sandboxed);
                let require_seccomp = matches!(child_policy.profile, ExecutionProfile::Sandboxed);

                // rlimits apply on every non-Full profile when configured.
                if let Err(e) = apply_rlimits(&child_policy, &mut report)
                    && fail_closed
                {
                    fatal.get_or_insert(format!("rlimits: {e}"));
                }
                match establish_namespaces(&child_policy, &mut report) {
                    Ok(()) => {}
                    Err(e) if fail_closed => {
                        fatal.get_or_insert(format!("namespaces: {e}"));
                    }
                    Err(_) => {}
                }
                match establish_no_new_privs(&mut report) {
                    Ok(()) => {}
                    Err(e) if fail_closed => {
                        fatal.get_or_insert(format!("no-new-privs: {e}"));
                    }
                    Err(_) => {}
                }
                match establish_landlock(&child_policy, &mut report) {
                    Ok(()) => {}
                    Err(e) if require_landlock && fail_closed => {
                        fatal.get_or_insert(format!("landlock: {e}"));
                    }
                    Err(_) => report.landlock = "off".to_owned(),
                }
                match install_seccomp(child_policy.allow_network) {
                    Ok(_) => report.seccomp = true,
                    Err(e) if require_seccomp && fail_closed => {
                        fatal.get_or_insert(format!("seccomp: {e}"));
                    }
                    Err(_) => {}
                }
                report.seccomp_table = if report.seccomp {
                    SECCOMP_TABLE_ARCH.to_owned()
                } else {
                    "none".to_owned()
                };
                report.env_stripped = true;

                let refused = fatal.is_some();
                write_report(
                    write_fd,
                    &WireReport {
                        ok: !refused,
                        error: fatal.clone(),
                        enforcement: report,
                    },
                );
                if refused {
                    libc::_exit(126);
                }
                Ok(())
            });
        }
        Ok(Some(EnforcementPipe { read_fd, write_fd }))
    }

    /// Issue #39: wire [`attach_sandbox`] for the tools-side launcher and hand back a
    /// non-blocking enforcement collector. Full-profile policies pass through with an
    /// honest "not applied" summary.
    pub fn attach_launcher(
        cmd: &mut std::process::Command,
        policy: &SandboxPolicy,
    ) -> Result<Box<dyn ariadne_tools::shell::EnforcementCollector>, SandboxError> {
        match attach_sandbox(cmd, policy)? {
            None => Ok(Box::new(super::PassthroughCollector)),
            Some(pipe) => Ok(Box::new(PipeCollector::new(pipe))),
        }
    }

    enum PipeState {
        Pending,
        Cached(String),
        Done,
    }

    /// Parent-side holder of one enforcement pipe for the launcher path. Non-blocking
    /// by design: the first [`PipeCollector::summary`] call closes our write end
    /// (arming EOF), drains whatever arrived and parses the report once the child has
    /// exec'd; before that it honestly returns `None` so background-job polling never
    /// blocks.
    struct PipeCollector {
        inner: std::sync::Mutex<PipeInner>,
    }

    struct PipeInner {
        read_fd: libc::c_int,
        write_fd: libc::c_int,
        state: PipeState,
    }

    impl PipeCollector {
        fn new(pipe: EnforcementPipe) -> Self {
            // Non-blocking reads: a job queried before its child exec'd gets `None`,
            // never a stalled caller.
            let flags = unsafe { libc::fcntl(pipe.read_fd, libc::F_GETFL) };
            if flags >= 0 {
                unsafe {
                    libc::fcntl(pipe.read_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            Self {
                inner: std::sync::Mutex::new(PipeInner {
                    read_fd: pipe.read_fd,
                    write_fd: pipe.write_fd,
                    state: PipeState::Pending,
                }),
            }
        }

    }

    impl ariadne_tools::shell::EnforcementCollector for PipeCollector {
        fn summary(&self) -> Option<String> {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let PipeState::Cached(s) = &inner.state {
                return Some(s.clone());
            }
            if matches!(inner.state, PipeState::Done) {
                return None;
            }
            // Drop our write end once: EOF — the readiness signal — only arrives
            // when every writer is gone. The child's CLOEXEC copy vanishes at exec
            // (or at exit when it refuses); this one here. `write_fd >= 0` is the
            // single-close guard.
            if inner.write_fd >= 0 {
                unsafe {
                    libc::close(inner.write_fd);
                }
                inner.write_fd = -1;
            }
            let mut raw: Vec<u8> = Vec::new();
            let mut buf = [0u8; 512];
            let mut eof = false;
            loop {
                let n = unsafe {
                    libc::read(inner.read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                };
                if n > 0 {
                    raw.extend_from_slice(&buf[..n as usize]);
                } else if n == 0 {
                    eof = true;
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break; // EAGAIN & friends: nothing arrived yet
                }
            }
            if raw.is_empty() && !eof {
                return None; // child has not reported yet — retry later
            }
            match serde_json::from_slice::<WireReport>(&raw) {
                Ok(report) => {
                    let summary = if report.ok {
                        format_enforcement(&report.enforcement)
                    } else {
                        format!(
                            "REFUSED by sandbox: {}",
                            report.error.unwrap_or_else(|| "unknown refusal".to_owned())
                        )
                    };
                    unsafe {
                        libc::close(inner.read_fd);
                    }
                    inner.read_fd = -1;
                    inner.state = PipeState::Cached(summary.clone());
                    Some(summary)
                }
                Err(_) => {
                    unsafe {
                        libc::close(inner.read_fd);
                    }
                    inner.read_fd = -1;
                    inner.state = PipeState::Done;
                    None
                }
            }
        }
    }

    impl Drop for PipeCollector {
        fn drop(&mut self) {
            let inner = self.inner.get_mut().unwrap_or_else(|p| p.into_inner());
            if inner.read_fd >= 0 {
                unsafe {
                    libc::close(inner.read_fd);
                }
                inner.read_fd = -1;
            }
            if inner.write_fd >= 0 {
                unsafe {
                    libc::close(inner.write_fd);
                }
                inner.write_fd = -1;
            }
        }
    }

    fn format_enforcement(e: &SandboxEnforcement) -> String {
        let rlimits = if e.rlimits_applied.is_empty() {
            "none".to_owned()
        } else {
            e.rlimits_applied.join("; ")
        };
        format!(
            "namespaces={} uid_map={} mount_private={} netns_isolated={} no_new_privs={} \
             landlock={} seccomp={}({}) rlimits=[{}] env_stripped={}",
            e.namespaces,
            e.uid_gid_mapped,
            e.mount_private,
            e.network_isolated,
            e.no_new_privs,
            e.landlock,
            e.seccomp,
            e.seccomp_table,
            rlimits,
            e.env_stripped
        )
    }

    /// Spawn `program` behind the kernel isolation `policy` demands. Behavior is
    /// unchanged by the Wave 8.1 refactor: the isolation wiring lives in
    /// [`attach_sandbox`] so the ordinary shell launcher can reuse it (#39).
    pub fn spawn_sandboxed(
        program: &str,
        args: &[&str],
        cwd: &Path,
        policy: &SandboxPolicy,
    ) -> Result<SandboxedProcess, SandboxError> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        cmd.current_dir(cwd);
        let pipe = attach_sandbox(&mut cmd, policy)?;

        let mut child = cmd.spawn().map_err(|e| {
            if let Some(p) = &pipe {
                unsafe {
                    libc::close(p.read_fd);
                    libc::close(p.write_fd);
                }
            }
            SandboxError::Spawn(e)
        })?;

        let Some(pipe) = pipe else {
            return Ok(SandboxedProcess {
                child,
                enforcement: SandboxEnforcement::default(),
            });
        };

        // Drop the parent's own write end *now*: EOF — the readiness signal —
        // only arrives when every writer is gone. The child's CLOEXEC copy
        // vanishes at exec (or at exit when it refuses); this one vanishes here.
        unsafe {
            libc::close(pipe.write_fd);
        }

        // Read the enforcement report to EOF (the child execs with its CLOEXEC
        // write end closed, or exits after refusing).
        let mut raw: Vec<u8> = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            let n = unsafe {
                libc::read(pipe.read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n > 0 {
                raw.extend_from_slice(&buf[..n as usize]);
            } else if n == 0 {
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        }
        unsafe {
            libc::close(pipe.read_fd);
        }

        let report: WireReport = serde_json::from_slice(&raw).map_err(|_| {
            let _ = child.wait();
            SandboxError::Refused {
                reason: format!("malformed enforcement report ({} bytes)", raw.len()),
            }
        })?;
        if !report.ok {
            let _ = child.wait();
            return Err(SandboxError::Refused {
                reason: report.error.unwrap_or_else(|| "unknown refusal".to_owned()),
            });
        }
        Ok(SandboxedProcess {
            child,
            enforcement: report.enforcement,
        })
    }
}

#[cfg(not(target_os = "linux"))]
mod platform_refusal {
    use std::path::Path;
    use super::{SandboxEnforcement, SandboxError, SandboxPolicy, SandboxedProcess};
    use crate::graph::ExecutionProfile;

    /// Non-Linux: `Full` keeps working exactly as before; Restricted/Sandboxed
    /// are refused closed rather than silently running unsandboxed.
    pub fn spawn_sandboxed(
        program: &str,
        args: &[&str],
        cwd: &Path,
        policy: &SandboxPolicy,
    ) -> Result<SandboxedProcess, SandboxError> {
        if !matches!(policy.profile, ExecutionProfile::Full) {
            let os = if cfg!(target_os = "android") {
                "android"
            } else if cfg!(target_os = "windows") {
                "windows"
            } else if cfg!(target_os = "macos") {
                "macos"
            } else {
                "this platform"
            };
            return Err(SandboxError::Unsupported {
                os,
                profile: policy.profile.as_str().to_owned(),
            });
        }
        let child = std::process::Command::new(program)
            .args(args)
            .current_dir(cwd)
            .spawn()?;
        Ok(SandboxedProcess {
            child,
            enforcement: SandboxEnforcement::default(),
        })
    }
}

#[cfg(target_os = "linux")]
pub use linux::spawn_sandboxed;
#[cfg(not(target_os = "linux"))]
pub use platform_refusal::spawn_sandboxed;
// ---------------------------------------------------------------------------
// Issue #39: sandbox-aware launcher for the ordinary `run_terminal` path.
// ---------------------------------------------------------------------------

/// Full-profile launcher result: isolation is not applied, by explicit configuration.
struct PassthroughCollector;

impl ariadne_tools::shell::EnforcementCollector for PassthroughCollector {
    fn summary(&self) -> Option<String> {
        Some("full profile — isolation not applied (by configuration)".to_owned())
    }
}

#[cfg(not(target_os = "linux"))]
fn os_name() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "this platform"
    }
}

/// Why `profile` cannot be enforced on this host, or `None` when it can. Pure
/// decision, unit-testable on any host; mirrors what [`spawn_sandboxed`] enforces
/// and lets callers refuse closed at wiring time (issue #42 pattern).
pub fn platform_refusal_reason(profile: ExecutionProfile) -> Option<String> {
    if matches!(profile, ExecutionProfile::Full) {
        return None; // explicit passthrough, every platform
    }
    #[cfg(target_os = "linux")]
    {
        linux::capability_refusal(std::env::consts::ARCH, profile)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = profile;
        Some(format!(
            "sandbox unavailable on {os} for profile '{p}'",
            os = os_name(),
            p = profile.as_str()
        ))
    }
}

/// Issue #39: the sandbox launcher the application wires into ordinary
/// `run_terminal` execution (foreground and background jobs share one instance).
/// Constructing it refuses closed when the platform or architecture cannot provide
/// what `policy.profile` demands, so a caller learns the reason before any command
/// runs instead of discovering it per spawn.
pub struct ShellSandboxLauncher {
    policy: SandboxPolicy,
}

impl ShellSandboxLauncher {
    pub fn new(policy: SandboxPolicy) -> Result<Self, String> {
        if let Some(reason) = platform_refusal_reason(policy.profile) {
            return Err(reason);
        }
        Ok(Self { policy })
    }

    /// The isolation this launcher applies at prepare time.
    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }
}

#[cfg(target_os = "linux")]
impl ariadne_tools::shell::SandboxLauncher for ShellSandboxLauncher {
    fn prepare(
        &self,
        cmd: &mut std::process::Command,
    ) -> Result<Box<dyn ariadne_tools::shell::EnforcementCollector>, String> {
        linux::attach_launcher(cmd, &self.policy).map_err(|e| e.to_string())
    }
}

#[cfg(not(target_os = "linux"))]
impl ariadne_tools::shell::SandboxLauncher for ShellSandboxLauncher {
    fn prepare(
        &self,
        _cmd: &mut std::process::Command,
    ) -> Result<Box<dyn ariadne_tools::shell::EnforcementCollector>, String> {
        // Mirrors [`spawn_sandboxed`] on these platforms: Full passes through
        // (nothing to isolate), everything else is refused with the reason. The
        // application wiring never constructs a non-Full launcher here — it refuses
        // closed at construction time instead.
        if matches!(self.policy.profile, ExecutionProfile::Full) {
            return Ok(Box::new(PassthroughCollector));
        }
        Err(platform_refusal_reason(self.policy.profile)
            .unwrap_or_else(|| "sandbox unavailable".to_owned()))
    }
}

/// What this build can actually enforce on this machine (issue #42/#44
/// diagnostics). Plain data for doctor/launcher surfacing.
pub fn sandbox_capability_summary() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut v = vec![format!("arch: {}", std::env::consts::ARCH)];
        match linux::seccomp_capability_gap(std::env::consts::ARCH) {
            None => v.push(format!(
                "seccomp: verified syscall table ({})",
                linux::SECCOMP_TABLE_ARCH
            )),
            Some(gap) => v.push(format!(
                "seccomp: {gap} — Sandboxed refuses, Restricted runs without it"
            )),
        }
        v.push(
            "namespaces: user+mount required; network denied => dedicated empty netns, \
             allowed => host-shared (reported, not claimed as isolation)"
                .to_owned(),
        );
        v.push("landlock: kernel ABI V1 (Linux 5.13+) required for Sandboxed".to_owned());
        v
    }
    #[cfg(not(target_os = "linux"))]
    {
        vec![format!(
            "platform {} cannot enforce isolation profiles (Restricted/Sandboxed refused closed)",
            std::env::consts::OS
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_derivation_from_grants_maps_scopes_to_dirs() {
        let ws = Path::new("/tmp/ws");
        let grants = vec![
            CapabilityGrant {
                capability: "fs.read".to_owned(),
                scope: "/tmp/ws/src".to_owned(),
                issuer: "test".to_owned(),
                budget: 10,
                expires_unix: 0,
            },
            CapabilityGrant {
                capability: "fs.write".to_owned(),
                scope: "*".to_owned(),
                issuer: "test".to_owned(),
                budget: 5,
                expires_unix: 0,
            },
        ];
        let policy = sandbox_policy_from_grants(&grants, ws, ExecutionProfile::Sandboxed);
        assert_eq!(policy.read_dirs, vec![PathBuf::from("/tmp/ws/src")]);
        assert_eq!(policy.write_dirs, vec![ws.to_path_buf()]); // "*" -> workspace
        assert!(!policy.allow_network);

        let with_net = vec![CapabilityGrant {
            capability: "net.read".to_owned(),
            scope: "*".to_owned(),
            issuer: "test".to_owned(),
            budget: 1,
            expires_unix: 0,
        }];
        let p2 = sandbox_policy_from_grants(&with_net, ws, ExecutionProfile::Restricted);
        assert!(p2.allow_network);

        // Expired grants do not enable network.
        let expired = vec![CapabilityGrant {
            capability: "net.read".to_owned(),
            scope: "*".to_owned(),
            issuer: "test".to_owned(),
            budget: 99,
            expires_unix: 1,
        }];
        let p3 = sandbox_policy_from_grants(&expired, ws, ExecutionProfile::Restricted);
        assert!(!p3.allow_network);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn seccomp_filter_shape_is_arch_guard_plus_triplets_plus_allow() {
        let denied = super::linux::escape_syscalls(false);
        let prog = super::linux::build_seccomp_filter(&denied);
        // arch guard (3) + one triplet per denied syscall + trailing ALLOW.
        assert_eq!(prog.len(), 4 + denied.len() * 3);
        assert_eq!(prog[0].k, 4); // seccomp_data.arch offset
        assert_eq!(prog.last().unwrap().k, super::linux::SECCOMP_RET_ALLOW);
        // network syscalls are in the deny list when disallowed
        assert!(denied.contains(&41u32));
        let online = super::linux::escape_syscalls(true);
        assert!(!online.contains(&41u32));
    }

    /// Issue #42: architecture selection is pure data — the verified table only
    /// exists for x86_64 and every other ABI is refused, testable on any host.
    #[cfg(target_os = "linux")]
    #[test]
    fn seccomp_arch_selection_refuses_unverified_abis() {
        assert!(super::linux::seccomp_capability_gap("x86_64").is_none());
        assert!(super::linux::seccomp_capability_gap("aarch64").is_some());
        assert!(super::linux::seccomp_capability_gap("riscv64").is_some());
        assert!(super::linux::seccomp_capability_gap("i386").is_some());

        // Sandboxed requires seccomp -> early user-visible refusal off-table.
        let refusal = super::linux::capability_refusal("aarch64", ExecutionProfile::Sandboxed);
        let reason = refusal.expect("aarch64 Sandboxed must refuse");
        assert!(reason.contains("seccomp"), "{reason}");
        assert!(reason.contains("aarch64"), "{reason}");

        // Full never refuses; on-arch Sandboxed proceeds; Restricted is
        // best-effort (the gap is surfaced via seccomp_table, not refused here).
        assert!(super::linux::capability_refusal("aarch64", ExecutionProfile::Full).is_none());
        assert!(super::linux::capability_refusal("x86_64", ExecutionProfile::Sandboxed).is_none());
        assert!(super::linux::capability_refusal("aarch64", ExecutionProfile::Restricted).is_none());

        // The diagnostic summary names the arch and the seccomp status.
        let summary = sandbox_capability_summary().join("\n");
        assert!(summary.contains("seccomp:"), "{summary}");
        assert!(summary.contains(&format!("arch: {}", std::env::consts::ARCH)), "{summary}");
    }

    // Issue #31 verification: fail-closed refusal must hold on every non-linux
    // target. The windows/macos CI jobs run `cargo test --workspace`, so this
    // exercises the platform_refusal path for real instead of assuming it.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_refuses_isolation_profiles_and_keeps_full_working() {
        let cwd = std::env::temp_dir();
        for profile in [ExecutionProfile::Restricted, ExecutionProfile::Sandboxed] {
            let policy = SandboxPolicy {
                profile,
                ..Default::default()
            };
            match spawn_sandboxed("true", &[], &cwd, &policy) {
                Err(SandboxError::Unsupported { .. }) => {}
                Ok(_) => panic!("non-linux must refuse isolation profiles closed"),
                Err(other) => panic!("expected Unsupported refusal, got {other}"),
            }
        }

        // Full keeps working exactly as before.
        let (program, args): (&str, Vec<String>) = if cfg!(target_os = "windows") {
            ("cmd", vec!["/C".into(), "exit".into(), "0".into()])
        } else {
            ("true", Vec::new())
        };
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut sandboxed = spawn_sandboxed(
            program,
            &arg_refs,
            &cwd,
            &SandboxPolicy {
                profile: ExecutionProfile::Full,
                ..Default::default()
            },
        )
        .expect("Full profile must keep working on non-linux");
        assert!(sandboxed.child.wait().unwrap().success());
    }
}
