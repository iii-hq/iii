// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The program that makes an operation of the worker fail, as `fails` of a case says. It runs in
//! the VM or the jail of the worker. One file with no crate: `rustc` alone compiles it there.
//!
//! ```text
//! run  <state> <ops> -- <command>    the parent of the worker
//!   child:   installs a seccomp filter: a syscall of <ops> waits for an answer; then execs <command>
//!   parent:  reads each one, finds its path, and answers: go on, or the errno of the case
//! set  <state> < plan                 what happens in the next run of a case
//! read <state>                        what happened until now
//! uses <state>                        the uses of the loopback since the last question: see `lo.rs`
//! end  <state>                        what happened, and nothing stays
//! change <state> < steps              the check itself changes files: see [`change`]
//! clean <pid>:<start time>...         each other process ends
//! ```
//!
//! What it cannot do, by the kernel: a filter only makes a syscall wait. "Go on" runs it as with no
//! filter, with the rights of the worker, and a stricter filter of the jail wins. It opens nothing
//! for the worker and it never says that an operation passed that did not run.
//!
//! What it keeps from the worker: the key of the check, which it reads and deletes before the worker
//! starts. Each question and each answer has a code that only the key makes, so the worker can give
//! no plan and no result, also when it changes this file or the socket. No process without
//! `CAP_SYS_PTRACE` can read the memory of this one. When this one ends, each waiting syscall fails
//! with ENOSYS, and the next question of the check has no answer.

mod lo;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CString, c_char, c_int, c_long, c_void};
use std::fs;
use std::hash::Hasher;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn prctl(option: c_int, ...) -> c_int;
    fn fork() -> c_int;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn ioctl(fd: c_int, request: u64, ...) -> c_int;
    fn poll(fds: *mut PollFd, count: u64, timeout: c_int) -> c_int;
    fn sendmsg(fd: c_int, message: *const MsgHdr, flags: c_int) -> isize;
    fn recvmsg(fd: c_int, message: *mut MsgHdr, flags: c_int) -> isize;
    fn _exit(code: c_int) -> !;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn getsockopt(fd: c_int, level: c_int, name: c_int, value: *mut c_int, len: *mut u32) -> c_int;
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}
#[repr(C)]
struct IoVec {
    base: *mut c_void,
    len: usize,
}
#[repr(C)]
struct MsgHdr {
    name: *mut c_void,
    name_len: u32,
    iov: *mut IoVec,
    iov_len: usize,
    control: *mut c_void,
    control_len: usize,
    flags: c_int,
}
/// One file descriptor in a control message.
#[repr(C, align(8))]
struct OneFd {
    len: usize,
    level: c_int,
    kind: c_int,
    fd: c_int,
}
#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}
#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Notif {
    id: u64,
    pid: u32,
    flags: u32,
    nr: i32,
    arch: u32,
    ip: u64,
    args: [u64; 6],
}
#[repr(C)]
struct Answer {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

const NOTIF_RECV: u64 = 0xC050_2100;
const NOTIF_SEND: u64 = 0xC018_2101;
const NOTIF_ID_VALID: u64 = 0x4008_2102;
const CONTINUE: u32 = 1;
const RET_NOTIFY: u32 = 0x7fc0_0000;
const RET_ALLOW: u32 = 0x7fff_0000;
const FLAG_NEW_LISTENER: c_long = 1 << 3;
const FLAG_WAIT_KILLABLE: c_long = 1 << 5;
/// The numbers of the two processors that a worker runs on.
const PIDFD_OPEN: c_long = 434;
const PIDFD_GETFD: c_long = 438;
const AT_FDCWD: i32 = -100;
const ENOENT: i32 = 2;
const EINTR: i32 = 4;
const EACCES: i32 = 13;
const EINVAL: i32 = 22;

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xC000_00B7;
#[cfg(target_arch = "x86_64")]
const SECCOMP: c_long = 317;
#[cfg(target_arch = "aarch64")]
const SECCOMP: c_long = 277;

/// Where a syscall has the file it works on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    /// The path at this argument, from the working folder.
    Path(usize),
    /// The folder descriptor and the path at these arguments.
    Dir(usize, usize),
    /// The descriptor at this argument.
    Fd(usize),
    /// The two paths of a rename.
    #[cfg(target_arch = "x86_64")]
    Two(usize, usize),
    TwoDirs([usize; 4]),
    /// The address at this argument, with its length at the other one.
    Address(usize, usize),
    /// No file.
    None,
    /// Only a clone that makes a thread: the flags are in this argument, or in memory.
    Thread {
        in_memory: bool,
    },
}

