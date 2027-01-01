// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end pairing over two real `nibble-transport` endpoints on loopback (02 §2.2–2.4).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use nibble_core::pairing::{
    LocalInfo, LockoutMemory, MemoryPeerStore, OpenError, PairFailure, PairRole, PairingEvent,
    PairingPolicy, PairingService, ResponderEvent, ResponderFailure, WindowEnd,
};
use nibble_crypto::{
    DiscKey, Identity, PairingCode, PairingSecret, PairingTranscript, PairingUri, SharedPins,
};
use nibble_proto::v1::{DeviceKind, PairEnvelope, PairRejectReason, PairRequest, pair_envelope};
use nibble_transport::dial::DialTiming;
use nibble_transport::{
    BindAddr, BindConfig, CloseCode, Timeouts, Transport, TransportConfig, TransportEvent,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

fn config() -> TransportConfig {
    TransportConfig {
        bind: BindConfig {
            addr: BindAddr::Specific("127.0.0.1".parse().unwrap()),
            port: 0,
        },
        timeouts: Timeouts {
            handshake: Duration::from_secs(3),
            ..Timeouts::default()
        },
        dial: DialTiming {
            hi_grace_ms: 300,
            hi_jitter_ms: 100,
            stagger_ms: 50,
            backoff_initial_ms: 100,
            backoff_max_ms: 1_000,
            ..DialTiming::default()
        },
        ..TransportConfig::default()
    }
}

/// Short timers so the deadline cases run quickly.
fn policy() -> PairingPolicy {
    PairingPolicy {
        secret_lifetime_ms: 3_000,
        step_timeout_ms: 1_500,
        reject_linger_ms: 300,
        ..PairingPolicy::default()
    }
}

struct Node {
    t: Transport,
    _ev: mpsc::Receiver<TransportEvent>,
    id: Arc<Identity>,
    pairing: PairingService,
    events: mpsc::UnboundedReceiver<PairingEvent>,
    store: Arc<MemoryPeerStore>,
}

impl Node {
    async fn start(name: &str, kind: DeviceKind, dk: u8) -> Self {
        Self::start_with(name, kind, dk, config()).await
    }

    async fn start_with(name: &str, kind: DeviceKind, dk: u8, config: TransportConfig) -> Self {
        let id = Arc::new(Identity::generate());
        let (t, ev) = Transport::start(config, id.clone(), SharedPins::new([]))
            .await
            .expect("start");
        let store = MemoryPeerStore::new();
        let local = LocalInfo {
            pk: id.public_key(),
            name: name.into(),
            kind,
            disc_key: DiscKey::from_bytes(&[dk; 32]).unwrap(),
        };
        let (pairing, events) = PairingService::start(
            t.clone(),
            local,
            store.clone(),
            policy(),
            LockoutMemory::default(),
        );
        Self {
            t,
            _ev: ev,
            id,
            pairing,
            events,
            store,
        }
    }

    async fn open(&self) -> String {
        let w = self
            .pairing
            .open_window(vec![self.t.local_addr()])
            .await
            .expect("window");
        w.uri.expose().to_owned()
    }

    async fn open_code(&self) -> PairingCode {
        self.pairing.open_code_window().await.expect("window").code
    }

    async fn new_code(&mut self) -> PairingCode {
        self.responder_event(|e| match e {
            ResponderEvent::NewCode { code, .. } => Some(code.clone()),
            _ => None,
        })
        .await
    }

    /// The next responder event matching `f`.
    async fn responder_event<T>(&mut self, mut f: impl FnMut(&ResponderEvent) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match timeout(left, self.events.recv()).await {
                Ok(Some(PairingEvent::Responder(e))) => {
                    if let Some(t) = f(&e) {
                        return t;
                    }
                }
                Ok(Some(_)) => {}
                _ => panic!("no matching responder event"),
            }
        }
    }

    async fn window_closed(&mut self) -> WindowEnd {
        self.responder_event(|e| match e {
            ResponderEvent::WindowClosed { reason, .. } => Some(*reason),
            _ => None,
        })
        .await
    }
}

