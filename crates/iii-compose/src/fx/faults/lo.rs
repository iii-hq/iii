// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The loopback interface of a run with `"loopback": true`: a part of `guest.rs`, with no crate too.
//!
//! ```text
//! worker ── connect 127.0.0.1:5432 ──► lo ──► a process of the worker listens: SYN, SYN-ACK
//!                                      │      nobody listens:                  SYN, no SYN-ACK
//!                                      ▼
//!                       a packet socket of the parent of the worker: a use of 127.0.0.1:5432
//! ```
//!
//! The kernel says who listens, and not a list of the listeners: one that a function opens for a
//! moment counts for its moment. A datagram that nobody gets has a "port unreachable" of the kernel.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int, c_void};
use std::fs;
use std::io::Error;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn bind(fd: c_int, address: *const c_void, size: u32) -> c_int;
    fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_void, size: u32) -> c_int;
    fn getsockopt(
        fd: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        size: *mut u32,
    ) -> c_int;
    fn recv(fd: c_int, into: *mut c_void, size: usize, flags: c_int) -> isize;
    fn if_nametoindex(name: *const c_char) -> u32;
    fn ioctl(fd: c_int, request: u64, ...) -> c_int;
}

/// The time for the answer to a SYN: on `lo` the kernel gives it before `connect` returns.
const ANSWER: Duration = Duration::from_millis(100);
/// The bytes of the packets that wait for a read, for the kernel.
const BUFFER: c_int = 16 << 20;
/// The protocol of a use.
const TCP: &str = "tcp";
const UDP: &str = "udp";

// The instructions of a filter of the kernel.
const WORD: u16 = 0x20;
const HALF: u16 = 0x28;
const BYTE: u16 = 0x30;
/// The size of the IPv4 header, and a byte after it.
const HEADER: u16 = 0xb1;
const AFTER: u16 = 0x50;
const AND: u16 = 0x54;
const IS: u16 = 0x15;
const FROM: u16 = 0x35;
const HAS: u16 = 0x45;
const KEEP: u16 = 0x06;