/// Each syscall that an operation of a case can name.
#[cfg(target_arch = "x86_64")]
const SYSCALLS: &[(&str, i32, At)] = &[
    ("open", 2, At::Path(0)),
    ("open", 85, At::Path(0)),
    ("open", 257, At::Dir(0, 1)),
    ("open", 437, At::Dir(0, 1)),
    ("read", 0, At::Fd(0)),
    ("read", 17, At::Fd(0)),
    ("read", 19, At::Fd(0)),
    ("read", 295, At::Fd(0)),
    ("read", 327, At::Fd(0)),
    ("write", 1, At::Fd(0)),
    ("write", 18, At::Fd(0)),
    ("write", 20, At::Fd(0)),
    ("write", 296, At::Fd(0)),
    ("write", 328, At::Fd(0)),
    ("write", 285, At::Fd(0)),
    ("write", 40, At::Fd(0)),
    ("write", 326, At::Fd(2)),
    ("write", 275, At::Fd(2)),
    ("fsync", 74, At::Fd(0)),
    ("fsync", 75, At::Fd(0)),
    ("truncate", 76, At::Path(0)),
    ("truncate", 77, At::Fd(0)),
    ("rename", 82, At::Two(0, 1)),
    ("rename", 264, At::TwoDirs([0, 1, 2, 3])),
    ("rename", 316, At::TwoDirs([0, 1, 2, 3])),
    ("unlink", 87, At::Path(0)),
    ("unlink", 263, At::Dir(0, 1)),
    ("rmdir", 84, At::Path(0)),
    ("rmdir", 263, At::Dir(0, 1)),
    ("mkdir", 83, At::Path(0)),
    ("mkdir", 258, At::Dir(0, 1)),
    ("readdir", 78, At::Fd(0)),
    ("readdir", 217, At::Fd(0)),
    ("stat", 4, At::Path(0)),
    ("stat", 5, At::Fd(0)),
    ("stat", 6, At::Path(0)),
    ("stat", 262, At::Dir(0, 1)),
    ("stat", 332, At::Dir(0, 1)),
    ("close", 3, At::Fd(0)),
    ("start_thread", 56, At::Thread { in_memory: false }),
    ("start_thread", 435, At::Thread { in_memory: true }),
    ("accept", 43, At::None),
    ("accept", 288, At::None),
    ("connect", 42, At::Address(1, 2)),
    ("send", 1, At::Fd(0)),
    ("send", 20, At::Fd(0)),
    ("send", 40, At::Fd(0)),
    ("send", 44, At::Fd(0)),
    ("send", 46, At::Fd(0)),
    ("send", 307, At::Fd(0)),
    ("receive", 0, At::Fd(0)),
    ("receive", 19, At::Fd(0)),
    ("receive", 45, At::Fd(0)),
    ("receive", 47, At::Fd(0)),
    ("receive", 299, At::Fd(0)),
];
#[cfg(target_arch = "aarch64")]
const SYSCALLS: &[(&str, i32, At)] = &[
    ("open", 56, At::Dir(0, 1)),
    ("open", 437, At::Dir(0, 1)),
    ("read", 63, At::Fd(0)),
    ("read", 65, At::Fd(0)),
    ("read", 67, At::Fd(0)),
    ("read", 69, At::Fd(0)),
    ("read", 286, At::Fd(0)),
    ("write", 64, At::Fd(0)),
    ("write", 66, At::Fd(0)),
    ("write", 68, At::Fd(0)),
    ("write", 70, At::Fd(0)),
    ("write", 287, At::Fd(0)),
    ("write", 47, At::Fd(0)),
    ("write", 71, At::Fd(0)),
    ("write", 285, At::Fd(2)),
    ("write", 76, At::Fd(2)),
    ("fsync", 82, At::Fd(0)),
    ("fsync", 83, At::Fd(0)),
    ("truncate", 45, At::Path(0)),
    ("truncate", 46, At::Fd(0)),
    ("rename", 38, At::TwoDirs([0, 1, 2, 3])),
    ("rename", 276, At::TwoDirs([0, 1, 2, 3])),
    ("unlink", 35, At::Dir(0, 1)),
    ("rmdir", 35, At::Dir(0, 1)),
    ("mkdir", 34, At::Dir(0, 1)),
    ("readdir", 61, At::Fd(0)),
    ("stat", 79, At::Dir(0, 1)),
    ("stat", 80, At::Fd(0)),
    ("stat", 291, At::Dir(0, 1)),
    ("close", 57, At::Fd(0)),
    ("start_thread", 220, At::Thread { in_memory: false }),
    ("start_thread", 435, At::Thread { in_memory: true }),
    ("accept", 202, At::None),
    ("accept", 242, At::None),
    ("connect", 203, At::Address(1, 2)),
    ("send", 64, At::Fd(0)),
    ("send", 66, At::Fd(0)),
    ("send", 71, At::Fd(0)),
    ("send", 206, At::Fd(0)),
    ("send", 211, At::Fd(0)),
    ("send", 269, At::Fd(0)),
    ("receive", 63, At::Fd(0)),
    ("receive", 65, At::Fd(0)),
    ("receive", 207, At::Fd(0)),
    ("receive", 212, At::Fd(0)),
    ("receive", 243, At::Fd(0)),
];
/// `unlinkat` removes a folder with this flag.
#[cfg(target_arch = "x86_64")]
const UNLINKAT: i32 = 263;
#[cfg(target_arch = "x86_64")]
const SENDMSG: u32 = 46;
#[cfg(target_arch = "aarch64")]
const UNLINKAT: i32 = 35;
#[cfg(target_arch = "aarch64")]
const SENDMSG: u32 = 211;
#[cfg(target_arch = "x86_64")]
const OPENAT2: i32 = 437;
#[cfg(target_arch = "aarch64")]
const OPENAT2: i32 = 437;
const AT_REMOVEDIR: u64 = 0x200;
const CLONE_THREAD: u64 = 0x0001_0000;
/// O_WRONLY, O_RDWR, O_CREAT and O_TRUNC, the same number on both architectures.
const O_WRITES: u64 = 0o1 | 0o2 | 0o100 | 0o1000;

/// One fault of the plan.
#[derive(Debug, Default)]
struct Fault {
    op: String,
    errno: i32,
    after: u64,
    times: Option<u64>,
    path: Option<Vec<u8>>,
    to: Option<Vec<u8>>,
    /// `stdout` or `stderr` in place of a path.
    stream: Option<i32>,
    /// The host and the port of a connection.
    address: Option<(String, u16)>,
    seen: u64,
    failed: u64,
}

/// What a syscall works on, read from the memory of the worker one time.
#[derive(Debug, Default)]
struct Target {
    ops: Vec<&'static str>,
    path: Option<PathBuf>,
    to: Option<PathBuf>,
    fd: Option<i32>,
    /// The other end of a connection.
    peer: Option<SocketAddr>,
    writes: bool,
}

#[derive(Default)]
struct Supervisor {
    state: PathBuf,
    key: u128,
    /// The number of the last question: each one has a higher one.
    last: u64,
    ops: Vec<String>,
    faults: Vec<Fault>,
    /// Each operation that failed, as a line of the result.
    hits: Vec<Hit>,
    notes: VecDeque<String>,
    /// The paths of the last listing of the disk, when an operation asked for them.
    /// None: not read yet, or not there. Then each file counts as an old one.
    listed: Option<(SystemTime, BTreeSet<Vec<u8>>)>,
    /// The other end of each socket, by its number: a broken one is not in the table of the kernel.
    peers: BTreeMap<u64, SocketAddr>,
    /// The addresses of each name of a case.
    names: BTreeMap<String, Vec<IpAddr>>,
    /// In a run with `loopback`.
    lo: Option<lo::Tap>,
}

/// An operation that failed. One for each path, also when it failed more than one time.
struct Hit {
    at: usize,
    access: &'static str,
    path: Option<PathBuf>,
    to: Option<PathBuf>,
}

/// How long the program answers after the end of the worker.
const ENDED: Duration = Duration::from_secs(600);
const HITS_MAX: usize = 1000;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let text: Vec<&str> = args.iter().map(String::as_str).collect();
    let code = match text.get(1..) {
        Some(["run", state, ops, "--", command @ ..]) if !command.is_empty() => {
            run(Path::new(state), ops, command)
        }
        Some([verb @ ("set" | "read" | "end" | "uses"), state, number, code]) => {
            ask(verb, Path::new(state), number, code)
        }
        Some(["change", state]) => change(Path::new(state)),
        Some(["clean", kept @ ..]) => clean(kept),
        _ => Err("usage: see the top of guest.rs".into()),
    };
    match code {
        Ok(code) => std::process::exit(code),
        Err(why) => {
            eprintln!("iii-fx-faults: {why}");
            std::process::exit(111);
        }
    }
}

fn socket_of(state: &Path) -> PathBuf {
    state.join("faults.sock")
}

fn last_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

// --- the parent of the worker ---------------------------------------------------------------

