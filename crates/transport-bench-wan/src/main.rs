//! EXPERIMENT: request/response over one multiplexed TCP connection (what a
//! worker's WebSocket is) and over one QUIC connection with a stream per
//! request, on whatever link lies between `server` and `client`.
//! `compress` measures codecs on envelopes like the engine's.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Mutex, mpsc, oneshot},
};

type Error = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = rustls::crypto::ring::default_provider().install_default();
    match args.first().map(String::as_str) {
        Some("server") => server().await.map_err(|e| anyhow::anyhow!("{e}")),
        // client <host> <tcp|quic> <bytes> <concurrency> <seconds> [big bytes in flight]
        Some("client") => client(&args[1..]).await.map_err(|e| anyhow::anyhow!("{e}")),
        Some("compress") => {
            compress();
            Ok(())
        }
        _ => anyhow::bail!("server | client | compress"),
    }
}

// Frames on TCP: u64 request id, u32 length, u32 length of the answer, payload.

async fn server() -> Result<(), Error> {
    let tcp = TcpListener::bind("0.0.0.0:47300").await?;
    tokio::spawn(async move {
        loop {
            let (socket, _) = tcp.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let (read, mut write) = socket.into_split();
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
            tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    if write.write_all(&frame).await.is_err() {
                        break;
                    }
                }
            });
            tokio::spawn(async move {
                let mut read = BufReader::with_capacity(128 * 1024, read);
                let mut head = [0u8; 16];
                while read.read_exact(&mut head).await.is_ok() {
                    let len = u32::from_le_bytes(head[8..12].try_into().unwrap());
                    let answer = u32::from_le_bytes(head[12..].try_into().unwrap()) as usize;
                    let mut body = vec![0u8; len as usize];
                    if read.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    let mut frame = Vec::with_capacity(16 + answer);
                    frame.extend_from_slice(&head[..8]);
                    frame.extend_from_slice(&(answer as u32).to_le_bytes());
                    frame.extend_from_slice(&[0; 4]);
                    frame.resize(16 + answer, b'x');
                    let _ = tx.send(frame).await;
                }
            });
        }
    });

    let cert = rcgen::generate_simple_self_signed(vec!["bench".into()])?;
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let mut config = quinn::ServerConfig::with_single_cert(vec![cert.cert.into()], key.into())?;
    config.transport_config(transport());
    let endpoint = quinn::Endpoint::server(config, "0.0.0.0:47301".parse()?)?;
    println!("ready");
    while let Some(incoming) = endpoint.accept().await {
        tokio::spawn(async move {
            let Ok(connection) = incoming.await else {
                return;
            };
            while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                tokio::spawn(async move {
                    let Ok(body) = recv.read_to_end(64 << 20).await else {
                        return;
                    };
                    let answer = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
                    let _ = send.write_all(&vec![b'x'; answer]).await;
                    let _ = send.finish();
                });
            }
        });
    }
    Ok(())
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams(4096u32.into())
        .stream_receive_window((16u32 << 20).into())
        .receive_window((64u32 << 20).into())
        .send_window(64 << 20);
    Arc::new(config)
}

#[derive(Clone)]
enum Link {
    Tcp {
        out: mpsc::Sender<Vec<u8>>,
        waiting: Arc<Mutex<HashMap<u64, oneshot::Sender<usize>>>>,
        next: Arc<std::sync::atomic::AtomicU64>,
    },
    Quic(quinn::Connection),
}

impl Link {
    async fn open(host: &str, kind: &str) -> Result<Self, Error> {
        if kind == "tcp" {
            let socket = TcpStream::connect((host, 47300)).await?;
            socket.set_nodelay(true)?;
            let (read, mut write) = socket.into_split();
            let (out, mut rx) = mpsc::channel::<Vec<u8>>(64);
            tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    write.write_all(&frame).await.unwrap();
                }
            });
            let waiting: Arc<Mutex<HashMap<u64, oneshot::Sender<usize>>>> = Default::default();
            let answers = waiting.clone();
            tokio::spawn(async move {
                let mut read = BufReader::with_capacity(128 * 1024, read);
                let mut head = [0u8; 16];
                while read.read_exact(&mut head).await.is_ok() {
                    let id = u64::from_le_bytes(head[..8].try_into().unwrap());
                    let len = u32::from_le_bytes(head[8..12].try_into().unwrap()) as usize;
                    let mut body = vec![0u8; len];
                    read.read_exact(&mut body).await.unwrap();
                    if let Some(answer) = answers.lock().await.remove(&id) {
                        let _ = answer.send(len);
                    }
                }
            });
            return Ok(Self::Tcp {
                out,
                waiting,
                next: Default::default(),
            });
        }
        let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
        let crypto = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate))
            .with_no_client_auth();
        let mut config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?,
        ));
        config.transport_config(transport());
        endpoint.set_default_client_config(config);
        let addr = tokio::net::lookup_host((host, 47301))
            .await?
            .next()
            .unwrap();
        Ok(Self::Quic(endpoint.connect(addr, "bench")?.await?))
    }

    async fn call(&self, bytes: usize, answer: usize) {
        match self {
            Self::Tcp { out, waiting, next } => {
                let id = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (tx, rx) = oneshot::channel();
                waiting.lock().await.insert(id, tx);
                let mut frame = Vec::with_capacity(16 + bytes);
                frame.extend_from_slice(&id.to_le_bytes());
                frame.extend_from_slice(&(bytes as u32).to_le_bytes());
                frame.extend_from_slice(&(answer as u32).to_le_bytes());
                frame.resize(16 + bytes, b'x');
                out.send(frame).await.unwrap();
                assert_eq!(rx.await.unwrap(), answer);
            }
            Self::Quic(connection) => {
                let (mut send, mut recv) = connection.open_bi().await.unwrap();
                let mut body = (answer as u32).to_le_bytes().to_vec();
                body.resize(bytes.max(4), b'x');
                send.write_all(&body).await.unwrap();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(64 << 20).await.unwrap().len(), answer);
            }
        }
    }
}

