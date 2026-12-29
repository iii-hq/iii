//! `lo.rs` with packets as a VM shows them: the kernel 6.12 of the guest, the packet socket on `lo`.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::net::UnixDatagram;
use std::time::{Duration, Instant};

#[path = "lo.rs"]
#[allow(dead_code)]
mod lo;

const SYN: u8 = 2;
const RST_ACK: u8 = 0x14;
const SYN_ACK: u8 = 0x12;
const ACK: u8 = 0x10;

fn address(text: &str) -> SocketAddr {
    text.parse().expect("an address")
}

fn ip(protocol: u8, from: IpAddr, to: IpAddr, rest: &[u8]) -> Vec<u8> {
    let mut packet = match from {
        IpAddr::V4(_) => vec![0x45, 0, 0, 0, 0, 0, 0x40, 0, 64, protocol, 0, 0],
        IpAddr::V6(_) => vec![0x60, 0, 0, 0, 0, 0, protocol, 64],
    };
    for ip in [from, to] {
        match ip {
            IpAddr::V4(ip) => packet.extend(ip.octets()),
            IpAddr::V6(ip) => packet.extend(ip.octets()),
        }
    }
    packet.extend(rest);
    packet
}

fn ports(from: SocketAddr, to: SocketAddr) -> Vec<u8> {
    [from.port().to_be_bytes(), to.port().to_be_bytes()].concat()
}

fn tcp(flags: u8, from: &str, to: &str, number: u32) -> Vec<u8> {
    let (from, to) = (address(from), address(to));
    let mut rest = ports(from, to);
    rest.extend(number.to_be_bytes());
    rest.extend([0, 0, 0, 0, 0x50, flags, 0, 0, 0, 0, 0, 0]);
    ip(6, from.ip(), to.ip(), &rest)
}

fn udp(from: &str, to: &str) -> Vec<u8> {
    let (from, to) = (address(from), address(to));
    ip(
        17,
        from.ip(),
        to.ip(),
        &[ports(from, to), vec![0, 9, 0, 0, b'x']].concat(),
    )
}

/// "Port unreachable" for `lost`, from its receiver.
fn unreachable(lost: &[u8], from: &str, to: &str) -> Vec<u8> {
    let (from, to) = (address(from).ip(), address(to).ip());
    let (protocol, kind) = if from.is_ipv4() {
        (1, [3, 3])
    } else {
        (58, [1, 4])
    };
    ip(protocol, to, from, &[&kind[..], &[0; 6], lost].concat())
}

/// The uses that the check gets, one step after the other.
fn told(steps: &[Vec<Vec<u8>>]) -> Vec<String> {
    let mut seen = lo::Seen::default();
    let step = |packets: &Vec<Vec<u8>>| {
        for packet in packets {
            seen.packet(packet, Instant::now());
        }
        seen.told(Instant::now()).trim_end().replace('\t', " ")
    };
    steps.iter().map(step).collect()
}

#[test]
fn a_connection_that_nobody_takes_is_a_use() {
    let refused =
        |of: &str, at: &str, number| vec![tcp(SYN, of, at, number), tcp(RST_ACK, at, of, 0)];
    let (a, b, c) = ("127.0.0.1:40000", "127.0.0.1:6379", "127.0.0.1:40001");
    let mut lite = udp(a, "127.0.0.1:53");
    lite[9] = 136;
    // The filter keeps the datagram itself out.
    let lost = |of: &str, at: &str| vec![unreachable(&udp(of, at), of, at)];
    assert_eq!(
        told(&[
            refused(a, b, 7),
            refused("[::1]:40000", "[::1]:6379", 7),
            // The own address of the guest: it goes over `lo` too.
            refused("100.96.0.2:40000", "100.96.0.2:6379", 7),
            [refused(a, b, 8), refused(c, b, 7), lost(a, "127.0.0.1:53")].concat(),
            lost("[::1]:9", "[::1]:53"),
            // Another protocol with ports: UDP-Lite.
            vec![unreachable(&lite, a, "127.0.0.1:53")],
            vec![],
        ]),
        [
            "use tcp 127.0.0.1 6379 1",
            "use tcp ::1 6379 1",
            "use tcp 100.96.0.2 6379 1",
            "use tcp 127.0.0.1 6379 2\nuse udp 127.0.0.1 53 1",
            "use udp ::1 53 1",
            "use udp 127.0.0.1 53 1",
            "",
        ]
    );
}

#[test]
fn one_to_a_process_of_the_worker_is_no_use() {
    let (a, b) = ("127.0.0.1:40000", "127.0.0.1:5432");
    let taken = vec![tcp(SYN, a, b, 7), tcp(SYN_ACK, b, a, 1), tcp(ACK, a, b, 8)];
    let steps = [
        taken.clone(),
        // The server closes with data that it did not read: an answer to no SYN.
        vec![tcp(RST_ACK, b, a, 9)],
        // The listener is gone: the same two ports.
        vec![tcp(SYN, a, b, 90), tcp(RST_ACK, b, a, 0)],
        taken,
    ];
    assert_eq!(told(&steps), ["", "", "use tcp 127.0.0.1 5432 1", ""]);
}

/// The worker can stop the RST with a rule of its firewall, or close the socket before it comes.
#[test]
fn a_syn_with_no_answer_is_a_use_once() {
    let (a, b) = ("127.0.0.1:40000", "127.0.0.1:6379");
    // The kernel sends it again in the next step.
    let again = vec![tcp(SYN, a, b, 7)];
    let steps = [again.clone(), again.clone(), vec![tcp(SYN, a, b, 8)], again];
    assert_eq!(
        told(&steps),
        [
            "use tcp 127.0.0.1 6379 1",
            "",
            "use tcp 127.0.0.1 6379 1",
            ""
        ]
    );
    // From a port to itself, nobody listens.
    let own = vec![tcp(SYN, b, b, 7), tcp(SYN_ACK, b, b, 7)];
    assert_eq!(told(&[own]), ["use tcp 127.0.0.1 6379 1"]);
}

