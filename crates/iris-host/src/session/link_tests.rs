//! Streams over made-up connections, to see how old pictures are when they arrive.

use std::{
    net::{SocketAddr, UdpSocket},
    sync::LazyLock,
};

use iris_voxl::encoder_trait::{EncodedPacket, FrameFormat};
use quinn::crypto::rustls::QuicClientConfig;
use socket2::SockRef;
use tokio_rustls::rustls::{self, pki_types::PrivateKeyDer};

use super::*;
use crate::CapturedPlane;

static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_us() -> u64 {
    STARTED.elapsed().as_micros() as u64
}

/// Makes packets of the size that was asked for, give or take a third.
struct SizedEncoder {
    config: EncoderConfig,
    keyframe: bool,
    count: usize,
}

impl VideoEncoder for SizedEncoder {
    fn encode(&mut self, frame: &Frame) -> Result<Option<EncodedPacket>, String> {
        // As long as real ones take.
        thread::sleep(Duration::from_millis(3));
        self.count += 1;
        let keyframe = std::mem::take(&mut self.keyframe);
        let even = self.config.max_kbps as usize * 125 / self.config.fps as usize;
        let len = even * (67 + self.count * 29 % 67) / 100 * if keyframe { 6 } else { 1 };
        Ok(Some(EncodedPacket {
            data: vec![0; len].into(),
            is_keyframe: keyframe,
            timestamp_us: frame.timestamp_us,
        }))
    }

    fn request_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn reconfigure(&mut self, config: &EncoderConfig) -> Result<(), String> {
        self.config = config.clone();
        Ok(())
    }
}

/// What a connection carries from the host to the client.
#[derive(Clone, Copy)]
struct Link {
    /// By second, starting over after the last.
    mbps: &'static [f64],
    one_way: Duration,
    /// Bytes that wait at most. Any more are lost.
    queue: f64,
    /// One of how many packets is lost anyway. 0 for none.
    lost: u32,
}

/// Stands between a client and `host`, and returns the address for the client.
fn relay(link: Link, host: SocketAddr) -> SocketAddr {
    let bind = || {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        SockRef::from(&socket)
            .set_recv_buffer_size(8 << 20)
            .unwrap();
        Arc::new(socket)
    };
    let (near, far) = (bind(), bind());
    let address = near.local_addr().unwrap();
    let client = Arc::new(Mutex::new(None));
    let later = |to: Arc<UdpSocket>, target: Box<dyn Fn() -> Option<SocketAddr> + Send>| {
        let (send, packets) = channel::<(Instant, Vec<u8>)>();
        thread::spawn(move || {
            for (due, packet) in packets {
                thread::sleep(due.saturating_duration_since(Instant::now()));
                if let Some(target) = target() {
                    let _ = to.send_to(&packet, target);
                }
            }
        });
        send
    };
    let up = later(far.clone(), Box::new(move || Some(host)));
    let known = client.clone();
    let down = later(near.clone(), Box::new(move || *known.lock()));
    thread::spawn(move || {
        let mut buffer = [0; 2048];
        // On Windows, an unreachable target shows as a failed read.
        loop {
            let Ok((len, from)) = near.recv_from(&mut buffer) else {
                continue;
            };
            *client.lock() = Some(from);
            if up
                .send((Instant::now() + link.one_way, buffer[..len].to_vec()))
                .is_err()
            {
                return;
            }
        }
    });
    thread::spawn(move || {
        let mut buffer = [0; 2048];
        let started = Instant::now();
        let mut free = started;
        let mut random = 1u32;
        loop {
            let Ok((len, _)) = far.recv_from(&mut buffer) else {
                continue;
            };
            let now = Instant::now();
            let second = (now - started).as_secs() as usize;
            let rate = link.mbps[second % link.mbps.len()] * 125_000.0;
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unlucky = link.lost > 0 && (random >> 8).is_multiple_of(link.lost);
            let waiting = free.saturating_duration_since(now).as_secs_f64() * rate;
            if unlucky || waiting > link.queue {
                continue;
            }
            free = free.max(now) + Duration::from_secs_f64(len as f64 / rate);
            if down
                .send((free + link.one_way, buffer[..len].to_vec()))
                .is_err()
            {
                return;
            }
        }
    });
    address
}

struct Seen {
    fps: f64,
    mbps: f64,
    /// How old pictures are on arrival, in milliseconds: the median, the 95th and 99th percentile
    /// and the worst.
    age: [f64; 4],
}

