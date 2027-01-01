// SPDX-License-Identifier: GPL-3.0-or-later
//! Real rustls handshakes over in-memory buffers (no network) for every verifier decision of
//! docs/protocol/03 §3.2–3.3 and 02 §2.3.

use std::io::{Read, Write};
use std::sync::Arc;

use nibble_crypto::identity::ED25519_SPKI_PREFIX;
use nibble_crypto::tls::{certified_key, crypto_provider, server_name};
use nibble_crypto::verify::ExpectedServerVerifier;
use nibble_crypto::{
    ALPN_PAIR_V1, ALPN_SESSION_V1, Authorized, ChannelBinding, ConfigError, Identity, PinSet,
    PublicKey, ServerAuth, SharedPins, code_client_config, pairing_client_config,
    pairing_server_config, peer_public_key, peer_public_key_from_identity, session_client_config,
    session_server_config, window_server_config,
};
use rustls::client::AlwaysResolvesClientRawPublicKeys;
use rustls::pki_types::CertificateDer;
use rustls::sign::CertifiedKey;
use rustls::{
    AlertDescription, ClientConfig, ClientConnection, HandshakeKind, ProtocolVersion, ServerConfig,
    ServerConnection,
};

/// Result of pumping a handshake to its end.
#[derive(Debug)]
struct Outcome {
    client: ClientConnection,
    server: ServerConnection,
    client_err: Option<rustls::Error>,
    server_err: Option<rustls::Error>,
}

impl Outcome {
    fn ok(&self) -> bool {
        self.client_err.is_none()
            && self.server_err.is_none()
            && !self.client.is_handshaking()
            && !self.server.is_handshaking()
    }

    #[track_caller]
    fn assert_ok(&self) {
        assert!(self.ok(), "handshake failed: {self:?}");
    }

    /// The server failed; the client got (or would get) the alert `alert`.
    #[track_caller]
    fn assert_server_rejects(&self, alert: AlertDescription) {
        let err = self.server_err.as_ref().expect("server must fail");
        assert!(
            !self.ok(),
            "handshake must not complete after a server error: {err:?}"
        );
        match &self.client_err {
            Some(rustls::Error::AlertReceived(a)) => assert_eq!(*a, alert, "{err:?}"),
            other => panic!("client should receive alert {alert:?}, got {other:?} ({err:?})"),
        }
    }

    /// The client failed and sent `alert`.
    #[track_caller]
    fn assert_client_rejects(&self, alert: AlertDescription) {
        let err = self.client_err.as_ref().expect("client must fail");
        match &self.server_err {
            Some(rustls::Error::AlertReceived(a)) => assert_eq!(*a, alert, "{err:?}"),
            other => panic!("server should receive alert {alert:?}, got {other:?} ({err:?})"),
        }
    }
}

/// Move bytes `from` → `to` until neither has anything to write. Errors are recorded per side;
/// a side that failed still flushes its alert.
fn transfer(from: &mut dyn rustls_conn::Conn, to: &mut dyn rustls_conn::Conn) -> bool {
    let mut buf = Vec::new();
    while from.wants_write() {
        if from.write_tls(&mut buf).unwrap_or(0) == 0 {
            break;
        }
    }
    if buf.is_empty() {
        return false;
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        if to.read_tls(&mut rd).unwrap_or(0) == 0 {
            break;
        }
        if to.process().is_err() {
            break;
        }
    }
    true
}

mod rustls_conn {
    //! Object-safe view of both connection types, recording the first processing error.
    pub trait Conn {
        fn wants_write(&self) -> bool;
        fn write_tls(&mut self, w: &mut dyn std::io::Write) -> std::io::Result<usize>;
        fn read_tls(&mut self, r: &mut dyn std::io::Read) -> std::io::Result<usize>;
        fn process(&mut self) -> Result<(), ()>;
    }