fn run(state: &Path, ops: &str, command: &[&str]) -> Result<i32, String> {
    let file = state.join("faults.key");
    let key = fs::read_to_string(&file).map_err(|e| format!("the key: {e}"))?;
    let key = u128::from_str_radix(key.trim(), 16).map_err(|e| format!("the key: {e}"))?;
    fs::remove_file(&file).map_err(|e| format!("the key: {e}"))?;
    // `loopback` is no operation.
    let (lo, ops): (Vec<&str>, Vec<&str>) = ops.split(',').partition(|op| *op == "loopback");
    let ops: Vec<String> = ops.into_iter().map(str::to_string).collect();
    let mut numbers: Vec<i32> = Vec::new();
    for op in &ops {
        let of_op = SYSCALLS.iter().filter(|(name, ..)| name == op);
        let before = numbers.len();
        for (_, number, _) in of_op {
            if !numbers.contains(number) {
                numbers.push(*number);
            }
        }
        // `rmdir` can share its one number with `unlink`.
        if numbers.len() == before && !SYSCALLS.iter().any(|(name, ..)| name == op) {
            return Err(format!("no operation `{op}`"));
        }
    }
    let argv: Vec<CString> = command
        .iter()
        .map(|arg| CString::new(*arg).map_err(|_| "a NUL in the command".to_string()))
        .collect::<Result<_, _>>()?;
    let mut pointers: Vec<*const c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    pointers.push(std::ptr::null());
    let socket = socket_of(state);
    let _ = fs::remove_file(&socket);
    let door = UnixListener::bind(&socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    door.set_nonblocking(true).map_err(|e| e.to_string())?;
    let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
    // SAFETY: a plain prctl call. 4: PR_SET_DUMPABLE. A process of the same user cannot read the
    // memory of this one. Before the fork, so the worker never sees it open; its exec makes the
    // worker itself dumpable again.
    if unsafe { prctl(4, 0u64, 0u64, 0u64, 0u64) } != 0 {
        return Err(last_error("PR_SET_DUMPABLE"));
    }
    // SAFETY: a plain prctl call. 36: PR_SET_CHILD_SUBREAPER, a process that the worker leaves
    // stays a child of this one, so its memory can be read.
    if unsafe { prctl(36, 1u64, 0u64, 0u64, 0u64) } != 0 {
        return Err(last_error("PR_SET_CHILD_SUBREAPER"));
    }
    // `lo` is up when the worker starts, and the worker does not get the socket: it is close-on-exec.
    let lo = lo.first().map(|_| lo::Tap::open()).transpose()?;
    // SAFETY: this process has one thread.
    let child = unsafe { fork() };
    if child < 0 {
        return Err(last_error("fork"));
    }
    if child == 0 {
        // With no operation, no syscall waits: no filter.
        let end = match numbers.as_slice() {
            [] => Ok(true),
            numbers => install(numbers).map(|listener| give(&theirs, listener)),
        };
        if let Err(why) = &end {
            eprintln!("iii-fx-faults: {why}");
        }
        // With no message when the parent did not get the listener: a write can wait for it.
        if !matches!(end, Ok(true)) {
            // SAFETY: the child ends here, with no destructor of the parent.
            unsafe { _exit(111) }
        }
        // SAFETY: `pointers` ends with a null and lives until the exec. The listener is
        // close-on-exec, by the kernel.
        unsafe { execvp(pointers[0], pointers.as_ptr()) };
        eprintln!("iii-fx-faults: {}", last_error(command[0]));
        // SAFETY: as above.
        unsafe { _exit(127) }
    }
    // With no filter, `theirs` stays open: nothing comes from `ours`.
    let theirs = Some(theirs).filter(|_| numbers.is_empty());
    let listener = match &theirs {
        Some(_) => OwnedFd::from(ours),
        None => take(&ours)?,
    };
    let mut supervisor = Supervisor {
        state: state.to_path_buf(),
        key,
        ops,
        lo,
        ..Supervisor::default()
    };
    supervisor.serve(&listener, &door, child)
}

/// Installs the filter on this process and its children, and gives its listener.
fn install(numbers: &[i32]) -> Result<OwnedFd, String> {
    let ret = |k| SockFilter {
        code: 0x06,
        jt: 0,
        jf: 0,
        k,
    };
    let load = |k| SockFilter {
        code: 0x20,
        jt: 0,
        jf: 0,
        k,
    };
    let count = numbers.len() as u8;
    // Another architecture goes on: the syscall runs, and the check sees what it did.
    let mut program = vec![
        load(4),
        SockFilter {
            code: 0x15,
            jt: 1,
            jf: 0,
            k: ARCH,
        },
        ret(RET_ALLOW),
        load(0),
        // The one message of `give`: nobody answers before the parent has the listener.
        SockFilter {
            code: 0x15,
            jt: 0,
            jf: 4,
            k: SENDMSG,
        },
        // The flags: the low half of the third argument.
        load(32),
        SockFilter {
            code: 0x15,
            jt: 0,
            jf: 1,
            k: GIVE_FLAGS as u32,
        },
        ret(RET_ALLOW),
        load(0),
    ];
    for (at, number) in numbers.iter().enumerate() {
        program.push(SockFilter {
            code: 0x15,
            jt: count - at as u8,
            jf: 0,
            k: *number as u32,
        });
    }
    program.push(ret(RET_ALLOW));
    program.push(ret(RET_NOTIFY));
    let prog = SockFprog {
        len: program.len() as u16,
        filter: program.as_ptr(),
    };
    let install = |flags: c_long| {
        // SAFETY: `prog` and its filter live until the call ends. 1: SECCOMP_SET_MODE_FILTER.
        unsafe { syscall(SECCOMP, 1 as c_long, flags, &prog as *const SockFprog) }
    };
    let mut flags = FLAG_NEW_LISTENER | FLAG_WAIT_KILLABLE;
    let mut fd = install(flags);
    if fd < 0 && errno() == EINVAL {
        // Before Linux 5.19.
        flags = FLAG_NEW_LISTENER;
        fd = install(flags);
    }
    if fd < 0 && errno() == EACCES {
        // No CAP_SYS_ADMIN: the kernel wants PR_SET_NO_NEW_PRIVS (38). A jail has it already.
        // SAFETY: a plain prctl call.
        if unsafe { prctl(38, 1u64, 0u64, 0u64, 0u64) } != 0 {
            return Err(last_error("PR_SET_NO_NEW_PRIVS"));
        }
        fd = install(flags);
    }
    if fd < 0 {
        return Err(last_error("the seccomp filter"));
    }
    // SAFETY: the kernel just gave this descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Flags that no program gives together: DONTWAIT, EOR, CONFIRM and NOSIGNAL. The filter lets a
/// `sendmsg` with them go on. A worker that uses them has a syscall as with no filter.
const GIVE_FLAGS: c_int = 0x40 | 0x80 | 0x800 | 0x4000;

/// Sends the listener to the parent, through the filter.
fn give(to: &UnixStream, listener: OwnedFd) -> bool {
    let mut byte = 1u8;
    let mut iov = IoVec {
        base: (&raw mut byte).cast(),
        len: 1,
    };
    let mut control = OneFd {
        len: 20,
        level: 1,
        kind: 1,
        fd: listener.as_raw_fd(),
    };
    let message = MsgHdr {
        name: std::ptr::null_mut(),
        name_len: 0,
        iov: &mut iov,
        iov_len: 1,
        control: (&raw mut control).cast(),
        control_len: size_of::<OneFd>(),
        flags: 0,
    };
    // SAFETY: each pointer is of a live local.
    let sent = unsafe { sendmsg(to.as_raw_fd(), &message, GIVE_FLAGS) };
    // Not dropped: `close` can be a syscall of the filter, and the exec closes it.
    std::mem::forget(listener);
    sent == 1
}

fn take(from: &UnixStream) -> Result<OwnedFd, String> {
    let mut byte = 0u8;
    let mut iov = IoVec {
        base: (&raw mut byte).cast(),
        len: 1,
    };
    let mut control = OneFd {
        len: 0,
        level: 0,
        kind: 0,
        fd: -1,
    };
    let mut message = MsgHdr {
        name: std::ptr::null_mut(),
        name_len: 0,
        iov: &mut iov,
        iov_len: 1,
        control: (&raw mut control).cast(),
        control_len: size_of::<OneFd>(),
        flags: 0,
    };
    // SAFETY: each pointer is of a live local. 0x40000000: MSG_CMSG_CLOEXEC.
    let got = unsafe { recvmsg(from.as_raw_fd(), &mut message, 0x4000_0000) };
    if got != 1 || control.kind != 1 || control.fd < 0 {
        return Err("the worker did not start: its filter was not installed".into());
    }
    // SAFETY: the kernel just gave this descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(control.fd) })
}

impl Supervisor {
    /// Until the last process of the worker ends, and then until nobody asks for a time: what failed
    /// before a worker ends is of the case too. The exit code of its first process.
    fn serve(
        &mut self,
        listener: &OwnedFd,
        door: &UnixListener,
        child: i32,
    ) -> Result<i32, String> {
        let mut code = None;
        let (mut asked, mut is_open) = (Instant::now(), true);
        loop {
            let mut fds = [
                PollFd {
                    fd: if is_open { listener.as_raw_fd() } else { -1 },
                    events: 1,
                    revents: 0,
                },
                PollFd {
                    fd: door.as_raw_fd(),
                    events: 1,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` has two entries.
            let ready = unsafe { poll(fds.as_mut_ptr(), 2, 200) };
            if ready < 0 && errno() != EINTR {
                return Err(last_error("poll"));
            }
            if fds[0].revents & 1 != 0 {
                self.answer(listener);
            }
            // POLLHUP: no process has the filter now.
            is_open &= fds[0].revents & 16 == 0;
            if fds[1].revents & 1 != 0
                && let Ok((stream, _)) = door.accept()
            {
                self.asked(stream);
                asked = Instant::now();
            }
            if let Some(lo) = &mut self.lo {
                lo.read();
            }
            loop {
                let mut status = 0;
                // SAFETY: a plain waitpid of any child. 1: WNOHANG.
                match unsafe { waitpid(-1, &mut status, 1) } {
                    0 => break,
                    pid if pid < 0 => {
                        if asked.elapsed() > ENDED {
                            return Ok(code.unwrap_or(0));
                        }
                        break;
                    }
                    pid if pid == child => {
                        let signal = status & 0x7f;
                        code = Some(if signal == 0 {
                            status >> 8 & 0xff
                        } else {
                            128 + signal
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    /// One waiting syscall.
    fn answer(&mut self, listener: &OwnedFd) {
        let fd = listener.as_raw_fd();
        let mut notif = Notif::default();
        // SAFETY: `notif` is zero, as the kernel wants, and has its size.
        if unsafe { ioctl(fd, NOTIF_RECV, &raw mut notif) } != 0 {
            return;
        }
        let known = SYSCALLS.iter().filter(|(_, nr, _)| *nr == notif.nr);
        let known: Vec<_> = known
            .filter(|(op, ..)| self.ops.iter().any(|o| o == op))
            .collect();
        let target = if self.faults.is_empty() || known.is_empty() {
            None
        } else {
            match target_of(&notif, &known, &mut self.peers) {
                Ok(target) => {
                    self.learn_names(&target);
                    Some(target)
                }
                Err(why) => {
                    self.note(format!("{} of process {}: {why}", known[0].0, notif.pid));
                    None
                }
            }
        };
        // What was read is of this syscall only when it still waits.
        // SAFETY: the kernel reads one u64.
        if unsafe { ioctl(fd, NOTIF_ID_VALID, &raw const notif.id) } != 0 {
            return;
        }
        let matching: Vec<usize> = match &target {
            Some(target) => (0..self.faults.len())
                .filter(|&at| self.is_of(&self.faults[at], target))
                .collect(),
            None => Vec::new(),
        };
        let failing = matching.iter().copied().find(|&at| {
            let fault = &self.faults[at];
            fault.seen >= fault.after && fault.times.is_none_or(|times| fault.failed < times)
        });
        let answer = Answer {
            id: notif.id,
            val: 0,
            error: failing.map_or(0, |at| -self.faults[at].errno),
            flags: if failing.is_none() { CONTINUE } else { 0 },
        };
        // SAFETY: the kernel reads `answer`.
        let sent = unsafe { ioctl(fd, NOTIF_SEND, &raw const answer) } == 0;
        if !sent {
            // A signal took the syscall away: the worker got no answer, so nothing failed.
            if errno() != ENOENT {
                self.note(last_error("the answer to a syscall"));
            }
            return;
        }
        // Counted only now: the worker has the answer.
        for at in matching {
            self.faults[at].seen += 1;
            if Some(at) == failing {
                break;
            }
        }
        if let (Some(at), Some(target)) = (failing, target) {
            self.faults[at].failed += 1;
            let access = access_of(&self.faults[at].op, &target);
            let hit = Hit {
                at,
                access,
                path: target.path,
                to: target.to,
            };
            if self
                .hits
                .iter()
                .any(|old| (old.at, &old.path, &old.to) == (at, &hit.path, &hit.to))
            {
                return;
            }
            if self.hits.len() == HITS_MAX {
                self.note(format!("more than {HITS_MAX} paths failed: name fewer"));
                return;
            }
            if ["delete", "rename"].contains(&access) {
                self.list();
            }
            self.hits.push(self.as_listed(hit));
        }
    }

    /// Reads the listing of the disk, when it is not the one that is here: the check can change
    /// files in the middle of a case.
    fn list(&mut self) {
        let made = fs::metadata(self.state.join("old"));
        let made = made.and_then(|file| file.modified()).ok();
        if self.listed.as_ref().map(|(made, _)| *made) != made || made.is_none() {
            let rows = made.and_then(|made| Some((made, listed(&self.state)?)));
            self.listed = rows.map(|(made, rows)| (made, rows.into_keys().collect()));
        }
    }

    /// The listing of the disk shows no delete of a file that the step itself made.
    fn as_listed(&self, mut hit: Hit) -> Hit {
        let is_old = |path: &Path| {
            let listed = self.listed.as_ref();
            listed.is_none_or(|(_, listed)| listed.contains(path.as_os_str().as_bytes()))
        };
        if !hit.path.as_deref().is_some_and(is_old) {
            hit.access = match hit.access {
                "delete" => "none",
                "rename" => "rename new",
                access => access,
            };
        }
        hit
    }

    fn is_of(&self, fault: &Fault, target: &Target) -> bool {
        if !target.ops.iter().any(|op| *op == fault.op) {
            return false;
        }
        // The files of the check never fail.
        let own =
            |path: &Option<PathBuf>| path.as_ref().is_some_and(|p| p.starts_with(&self.state));
        if let Some(stream) = fault.stream {
            // Only while it is the log of the check: the worker can put a file there.
            return target.fd == Some(stream)
                && target.path.as_deref() == Some(&self.state.join("worker.log"));
        }
        if own(&target.path) || own(&target.to) {
            return false;
        }
        if let Some((host, port)) = &fault.address {
            let is_it = |peer: SocketAddr| {
                let names = self.names.get(host);
                peer.port() == *port
                    && names.is_some_and(|ips| ips.contains(&peer.ip().to_canonical()))
            };
            return target.peer.is_some_and(is_it);
        }
        let is = |pattern: &Option<Vec<u8>>, path: &Option<PathBuf>| match (pattern, path) {
            (None, _) => true,
            (Some(pattern), Some(path)) => matches(pattern, path.as_os_str().as_bytes()),
            (Some(_), None) => false,
        };
        is(&fault.path, &target.path) && is(&fault.to, &target.to)
    }

    /// The addresses of the hosts of the case, when an operation is on a port of one.
    fn learn_names(&mut self, target: &Target) {
        let Some(peer) = target.peer else {
            return;
        };
        let hosts = self
            .faults
            .iter()
            .filter_map(|fault| fault.address.as_ref());
        let hosts =
            hosts.filter(|(host, port)| *port == peer.port() && !self.names.contains_key(host));
        let hosts: Vec<String> = hosts.map(|(host, _)| host.clone()).collect();
        for host in hosts {
            let ips = addresses_of(&host).unwrap_or_else(|why| {
                self.note(format!("the address of {host}: {why}"));
                Vec::new()
            });
            self.names.insert(host, ips);
        }
    }

    fn note(&mut self, text: String) {
        if self.notes.len() < 20 && !self.notes.contains(&text) {
            self.notes.push_back(text);
        }
    }

    /// A question of the check, on its socket.
    fn asked(&mut self, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut text = String::new();
        if stream.read_to_string(&mut text).is_err() {
            return;
        }
        let (head, plan) = text.split_once('\n').unwrap_or((&text, ""));
        let parts: Vec<&str> = head.split(' ').collect();
        let [verb, number, code] = parts.as_slice() else {
            return;
        };
        let is_new = number.parse().is_ok_and(|number: u64| number > self.last);
        if !is_new || *code != code_of(self.key, &["ask", verb, number, plan]) {
            self.note("a process that is not the check asked for the faults of the case".into());
            return;
        }
        self.last = number.parse().unwrap_or(u64::MAX);
        let (verb, number) = (*verb, *number);
        let answer = match verb {
            "set" => match plan.lines().map(fault_of).collect::<Result<Vec<_>, _>>() {
                Ok(faults) => {
                    self.clear();
                    self.faults = faults;
                    "ok\n".to_string()
                }
                Err(why) => format!("error\t{why}\n"),
            },
            "read" | "end" => {
                let out = self.told();
                if verb == "end" {
                    self.clear();
                }
                out + "ok\n"
            }
            "uses" => match self.lo.as_mut().map_or(Ok(String::new()), lo::Tap::told) {
                Ok(uses) => uses + "ok\n",
                Err(why) => format!("error\t{why}\n"),
            },
            _ => "error\tno such question\n".to_string(),
        };
        let code = code_of(self.key, &["told", verb, number, plan, &answer]);
        let _ = stream.write_all(format!("{answer}code\t{code}\n").as_bytes());
    }
}

impl Supervisor {
    fn clear(&mut self) {
        self.listed = None;
        self.faults.clear();
        self.names.clear();
        self.hits.clear();
        self.notes.clear();
    }

    /// What happened, for the check.
    fn told(&self) -> String {
        let mut out = String::new();
        for (at, fault) in self.faults.iter().enumerate() {
            out += &format!("fault\t{at}\t{}\t{}\n", fault.seen, fault.failed);
        }
        let mut hit = |at: usize, access: &str, path: Option<&Path>| {
            let hex = path.map_or("-".into(), |path| to_hex(path.as_os_str().as_bytes()));
            out += &format!("hit\t{at}\t{access}\t{hex}\n");
        };
        for Hit {
            at,
            access,
            path,
            to,
        } in &self.hits
        {
            let path = path.as_deref();
            match *access {
                "rename" => hit(*at, "delete", path),
                "rename new" => hit(*at, "none", path),
                access => hit(*at, access, path),
            }
            if access.starts_with("rename") {
                hit(*at, "write", to.as_deref());
            }
        }
        for note in &self.notes {
            out += &format!("note\t{}\n", to_hex(note.as_bytes()));
        }
        out
    }
}

/// The rows of the last listing of the disk: the path, and the row. None: there is no listing, so
/// nobody knows which files are old.
fn listed(state: &Path) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
    let bytes = fs::read(state.join("old")).ok()?;
    let rows = bytes
        .split(|byte| *byte == b'\n')
        .filter(|row| !row.is_empty());
    let rows = rows.map(|row| {
        let end = row
            .iter()
            .position(|byte| *byte == b'\t')
            .unwrap_or(row.len());
        (row[..end].to_vec(), row.to_vec())
    });
    Some(rows.collect())
}

/// `op errno after times path to stream host port`, with tabs, `-` for none, and the paths and the
/// host in hex.
fn fault_of(line: &str) -> Result<Fault, String> {
    let bad = || format!("a fault that cannot be read: {line}");
    let [op, errno, after, times, path, to, stream, host, port] = line
        .split('\t')
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| bad())?;
    let path_of = |text: &str| match text {
        "-" => Ok(None),
        hex => from_hex(hex).map(Some).ok_or_else(bad),
    };
    Ok(Fault {
        op: op.to_string(),
        errno: errno
            .parse()
            .ok()
            .filter(|n| (0..4096).contains(n))
            .ok_or_else(bad)?,
        after: after.parse().map_err(|_| bad())?,
        times: match times {
            "-" => None,
            times => Some(times.parse().map_err(|_| bad())?),
        },
        path: path_of(path)?,
        to: path_of(to)?,
        stream: match stream {
            "-" => None,
            "stdout" => Some(1),
            "stderr" => Some(2),
            _ => return Err(bad()),
        },
        address: match (path_of(host)?, port) {
            (None, "-") => None,
            (Some(host), port) => Some((
                String::from_utf8(host).map_err(|_| bad())?,
                port.parse().map_err(|_| bad())?,
            )),
            _ => return Err(bad()),
        },
        seen: 0,
        failed: 0,
    })
}

/// What an operation that failed is, as an effect. `none`: nothing that the listing of the disk
/// or a type speaks of.
fn access_of(op: &str, target: &Target) -> &'static str {
    let Some(path) = &target.path else {
        return "none";
    };
    let is_device = ["/dev", "/proc", "/sys"]
        .iter()
        .any(|of| path.starts_with(of));
    if is_device && !path.starts_with("/dev/shm") {
        return "none";
    }
    match op {
        "open" if target.writes => "write",
        "open" | "read" | "readdir" => "read",
        // It says that the names in the folder are safe, and changes none.
        "fsync" if path.is_dir() => "none",
        "write" | "fsync" | "truncate" | "mkdir" => "write",
        "rename" => "rename",
        "unlink" | "rmdir" => "delete",
        _ => "none",
    }
}

// --- what a syscall works on ------------------------------------------------------------------

fn target_of(
    notif: &Notif,
    known: &[&(&'static str, i32, At)],
    peers: &mut BTreeMap<u64, SocketAddr>,
) -> Result<Target, String> {
    let (_, nr, at) = *known[0];
    let args = notif.args;
    let pid = notif.pid;
    let mut ops: Vec<&'static str> = known.iter().map(|(op, ..)| *op).collect();
    if nr == UNLINKAT {
        let is = if args[2] & AT_REMOVEDIR != 0 {
            "rmdir"
        } else {
            "unlink"
        };
        ops.retain(|op| *op == is);
    }
    let mut target = Target {
        ops,
        ..Target::default()
    };
    // `open` and a rename do not follow a link at the end in the same way as the others.
    let follows = !matches!(known[0].0, "rename" | "unlink" | "rmdir" | "mkdir");
    match at {
        At::None => {}
        At::Thread { in_memory } => {
            let flags = if in_memory {
                let mut bytes = [0u8; 8];
                memory(pid, args[0], &mut bytes)?;
                u64::from_ne_bytes(bytes)
            } else {
                args[0]
            };
            if flags & CLONE_THREAD == 0 {
                target.ops.clear();
            }
        }
        At::Fd(at) => {
            let fd = args[at] as i32;
            target.fd = Some(fd);
            target.path = path_of_fd(pid, fd);
            let of_socket = |op: &&str| ["send", "receive"].contains(op);
            if target.path.is_none() && target.ops.iter().any(of_socket) {
                target.peer = peer_of(pid, fd, peers)?;
            }
            // `read` and `write` are of files, `send` and `receive` of connections.
            let is_socket = target.peer.is_some();
            target.ops.retain(|op| of_socket(op) == is_socket);
        }
        At::Address(at, length) => {
            let mut bytes = [0u8; 28];
            let length = bytes.len().min(args[length] as usize);
            memory(pid, args[at], &mut bytes[..length])?;
            target.peer = address_in(&bytes[..length]);
            // A lookup of a name connects a UDP socket too, to compare its addresses.
            if target.peer.is_some() && !is_stream(&worker_socket(pid, args[0] as i32)?) {
                target.peer = None;
            }
        }
        At::Path(at) => {
            target.path = Some(resolved(pid, AT_FDCWD, &c_text(pid, args[at])?, follows)?)
        }
        At::Dir(dir, at) => {
            let text = match args[at] {
                0 => Vec::new(),
                pointer => c_text(pid, pointer)?,
            };
            // `AT_EMPTY_PATH`: the descriptor itself.
            target.path = if text.is_empty() {
                path_of_fd(pid, args[dir] as i32)
            } else {
                Some(resolved(pid, args[dir] as i32, &text, follows)?)
            };
        }
        #[cfg(target_arch = "x86_64")]
        At::Two(from, to) => {
            target.path = Some(resolved(pid, AT_FDCWD, &c_text(pid, args[from])?, false)?);
            target.to = Some(resolved(pid, AT_FDCWD, &c_text(pid, args[to])?, false)?);
        }
        At::TwoDirs([from_dir, from, to_dir, to]) => {
            target.path = Some(resolved(
                pid,
                args[from_dir] as i32,
                &c_text(pid, args[from])?,
                false,
            )?);
            target.to = Some(resolved(
                pid,
                args[to_dir] as i32,
                &c_text(pid, args[to])?,
                false,
            )?);
        }
    }
    if known[0].0 == "open" {
        let flags = if nr == OPENAT2 {
            let mut bytes = [0u8; 8];
            memory(pid, args[2], &mut bytes)?;
            u64::from_ne_bytes(bytes)
        } else if let At::Dir(..) = at {
            args[2]
        } else if nr == 85 {
            O_WRITES
        } else {
            args[1]
        };
        target.writes = flags & O_WRITES != 0;
    }
    Ok(target)
}

fn memory(pid: u32, at: u64, into: &mut [u8]) -> Result<usize, String> {
    let file = fs::File::open(format!("/proc/{pid}/mem"));
    file.and_then(|file| file.read_at(into, at))
        .map_err(|error| format!("its memory cannot be read: {error}"))
}

fn c_text(pid: u32, at: u64) -> Result<Vec<u8>, String> {
    let mut text = Vec::new();
    // One page at a time: the page after the text can be missing.
    while text.len() < 4096 {
        let from = at + text.len() as u64;
        let mut page = vec![0u8; (4096 - (from % 4096)) as usize];
        let got = memory(pid, from, &mut page)?;
        if let Some(end) = page[..got].iter().position(|byte| *byte == 0) {
            text.extend_from_slice(&page[..end]);
            return Ok(text);
        }
        if got == 0 {
            break;
        }
        text.extend_from_slice(&page[..got]);
    }
    Err("a path that is too long".into())
}

/// The file of a descriptor. None: a socket, a pipe, or no descriptor.
fn path_of_fd(pid: u32, fd: i32) -> Option<PathBuf> {
    let link = fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
    let bytes = link.as_os_str().as_bytes();
    let bytes = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    let is_file = bytes.starts_with(b"/") && !bytes.starts_with(b"/memfd:");
    is_file.then(|| PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
}

/// A `sockaddr` of the two families of IP.
fn address_in(bytes: &[u8]) -> Option<SocketAddr> {
    let family = u16::from_ne_bytes(bytes.get(..2)?.try_into().ok()?);
    let port = u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?);
    let ip: IpAddr = match family {
        2 => <[u8; 4]>::try_from(bytes.get(4..8)?).ok()?.into(),
        10 => <[u8; 16]>::try_from(bytes.get(8..24)?).ok()?.into(),
        _ => return None,
    };
    Some(SocketAddr::new(ip.to_canonical(), port))
}

/// A copy of a socket of the worker.
fn worker_socket(pid: u32, fd: i32) -> Result<OwnedFd, String> {
    // `pid` can be a thread, and the kernel opens only its process.
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let process = status.lines().find_map(|line| line.strip_prefix("Tgid:"));
    let process: c_long = process
        .and_then(|process| process.trim().parse().ok())
        .ok_or("the process of a socket is not known")?;
    let owned = |fd: c_long| match fd {
        ..0 => Err(last_error("a socket cannot be read")),
        // SAFETY: the kernel made it for this process.
        fd => Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }),
    };
    // SAFETY: both have only numbers.
    let process = owned(unsafe { syscall(PIDFD_OPEN, process, 0 as c_long) })?;
    let process = process.as_raw_fd() as c_long;
    owned(unsafe { syscall(PIDFD_GETFD, process, fd as c_long, 0 as c_long) })
}

fn is_stream(socket: &OwnedFd) -> bool {
    const SOL_SOCKET: c_int = 1;
    const SO_TYPE: c_int = 3;
    const SOCK_STREAM: c_int = 1;
    let (mut kind, mut len) = (0, size_of::<c_int>() as u32);
    // SAFETY: the kernel writes one number.
    let done = unsafe {
        getsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            SO_TYPE,
            &raw mut kind,
            &raw mut len,
        )
    };
    done == 0 && kind == SOCK_STREAM
}

/// The other end of a TCP connection. A connection that broke has none: `known` has its last one.
fn peer_of(
    pid: u32,
    fd: i32,
    known: &mut BTreeMap<u64, SocketAddr>,
) -> Result<Option<SocketAddr>, String> {
    let link = fs::read_link(format!("/proc/{pid}/fd/{fd}")).unwrap_or_default();
    let number = link.to_str().and_then(|link| link.strip_prefix("socket:["));
    let number = number.and_then(|link| link.strip_suffix(']')?.parse::<u64>().ok());
    let Some(number) = number else {
        return Ok(None);
    };
    let socket = worker_socket(pid, fd)?;
    if !is_stream(&socket) {
        return Ok(None);
    }
    let Ok(peer) = TcpStream::from(socket).peer_addr() else {
        return Ok(known.get(&number).copied());
    };
    let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
    if known.len() >= 10_000 {
        known.clear();
    }
    known.insert(number, peer);
    Ok(Some(peer))
}

/// The addresses of a name, by the name server of the sandbox: it gives each name an address of its
/// own. Not by `/etc/hosts`: the worker can write there that another server has this name.
fn addresses_of(host: &str) -> Result<Vec<IpAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip.to_canonical()]);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()]);
    }
    let config = fs::read_to_string("/etc/resolv.conf").map_err(|e| format!("resolv.conf: {e}"))?;
    let mut servers = config
        .lines()
        .filter_map(|line| line.strip_prefix("nameserver"));
    let server = servers.next().ok_or("no name server")?.trim();
    let server: IpAddr = server.parse().map_err(|_| "a bad name server")?;
    let local = if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    // One question for the A records of the name.
    let mut question = vec![0x1f, 0x5a, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for part in host.trim_end_matches('.').split('.') {
        let length = u8::try_from(part.len())
            .ok()
            .filter(|n| (1..64).contains(n));
        question.push(length.ok_or("a bad name")?);
        question.extend(part.as_bytes());
    }
    question.extend([0, 0, 1, 0, 1]);
    let asked = || -> std::io::Result<Vec<u8>> {
        let socket = UdpSocket::bind(local)?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.connect((server, 53))?;
        socket.send(&question)?;
        let mut answer = vec![0; 4096];
        let length = socket.recv(&mut answer)?;
        answer.truncate(length);
        Ok(answer)
    };
    let answer = asked().map_err(|e| format!("the name server: {e}"))?;
    let found = a_records(&answer, question.len());
    (!found.is_empty())
        .then_some(found)
        .ok_or_else(|| "it has none".to_string())
}

/// The addresses in an answer of a name server, after the question.
fn a_records(answer: &[u8], mut at: usize) -> Vec<IpAddr> {
    let mut out = Vec::new();
    loop {
        // The name: its parts, or a pointer of two bytes.
        loop {
            match answer.get(at) {
                Some(0) => {
                    at += 1;
                    break;
                }
                Some(n) if n & 0xc0 != 0 => {
                    at += 2;
                    break;
                }
                Some(n) => at += 1 + usize::from(*n),
                None => return out,
            }
        }
        let Some(head) = answer.get(at..at + 10) else {
            return out;
        };
        let length = usize::from(u16::from_be_bytes([head[8], head[9]]));
        let Some(data) = answer.get(at + 10..at + 10 + length) else {
            return out;
        };
        if let ([0, 1], Ok(ip)) = (&head[..2], <[u8; 4]>::try_from(data)) {
            out.push(ip.into());
        }
        at += 10 + length;
    }
}

/// The path with no link and no `..`, as the listing of the disk has it.
fn resolved(pid: u32, dir: i32, text: &[u8], follow: bool) -> Result<PathBuf, String> {
    let root = fs::read_link(format!("/proc/{pid}/root")).map_err(|e| format!("its root: {e}"))?;
    if root != Path::new("/") {
        return Err("it has another root folder".into());
    }
    let text = Path::new(std::ffi::OsStr::from_bytes(text));
    let whole = if text.is_absolute() {
        text.to_path_buf()
    } else {
        let base = if dir == AT_FDCWD {
            fs::read_link(format!("/proc/{pid}/cwd")).map_err(|e| format!("its folder: {e}"))?
        } else {
            path_of_fd(pid, dir).ok_or("a folder that is not open")?
        };
        base.join(text)
    };
    if follow && let Ok(real) = fs::canonicalize(&whole) {
        return Ok(real);
    }
    if let (Some(parent), Some(name)) = (whole.parent(), whole.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        return Ok(parent.join(name));
    }
    let mut out = PathBuf::from("/");
    for part in whole.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    Ok(out)
}

/// `*` stands for any text with no `/`. The worker waits for the answer, so this goes back only to
/// the last `*`: a longer text for one before it gives the last one no other place.
fn matches(pattern: &[u8], path: &[u8]) -> bool {
    let (mut of, mut at) = (0, 0);
    // The place after the last `*`, and the end of its text.
    let mut star: Option<(usize, usize)> = None;
    while at < path.len() {
        match (pattern.get(of), star) {
            (Some(b'*'), _) => {
                of += 1;
                star = Some((of, at));
            }
            (Some(byte), _) if *byte == path[at] => {
                of += 1;
                at += 1;
            }
            (_, Some((after, end))) if path[end] != b'/' => {
                star = Some((after, end + 1));
                (of, at) = (after, end + 1);
            }
            _ => return false,
        }
    }
    pattern[of..].iter().all(|byte| *byte == b'*')
}

// --- the check, on the socket -----------------------------------------------------------------

/// The code of a text, that only the key makes (SipHash).
#[allow(deprecated)]
fn code_of(key: u128, parts: &[&str]) -> String {
    let mut hasher = std::hash::SipHasher::new_with_keys((key >> 64) as u64, key as u64);
    for part in parts {
        hasher.write(&(part.len() as u64).to_le_bytes());
        hasher.write(part.as_bytes());
    }
    format!("{:016x}", hasher.finish())
}

/// A question of the check: this process only carries it, and the answer. It has no key.
fn ask(verb: &str, state: &Path, number: &str, code: &str) -> Result<i32, String> {
    let mut plan = String::new();
    if verb == "set" {
        std::io::stdin()
            .read_to_string(&mut plan)
            .map_err(|e| e.to_string())?;
    }
    let failed = |e: std::io::Error| format!("no supervisor: {e}");
    let mut stream = UnixStream::connect(socket_of(state)).map_err(failed)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let ask = format!("{verb} {number} {code}\n{plan}");
    stream.write_all(ask.as_bytes()).map_err(failed)?;
    stream.shutdown(std::net::Shutdown::Write).map_err(failed)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).map_err(failed)?;
    print!("{answer}");
    Ok(0)
}

/// Ends each process but the `<pid>:<start time>` of `kept`, the parents of this one and the
/// threads of the kernel. A process that the install left could read the key.
fn clean(kept: &[&str]) -> Result<i32, String> {
    let first = stat_of(1).map(|stat| format!("1:{}", stat.start));
    if !first.is_some_and(|first| kept.contains(&first.as_str())) {
        return Err("a list of another system".into());
    }
    let mut mine = vec![std::process::id()];
    while let Some(parent) = mine
        .last()
        .and_then(|pid| stat_of(*pid))
        .map(|stat| stat.parent)
    {
        mine.push(parent);
    }
    for _ in 0..100 {
        let mut left = Vec::new();
        for entry in fs::read_dir("/proc").map_err(|e| e.to_string())?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let Some(stat) = stat_of(pid) else {
                continue;
            };
            let is_kept = kept.contains(&format!("{pid}:{}", stat.start).as_str());
            // Only the kernel makes a child of its thread 2: a kept process has no other one.
            if is_kept || stat.is_dead || stat.parent == 2 || mine.contains(&pid) {
                continue;
            }
            // SAFETY: a plain call.
            unsafe { kill(pid as c_int, 9) };
            left.push(format!("{pid} ({})", stat.name));
        }
        if left.is_empty() {
            println!("ok");
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(20));
        if left.len() > 1000 {
            break;
        }
    }
    Err("the processes that the install left do not end".into())
}

struct Stat {
    name: String,
    is_dead: bool,
    parent: u32,
    start: String,
}

/// None: no such process.
fn stat_of(pid: u32) -> Option<Stat> {
    let text = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let text = String::from_utf8_lossy(&text);
    // The name can have each character.
    let (before, after) = text.rsplit_once(')')?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    Some(Stat {
        name: before.split_once('(')?.1.to_string(),
        is_dead: matches!(fields.first(), Some(&("Z" | "X"))),
        parent: fields.get(1)?.parse().ok()?,
        start: fields.get(19)?.to_string(),
    })
}

/// Changes files for the check, and makes the last listing of the disk say so: the next listing
/// shows only what the worker did. A step: `write <path> <content>`, `folder <path>` or
/// `delete <path>`, with tabs, in hex. It prints `seen <access> <path>` for each change that the
/// worker made before and that the listing can no longer show.
fn change(state: &Path) -> Result<i32, String> {
    let mut steps = String::new();
    std::io::stdin()
        .read_to_string(&mut steps)
        .map_err(|e| e.to_string())?;
    let mut listing = Listing(listed(state).ok_or("there is no listing of the disk")?);
    for step in steps.lines() {
        let bad = || format!("a step that cannot be read: {step}");
        let parts: Vec<&str> = step.split('\t').collect();
        let bytes = |hex: &str| from_hex(hex).ok_or_else(bad);
        let path = |hex: &str| {
            let path = PathBuf::from(std::ffi::OsString::from_vec(bytes(hex)?));
            Ok::<_, String>(resolved(
                std::process::id(),
                AT_FDCWD,
                path.as_os_str().as_bytes(),
                false,
            )?)
        };
        match parts.as_slice() {
            ["write", at, content] => {
                let at = path(at)?;
                listing.write(&fs::canonicalize(&at).unwrap_or(at), &bytes(content)?)?;
            }
            ["folder", at] => listing.folder(&path(at)?)?,
            ["delete", at] => listing.delete(&path(at)?)?,
            _ => return Err(bad()),
        }
    }
    let mut rows: Vec<&Vec<u8>> = listing.0.values().collect();
    rows.sort();
    let mut text = Vec::new();
    for row in rows {
        text.extend_from_slice(row);
        text.push(b'\n');
    }
    let made = state.join("old.made");
    fs::write(&made, text)
        .and_then(|()| fs::rename(&made, state.join("old")))
        .map_err(|e| format!("the listing: {e}"))?;
    println!("ok");
    Ok(0)
}

/// The last listing of the disk: the path, and its row.
struct Listing(BTreeMap<Vec<u8>, Vec<u8>>);

impl Listing {
    /// As `find -printf '%p\t%y\t%C@\t%s'` writes it. None: the listing does not have it.
    fn row(path: &Path, stat: &fs::Metadata) -> Option<Vec<u8>> {
        // By its folder: in an overlay a file has the device of its layer.
        let dev = fs::metadata(path.parent()?).ok()?.dev();
        let is_there = |of: &&&str| fs::metadata(of).is_ok_and(|of| of.dev() == dev);
        ["/", "/tmp", "/run", "/dev/shm"].iter().find(is_there)?;
        let kind = match stat.file_type() {
            kind if kind.is_dir() => 'd',
            kind if kind.is_symlink() => 'l',
            kind if kind.is_file() => 'f',
            _ => return None,
        };
        let mut row = path.as_os_str().as_bytes().to_vec();
        let of = format!(
            "\t{kind}\t{}.{:09}0\t{}",
            stat.ctime(),
            stat.ctime_nsec(),
            stat.size()
        );
        row.extend_from_slice(of.as_bytes());
        Some(row)
    }

    /// Says what the worker did to `path` since the last listing. A folder that was there says
    /// nothing, as in the script of the listing.
    fn tell(&self, path: &Path) {
        let key = path.as_os_str().as_bytes();
        let now = fs::symlink_metadata(path)
            .ok()
            .and_then(|stat| Listing::row(path, &stat));
        let is_dir = |row: &[u8]| row[key.len()..].starts_with(b"\td");
        let access = match (self.0.get(key), &now) {
            (None, None) => return,
            (Some(_), None) => "delete",
            (None, Some(_)) => "write",
            (Some(old), Some(now)) if is_dir(now) || old == now => return,
            _ => "write",
        };
        println!("seen\t{access}\t{}", to_hex(key));
    }

    fn keep(&mut self, path: &Path, stat: &fs::Metadata) {
        if let Some(row) = Listing::row(path, stat) {
            self.0.insert(path.as_os_str().as_bytes().to_vec(), row);
        }
    }

    fn write(&mut self, path: &Path, content: &[u8]) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
        if let Some(parent) = path.parent() {
            self.folder(parent)?;
        }
        self.tell(path);
        // Not a new file: the worker can have this one open.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(failed)?;
        file.write_all(content).map_err(failed)?;
        // From the open file: what the worker writes after this line is its own.
        self.keep(path, &file.metadata().map_err(failed)?);
        Ok(())
    }

    fn folder(&mut self, path: &Path) -> Result<(), String> {
        if path.is_dir() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            self.folder(parent)?;
        }
        self.tell(path);
        fs::create_dir(path).map_err(|e| format!("cannot make {}: {e}", path.display()))?;
        self.keep(
            path,
            &fs::symlink_metadata(path).map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    fn delete(&mut self, path: &Path) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("cannot delete {}: {e}", path.display());
        let stat = match fs::symlink_metadata(path) {
            Ok(stat) => Some(stat),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(failed(e)),
        };
        // First what is in it: a file of the worker that nobody listed is an effect of it.
        let mut below = path.as_os_str().as_bytes().to_vec();
        below.push(b'/');
        if stat.as_ref().is_some_and(|stat| stat.is_dir()) {
            for entry in fs::read_dir(path).map_err(failed)? {
                self.delete(&entry.map_err(failed)?.path())?;
            }
        }
        let gone: Vec<Vec<u8>> = self
            .0
            .keys()
            .filter(|key| key.starts_with(&below))
            .cloned()
            .collect();
        for key in gone {
            println!("seen\tdelete\t{}", to_hex(&key));
            self.0.remove(&key);
        }
        self.tell(path);
        match stat {
            Some(stat) if stat.is_dir() => fs::remove_dir(path).map_err(failed)?,
            Some(_) => fs::remove_file(path).map_err(failed)?,
            None => {}
        }
        self.0.remove(path.as_os_str().as_bytes());
        Ok(())
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    (bytes.len() % 2 == 0).then_some(())?;
    bytes
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}