async fn client(args: &[String]) -> Result<(), Error> {
    let (host, kind) = (&args[0], args[1].as_str());
    let bytes: usize = args[2].parse()?;
    let concurrency: usize = args[3].parse()?;
    let secs: f64 = args[4].parse()?;
    let big: usize = args.get(5).map_or(Ok(0), |v| v.parse())?;
    let link = Link::open(host, kind).await?;
    for _ in 0..20 {
        link.call(bytes, bytes).await;
    }
    let deadline = Instant::now() + Duration::from_secs_f64(secs);
    let background = (big > 0).then(|| {
        let link = link.clone();
        tokio::spawn(async move {
            while Instant::now() < deadline {
                link.call(big, 16).await;
            }
        })
    });
    let tasks: Vec<_> = (0..concurrency)
        .map(|_| {
            let link = link.clone();
            tokio::spawn(async move {
                let mut ns = Vec::new();
                while Instant::now() < deadline {
                    let begin = Instant::now();
                    link.call(bytes, bytes).await;
                    ns.push(begin.elapsed().as_nanos() as u64);
                }
                ns
            })
        })
        .collect();
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await?);
    }
    if let Some(task) = background {
        task.abort();
    }
    all.sort_unstable();
    let at = |q: f64| all[((all.len() - 1) as f64 * q) as usize] as f64 / 1e6;
    println!(
        "{}",
        json!({ "kind": kind, "bytes": bytes, "conc": concurrency, "big": big, "ops_s": all.len() as f64 / secs,
                "p50_ms": at(0.5), "p90_ms": at(0.9), "p99_ms": at(0.99), "max_ms": at(1.0) })
    );
    Ok(())
}

/// Accepts the benchmark server's self-signed certificate.
#[derive(Debug)]
struct AnyCertificate;

impl rustls::client::danger::ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// An `invokefunction` envelope whose data is about `bytes` of records.
fn envelope(bytes: usize) -> String {
    let record = |i: usize| {
        let h = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        json!({ "id": format!("ord_{h:016x}"), "customer": format!("Cliente {}", h % 9973),
                "email": format!("c{}@example.com", h % 99991), "total": (h % 1_000_000) as f64 / 100.0,
                "paid": h % 3 == 0, "created_at": 1_798_000_000u64 + h % 1_000_000, "tags": ["retail", "br"] })
    };
    let count = bytes / (record(1).to_string().len() + 1);
    json!({ "type": "invokefunction", "invocation_id": "7f0b7a0e-7a55-4f8e-9f0e-0d8f3f0f6c11",
            "function_id": "orders::import", "traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "data": { "items": (0..count.max(1)).map(record).collect::<Vec<_>>() } })
    .to_string()
}

fn compress() {
    use std::io::{Read, Write};
    for bytes in [300, 2_000, 10_000, 100_000, 1_000_000] {
        let input = envelope(bytes);
        let input = input.as_bytes();
        let rounds = (20_000_000 / input.len()).clamp(5, 20_000);
        let time = |f: &mut dyn FnMut() -> Vec<u8>| {
            let out = f();
            let begin = Instant::now();
            for _ in 0..rounds {
                std::hint::black_box(f());
            }
            (out, begin.elapsed().as_secs_f64() * 1e6 / rounds as f64)
        };
        let report = |name: &str, packed: (Vec<u8>, f64), unpack_us: f64| {
            println!(
                "{}",
                json!({ "codec": name, "bytes": input.len(), "packed": packed.0.len(),
                        "ratio": input.len() as f64 / packed.0.len() as f64,
                        "pack_us": packed.1, "unpack_us": unpack_us })
            );
        };
        let deflate = time(&mut || {
            let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
            e.write_all(input).unwrap();
            e.finish().unwrap()
        });
        let packed = deflate.0.clone();
        let (_, us) = time(&mut || {
            let mut out = Vec::with_capacity(input.len());
            flate2::read::DeflateDecoder::new(&packed[..])
                .read_to_end(&mut out)
                .unwrap();
            out
        });
        report("deflate-6", deflate, us);
        for level in [1, 3] {
            let mut compressor = zstd::bulk::Compressor::new(level).unwrap();
            let zstd = time(&mut || compressor.compress(input).unwrap());
            let packed = zstd.0.clone();
            let mut decompressor = zstd::bulk::Decompressor::new().unwrap();
            let (_, us) = time(&mut || decompressor.decompress(&packed, input.len()).unwrap());
            report(&format!("zstd-{level}"), zstd, us);
        }
    }
}