    pub struct Side<'a, C> {
        pub conn: &'a mut C,
        pub err: &'a mut Option<rustls::Error>,
    }

    macro_rules! imp {
        ($t:ty) => {
            impl Conn for Side<'_, $t> {
                fn wants_write(&self) -> bool {
                    self.conn.wants_write()
                }
                fn write_tls(&mut self, w: &mut dyn std::io::Write) -> std::io::Result<usize> {
                    self.conn.write_tls(w)
                }
                fn read_tls(&mut self, r: &mut dyn std::io::Read) -> std::io::Result<usize> {
                    if self.err.is_some() {
                        return Ok(0);
                    }
                    self.conn.read_tls(r)
                }
                fn process(&mut self) -> Result<(), ()> {
                    if self.err.is_some() {
                        return Err(());
                    }
                    match self.conn.process_new_packets() {
                        Ok(_) => Ok(()),
                        Err(e) => {
                            *self.err = Some(e);
                            Err(())
                        }
                    }
                }
            }
        };
    }
    imp!(rustls::ClientConnection);
    imp!(rustls::ServerConnection);
}

fn handshake(client: Arc<ClientConfig>, server: Arc<ServerConfig>) -> Outcome {
    let mut c = ClientConnection::new(client, server_name()).expect("client connection");
    let mut s = ServerConnection::new(server).expect("server connection");
    let (mut ce, mut se) = (None, None);
    for _ in 0..20 {
        let mut cs = rustls_conn::Side {
            conn: &mut c,
            err: &mut ce,
        };
        let mut ss = rustls_conn::Side {
            conn: &mut s,
            err: &mut se,
        };
        let a = transfer(&mut cs, &mut ss);
        let b = transfer(&mut ss, &mut cs);
        if !a && !b {
            break;
        }
    }
    Outcome {
        client: c,
        server: s,
        client_err: ce,
        server_err: se,
    }
}

fn session_pair(
    client: &Identity,
    server: &Identity,
    pins: Arc<SharedPins>,
) -> (Arc<ClientConfig>, Arc<ServerConfig>) {
    (
        Arc::new(session_client_config(client, &server.public_key()).unwrap()),
        Arc::new(session_server_config(server, pins).unwrap()),
    )
}

/// A client with the profile of `session_client_config`, but presenting `ck` (any
/// certificate list and signer) and expecting `expected`.
fn raw_client(ck: Arc<CertifiedKey>, expected: PublicKey, alpn: &[u8]) -> Arc<ClientConfig> {
    let mut c = ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(ExpectedServerVerifier::new(expected))
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(ck)));
    c.alpn_protocols = vec![alpn.to_vec()];
    c.enable_sni = false;
    c.resumption = rustls::client::Resumption::disabled();
    Arc::new(c)
}

/// `identity`'s signer with the certificate list replaced by `certs`.
fn with_certs(identity: &Identity, certs: Vec<Vec<u8>>) -> Arc<CertifiedKey> {
    let ck = certified_key(identity);
    Arc::new(CertifiedKey::new(
        certs.into_iter().map(CertificateDer::from).collect(),
        ck.key.clone(),
    ))
}

fn hex(s: &str) -> Vec<u8> {
    data_encoding::HEXLOWER.decode(s.as_bytes()).unwrap()
}

fn spki_of_raw(raw: &[u8]) -> Vec<u8> {
    let mut v = ED25519_SPKI_PREFIX.to_vec();
    v.extend_from_slice(raw);
    v
}

fn exchange_data(o: &mut Outcome) {
    o.client.writer().write_all(b"ping").unwrap();
    let mut buf = Vec::new();
    o.client.write_tls(&mut buf).unwrap();
    o.server.read_tls(&mut &buf[..]).unwrap();
    o.server.process_new_packets().unwrap();
    let mut got = [0u8; 4];
    o.server.reader().read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
}