fn stream_over(link: Link, length: Duration) -> Seen {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let made = rcgen::generate_simple_self_signed(["iris".to_owned()]).unwrap();
    let key = PrivateKeyDer::try_from(made.key_pair.serialize_der()).unwrap();
    // As in `tls`.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .unwrap();
    let host = quic::bind("127.0.0.1:0".parse().unwrap(), tls).unwrap();
    let address = relay(link, host.local_addr().unwrap());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(made.cert.der().clone()).unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let (sender, receiver) = runtime.block_on(async {
        let connecting = client.connect_with(config, address, "iris").unwrap();
        tokio::join!(
            async { host.accept().await.unwrap().await.unwrap() },
            async { connecting.await.unwrap() }
        )
    });

    let arrived = Arc::new(Mutex::new(Vec::<(u64, u64, u64, usize)>::new()));
    let arrivals = arrived.clone();
    runtime.spawn(async move {
        while let Ok(mut stream) = receiver.accept_uni().await {
            let arrivals = arrivals.clone();
            tokio::spawn(async move {
                let Ok(data) = stream.read_to_end(32 << 20).await else {
                    return;
                };
                let len = data.len();
                if let Ok(BinaryFrame::Video { timestamp_us, .. }) =
                    BinaryFrame::decode(data.into())
                {
                    arrivals
                        .lock()
                        .push((stream.id().index(), timestamp_us, now_us(), len));
                }
            });
        }
    });

    let mailbox = Mailbox::default();
    let (video, mut frames) = mpsc::channel::<BinaryFrame>(1);
    let deliveries = Arc::new(Deliveries::default());
    let watched = deliveries.clone();
    let out = mpsc::channel::<Message>(1).0.downgrade();
    let writing = sender.clone();
    let writer = runtime.spawn(async move {
        let mut buffer = BytesMut::new();
        while let Some(frame) = frames.recv().await {
            frame.encode(&mut buffer);
            quic::send_video(writing.clone(), buffer.split().freeze(), watched.clone()).await;
        }
    });
    let started = now_us();
    thread::scope(|scope| {
        scope.spawn(|| {
            let _entered = runtime.enter();
            let new_encoder: NewEncoder = |config, _| {
                Ok(Box::new(SizedEncoder {
                    config: config.clone(),
                    keyframe: true,
                    count: 0,
                }))
            };
            encode(&mailbox, &video, &deliveries, &out, new_encoder).unwrap();
        });
        let _close = Close(&mailbox);
        let began = Instant::now();
        let mut due = began;
        while began.elapsed() < length {
            let frame = CapturedFrame {
                format: FrameFormat::Bgra,
                width: 2560,
                height: 1440,
                planes: Vec::<CapturedPlane>::new(),
                timestamp_us: now_us(),
            };
            mailbox.put(&tests::show(1, VideoCodec::H264), frame);
            due += frame_time(60);
            thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    });
    drop(video);
    let _ = runtime.block_on(async { timeout(Duration::from_secs(1), writer).await });
    let stats = sender.stats();
    println!(
        "  lost {} of {} packets",
        stats.path.lost_packets, stats.path.sent_packets
    );
    sender.close(0u32.into(), b"");

    let mut arrived = std::mem::take(&mut *arrived.lock());
    arrived.sort_unstable();
    // Pictures wait for those before them. The first second is the start of the connection.
    let mut ready = 0;
    let mut ages = Vec::new();
    let mut bytes = 0;
    for (_, taken, came, len) in arrived {
        ready = ready.max(came);
        if taken > started + 1_000_000 {
            ages.push((ready - taken) as f64 / 1000.0);
            bytes += len;
        }
    }
    ages.sort_unstable_by(f64::total_cmp);
    let seconds = length.as_secs_f64() - 1.0;
    let at = |part: f64| ages[((ages.len() - 1) as f64 * part) as usize];
    Seen {
        fps: ages.len() as f64 / seconds,
        mbps: bytes as f64 / 125_000.0 / seconds,
        age: [at(0.5), at(0.95), at(0.99), at(1.0)],
    }
}

#[test]
#[ignore = "measures for a quarter of a minute: run alone, with --release and --nocapture"]
fn pictures_arrive_soon_over_slow_connections() {
    LazyLock::force(&STARTED);
    let ms = Duration::from_millis;
    let links = [
        (
            "LAN",
            Link {
                mbps: &[900.0],
                one_way: ms(0),
                queue: 2e6,
                lost: 0,
            },
        ),
        (
            "20 Mbit/s",
            Link {
                mbps: &[20.0],
                one_way: ms(10),
                queue: 300e3,
                lost: 0,
            },
        ),
        (
            "8 Mbit/s",
            Link {
                mbps: &[8.0],
                one_way: ms(20),
                queue: 300e3,
                lost: 0,
            },
        ),
        (
            "50 Mbit/s, 1% lost",
            Link {
                mbps: &[50.0],
                one_way: ms(15),
                queue: 500e3,
                lost: 100,
            },
        ),
        (
            "40, then 6 Mbit/s",
            Link {
                mbps: &[40.0, 40.0, 40.0, 40.0, 6.0, 6.0, 6.0, 6.0],
                one_way: ms(10),
                queue: 300e3,
                lost: 0,
            },
        ),
    ];
    thread::scope(|scope| {
        let running = links.map(|(name, link)| {
            scope.spawn(move || (name, stream_over(link, Duration::from_secs(16))))
        });
        for run in running {
            let (
                name,
                Seen {
                    fps,
                    mbps,
                    age: [p50, p95, p99, worst],
                },
            ) = run.join().unwrap();
            println!("{name:20} {fps:5.1} fps {mbps:5.1} Mbit/s, {p50:6.1} ms old, 95% {p95:6.1}, 99% {p99:6.1}, worst {worst:6.1}");
        }
    });
}