/// A line of the filter: its name, the instruction and its value, and the line after it when that
/// is true, and when not. No name: the next line.
type Line = (&'static str, u16, u32, &'static str, &'static str);

/// Each packet is there two times: only as its sender puts it on `lo`.
pub const SENT: &[Line] = &[
    ("", WORD, 0xffff_f004, "", ""), // the direction
    ("", IS, 4, "", "drop"),
];

/// What the program reads: each SYN, each ICMP message, and each datagram to more than one receiver.
/// Not the traffic after a SYN: a buffer full of it would lose a use.
pub const KEPT: &[Line] = &[
    ("", BYTE, 0, "", ""), // the version
    ("", AND, 0xf0, "", ""),
    ("", IS, 0x60, "v6", ""),
    ("", IS, 0x40, "", "drop"),
    ("", BYTE, 9, "", ""), // the protocol
    ("", IS, 1, "keep", ""),
    ("", IS, 17, "udp", ""),
    ("", IS, 6, "", "drop"),
    ("", HALF, 6, "", ""), // a later part of a packet has no flags
    ("", HAS, 0x1fff, "drop", ""),
    ("", HEADER, 0, "", ""),
    ("", AFTER, 13, "", ""), // the flags
    ("", HAS, 2, "keep", "drop"),
    ("udp", WORD, 16, "", ""), // the receiver
    ("", IS, 0x7fff_ffff, "keep", ""),
    ("", FROM, 0xe000_0000, "keep", "drop"),
    ("v6", BYTE, 6, "", ""), // the next header
    ("", IS, 17, "udp6", ""),
    // ICMP, or one more header before the protocol.
    ("", IS, 6, "", "keep"),
    ("", BYTE, 53, "", ""),
    ("", HAS, 2, "keep", "drop"),
    ("udp6", BYTE, 24, "", ""),
    ("", IS, 0xff, "keep", "drop"),
    ("keep", KEEP, 512, "", ""),
    ("drop", KEEP, 0, "", ""),
];

#[repr(C)]
struct Step {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct Program {
    len: u16,
    steps: *const Step,
}

fn steps_of(lines: &[Line]) -> Vec<Step> {
    let far = |at: usize, name: &str| match name {
        "" => 0,
        name => lines.iter().position(|line| line.0 == name).unwrap_or(0) - at - 1,
    };
    let step = |(at, &(_, code, k, yes, no)): (usize, &Line)| Step {
        code,
        jt: far(at, yes) as u8,
        jf: far(at, no) as u8,
        k,
    };
    lines.iter().enumerate().map(step).collect()
}

fn failed(what: &str) -> String {
    format!("the loopback interface: {what}: {}", Error::last_os_error())
}

/// Puts the filter of `lines` on a socket.
pub fn attach(fd: &impl AsRawFd, lines: &[Line]) -> Result<(), String> {
    let steps = steps_of(lines);
    let program = Program {
        len: steps.len() as u16,
        steps: steps.as_ptr(),
    };
    // 26: SO_ATTACH_FILTER. The kernel copies the program.
    set(fd, 26, &program, "the filter")
}

/// Sets an option of the socket itself.
fn set<T>(fd: &impl AsRawFd, name: c_int, value: &T, what: &str) -> Result<(), String> {
    let size = size_of::<T>() as u32;
    // SAFETY: the kernel reads `size` bytes of `value`. 1: SOL_SOCKET.
    match unsafe { setsockopt(fd.as_raw_fd(), 1, name, (&raw const *value).cast(), size) } {
        0 => Ok(()),
        _ => Err(failed(what)),
    }
}

/// The packet socket on `lo`. It is close-on-exec: the worker never has it.
pub struct Tap {
    fd: OwnedFd,
    seen: Seen,
}

impl Tap {
    /// Sets `lo` up, and sees each packet from then on. Before the worker starts.
    pub fn open() -> Result<Tap, String> {
        // SAFETY: a plain call. 17: AF_PACKET. 2: SOCK_DGRAM, with no header of the interface;
        // non-blocking and close-on-exec. Protocol 0: no packet before the bind.
        let fd = unsafe { socket(17, 2 | 0o4000 | 0o2_000_000, 0) };
        if fd < 0 {
            return Err(failed("a packet socket"));
        }
        // SAFETY: the kernel just gave this descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        attach(&fd, &[SENT, KEPT].concat())?;
        // 33: SO_RCVBUFFORCE.
        set(&fd, 33, &BUFFER, "the buffer")?;
        // The kernel sends no more "port unreachable" than this.
        for name in ["icmp_msgs_per_sec", "icmp_msgs_burst"] {
            let path = format!("/proc/sys/net/ipv4/{name}");
            fs::write(&path, "10000000").map_err(|e| format!("{path}: {e}"))?;
        }
        // SAFETY: a string with its NUL.
        let index = unsafe { if_nametoindex(c"lo".as_ptr()) };
        let mut address = [0u8; 20];
        address[..2].copy_from_slice(&17u16.to_ne_bytes());
        // ETH_P_ALL: also the packets that go out.
        address[2..4].copy_from_slice(&3u16.to_be_bytes());
        address[4..8].copy_from_slice(&index.to_ne_bytes());
        // SAFETY: `address` is a sockaddr_ll, and has its size.
        if index == 0 || unsafe { bind(fd.as_raw_fd(), address.as_ptr().cast(), 20) } != 0 {
            return Err(failed("the bind"));
        }
        up()?;
        Ok(Tap {
            fd,
            seen: Seen::default(),
        })
    }

    /// The packets that wait.
    pub fn read(&mut self) {
        let mut packet = [0u8; 512];
        loop {
            // SAFETY: `packet` has its size.
            let size = unsafe { recv(self.fd.as_raw_fd(), packet.as_mut_ptr().cast(), 512, 0) };
            let Ok(size) = usize::try_from(size) else {
                return;
            };
            self.seen.packet(&packet[..size.min(512)], Instant::now());
        }
    }

    /// The uses since the last question, for the check.
    pub fn told(&mut self) -> Result<String, String> {
        self.read();
        let asked = Instant::now();
        while self.seen.waits(asked) && asked.elapsed() < ANSWER {
            std::thread::sleep(Duration::from_millis(5));
            self.read();
        }
        let (mut counts, mut size) = ([0u32; 2], 8u32);
        // SAFETY: `counts` has its size. 263: SOL_PACKET, 6: PACKET_STATISTICS, which starts again
        // at each read.
        let done = unsafe {
            let into = counts.as_mut_ptr().cast();
            getsockopt(self.fd.as_raw_fd(), 263, 6, into, &mut size)
        };
        match (done, counts[1]) {
            (0, 0) => Ok(self.seen.told(asked)),
            (0, lost) => Err(format!("the loopback interface: {lost} packets are lost")),
            _ => Err(failed("the count of the packets")),
        }
    }
}

/// `ifconfig lo up`.
fn up() -> Result<(), String> {
    // SAFETY: a plain call. 2: AF_INET, 2: SOCK_DGRAM, close-on-exec.
    let fd = unsafe { socket(2, 2 | 0o2_000_000, 0) };
    if fd < 0 {
        return Err(failed("a socket"));
    }
    // SAFETY: the kernel just gave this descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // An ifreq: the name, and the flags in the first two bytes after it.
    let mut request = [0u8; 40];
    request[..2].copy_from_slice(b"lo");
    // SAFETY: `request` has the size of an ifreq. 0x8913: SIOCGIFFLAGS, 0x8914: SIOCSIFFLAGS.
    let done = unsafe {
        ioctl(fd.as_raw_fd(), 0x8913, request.as_mut_ptr()) == 0 && {
            request[16] |= 1;
            ioctl(fd.as_raw_fd(), 0x8914, request.as_mut_ptr()) == 0
        }
    };
    if done { Ok(()) } else { Err(failed("up")) }
}

/// What the packets say.
#[derive(Default)]
pub struct Seen {
    /// Each SYN with no answer yet: its two ends, its number, and since when.
    open: BTreeMap<(SocketAddr, SocketAddr), (u32, Instant)>,
    /// The ones that the check has already: without an answer, the kernel sends a SYN again.
    old: BTreeSet<(SocketAddr, SocketAddr, u32)>,
    uses: BTreeMap<(&'static str, SocketAddr), u64>,
}

impl Seen {
    pub fn packet(&mut self, packet: &[u8], now: Instant) {
        let Some((protocol, from, to, rest)) = ip(packet) else {
            return;
        };
        match protocol {
            6 => {
                let Some((from, to)) = ends(from, to, rest) else {
                    return;
                };
                let (Some(number), Some(flags)) = (word(rest, 4), rest.get(13)) else {
                    return;
                };
                match flags & 0x12 {
                    // From a port to itself, the SYN is its own answer, and nobody listens.
                    2 if !self.old.contains(&(from, to, number)) => {
                        self.open.entry((from, to)).or_insert((number, now)).0 = number;
                    }
                    0x12 if from != to => {
                        self.open.remove(&(to, from));
                    }
                    _ => {}
                }
            }
            // To more than one receiver: the kernel sends no error.
            17 => {
                if let Some((_, to)) = ends(from, to, rest) {
                    *self.uses.entry((UDP, to)).or_default() += 1;
                }
            }
            // "Unreachable", with the start of the packet that nobody gets.
            1 | 58 if rest.first() == Some(if protocol == 1 { &3 } else { &1 }) => {
                // A SYN counts with no answer, also when this one comes for it.
                let lost = rest.get(8..).and_then(ip);
                if let Some((protocol, from, to, rest)) = lost
                    && protocol != 6
                    && let Some((_, to)) = ends(from, to, rest)
                {
                    *self.uses.entry((UDP, to)).or_default() += 1;
                }
            }
            _ => {}
        }
    }

    /// Whether a SYN from before `asked` has no answer.
    pub fn waits(&self, asked: Instant) -> bool {
        self.open.values().any(|(_, since)| *since <= asked)
    }

    /// `use <protocol> <address> <port> <count>` for each use from before `asked`, and it starts
    /// again.
    pub fn told(&mut self, asked: Instant) -> String {
        let open = std::mem::take(&mut self.open).into_iter();
        let (new, old): (BTreeMap<_, _>, BTreeMap<_, _>) =
            open.partition(|(_, (_, since))| *since > asked);
        self.open = new;
        for ((from, to), (number, _)) in old {
            self.old.insert((from, to, number));
            *self.uses.entry((TCP, to)).or_default() += 1;
        }
        let uses = std::mem::take(&mut self.uses).into_iter();
        let line = |((protocol, to), count): ((&str, SocketAddr), u64)| {
            format!("use\t{protocol}\t{}\t{}\t{count}\n", to.ip(), to.port())
        };
        uses.map(line).collect()
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(four))
}

/// The two ports at the start of TCP and UDP.
fn ends(from: IpAddr, to: IpAddr, rest: &[u8]) -> Option<(SocketAddr, SocketAddr)> {
    let ports = word(rest, 0)?;
    let (of, at) = ((ports >> 16) as u16, ports as u16);
    Some((SocketAddr::new(from, of), SocketAddr::new(to, at)))
}

/// The protocol of an IP packet, its two addresses, and what comes after its headers.
fn ip(packet: &[u8]) -> Option<(u8, IpAddr, IpAddr, &[u8])> {
    let first = *packet.first()?;
    if first >> 4 == 4 {
        let address = |at| Some(IpAddr::V4(Ipv4Addr::from_bits(word(packet, at)?)));
        let rest = packet.get(usize::from(first & 15) * 4..)?;
        return Some((*packet.get(9)?, address(12)?, address(16)?, rest));
    }
    let address = |at: usize| {
        let bytes: [u8; 16] = packet.get(at..at + 16)?.try_into().ok()?;
        Some(IpAddr::V6(Ipv6Addr::from(bytes)))
    };
    let (mut next, mut rest) = (*packet.get(6)?, packet.get(40..)?);
    // Hop by hop, routing, destination options; a fragment has one size.
    while [0, 43, 44, 60].contains(&next) {
        let size = if next == 44 {
            8
        } else {
            usize::from(*rest.get(1)?) * 8 + 8
        };
        (next, rest) = (*rest.first()?, rest.get(size..)?);
    }
    Some((next, address(8)?, address(24)?, rest))
}