#[test]
fn mutual_rpk_session_works() {
    let a = Identity::generate();
    let b = Identity::generate();
    let (c, s) = session_pair(&a, &b, SharedPins::new([a.public_key()]));
    let mut o = handshake(c, s);
    o.assert_ok();
    assert_eq!(o.client.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    assert_eq!(o.server.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    assert_eq!(o.client.alpn_protocol(), Some(ALPN_SESSION_V1));
    assert_eq!(o.server.alpn_protocol(), Some(ALPN_SESSION_V1));
    assert_eq!(
        o.client.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519MLKEM768
    );
    assert_eq!(o.client.handshake_kind(), Some(HandshakeKind::Full));
    // Both sides see the other's authenticated key.
    assert_eq!(
        peer_public_key(o.server.peer_certificates()).unwrap(),
        a.public_key()
    );
    assert_eq!(
        peer_public_key(o.client.peer_certificates()).unwrap(),
        b.public_key()
    );
    // quinn's peer_identity() shape.
    let id: Box<dyn std::any::Any> = Box::new(o.server.peer_certificates().unwrap().to_vec());
    assert_eq!(
        peer_public_key_from_identity(Some(id.as_ref())).unwrap(),
        a.public_key()
    );
    assert!(peer_public_key_from_identity(None).is_err());
    // No SNI was sent.
    assert_eq!(o.server.server_name(), None);
    exchange_data(&mut o);
    // The server certificate type is a raw key: no X.509 was parsed (the SPKI is 44 bytes).
    assert_eq!(o.client.peer_certificates().unwrap()[0].len(), 44);
}

#[test]
fn unknown_client_key_is_rejected() {
    let a = Identity::generate();
    let b = Identity::generate();
    let other = Identity::generate();
    let (c, s) = session_pair(&a, &b, SharedPins::new([other.public_key()]));
    handshake(c, s).assert_server_rejects(AlertDescription::BadCertificate);
}

#[test]
fn own_key_is_rejected_even_if_pinned() {
    let b = Identity::generate();
    // The client presents the server's own key (a reflected/self connection).
    let ck = certified_key(&b);
    let c = raw_client(ck, b.public_key(), ALPN_SESSION_V1);
    let s = Arc::new(session_server_config(&b, SharedPins::new([b.public_key()])).unwrap());
    handshake(c, s).assert_server_rejects(AlertDescription::BadCertificate);
    // And the builders refuse to dial our own key at all.
    assert!(matches!(
        session_client_config(&b, &b.public_key()),
        Err(ConfigError::OwnKey)
    ));
    assert!(matches!(
        pairing_client_config(&b, &b.public_key()),
        Err(ConfigError::OwnKey)
    ));
    // Pairing server: own key rejected too.
    let s = Arc::new(pairing_server_config(&b).unwrap());
    let c = raw_client(certified_key(&b), b.public_key(), ALPN_PAIR_V1);
    handshake(c, s).assert_server_rejects(AlertDescription::BadCertificate);
}

#[test]
fn malformed_client_certificates_are_rejected() {
    let a = Identity::generate();
    let b = Identity::generate();
    let pins = SharedPins::new([a.public_key()]);
    let s = Arc::new(session_server_config(&b, pins).unwrap());
    let spki = a.public_key().to_spki();
    let mut longer = spki.clone();
    longer.push(0);
    let mut ed448 = spki.clone();
    ed448[8] = 0x71;
    let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
        ("spki one byte too long", vec![longer]),
        ("spki one byte short", vec![spki[..43].to_vec()]),
        ("wrong OID (Ed448)", vec![ed448]),
        (
            "raw key without SPKI prefix",
            vec![a.public_key().as_bytes().to_vec()],
        ),
        ("two entries", vec![spki.clone(), spki.clone()]),
        (
            "small-order key (identity point)",
            vec![spki_of_raw(&hex(
                "0100000000000000000000000000000000000000000000000000000000000000",
            ))],
        ),
        (
            "small-order key (order 2)",
            vec![spki_of_raw(&hex(
                "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            ))],
        ),
        (
            "non-canonical y = p + 3",
            vec![spki_of_raw(&hex(
                "f0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            ))],
        ),
        (
            "x = 0 with sign bit",
            vec![spki_of_raw(&hex(
                "0100000000000000000000000000000000000000000000000000000000000080",
            ))],
        ),
    ];
    for (what, certs) in cases {
        let c = raw_client(with_certs(&a, certs), b.public_key(), ALPN_SESSION_V1);
        let o = handshake(c, s.clone());
        assert!(
            matches!(
                o.server_err,
                Some(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::BadEncoding
                ))
            ),
            "{what}: rejected by the verifier: {o:?}"
        );
        o.assert_server_rejects(AlertDescription::BadCertificate);
    }
}

#[test]
fn signature_proves_possession() {
    // The client claims the pinned key `a` but holds only `mallory`'s private key.
    let a = Identity::generate();
    let mallory = Identity::generate();
    let b = Identity::generate();
    let s = Arc::new(session_server_config(&b, SharedPins::new([a.public_key()])).unwrap());
    let c = raw_client(
        with_certs(&mallory, vec![a.public_key().to_spki()]),
        b.public_key(),
        ALPN_SESSION_V1,
    );
    handshake(c, s).assert_server_rejects(AlertDescription::DecryptError);
}

#[test]
fn revoked_peer_is_rejected_after_swap() {
    let a = Identity::generate();
    let b = Identity::generate();
    let pins = SharedPins::new([a.public_key()]);
    let (c, s) = session_pair(&a, &b, pins.clone());
    handshake(c.clone(), s.clone()).assert_ok();
    // Unpair: same server config object, no rebuild.
    assert!(pins.remove(&a.public_key()));
    handshake(c.clone(), s.clone()).assert_server_rejects(AlertDescription::BadCertificate);
    // Re-pairing restores it.
    pins.insert(a.public_key());
    handshake(c.clone(), s.clone()).assert_ok();
    pins.replace([]);
    handshake(c, s).assert_server_rejects(AlertDescription::BadCertificate);
}

#[test]
fn intended_peer_mismatch_is_rejected() {
    let a = Identity::generate();
    let b = Identity::generate();
    let c_peer = Identity::generate();
    // a intends to reach c_peer, but b answers (another peer, or a stranger, at that address).
    let c = Arc::new(session_client_config(&a, &c_peer.public_key()).unwrap());
    let s = Arc::new(session_server_config(&b, SharedPins::new([a.public_key()])).unwrap());
    handshake(c, s).assert_client_rejects(AlertDescription::BadCertificate);
}

#[test]
fn pairing_accepts_any_key_and_pins_pk_r() {
    let r = Identity::generate();
    let i = Identity::generate();
    let s = Arc::new(pairing_server_config(&r).unwrap());
    let c = Arc::new(pairing_client_config(&i, &r.public_key()).unwrap());
    let o = handshake(c, s.clone());
    o.assert_ok();
    assert_eq!(o.server.alpn_protocol(), Some(ALPN_PAIR_V1));
    // Both sides compute the same channel binding E.
    let ec = ChannelBinding::from_rustls(&o.client).unwrap();
    let es = ChannelBinding::from_rustls(&o.server).unwrap();
    assert_eq!(ec, es);
    // E differs per connection.
    let c2 = Arc::new(pairing_client_config(&i, &r.public_key()).unwrap());
    let o2 = handshake(c2, s.clone());
    assert_ne!(ChannelBinding::from_rustls(&o2.client).unwrap(), ec);
    // A different pk_R in the URI: the client rejects the server.
    let wrong = Identity::generate();
    let c3 = Arc::new(pairing_client_config(&i, &wrong.public_key()).unwrap());
    handshake(c3, s).assert_client_rejects(AlertDescription::BadCertificate);
}

#[test]
fn code_pairing_accepts_any_server_key_but_our_own() {
    let r = Identity::generate();
    let i = Identity::generate();
    let c = Arc::new(code_client_config(&i).unwrap());
    let o = handshake(c.clone(), Arc::new(pairing_server_config(&r).unwrap()));
    o.assert_ok();
    assert_eq!(
        peer_public_key(o.client.peer_certificates()).unwrap(),
        r.public_key()
    );
    let ec = ChannelBinding::from_rustls(&o.client).unwrap();
    assert_eq!(ec, ChannelBinding::from_rustls(&o.server).unwrap());
    assert_ne!(ec.as_bytes(), ec.code_bytes(), "each version has its label");
    // Ourselves (a reflected connection).
    let own = Arc::new(pairing_server_config(&i).unwrap());
    handshake(c.clone(), own).assert_client_rejects(AlertDescription::BadCertificate);
    // It never opens a session.
    let s = Arc::new(session_server_config(&r, SharedPins::new([i.public_key()])).unwrap());
    handshake(c, s).assert_server_rejects(AlertDescription::NoApplicationProtocol);
}

#[test]
fn alpn_is_enforced() {
    let r = Identity::generate();
    let i = Identity::generate();
    // A session client against a pairing-only server, and the other way round.
    let s = Arc::new(pairing_server_config(&r).unwrap());
    let c = Arc::new(session_client_config(&i, &r.public_key()).unwrap());
    handshake(c, s).assert_server_rejects(AlertDescription::NoApplicationProtocol);
    let s = Arc::new(session_server_config(&r, SharedPins::new([i.public_key()])).unwrap());
    let c = Arc::new(pairing_client_config(&i, &r.public_key()).unwrap());
    handshake(c, s).assert_server_rejects(AlertDescription::NoApplicationProtocol);
}

#[test]
fn window_config_needs_authorize() {
    let r = Identity::generate();
    let peer = Identity::generate();
    let stranger = Identity::generate();
    let pins = SharedPins::new([peer.public_key()]);
    let s = Arc::new(window_server_config(&r, pins.clone()).unwrap());
    let auth = ServerAuth::new(pins.clone(), r.public_key());
    let check = |o: &Outcome| {
        let pk = peer_public_key(o.server.peer_certificates()).unwrap();
        auth.authorize(o.server.alpn_protocol().unwrap(), &pk)
    };
    // Pinned peer on nibble/1: session.
    let o = handshake(
        Arc::new(session_client_config(&peer, &r.public_key()).unwrap()),
        s.clone(),
    );
    o.assert_ok();
    assert_eq!(check(&o), Ok(Authorized::Session));
    // Stranger on nibble-pair/1: pairing.
    let o = handshake(
        Arc::new(pairing_client_config(&stranger, &r.public_key()).unwrap()),
        s.clone(),
    );
    o.assert_ok();
    assert_eq!(check(&o), Ok(Authorized::Pairing));
    // Stranger on nibble/1: the handshake passes (the verifier cannot see the ALPN) and the
    // post-handshake check refuses it.
    let o = handshake(
        Arc::new(session_client_config(&stranger, &r.public_key()).unwrap()),
        s.clone(),
    );
    o.assert_ok();
    assert!(check(&o).is_err());
    // Own key still fails in the handshake.
    let c = raw_client(certified_key(&r), r.public_key(), ALPN_PAIR_V1);
    handshake(c, s).assert_server_rejects(AlertDescription::BadCertificate);
    assert!(pins.contains(&peer.public_key()));
}

#[test]
fn client_without_key_fails() {
    let b = Identity::generate();
    let s = Arc::new(session_server_config(&b, SharedPins::new([])).unwrap());
    let mut c = ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(ExpectedServerVerifier::new(b.public_key()))
        .with_no_client_auth();
    c.alpn_protocols = vec![ALPN_SESSION_V1.to_vec()];
    let o = handshake(Arc::new(c), s);
    assert!(!o.ok());
    assert!(o.server_err.is_some(), "{o:?}");
}

#[test]
fn tls12_is_refused() {
    let b = Identity::generate();
    let s = Arc::new(session_server_config(&b, SharedPins::new([])).unwrap());
    let mut c = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS12])
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(ExpectedServerVerifier::new(b.public_key()))
    .with_no_client_auth();
    c.alpn_protocols = vec![ALPN_SESSION_V1.to_vec()];
    let o = handshake(Arc::new(c), s);
    o.assert_server_rejects(AlertDescription::ProtocolVersion);
}

#[test]
fn no_resumption_and_no_early_data() {
    let a = Identity::generate();
    let b = Identity::generate();
    let s = Arc::new(session_server_config(&b, SharedPins::new([a.public_key()])).unwrap());
    // A client that *wants* resumption and early data (rustls defaults plus early data).
    let mut c = ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(ExpectedServerVerifier::new(b.public_key()))
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(
            certified_key(&a),
        )));
    c.alpn_protocols = vec![ALPN_SESSION_V1.to_vec()];
    c.enable_early_data = true;
    let c = Arc::new(c);
    for _ in 0..3 {
        let mut o = handshake(c.clone(), s.clone());
        o.assert_ok();
        assert_eq!(o.client.handshake_kind(), Some(HandshakeKind::Full));
        assert_eq!(o.server.handshake_kind(), Some(HandshakeKind::Full));
        assert!(!o.client.is_early_data_accepted());
        assert!(o.server.early_data().is_none());
        exchange_data(&mut o);
    }
    // Our own client config never offers resumption or early data either.
    let ours = session_client_config(&a, &b.public_key()).unwrap();
    assert!(!ours.enable_early_data);
    assert!(!ours.enable_sni);
    let ours = Arc::new(ours);
    for _ in 0..2 {
        let mut o = handshake(ours.clone(), s.clone());
        o.assert_ok();
        assert_eq!(o.client.handshake_kind(), Some(HandshakeKind::Full));
        assert!(o.client.early_data().is_none());
        exchange_data(&mut o);
    }
}