async fn pair(i: &Node, uri: &str) -> Result<Box<nibble_core::pairing::PairedInfo>, PairFailure> {
    timeout(WAIT, i.pairing.pair_from_uri(uri))
        .await
        .expect("attempt finishes")
}

#[tokio::test]
async fn two_endpoints_pair() {
    let mut r = Node::start("responder phone", DeviceKind::Phone, 1).await;
    let i = Node::start("initiator pc", DeviceKind::Desktop, 2).await;
    let uri = r.open().await;
    let info = pair(&i, &uri).await.expect("paired");
    assert_eq!(info.role, PairRole::Initiator);
    assert!(info.peer_confirmed, "R closed with PAIRED");
    assert_eq!(info.peer_fingerprint, r.id.public_key().fingerprint());
    assert_eq!(info.own_fingerprint, i.id.public_key().fingerprint());

    // I stored R, unconfirmed, with the URI addresses and R's name from PairAccept.
    let on_i = i
        .store
        .get(&r.id.device_id())
        .expect("R stored on I")
        .pairing;
    assert_eq!(on_i.pk, r.id.public_key());
    assert_eq!(on_i.name, "responder phone");
    assert_eq!(on_i.kind, DeviceKind::Phone);
    assert_eq!(on_i.disc_key.as_bytes(), &[1; 32]);
    assert_eq!(on_i.addrs, vec![r.t.local_addr()]);
    assert!(on_i.unconfirmed);

    // R stored I with the observed source address (I dials from its listening socket).
    let paired = r
        .responder_event(|e| match e {
            ResponderEvent::Paired { info, .. } => Some(info.clone()),
            _ => None,
        })
        .await;
    assert_eq!(paired.peer_fingerprint, i.id.public_key().fingerprint());
    let on_r = r
        .store
        .get(&i.id.device_id())
        .expect("I stored on R")
        .pairing;
    assert_eq!(on_r.pk, i.id.public_key());
    assert_eq!(on_r.name, "initiator pc");
    assert_eq!(on_r.kind, DeviceKind::Desktop);
    assert_eq!(on_r.disc_key.as_bytes(), &[2; 32]);
    assert_eq!(on_r.addrs, vec![i.t.local_addr()]);
    assert!(!on_r.unconfirmed);
    assert_eq!(r.window_closed().await, WindowEnd::Paired);

    // The window is closed: the ALPN is no longer offered.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let other = Node::start("late", DeviceKind::Laptop, 3).await;
    assert_eq!(
        pair(&other, &uri).await.unwrap_err(),
        PairFailure::Unreachable
    );
}

async fn pair_code(
    i: &Node,
    code: &PairingCode,
    addrs: Vec<SocketAddr>,
) -> Result<Box<nibble_core::pairing::PairedInfo>, PairFailure> {
    timeout(WAIT, i.pairing.pair_from_code(code.clone(), addrs))
        .await
        .expect("attempt finishes")
}

/// Any code but this one.
fn other_code(code: &PairingCode) -> PairingCode {
    ["00000000", "00000001"]
        .into_iter()
        .map(|c| PairingCode::parse(c).unwrap())
        .find(|c| c.to_display() != code.to_display())
        .unwrap()
}