/// One that starts after the question is of the next step: its answer can still come.
#[test]
fn a_syn_after_the_question_waits_for_its_answer() {
    let (a, b) = ("127.0.0.1:40000", "127.0.0.1:5432");
    let mut seen = lo::Seen::default();
    let asked = Instant::now();
    seen.packet(&tcp(SYN, a, b, 7), asked + Duration::from_millis(1));
    assert!(!seen.waits(asked));
    assert_eq!(seen.told(asked), "");
    let later = asked + Duration::from_millis(1);
    assert!(seen.waits(later));
    seen.packet(&tcp(SYN_ACK, b, a, 1), later);
    assert!(!seen.waits(later));
    assert_eq!(seen.told(later), "");
}

#[test]
fn a_packet_that_ends_too_early_says_nothing() {
    let syn = tcp(SYN, "127.0.0.1:1", "127.0.0.1:2", 7);
    let syn6 = tcp(SYN, "[::1]:1", "[::1]:2", 7);
    let lost = unreachable(
        &udp("127.0.0.1:1", "127.0.0.1:2"),
        "127.0.0.1:1",
        "127.0.0.1:2",
    );
    let mut seen = lo::Seen::default();
    for packet in [&syn, &syn6, &lost] {
        for size in 0..packet.len() {
            seen.packet(&packet[..size], Instant::now());
        }
    }
    // The flags of a SYN are its byte 13, and the ports of the lost packet its first four.
    let uses = seen.told(Instant::now());
    let hosts: Vec<&str> = uses
        .lines()
        .filter_map(|line| line.split('\t').nth(2))
        .collect();
    assert_eq!(hosts, ["127.0.0.1", "::1", "127.0.0.1"], "{uses}");
}

/// The filter runs in the kernel, here on a socket that needs no rights.
#[test]
fn the_filter_lets_only_the_packets_of_a_use_through() {
    let (from, to) = UnixDatagram::pair().expect("a pair");
    to.set_nonblocking(true).expect("non-blocking");
    lo::attach(&to, lo::KEPT).expect("the filter");
    let passes = |packet: &[u8]| {
        from.send(packet).expect("send");
        let mut into = [0u8; 600];
        match to.recv(&mut into) {
            Ok(size) => {
                assert_eq!(into[..size], packet[..packet.len().min(512)]);
                true
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::WouldBlock);
                false
            }
        }
    };
    let (a, b) = ("127.0.0.1:40000", "127.0.0.1:6379");
    let (c, d) = ("[::1]:40000", "[::1]:6379");
    let mut long = tcp(SYN, a, b, 7);
    long.resize(2000, 0);
    // Four bytes of options before TCP, and one more header.
    let mut options = tcp(SYN, a, b, 7);
    options[0] = 0x46;
    options.splice(20..20, [1; 4]);
    let mut data_options = options.clone();
    data_options[24 + 13] = ACK;
    let mut more = tcp(SYN, c, d, 7);
    more[6] = 60;
    more.splice(40..40, [6, 0, 1, 4, 0, 0, 0, 0]);
    let mut part = tcp(SYN, a, b, 7);
    part[7] = 1;
    for (packet, kept, what) in [
        (tcp(SYN, a, b, 7), true, "SYN"),
        (tcp(SYN_ACK, b, a, 7), true, "SYN-ACK"),
        (tcp(ACK, a, b, 7), false, "data"),
        (tcp(RST_ACK, b, a, 7), false, "RST"),
        (tcp(SYN, c, d, 7), true, "SYN, IPv6"),
        (tcp(ACK, c, d, 7), false, "data, IPv6"),
        (long, true, "a SYN with data"),
        (options, true, "a SYN with options"),
        (data_options, false, "data with options"),
        (more.clone(), true, "a SYN after one more header"),
        (part, false, "a later part"),
        (udp(a, b), false, "a datagram"),
        (udp(c, d), false, "a datagram, IPv6"),
        (udp(a, "127.255.255.255:9"), true, "a broadcast"),
        (udp(a, "224.0.0.251:5353"), true, "a multicast"),
        (udp(c, "[ff02::fb]:5353"), true, "a multicast, IPv6"),
        (unreachable(&udp(a, b), a, b), true, "unreachable"),
        (unreachable(&udp(c, d), c, d), true, "unreachable, IPv6"),
        (vec![0; 60], false, "no IP"),
    ] {
        assert_eq!(passes(&packet), kept, "{what}");
    }
    assert_eq!(told(&[vec![more]]), ["use tcp ::1 6379 1"]);
    let many = udp(a, "127.255.255.255:9");
    assert_eq!(told(&[vec![many]]), ["use udp 127.255.255.255 9 1"]);

    // Only what the sender puts on `lo`: this socket has no such packet.
    lo::attach(&to, &[lo::SENT, lo::KEPT].concat()).expect("the filter");
    assert!(!passes(&tcp(SYN, a, b, 7)));
}

/// With no right for a packet socket, the worker does not start: the check says why.
#[test]
fn with_no_rights_there_is_an_error() {
    if !nix::unistd::geteuid().is_root() {
        let why = lo::Tap::open().err().expect("an error");
        assert!(
            why.starts_with("the loopback interface: a packet socket: "),
            "{why}"
        );
    }
}