/// A wrong code, then the new one: over UDP and, with every datagram dropped, over TCP.
#[tokio::test]
async fn codes_pair_over_udp_and_tcp() {
    for tcp in [false, true] {
        let mut cfg = config();
        if tcp {
            cfg.datagram_filter = Some(Arc::new(|_| false));
        }
        let mut r = Node::start_with("r", DeviceKind::Phone, 1, cfg.clone()).await;
        let i = Node::start_with("i", DeviceKind::Desktop, 2, cfg).await;
        let to = vec![r.t.local_addr()];
        let code = r.open_code().await;
        assert_eq!(
            pair_code(&i, &other_code(&code), to.clone())
                .await
                .unwrap_err(),
            PairFailure::WrongCode
        );
        let new = r.new_code().await;
        assert!(i.store.is_empty() && r.store.is_empty());
        let info = pair_code(&i, &new, to).await.expect("paired");
        assert!(info.peer_confirmed);
        let on_i = i.store.get(&r.id.device_id()).unwrap().pairing;
        let on_r = r.store.get(&i.id.device_id()).unwrap().pairing;
        assert_eq!((on_i.name.as_str(), on_r.name.as_str()), ("r", "i"));
        assert_eq!(on_i.kind, DeviceKind::Phone);
        assert_eq!(on_r.disc_key.as_bytes(), &[2; 32]);
        assert_eq!(on_i.addrs, vec![r.t.local_addr()]);
        assert_eq!(r.window_closed().await, WindowEnd::Paired);
    }
}

/// One typed code is one guess, also when several addresses answer.
#[tokio::test]
async fn one_guess_with_several_addresses() {
    let mut r1 = Node::start("r1", DeviceKind::Phone, 1).await;
    let mut r2 = Node::start("r2", DeviceKind::Phone, 2).await;
    let i = Node::start("i", DeviceKind::Desktop, 3).await;
    let (c1, c2) = (r1.open_code().await, r2.open_code().await);
    let wrong = ["00000000", "00000001", "00000002"]
        .into_iter()
        .map(|c| PairingCode::parse(c).unwrap())
        .find(|c| [&c1, &c2].iter().all(|x| x.to_display() != c.to_display()))
        .unwrap();
    let to = vec![r1.t.local_addr(), r2.t.local_addr()];
    assert_eq!(
        pair_code(&i, &wrong, to).await.unwrap_err(),
        PairFailure::WrongCode
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut guesses = 0;
    for r in [&mut r1, &mut r2] {
        while let Ok(e) = r.events.try_recv() {
            guesses += usize::from(matches!(
                e,
                PairingEvent::Responder(ResponderEvent::NewCode { .. })
            ));
        }
    }
    assert_eq!(guesses, 1);
}

/// The third wrong code ends the window and starts the lockout: for codes, not for links.
#[tokio::test]
async fn three_wrong_codes_lock_codes_only() {
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let to = vec![r.t.local_addr()];
    let mut code = r.open_code().await;
    for n in 1..=3 {
        assert_eq!(
            pair_code(&i, &other_code(&code), to.clone())
                .await
                .unwrap_err(),
            PairFailure::WrongCode
        );
        if n < 3 {
            code = r.new_code().await;
        }
    }
    assert_eq!(r.window_closed().await, WindowEnd::Failures);
    assert!(matches!(
        r.pairing.open_code_window().await,
        Err(OpenError::LockedOut { .. })
    ));
    let uri = r.open().await;
    pair(&i, &uri).await.expect("a link still works");
    r.open_code().await;
}

/// Each side has the other kind of window: nothing pairs, and no attempt is counted.
#[tokio::test]
async fn a_code_does_not_open_a_link_window_and_the_reverse() {
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = r.open().await;
    let to = vec![r.t.local_addr()];
    let any = PairingCode::parse("1234 5678").unwrap();
    assert_eq!(
        pair_code(&i, &any, to.clone()).await.unwrap_err(),
        PairFailure::CodeUnsupported
    );
    let code = r.open_code().await;
    assert!(matches!(
        pair(&i, &uri).await.unwrap_err(),
        PairFailure::Rejected { .. }
    ));
    pair_code(&i, &code, to)
        .await
        .expect("the code is still good");
    assert_eq!(r.window_closed().await, WindowEnd::Replaced);
    assert_eq!(r.window_closed().await, WindowEnd::Paired);
}

#[tokio::test]
async fn roles_are_reversible() {
    // The PC opens the window and the phone pairs: same flow, other kinds.
    let r = Node::start("pc", DeviceKind::Desktop, 1).await;
    let i = Node::start("phone", DeviceKind::Phone, 2).await;
    let uri = r.open().await;
    pair(&i, &uri).await.expect("paired");
    assert!(r.store.get(&i.id.device_id()).is_some());
}

#[tokio::test]
async fn wrong_secret_is_rejected_and_the_window_stays_usable() {
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = r.open().await;
    let mut bad = PairingUri::parse(&uri).unwrap();
    bad.secret = PairingSecret::from_bytes(&[0; 16]).unwrap();
    for _ in 0..4 {
        let f = pair(&i, &bad.to_uri()).await.unwrap_err();
        assert_eq!(
            f,
            PairFailure::Rejected {
                reason: Some(PairRejectReason::AuthFailed)
            }
        );
        assert!(f.suggest_fresh_code());
    }
    assert!(i.store.is_empty() && r.store.is_empty());
    // Decision 4: the failures consumed nothing; the real link still works.
    pair(&i, &uri).await.expect("paired after failures");
    assert!(r.store.get(&i.id.device_id()).is_some());
    r.responder_event(|e| match e {
        ResponderEvent::Paired { .. } => Some(()),
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn wrong_pk_in_the_uri_fails_at_tls() {
    let r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = r.open().await;
    let mut bad = PairingUri::parse(&uri).unwrap();
    bad.pk = Identity::generate().public_key();
    assert_eq!(
        pair(&i, &bad.to_uri()).await.unwrap_err(),
        PairFailure::WrongDevice
    );
    assert!(i.store.is_empty() && r.store.is_empty());
}

#[tokio::test]
async fn own_uri_is_refused() {
    let r = Node::start("r", DeviceKind::Phone, 1).await;
    let uri = r.open().await;
    assert_eq!(pair(&r, &uri).await.unwrap_err(), PairFailure::OwnLink);
}

#[tokio::test]
async fn expired_window() {
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = r.open().await;
    assert_eq!(r.window_closed().await, WindowEnd::Expired);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pair(&i, &uri).await.unwrap_err(), PairFailure::Unreachable);
    assert!(i.store.is_empty() && r.store.is_empty());
}

#[tokio::test]
async fn cancelled_window() {
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = r.open().await;
    r.pairing.cancel_window();
    assert_eq!(r.window_closed().await, WindowEnd::Cancelled);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pair(&i, &uri).await.unwrap_err(), PairFailure::Unreachable);
    assert!(i.store.is_empty() && r.store.is_empty());
}

#[tokio::test]
async fn lost_pair_complete_means_r_stores_nothing() {
    // A hand-driven initiator that knows s, gets PairAccept, and never sends PairComplete.
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = PairingUri::parse(&r.open().await).unwrap();
    let mut conn = i.t.dial_pairing(uri.pk, &uri.addrs).await.expect("dialed");
    let mac = PairingTranscript {
        secret: &uri.secret,
        binding: conn.channel_binding(),
        pk_r: &uri.pk,
        pk_i: &i.id.public_key(),
    }
    .mac_i();
    conn.send(&PairEnvelope {
        body: Some(pair_envelope::Body::Req(PairRequest {
            v: 1,
            mac: mac.as_bytes().to_vec(),
            name: "i".into(),
            kind: DeviceKind::Desktop as i32,
            disc_key: vec![2; 32],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let acc = timeout(WAIT, conn.recv()).await.unwrap().unwrap();
    assert!(matches!(acc.body, Some(pair_envelope::Body::Acc(_))));
    // No PairComplete: R gives up after the step timeout.
    let why = r
        .responder_event(|e| match e {
            ResponderEvent::Failed { reason, .. } => Some(*reason),
            _ => None,
        })
        .await;
    assert_eq!(why, ResponderFailure::Timeout);
    assert_eq!(r.window_closed().await, WindowEnd::Incomplete);
    assert_eq!(
        timeout(WAIT, conn.closed()).await.unwrap(),
        Some(CloseCode::PairingFailed)
    );
    assert!(r.store.is_empty(), "R stored nothing");
}

#[tokio::test]
async fn idle_pairing_connection_times_out_without_any_frame() {
    let mut r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let uri = PairingUri::parse(&r.open().await).unwrap();
    let mut conn = i.t.dial_pairing(uri.pk, &uri.addrs).await.expect("dialed");
    // Open the stream with a frame R must answer with BAD_REQUEST and nothing identifying.
    conn.send(&PairEnvelope { body: None }).await.unwrap();
    let rej = timeout(WAIT, conn.recv()).await.unwrap().unwrap();
    assert_eq!(
        rej,
        PairEnvelope {
            body: Some(pair_envelope::Body::Rej(nibble_proto::v1::PairReject {
                reason: PairRejectReason::BadRequest as i32
            }))
        }
    );
    // A second connection that sends nothing is closed after the step deadline.
    let conn2 = i.t.dial_pairing(uri.pk, &uri.addrs).await.expect("dialed");
    let start = tokio::time::Instant::now();
    assert_eq!(
        timeout(WAIT, conn2.closed()).await.unwrap(),
        Some(CloseCode::PairingFailed)
    );
    assert!(start.elapsed() >= Duration::from_millis(1_000));
    // The window is still open (no failure counted).
    let i2 = Node::start("i2", DeviceKind::Laptop, 3).await;
    let full = PairingUri { ..uri };
    pair(&i2, &full.to_uri()).await.expect("still pairs");
    assert_eq!(r.window_closed().await, WindowEnd::Paired);
}

#[tokio::test]
async fn re_pairing_replaces_the_stored_values() {
    let r = Node::start("r", DeviceKind::Phone, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    pair(&i, &r.open().await).await.expect("first");
    r.store.set_setting(&i.id.device_id(), "clip.text", "send");
    // R renamed itself and rotated its disc_key.
    r.pairing.set_local(LocalInfo {
        pk: r.id.public_key(),
        name: "renamed".into(),
        kind: DeviceKind::Tablet,
        disc_key: DiscKey::from_bytes(&[9; 32]).unwrap(),
    });
    pair(&i, &r.open().await).await.expect("second");
    let on_i = i.store.get(&r.id.device_id()).unwrap().pairing;
    assert_eq!(on_i.name, "renamed");
    assert_eq!(on_i.kind, DeviceKind::Tablet);
    assert_eq!(on_i.disc_key.as_bytes(), &[9; 32]);
    let on_r = r.store.get(&i.id.device_id()).unwrap();
    assert_eq!(
        on_r.settings.get("clip.text").map(String::as_str),
        Some("send")
    );
}

/// Windows open in the order of the calls, however their answers are awaited.
#[tokio::test]
async fn the_last_window_asked_for_wins() {
    let mut r = Node::start("r", DeviceKind::Desktop, 1).await;
    let i = Node::start("i", DeviceKind::Desktop, 2).await;
    let link = r.pairing.open_window(vec![r.t.local_addr()]);
    let code = r.pairing.open_code_window();
    let code = code.await.expect("window");
    let link = link.await.expect("window");
    assert!(link.window < code.window);
    assert_eq!(r.window_closed().await, WindowEnd::Replaced);
    let to = vec![r.t.local_addr()];
    pair_code(&i, &code.code, to).await.expect("the code works");
    // A cancel after it holds too.
    let opened = r.pairing.open_code_window();
    r.pairing.cancel_window();
    opened.await.expect("window");
    assert_eq!(r.window_closed().await, WindowEnd::Paired);
    assert_eq!(r.window_closed().await, WindowEnd::Cancelled);
}
