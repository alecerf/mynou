//! Original TLS client: TLS 1.3 with X25519, ChaCha20-Poly1305 or AES-128-GCM,
//! RSA-PSS and P-256/P-384, and TLS 1.2 for servers without it: ECDHE X25519
//! or P-256 with AES-128-GCM or ChaCha20-Poly1305, secure renegotiation
//! required, extended master secret when offered, no resumption or
//! renegotiation. A TLS 1.3 HelloRetryRequest is followed when it only asks
//! for a cookie: X25519 is the only TLS 1.3 key exchange.
//! Certificate authentication is mandatory; unsupported algorithms fail closed.
//! The client has no certificate of its own: it answers a server's request
//! for one with an empty Certificate, and the server decides whether to go on.
use crate::Result;
use crate::crypto::{
    Aes128Gcm, ChaCha20Poly1305, Sha256, constant_time_eq, fill_random as secure_random,
    hkdf_expand, hkdf_extract, hmac_sha256, sha256, x25519, x25519_public_key,
};
use crate::net::DeadlineStream;
use crate::pki::{
    PublicKey, TrustAnchors, p256_public_key, p256_shared_secret, validate_chain_with,
    verify_ecdsa_cross_hash, verify_ecdsa_p256_sha256, verify_ecdsa_p384_sha384,
    verify_pkcs1_sha256, verify_pkcs1_sha384, verify_pss_sha256, verify_pss_sha384,
};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_RECORD: usize = 16_384 + 256;
const MAX_HANDSHAKE: usize = 262_144;
/// A server that asked for a client certificate refused the empty answer:
/// certificate_required in TLS 1.3 (RFC 8446 4.4.2.4), handshake_failure or
/// bad_certificate in TLS 1.2 (RFC 5246 7.4.6).
const CERTIFICATE_REQUIRED: &str =
    "TLS server requires a client certificate, which Mynou does not support";
/// The ALPN name of HTTP/1.1 (RFC 7301). Other protocols, such as IRC, are
/// offered without ALPN.
pub(crate) const HTTP_1_1: &[u8] = b"http/1.1";
/// The dummy ChangeCipherSpec of middlebox compatibility mode (RFC 8446 D.4),
/// and the real one of TLS 1.2.
const CHANGE_CIPHER_SPEC: [u8; 6] = [20, 3, 3, 0, 1, 1];

pub struct TlsStream {
    stream: DeadlineStream,
    send: Protection,
    receive: Protection,
    pending: Vec<u8>,
    offset: usize,
    post_handshake: Vec<u8>,
    closed: bool,
    /// The TLS 1.3 server asked for a client certificate, so a connection it
    /// drops before sending anything was most likely refused for it.
    certificate_requested: bool,
    /// A record arrived after the handshake.
    heard: bool,
}

/// The TLS 1.3 suites offered, both with SHA-256. ChaCha20-Poly1305 comes
/// first: AES here is constant-time software, many times slower, for servers
/// without ChaCha20.
const TLS13_AES_128_GCM: u16 = 0x1301;
const TLS13_CHACHA20: u16 = 0x1303;

/// The AEAD of a suite, for both versions.
#[derive(Clone)]
enum Aead {
    AesGcm(Aes128Gcm),
    ChaCha(ChaCha20Poly1305),
}

impl Aead {
    fn new(suite: u16, key: &[u8]) -> Result<Self> {
        Ok(match suite {
            TLS13_AES_128_GCM | ECDHE_ECDSA_AES_128_GCM | ECDHE_RSA_AES_128_GCM => Self::AesGcm(
                Aes128Gcm::new(key.try_into().map_err(|_| "Invalid TLS key")?),
            ),
            _ => Self::ChaCha(ChaCha20Poly1305::new(
                key.try_into().map_err(|_| "Invalid TLS key")?,
            )),
        })
    }

    fn seal(&self, nonce: [u8; 12], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::AesGcm(cipher) => cipher.seal(nonce, aad, plaintext),
            Self::ChaCha(cipher) => cipher.seal(nonce, aad, plaintext),
        }
    }

    fn open(&self, nonce: [u8; 12], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::AesGcm(cipher) => cipher.open(nonce, aad, sealed),
            Self::ChaCha(cipher) => cipher.open(nonce, aad, sealed),
        }
    }
}

struct RecordKeys {
    suite: u16,
    secret: [u8; 32],
    aead: Aead,
    iv: [u8; 12],
    sequence: u64,
}

impl RecordKeys {
    fn new(suite: u16, secret: [u8; 32]) -> Result<Self> {
        let length = if suite == TLS13_AES_128_GCM { 16 } else { 32 };
        let mut key = expand_label(&secret, "key", &[], length)?;
        let aead = Aead::new(suite, &key);
        key.fill(0);
        let iv = expand_label(&secret, "iv", &[], 12)?
            .try_into()
            .map_err(|_| "Invalid TLS nonce")?;
        Ok(Self {
            suite,
            secret,
            aead: aead?,
            iv,
            sequence: 0,
        })
    }

    fn nonce(&self) -> [u8; 12] {
        let mut nonce = self.iv;
        for (out, input) in nonce[4..].iter_mut().zip(self.sequence.to_be_bytes()) {
            *out ^= input;
        }
        nonce
    }

    fn advance(&mut self) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("TLS sequence counter exhausted")?;
        Ok(())
    }

    fn update(&mut self) -> Result<()> {
        let secret = expand_label(&self.secret, "traffic upd", &[], 32)?
            .try_into()
            .map_err(|_| "Invalid TLS secret")?;
        *self = Self::new(self.suite, secret)?;
        Ok(())
    }

    fn seal(&mut self, kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
        if payload.len() > 16_384 {
            return Err("TLS record to send is too large".into());
        }
        let mut inner = Vec::with_capacity(payload.len() + 1);
        inner.extend_from_slice(payload);
        inner.push(kind);
        let length = u16::try_from(inner.len() + 16).map_err(|_| "TLS record is too large")?;
        let mut record = vec![23, 3, 3];
        record.extend_from_slice(&length.to_be_bytes());
        let ciphertext = self.aead.seal(self.nonce(), &record, &inner)?;
        self.advance()?;
        record.extend_from_slice(&ciphertext);
        Ok(record)
    }

    fn open(&mut self, header: &[u8; 5], ciphertext: &[u8]) -> Result<(u8, Vec<u8>)> {
        if header[0] != 23 || header[1..3] != [3, 3] || ciphertext.len() < 17 {
            return Err("Invalid encrypted TLS record".into());
        }
        let mut plaintext = self
            .aead
            .open(self.nonce(), header, ciphertext)
            .map_err(|_| "TLS record authentication failed")?;
        self.advance()?;
        while plaintext.last() == Some(&0) {
            plaintext.pop();
        }
        let kind = plaintext
            .pop()
            .ok_or("TLS record has no inner content type")?;
        if plaintext.len() > 16_384 || !matches!(kind, 21..=23) {
            return Err("Invalid TLS record type or length".into());
        }
        Ok((kind, plaintext))
    }
}

/// Record protection of an established connection.
enum Protection {
    Tls13(RecordKeys),
    Tls12(LegacyKeys),
}

impl Protection {
    fn seal(&mut self, kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Tls13(keys) => keys.seal(kind, payload),
            Self::Tls12(keys) => keys.seal(kind, payload),
        }
    }
    fn open(&mut self, header: &[u8; 5], payload: &[u8]) -> Result<(u8, Vec<u8>)> {
        match self {
            Self::Tls13(keys) => keys.open(header, payload),
            Self::Tls12(keys) => keys.open(header, payload),
        }
    }
    fn update(&mut self) -> Result<()> {
        match self {
            Self::Tls13(keys) => keys.update(),
            Self::Tls12(_) => Err("TLS 1.2 has no KeyUpdate".into()),
        }
    }
}

/// The TLS 1.2 suites offered, all with ECDHE and the SHA-256 PRF.
const ECDHE_ECDSA_AES_128_GCM: u16 = 0xc02b;
const ECDHE_RSA_AES_128_GCM: u16 = 0xc02f;
const ECDHE_RSA_CHACHA20: u16 = 0xcca8;
const ECDHE_ECDSA_CHACHA20: u16 = 0xcca9;

/// TLS 1.2 record protection (RFC 5288 and RFC 7905).
struct LegacyKeys {
    cipher: Aead,
    /// The 4-byte GCM salt, or the 12-byte ChaCha20 IV.
    iv: [u8; 12],
    sequence: u64,
}

impl LegacyKeys {
    fn new(suite: u16, key: &[u8], iv: &[u8]) -> Result<Self> {
        let cipher = Aead::new(suite, key)?;
        let mut fixed = [0; 12];
        fixed[..iv.len()].copy_from_slice(iv);
        Ok(Self {
            cipher,
            iv: fixed,
            sequence: 0,
        })
    }

    /// GCM sends the sequence number as its explicit nonce; ChaCha20 mixes it in.
    fn nonce(&self) -> ([u8; 12], Option<[u8; 8]>) {
        let sequence = self.sequence.to_be_bytes();
        let mut nonce = self.iv;
        match self.cipher {
            Aead::AesGcm(_) => {
                nonce[4..].copy_from_slice(&sequence);
                (nonce, Some(sequence))
            }
            Aead::ChaCha(_) => {
                for (out, input) in nonce[4..].iter_mut().zip(sequence) {
                    *out ^= input;
                }
                (nonce, None)
            }
        }
    }

    fn aad(&self, kind: u8, length: usize) -> Result<[u8; 13]> {
        let mut aad = [0; 13];
        aad[..8].copy_from_slice(&self.sequence.to_be_bytes());
        aad[8] = kind;
        aad[9..11].copy_from_slice(&[3, 3]);
        aad[11..].copy_from_slice(
            &u16::try_from(length)
                .map_err(|_| "TLS record is too large")?
                .to_be_bytes(),
        );
        Ok(aad)
    }

    fn advance(&mut self) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("TLS sequence counter exhausted")?;
        Ok(())
    }

    fn seal(&mut self, kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
        if payload.len() > 16_384 {
            return Err("TLS record to send is too large".into());
        }
        let aad = self.aad(kind, payload.len())?;
        let (nonce, explicit) = self.nonce();
        let sealed = self.cipher.seal(nonce, &aad, payload)?;
        let explicit = explicit.as_ref().map_or(&[][..], |bytes| &bytes[..]);
        let length =
            u16::try_from(explicit.len() + sealed.len()).map_err(|_| "TLS record is too large")?;
        let mut record = vec![kind, 3, 3];
        record.extend_from_slice(&length.to_be_bytes());
        record.extend_from_slice(explicit);
        record.extend_from_slice(&sealed);
        self.advance()?;
        Ok(record)
    }

    fn open(&mut self, header: &[u8; 5], payload: &[u8]) -> Result<(u8, Vec<u8>)> {
        let kind = header[0];
        if !matches!(kind, 21..=23) || header[1..3] != [3, 3] {
            return Err("Invalid encrypted TLS record".into());
        }
        let (mut nonce, explicit) = self.nonce();
        let sealed = match explicit {
            Some(_) => {
                if payload.len() < 8 + 16 {
                    return Err("Invalid encrypted TLS record".into());
                }
                nonce[4..].copy_from_slice(&payload[..8]);
                &payload[8..]
            }
            None => payload,
        };
        if sealed.len() < 16 || sealed.len() - 16 > 16_384 {
            return Err("Invalid TLS record type or length".into());
        }
        let aad = self.aad(kind, sealed.len() - 16)?;
        let plaintext = self
            .cipher
            .open(nonce, &aad, sealed)
            .map_err(|_| "TLS record authentication failed")?;
        self.advance()?;
        Ok((kind, plaintext))
    }
}

/// The TLS 1.2 PRF with HMAC-SHA-256 (RFC 5246 section 5).
fn prf(secret: &[u8], label: &[u8], seed: &[u8], length: usize) -> Vec<u8> {
    let mut label_seed = label.to_vec();
    label_seed.extend_from_slice(seed);
    let mut a = hmac_sha256(secret, &label_seed);
    let mut out = Vec::with_capacity(length + 32);
    while out.len() < length {
        let mut input = a.to_vec();
        input.extend_from_slice(&label_seed);
        out.extend_from_slice(&hmac_sha256(secret, &input));
        a = hmac_sha256(secret, &a);
    }
    out.truncate(length);
    out
}

/// What the server chose.
enum ServerHello {
    Tls13 {
        suite: u16,
        /// The server's X25519 share.
        share: [u8; 32],
    },
    /// A HelloRetryRequest that only asks the client to echo a cookie: one
    /// for another group fails while parsing (RFC 8446 4.1.4).
    Retry { suite: u16, cookie: Vec<u8> },
    Tls12 {
        random: [u8; 32],
        suite: u16,
        stapled: bool,
        /// Extended master secret (RFC 7627), used whenever the server has it.
        extended: bool,
    },
}

impl TlsStream {
    /// Renew a complete operation between records on a persistent connection.
    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.stream.set_deadline(deadline);
    }

    /// Whether decrypted bytes are waiting, so a read returns without input.
    pub(crate) fn buffered(&self) -> bool {
        self.offset < self.pending.len()
    }

    pub fn connect(stream: TcpStream, hostname: &str, alpn: Option<&[u8]>) -> Result<Self> {
        let timeout = stream
            .read_timeout()
            .map_err(|_| "TLS TCP timeout is unavailable")?
            .unwrap_or(Duration::from_secs(30));
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("TLS timeout is too large")?;
        Self::connect_stream(DeadlineStream::new(stream, deadline), hostname, alpn)
    }

    /// `alpn` names the application protocol to announce, such as
    /// [`HTTP_1_1`]; None announces nothing.
    pub(crate) fn connect_stream(
        stream: DeadlineStream,
        hostname: &str,
        alpn: Option<&[u8]>,
    ) -> Result<Self> {
        let roots = load_roots()?;
        Self::connect_with_roots(stream, hostname, &roots, alpn)
    }

    fn connect_with_roots(
        mut stream: DeadlineStream,
        hostname: &str,
        roots: &TrustAnchors,
        alpn: Option<&[u8]>,
    ) -> Result<Self> {
        let mut random = [0; 96];
        secure_random(&mut random)?;
        let mut secret = [0; 32];
        secret.copy_from_slice(&random[..32]);
        let public = x25519_public_key(secret);
        let client_random: [u8; 32] = random[32..64]
            .try_into()
            .map_err(|_| "Invalid TLS random bytes")?;
        // Middlebox compatibility mode (RFC 8446 D.4), as common clients do:
        // a fresh session ID, and one dummy ChangeCipherSpec before the
        // client's second flight. TLS 1.2 servers only see an unknown session.
        let session_id: [u8; 32] = random[64..]
            .try_into()
            .map_err(|_| "Invalid TLS random bytes")?;
        let hello = client_hello(hostname, &client_random, &session_id, &public, alpn, None)?;
        let mut transcript = Sha256::new();
        transcript.update(&hello);
        write_plain_record(&mut stream, 22, &hello)?;
        let (mut server_hello, mut rest) = read_server_hello(&mut stream)?;
        let mut chosen = parse_server_hello(&server_hello, &session_id, alpn)?;
        let mut change_cipher_spec_sent = false;
        if let ServerHello::Retry { suite, cookie } = &chosen {
            if !rest.is_empty() {
                return Err("TLS data after HelloRetryRequest".into());
            }
            let retry = *suite;
            let second = client_hello(
                hostname,
                &client_random,
                &session_id,
                &public,
                alpn,
                Some(cookie.as_slice()),
            )?;
            // The transcript restarts from the first ClientHello's hash
            // (RFC 8446 4.4.1).
            transcript = Sha256::new();
            transcript.update(&handshake_message(254, &sha256(&hello))?);
            transcript.update(&server_hello);
            transcript.update(&second);
            let mut flight = CHANGE_CIPHER_SPEC.to_vec();
            flight.extend_from_slice(&plain_record(22, &second)?);
            stream
                .write_all(&flight)
                .map_err(|_| "Unable to write TLS handshake")?;
            change_cipher_spec_sent = true;
            (server_hello, rest) = read_server_hello(&mut stream)?;
            chosen = parse_server_hello(&server_hello, &session_id, alpn)?;
            match chosen {
                ServerHello::Tls13 { suite, .. } if suite == retry => {}
                ServerHello::Tls13 { .. } => {
                    return Err("TLS server changed its suite after HelloRetryRequest".into());
                }
                ServerHello::Retry { .. } => {
                    return Err("TLS server sent a second HelloRetryRequest".into());
                }
                ServerHello::Tls12 { .. } => {
                    return Err("TLS server changed its version after HelloRetryRequest".into());
                }
            }
        }
        transcript.update(&server_hello);
        let (suite, peer) = match chosen {
            // Everything after a TLS 1.3 ServerHello is encrypted.
            ServerHello::Tls13 { .. } if !rest.is_empty() => {
                return Err("Plaintext TLS data after ServerHello".into());
            }
            ServerHello::Tls13 { suite, share } => (suite, share),
            ServerHello::Retry { .. } => return Err("Unexpected TLS HelloRetryRequest".into()),
            ServerHello::Tls12 {
                random: server_random,
                suite,
                stapled,
                extended,
            } => {
                let result = legacy_handshake(
                    &mut stream,
                    Legacy {
                        hostname,
                        roots,
                        buffered: rest,
                        transcript,
                        client_random,
                        server_random,
                        secret,
                        suite,
                        stapled,
                        extended,
                    },
                );
                secret.fill(0);
                random.fill(0);
                let (send, receive) = result?;
                return Ok(Self {
                    stream,
                    send: Protection::Tls12(send),
                    receive: Protection::Tls12(receive),
                    pending: Vec::new(),
                    offset: 0,
                    post_handshake: Vec::new(),
                    closed: false,
                    certificate_requested: false,
                    heard: false,
                });
            }
        };
        let shared = x25519(secret, peer)?;
        secret.fill(0);
        random.fill(0);
        let zeros = [0; 32];
        let early = hkdf_extract(&zeros, &zeros);
        let derived = derive_secret(&early, "derived", &sha256(&[]))?;
        let handshake = hkdf_extract(&derived, &shared);
        let digest = transcript.clone().finalize();
        let send_secret = derive_secret(&handshake, "c hs traffic", &digest)?;
        let receive_secret = derive_secret(&handshake, "s hs traffic", &digest)?;
        let mut send_hs = RecordKeys::new(suite, send_secret)?;
        let mut receive_hs = RecordKeys::new(suite, receive_secret)?;
        let mut buffered = Vec::new();
        let mut stage = 0;
        let mut leaf_key = None;
        // The context of the server's CertificateRequest, when it sent one.
        let mut certificate_request = None;
        let mut finished = false;
        for _ in 0..256 {
            while buffered.len() >= 4 {
                let length = u24(&buffered[1..4]);
                if length > MAX_HANDSHAKE {
                    return Err("TLS handshake message is too large".into());
                }
                if buffered.len() < length + 4 {
                    break;
                }
                let message: Vec<u8> = buffered.drain(..length + 4).collect();
                match (stage, message[0]) {
                    (0, 8) => {
                        parse_encrypted_extensions(&message[4..], alpn)?;
                        stage = 1;
                    }
                    // At most one, right after EncryptedExtensions (RFC 8446 4.3.2).
                    (1, 13) if certificate_request.is_none() => {
                        certificate_request = Some(parse_certificate_request(&message[4..])?);
                    }
                    (1, 11) => {
                        let chain = parse_certificates(&message[4..])?;
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_err(|_| "Invalid system clock for TLS")?
                            .as_secs();
                        leaf_key = Some(validate_chain_with(&chain, roots, hostname, now)?);
                        stage = 2;
                    }
                    (2, 15) => {
                        let key = leaf_key.as_ref().ok_or("Missing TLS certificate")?;
                        verify_certificate_signature(key, &message[4..], &transcript)?;
                        stage = 3;
                    }
                    (3, 20) => {
                        if message.len() != 36 {
                            return Err("Invalid TLS Finished message".into());
                        }
                        let key = expand_label(&receive_secret, "finished", &[], 32)?;
                        let expected = hmac_sha256(&key, &transcript.clone().finalize());
                        if !constant_time_eq(&expected, &message[4..]) {
                            return Err("TLS Finished authentication failed".into());
                        }
                        finished = true;
                        stage = 4;
                    }
                    _ => return Err("Invalid TLS handshake order or type".into()),
                }
                transcript.update(&message);
                if finished {
                    break;
                }
            }
            if finished {
                break;
            }
            let (header, payload) = read_record(&mut stream)?;
            if header[0] == 20 {
                if payload != [1] {
                    return Err("Invalid TLS ChangeCipherSpec".into());
                }
                continue;
            }
            if header[0] == 21 {
                handshake_alert(&payload, true)?;
                continue;
            }
            let (kind, plaintext) = receive_hs.open(&header, &payload)?;
            match kind {
                22 => {
                    if buffered.len() + plaintext.len() > MAX_HANDSHAKE + 4 {
                        return Err("TLS handshake exceeds the limit".into());
                    }
                    buffered.extend_from_slice(&plaintext);
                }
                21 => handshake_alert(&plaintext, true)?,
                _ => return Err("TLS data received before authentication".into()),
            }
        }
        if !finished || !buffered.is_empty() {
            return Err("Incomplete TLS handshake or premature data".into());
        }
        let server_finished_digest = transcript.clone().finalize();
        let master_derived = derive_secret(&handshake, "derived", &sha256(&[]))?;
        let master = hkdf_extract(&master_derived, &zeros);
        let send = RecordKeys::new(
            suite,
            derive_secret(&master, "c ap traffic", &server_finished_digest)?,
        )?;
        let receive = RecordKeys::new(
            suite,
            derive_secret(&master, "s ap traffic", &server_finished_digest)?,
        )?;
        // Without a certificate, a requested client answers with an empty one
        // and no CertificateVerify (RFC 8446 4.4.2). Its Finished covers that
        // Certificate; the application secrets above end at the server's.
        let mut flight = Vec::new();
        if let Some(context) = &certificate_request {
            let certificate = empty_certificate(context)?;
            transcript.update(&certificate);
            flight.extend_from_slice(&certificate);
        }
        let finish_key = expand_label(&send_secret, "finished", &[], 32)?;
        let verify = hmac_sha256(&finish_key, &transcript.clone().finalize());
        flight.extend_from_slice(&handshake_message(20, &verify)?);
        let mut records = Vec::new();
        if !change_cipher_spec_sent {
            records.extend_from_slice(&CHANGE_CIPHER_SPEC);
        }
        records.extend_from_slice(&send_hs.seal(22, &flight)?);
        stream
            .write_all(&records)
            .map_err(|_| "Unable to send TLS Finished")?;
        Ok(Self {
            stream,
            send: Protection::Tls13(send),
            receive: Protection::Tls13(receive),
            pending: Vec::new(),
            offset: 0,
            post_handshake: Vec::new(),
            closed: false,
            certificate_requested: certificate_request.is_some(),
            heard: false,
        })
    }

    /// Reads records until application data or the end. A transport error
    /// keeps its kind, so that callers tell a deadline from a closed
    /// connection; a TLS failure, such as a server's alert, is InvalidData.
    fn receive_application(&mut self) -> io::Result<()> {
        let tls13 = matches!(self.receive, Protection::Tls13(_));
        for _ in 0..256 {
            let (header, payload) = next_record(&mut self.stream).map_err(|e| self.explain(e))?;
            let (kind, plaintext) = self.receive.open(&header, &payload).map_err(io_error)?;
            self.heard = true;
            if kind != 22 && !self.post_handshake.is_empty() {
                return Err(io_error("Incomplete TLS post-handshake message".into()));
            }
            match kind {
                23 => {
                    if plaintext.is_empty() {
                        continue;
                    }
                    self.pending = plaintext;
                    self.offset = 0;
                    return Ok(());
                }
                // A TLS 1.3 server reads the client's empty certificate after
                // its own Finished, so its refusal, certificate_required,
                // comes here.
                21 => match alert(&plaintext, tls13) {
                    Alert::Ignore => {}
                    Alert::Close => {
                        self.closed = true;
                        return Ok(());
                    }
                    Alert::Fatal(message) => return Err(io_error(message)),
                },
                22 => {
                    if self.post_handshake.len() + plaintext.len() > MAX_HANDSHAKE {
                        return Err(io_error("TLS post-handshake message is too large".into()));
                    }
                    self.post_handshake.extend_from_slice(&plaintext);
                    self.process_post_handshake().map_err(io_error)?;
                }
                _ => return Err(io_error("Invalid TLS content type".into())),
            }
        }
        Err(io_error(
            "Too many TLS messages without application data".into(),
        ))
    }

    /// A TLS 1.3 server that asked for a certificate and drops the connection
    /// before sending anything has most likely refused the empty one, even
    /// when a reset cost its alert.
    fn explain(&self, error: io::Error) -> io::Error {
        if self.certificate_requested
            && !self.heard
            && matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            )
        {
            return io::Error::new(
                error.kind(),
                format!(
                    "{error}, after asking for a client certificate: the server may require one, which Mynou does not support"
                ),
            );
        }
        error
    }

    fn process_post_handshake(&mut self) -> Result<()> {
        while self.post_handshake.len() >= 4 {
            let length = u24(&self.post_handshake[1..4]);
            if length > MAX_HANDSHAKE - 4 {
                return Err("TLS post-handshake message is too large".into());
            }
            if self.post_handshake.len() < length + 4 {
                return Ok(());
            }
            let message: Vec<u8> = self.post_handshake.drain(..length + 4).collect();
            if let Protection::Tls12(_) = self.receive {
                // A HelloRequest may be ignored (RFC 5246 7.4.1.1): this client
                // never renegotiates. Anything else after Finished is invalid.
                if message == [0, 0, 0, 0] {
                    continue;
                }
                return Err("Unsupported TLS 1.2 post-handshake message".into());
            }
            match message[0] {
                4 => validate_ticket(&message[4..])?,
                24 => {
                    if message.len() != 5 || message[4] > 1 || !self.post_handshake.is_empty() {
                        return Err("Invalid TLS KeyUpdate".into());
                    }
                    self.receive.update()?;
                    if message[4] == 1 {
                        let reply = self.send.seal(22, &[24, 0, 0, 1, 0])?;
                        self.stream
                            .write_all(&reply)
                            .map_err(|_| "Unable to send TLS KeyUpdate response")?;
                        self.send.update()?;
                    }
                }
                _ => return Err("Unsupported TLS post-handshake message".into()),
            }
        }
        Ok(())
    }
}

impl Read for TlsStream {
    fn read(&mut self, destination: &mut [u8]) -> io::Result<usize> {
        if destination.is_empty() {
            return Ok(0);
        }
        if self.offset == self.pending.len()
            && !self.closed
            && let Err(error) = self.receive_application()
        {
            self.closed = true;
            self.pending.clear();
            self.offset = 0;
            return Err(error);
        }
        let available = self.pending.len() - self.offset;
        let amount = destination.len().min(available);
        destination[..amount].copy_from_slice(&self.pending[self.offset..self.offset + amount]);
        self.offset += amount;
        Ok(amount)
    }
}

impl Write for TlsStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TLS connection closed",
            ));
        }
        if data.is_empty() {
            return Ok(0);
        }
        let amount = data.len().min(16_384);
        let record = self.send.seal(23, &data[..amount]).map_err(io_error)?;
        if let Err(error) = self.stream.write_all(&record) {
            self.closed = true;
            return Err(error);
        }
        Ok(amount)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn io_error(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// How the client takes an alert from the server (RFC 8446 6, RFC 5246 7.2).
#[derive(Debug, PartialEq)]
enum Alert {
    /// A warning that changes nothing.
    Ignore,
    /// close_notify: the server sends nothing more.
    Close,
    /// The error the alert reports, which ends the connection.
    Fatal(String),
}

/// TLS 1.3 treats every alert as an error, except the closure alerts
/// close_notify and user_canceled (RFC 8446 6.1), which close_notify follows.
/// TLS 1.2 goes on after any warning (RFC 5246 7.2.2); the version is not yet
/// known before the ServerHello, where only TLS 1.2 servers send warnings.
fn alert(payload: &[u8], tls13: bool) -> Alert {
    let &[level, description] = payload else {
        return Alert::Fatal("Invalid TLS alert".into());
    };
    match description {
        0 => Alert::Close,
        90 if tls13 => Alert::Ignore,
        _ if level == 1 && !tls13 => Alert::Ignore,
        116 => Alert::Fatal(CERTIFICATE_REQUIRED.into()),
        _ => Alert::Fatal(format!(
            "TLS alert from server: {}",
            alert_name(description)
        )),
    }
}

/// An alert during the handshake: a TLS 1.2 warning is ignored. Anything
/// else ends the handshake, user_canceled and close_notify included.
fn handshake_alert(payload: &[u8], tls13: bool) -> Result<()> {
    match (alert(payload, tls13), payload) {
        (Alert::Ignore, [_, 90]) => Err(format!("TLS alert from server: {}", alert_name(90))),
        (Alert::Ignore, _) => Ok(()),
        (Alert::Close, _) => Err("Server closed the connection during the TLS handshake".into()),
        (Alert::Fatal(message), _) => Err(message),
    }
}

/// The name of an alert, as RFC 8446 6 and RFC 5246 7.2 spell it.
fn alert_name(description: u8) -> String {
    let name = match description {
        0 => "close_notify",
        10 => "unexpected_message",
        20 => "bad_record_mac",
        21 => "decryption_failed",
        22 => "record_overflow",
        30 => "decompression_failure",
        40 => "handshake_failure",
        41 => "no_certificate",
        42 => "bad_certificate",
        43 => "unsupported_certificate",
        44 => "certificate_revoked",
        45 => "certificate_expired",
        46 => "certificate_unknown",
        47 => "illegal_parameter",
        48 => "unknown_ca",
        49 => "access_denied",
        50 => "decode_error",
        51 => "decrypt_error",
        60 => "export_restriction",
        70 => "protocol_version",
        71 => "insufficient_security",
        80 => "internal_error",
        86 => "inappropriate_fallback",
        90 => "user_canceled",
        100 => "no_renegotiation",
        109 => "missing_extension",
        110 => "unsupported_extension",
        111 => "certificate_unobtainable",
        112 => "unrecognized_name",
        113 => "bad_certificate_status_response",
        114 => "bad_certificate_hash_value",
        115 => "unknown_psk_identity",
        116 => "certificate_required",
        120 => "no_application_protocol",
        _ => return format!("unknown alert {description}"),
    };
    name.into()
}

/// The trust anchors: `MYNOU_CA_FILE`, or the system bundle.
fn load_roots() -> Result<Arc<TrustAnchors>> {
    let path = std::env::var_os("MYNOU_CA_FILE")
        .map_or_else(|| PathBuf::from("/etc/ssl/cert.pem"), PathBuf::from);
    ROOTS.load(&path)
}

static ROOTS: RootsCache = RootsCache::new();

/// Parsed trust anchors, kept while their file stays the same: reading and
/// parsing a bundle of up to 4 MiB for every connection would be wasted.
struct RootsCache(Mutex<Option<CachedRoots>>);

struct CachedRoots {
    path: PathBuf,
    stamp: Stamp,
    anchors: Arc<TrustAnchors>,
}

/// What tells one version of a file from another: replacing the file changes
/// its inode, and writing to it changes its change time.
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

impl RootsCache {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn load(&self, path: &Path) -> Result<Arc<TrustAnchors>> {
        let mut cached = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let current = std::fs::metadata(path).ok().map(|m| Stamp::of(&m));
        if let Some(entry) = cached.as_ref()
            && entry.path == path
            && Some(entry.stamp) == current
        {
            return Ok(entry.anchors.clone());
        }
        let (stamp, data) = read_roots(path)?;
        let anchors = Arc::new(TrustAnchors::from_pem(&data)?);
        *cached = Some(CachedRoots {
            path: path.to_owned(),
            stamp,
            anchors: anchors.clone(),
        });
        Ok(anchors)
    }
}

/// The bundle's bytes, with the stamp of the very file they were read from.
fn read_roots(path: &Path) -> Result<(Stamp, Vec<u8>)> {
    let mut file = File::open(path)
        .map_err(|_| "Missing TLS trust anchors: set MYNOU_CA_FILE to a PEM bundle")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Unable to read TLS trust anchors")?;
    if !metadata.is_file() || metadata.len() > 4 * 1024 * 1024 {
        return Err("TLS trust anchor file is invalid or too large".into());
    }
    let mut data = Vec::new();
    Read::by_ref(&mut file)
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|_| "Unable to read TLS trust anchors")?;
    if data.is_empty() || data.len() > 4 * 1024 * 1024 {
        return Err("TLS trust anchor file is empty or too large".into());
    }
    Ok((Stamp::of(&metadata), data))
}

fn expand_label(secret: &[u8], label: &str, context: &[u8], length: usize) -> Result<Vec<u8>> {
    let length = u16::try_from(length).map_err(|_| "Invalid TLS HKDF length")?;
    let full_label = format!("tls13 {label}");
    let label_len = u8::try_from(full_label.len()).map_err(|_| "TLS HKDF label is too large")?;
    let context_len = u8::try_from(context.len()).map_err(|_| "TLS HKDF context is too large")?;
    let mut info = Vec::with_capacity(4 + full_label.len() + context.len());
    info.extend_from_slice(&length.to_be_bytes());
    info.push(label_len);
    info.extend_from_slice(full_label.as_bytes());
    info.push(context_len);
    info.extend_from_slice(context);
    hkdf_expand(secret, &info, length as usize)
}

fn derive_secret(secret: &[u8], label: &str, digest: &[u8; 32]) -> Result<[u8; 32]> {
    expand_label(secret, label, digest, 32)?
        .try_into()
        .map_err(|_| "Invalid derived TLS secret".into())
}

fn handshake_message(kind: u8, body: &[u8]) -> Result<Vec<u8>> {
    if body.len() > MAX_HANDSHAKE {
        return Err("TLS message is too large".into());
    }
    let length = (body.len() as u32).to_be_bytes();
    let mut message = vec![kind, length[1], length[2], length[3]];
    message.extend_from_slice(body);
    Ok(message)
}

fn extension(out: &mut Vec<u8>, kind: u16, body: &[u8]) -> Result<()> {
    let length = u16::try_from(body.len()).map_err(|_| "TLS extension is too large")?;
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(body);
    Ok(())
}

/// The ClientHello. After a HelloRetryRequest, the same one again with the
/// server's cookie (RFC 8446 4.1.2).
fn client_hello(
    hostname: &str,
    random: &[u8; 32],
    session: &[u8; 32],
    public: &[u8; 32],
    alpn: Option<&[u8]>,
    cookie: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let mut body = vec![3, 3];
    body.extend_from_slice(random);
    body.push(32);
    body.extend_from_slice(session);
    body.extend_from_slice(&[0, 12]);
    for suite in [
        TLS13_CHACHA20,
        TLS13_AES_128_GCM,
        ECDHE_ECDSA_CHACHA20,
        ECDHE_RSA_CHACHA20,
        ECDHE_ECDSA_AES_128_GCM,
        ECDHE_RSA_AES_128_GCM,
    ] {
        body.extend_from_slice(&suite.to_be_bytes());
    }
    body.extend_from_slice(&[1, 0]);
    let mut extensions = Vec::new();
    if hostname.parse::<IpAddr>().is_err() {
        if hostname.is_empty() || hostname.len() > 253 || !hostname.is_ascii() {
            return Err("Invalid TLS hostname".into());
        }
        let mut name = Vec::new();
        name.extend_from_slice(&((hostname.len() + 3) as u16).to_be_bytes());
        name.push(0);
        name.extend_from_slice(&(hostname.len() as u16).to_be_bytes());
        name.extend_from_slice(hostname.as_bytes());
        extension(&mut extensions, 0, &name)?;
    }
    extension(&mut extensions, 43, &[4, 3, 4, 3, 3])?;
    // P-256 serves TLS 1.2 servers without X25519. Its arithmetic is not
    // constant-time, so a TLS 1.3 server that asks for it is refused.
    extension(&mut extensions, 10, &[0, 4, 0, 29, 0, 23])?;
    // PKCS#1 v1.5 is for TLS 1.2 ServerKeyExchange only; TLS 1.3 refuses it.
    extension(
        &mut extensions,
        13,
        &[0, 12, 8, 4, 8, 5, 4, 3, 5, 3, 4, 1, 5, 1],
    )?;
    extension(&mut extensions, 11, &[1, 0])?;
    extension(&mut extensions, 23, &[])?;
    extension(&mut extensions, 0xff01, &[0])?;
    extension(
        &mut extensions,
        50,
        &[0, 12, 8, 4, 8, 5, 4, 1, 5, 1, 4, 3, 5, 3],
    )?;
    extension(&mut extensions, 5, &[1, 0, 0, 0, 0])?;
    extension(&mut extensions, 18, &[])?;
    let mut share = vec![0, 36, 0, 29, 0, 32];
    share.extend_from_slice(public);
    extension(&mut extensions, 51, &share)?;
    if let Some(protocol) = alpn {
        extension(&mut extensions, 16, &alpn_list(protocol)?)?;
    }
    if let Some(cookie) = cookie {
        let length = u16::try_from(cookie.len()).map_err(|_| "TLS cookie is too large")?;
        let mut value = length.to_be_bytes().to_vec();
        value.extend_from_slice(cookie);
        extension(&mut extensions, 44, &value)?;
    }
    body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
    body.extend_from_slice(&extensions);
    handshake_message(1, &body)
}

/// An ALPN extension body naming one protocol (RFC 7301 3.1). A server that
/// selects it sends the same body back.
fn alpn_list(protocol: &[u8]) -> Result<Vec<u8>> {
    let length = u8::try_from(protocol.len())
        .ok()
        .filter(|length| *length > 0)
        .ok_or("Invalid ALPN protocol name")?;
    let mut list = (u16::from(length) + 1).to_be_bytes().to_vec();
    list.push(length);
    list.extend_from_slice(protocol);
    Ok(list)
}

fn write_plain_record<W: Write>(stream: &mut W, kind: u8, data: &[u8]) -> Result<()> {
    let mut record = plain_record(kind, data)?;
    // The first ClientHello may carry 3.1, for old servers (RFC 8446 5.1).
    record[2] = 1;
    stream
        .write_all(&record)
        .map_err(|_| "Unable to write TLS handshake".into())
}

fn plain_record(kind: u8, data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > 16_384 {
        return Err("Initial TLS record is too large".into());
    }
    let mut record = vec![kind, 3, 3];
    record.extend_from_slice(&(data.len() as u16).to_be_bytes());
    record.extend_from_slice(data);
    Ok(record)
}

/// A record during the handshake, or why none came.
fn read_record<R: Read>(stream: &mut R) -> Result<([u8; 5], Vec<u8>)> {
    next_record(stream).map_err(|error| {
        if crate::net::timed_out(&error) {
            "TLS handshake timed out or deadline exceeded".into()
        } else if error.kind() == io::ErrorKind::UnexpectedEof {
            "Server closed the connection during the TLS handshake".into()
        } else {
            error.to_string()
        }
    })
}

/// One record, or why none came. A transport error keeps its kind, so that a
/// reader tells a deadline from a closed connection.
fn next_record<R: Read>(stream: &mut R) -> io::Result<([u8; 5], Vec<u8>)> {
    let closed = |error: io::Error, message: &str| match error.kind() {
        io::ErrorKind::UnexpectedEof => io::Error::new(io::ErrorKind::UnexpectedEof, message),
        _ => error,
    };
    let mut header = [0; 5];
    stream
        .read_exact(&mut header)
        .map_err(|e| closed(e, "Server closed the TLS connection without close_notify"))?;
    if header[1] != 3 || !matches!(header[2], 1..=3) {
        return Err(io_error("Invalid TLS record version".into()));
    }
    let length = u16::from_be_bytes([header[3], header[4]]) as usize;
    if length == 0 || length > MAX_RECORD {
        return Err(io_error("Invalid TLS record length".into()));
    }
    let mut payload = vec![0; length];
    stream
        .read_exact(&mut payload)
        .map_err(|e| closed(e, "Server closed the TLS connection inside a record"))?;
    Ok((header, payload))
}

/// The ServerHello, and what followed it in the same records: TLS 1.2 servers
/// may coalesce their whole first flight.
fn read_server_hello<R: Read>(stream: &mut R) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut buffered = Vec::new();
    for _ in 0..32 {
        let (header, data) = read_record(stream)?;
        match header[0] {
            20 if data == [1] => continue,
            22 => {}
            21 => {
                handshake_alert(&data, false).map_err(|error| match data.as_slice() {
                    [2, description @ (40 | 70 | 71)] => format!(
                        "Server rejected every TLS version and algorithm offered: {}",
                        alert_name(*description)
                    ),
                    _ => error,
                })?;
                continue;
            }
            _ => return Err("Unexpected initial TLS record".into()),
        }
        buffered.extend_from_slice(&data);
        if buffered.len() > MAX_RECORD + 4096 {
            return Err("TLS ServerHello is too large".into());
        }
        if buffered.len() >= 4 {
            if buffered[0] != 2 {
                return Err("TLS ServerHello expected".into());
            }
            let length = u24(&buffered[1..4]);
            if length > 4092 {
                return Err("Invalid TLS ServerHello".into());
            }
            if length + 4 <= buffered.len() {
                let rest = buffered.split_off(length + 4);
                return Ok((buffered, rest));
            }
        }
    }
    Err("Incomplete TLS ServerHello".into())
}

/// The random of a HelloRetryRequest (RFC 8446 4.1.3).
const RETRY: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

fn parse_server_hello(
    message: &[u8],
    session: &[u8; 32],
    alpn: Option<&[u8]>,
) -> Result<ServerHello> {
    let mut data = Decoder::new(message.get(4..).ok_or("Incomplete TLS ServerHello")?);
    if data.u16()? != 0x0303 {
        return Err("Invalid TLS ServerHello version".into());
    }
    let random = data.bytes(32)?;
    if !message_has_tls13(message) {
        return parse_legacy_hello(random, data, alpn);
    }
    let retry = random == RETRY;
    let length = data.u8()? as usize;
    if data.bytes(length)? != session {
        return Err("Invalid TLS ServerHello session ID".into());
    }
    let suite = data.u16()?;
    if !matches!(suite, TLS13_CHACHA20 | TLS13_AES_128_GCM) || data.u8()? != 0 {
        return Err("Server selected a TLS 1.3 suite that was not offered".into());
    }
    let length = data.u16()? as usize;
    let extensions = data.bytes(length)?;
    data.finish()?;
    let mut ext = Decoder::new(extensions);
    let mut seen = Vec::new();
    let mut version = false;
    let mut public = None;
    let mut cookie = None;
    while !ext.empty() {
        let kind = ext.u16()?;
        let length = ext.u16()? as usize;
        let value = ext.bytes(length)?;
        if seen.contains(&kind) {
            return Err("Duplicate TLS extension".into());
        }
        seen.push(kind);
        match kind {
            43 if value == [3, 4] => version = true,
            // X25519 is the only TLS 1.3 group, and its share was sent: a
            // retry for any group fails (RFC 8446 4.1.4).
            51 if retry => {
                let reason = match value {
                    [0, 23] => "TLS 1.3 server requires P-256, supported only for TLS 1.2",
                    [0, 29] => "TLS HelloRetryRequest asks again for the X25519 share",
                    _ => "TLS HelloRetryRequest selects a group that was not offered",
                };
                return Err(reason.into());
            }
            51 if value.len() == 36 && value[..4] == [0, 29, 0, 32] => {
                public = Some(
                    value[4..]
                        .try_into()
                        .map_err(|_| "Invalid TLS X25519 key")?,
                );
            }
            44 if retry => {
                let mut field = Decoder::new(value);
                let length = field.u16()? as usize;
                let value = field.bytes(length)?;
                field.finish()?;
                if value.is_empty() {
                    return Err("Invalid TLS cookie".into());
                }
                cookie = Some(value.to_vec());
            }
            _ => return Err("Invalid or unsupported TLS ServerHello extension".into()),
        }
    }
    if !version {
        return Err("TLS 1.3 selection is missing".into());
    }
    if retry {
        // A retry must change the ClientHello (RFC 8446 4.1.4).
        return cookie
            .map(|cookie| ServerHello::Retry { suite, cookie })
            .ok_or("TLS HelloRetryRequest changes nothing".into());
    }
    public
        .map(|share| ServerHello::Tls13 { suite, share })
        .ok_or("TLS X25519 key is missing".into())
}

/// Whether a ServerHello selects TLS 1.3 through supported_versions.
fn message_has_tls13(message: &[u8]) -> bool {
    let read = || -> Result<bool> {
        let mut data = Decoder::new(message.get(4..).ok_or("Incomplete TLS ServerHello")?);
        data.bytes(2 + 32)?;
        let length = data.u8()? as usize;
        data.bytes(length + 3)?;
        if data.empty() {
            return Ok(false);
        }
        let length = data.u16()? as usize;
        let mut ext = Decoder::new(data.bytes(length)?);
        while !ext.empty() {
            let kind = ext.u16()?;
            let length = ext.u16()? as usize;
            ext.bytes(length)?;
            if kind == 43 {
                return Ok(true);
            }
        }
        Ok(false)
    };
    read().unwrap_or(true)
}

/// A TLS 1.2 ServerHello, after its version and random.
fn parse_legacy_hello(
    random: &[u8],
    mut data: Decoder,
    alpn: Option<&[u8]>,
) -> Result<ServerHello> {
    // RFC 8446 4.1.3: a server able to speak TLS 1.3 marks a downgrade here.
    if random[24..31] == *b"DOWNGRD" {
        return Err("TLS downgrade detected".into());
    }
    let length = data.u8()? as usize;
    if length > 32 {
        return Err("Invalid TLS ServerHello session ID".into());
    }
    data.bytes(length)?;
    let suite = data.u16()?;
    if !matches!(
        suite,
        ECDHE_ECDSA_AES_128_GCM | ECDHE_RSA_AES_128_GCM | ECDHE_RSA_CHACHA20 | ECDHE_ECDSA_CHACHA20
    ) || data.u8()? != 0
    {
        return Err("Server selected a TLS 1.2 suite that was not offered".into());
    }
    let length = data.u16()? as usize;
    let extensions = data.bytes(length)?;
    data.finish()?;
    let alpn = alpn.map(alpn_list).transpose()?;
    let mut ext = Decoder::new(extensions);
    let mut seen = Vec::new();
    let (mut extended, mut renegotiation, mut stapled) = (false, false, false);
    while !ext.empty() {
        let kind = ext.u16()?;
        let length = ext.u16()? as usize;
        let value = ext.bytes(length)?;
        if seen.contains(&kind) {
            return Err("Duplicate TLS extension".into());
        }
        seen.push(kind);
        match kind {
            0 if value.is_empty() => {}
            5 if value.is_empty() => stapled = true,
            11 => {
                let mut formats = Decoder::new(value);
                let length = formats.u8()? as usize;
                if !formats.bytes(length)?.contains(&0) {
                    return Err("TLS server lacks uncompressed points".into());
                }
                formats.finish()?;
            }
            16 if alpn.as_deref() == Some(value) => {}
            23 if value.is_empty() => extended = true,
            0xff01 if value == [0] => renegotiation = true,
            _ => return Err("Invalid or unsupported TLS ServerHello extension".into()),
        }
    }
    if !renegotiation {
        return Err("TLS 1.2 server lacks secure renegotiation".into());
    }
    Ok(ServerHello::Tls12 {
        random: random.try_into().map_err(|_| "Invalid TLS random")?,
        suite,
        stapled,
        extended,
    })
}

/// What a TLS 1.2 handshake starts from, after ClientHello and ServerHello.
struct Legacy<'a> {
    hostname: &'a str,
    roots: &'a TrustAnchors,
    /// Handshake bytes that arrived with the ServerHello.
    buffered: Vec<u8>,
    transcript: Sha256,
    client_random: [u8; 32],
    server_random: [u8; 32],
    secret: [u8; 32],
    suite: u16,
    stapled: bool,
    extended: bool,
}

/// The rest of a full TLS 1.2 handshake (RFC 5246 and RFC 7627): the server's
/// certificate and signed X25519 share, then both Finished messages.
fn legacy_handshake(
    stream: &mut DeadlineStream,
    mut session: Legacy,
) -> Result<(LegacyKeys, LegacyKeys)> {
    let mut buffered = std::mem::take(&mut session.buffered);
    let mut leaf_key = None;
    let mut peer = None;
    let mut certificate_requested = false;
    let mut stage = 0;
    'flight: for _ in 0..256 {
        while buffered.len() >= 4 {
            let length = u24(&buffered[1..4]);
            if length > MAX_HANDSHAKE {
                return Err("TLS handshake message is too large".into());
            }
            if buffered.len() < length + 4 {
                break;
            }
            let message: Vec<u8> = buffered.drain(..length + 4).collect();
            match (stage, message[0]) {
                (0, 11) => {
                    let chain = parse_legacy_certificates(&message[4..])?;
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| "Invalid system clock for TLS")?
                        .as_secs();
                    leaf_key = Some(validate_chain_with(
                        &chain,
                        session.roots,
                        session.hostname,
                        now,
                    )?);
                    stage = 1;
                }
                // OCSP stapling is offered but not evaluated, as in TLS 1.3.
                (1, 22) if session.stapled => stage = 2,
                (1 | 2, 12) => {
                    let key = leaf_key.as_ref().ok_or("Missing TLS certificate")?;
                    peer = Some(verify_key_exchange(key, &session, &message[4..])?);
                    stage = 3;
                }
                // At most one, between ServerKeyExchange and ServerHelloDone.
                (3, 13) if !certificate_requested => {
                    parse_legacy_certificate_request(&message[4..])?;
                    certificate_requested = true;
                }
                (3, 14) if message.len() == 4 => {
                    session.transcript.update(&message);
                    if !buffered.is_empty() {
                        return Err("TLS data after ServerHelloDone".into());
                    }
                    stage = 4;
                    break 'flight;
                }
                _ => return Err("Invalid TLS handshake order or type".into()),
            }
            session.transcript.update(&message);
        }
        let (header, payload) = read_record(stream)?;
        match header[0] {
            22 => {
                if buffered.len() + payload.len() > MAX_HANDSHAKE + 4 {
                    return Err("TLS handshake exceeds the limit".into());
                }
                buffered.extend_from_slice(&payload);
            }
            21 => handshake_alert(&payload, false)?,
            _ => return Err("Unexpected TLS record during the handshake".into()),
        }
    }
    if stage != 4 {
        return Err("Incomplete TLS 1.2 handshake".into());
    }
    let (public, mut shared) = match peer.ok_or("Incomplete TLS 1.2 handshake")? {
        Share::X25519(peer) => (
            x25519_public_key(session.secret).to_vec(),
            x25519(session.secret, peer)?.to_vec(),
        ),
        Share::P256(peer) => {
            // A fresh scalar in [1, n - 1]; almost every draw is in range.
            let mut scalar = [0; 32];
            let mut public = None;
            for _ in 0..16 {
                secure_random(&mut scalar)?;
                if let Ok(point) = p256_public_key(&scalar) {
                    public = Some(point);
                    break;
                }
            }
            let public = public.ok_or("Unable to draw a P-256 scalar")?;
            let shared = p256_shared_secret(&scalar, &peer);
            scalar.fill(0);
            (public, shared?.to_vec())
        }
    };
    // Without a certificate, a requested client sends an empty Certificate
    // before its key exchange, and no CertificateVerify (RFC 5246 7.4.6).
    let mut handshake = Vec::new();
    if certificate_requested {
        let certificate = handshake_message(11, &[0, 0, 0])?;
        session.transcript.update(&certificate);
        handshake.extend_from_slice(&certificate);
    }
    let mut exchange = vec![u8::try_from(public.len()).map_err(|_| "Invalid TLS key share")?];
    exchange.extend_from_slice(&public);
    let exchange = handshake_message(16, &exchange)?;
    session.transcript.update(&exchange);
    handshake.extend_from_slice(&exchange);
    // RFC 7627 binds the master secret to the whole handshake so far. A server
    // without it gets the RFC 5246 secret: the triple-handshake attack it
    // prevents needs resumption, renegotiation or client certificates, and
    // this client does none of them: it never sends a certificate.
    let mut master = if session.extended {
        prf(
            &shared,
            b"extended master secret",
            &session.transcript.clone().finalize(),
            48,
        )
    } else {
        let mut randoms = session.client_random.to_vec();
        randoms.extend_from_slice(&session.server_random);
        prf(&shared, b"master secret", &randoms, 48)
    };
    shared.fill(0);
    let (key, iv) = match session.suite {
        ECDHE_ECDSA_AES_128_GCM | ECDHE_RSA_AES_128_GCM => (16, 4),
        _ => (32, 12),
    };
    let mut seed = session.server_random.to_vec();
    seed.extend_from_slice(&session.client_random);
    let mut block = prf(&master, b"key expansion", &seed, 2 * (key + iv));
    let mut send = LegacyKeys::new(session.suite, &block[..key], &block[2 * key..2 * key + iv])?;
    let mut receive = LegacyKeys::new(session.suite, &block[key..2 * key], &block[2 * key + iv..])?;
    block.fill(0);
    let verify = prf(
        &master,
        b"client finished",
        &session.transcript.clone().finalize(),
        12,
    );
    let finished = handshake_message(20, &verify)?;
    session.transcript.update(&finished);
    // After ServerHello every record carries the negotiated version, 3.3.
    let mut flight = vec![22, 3, 3];
    flight.extend_from_slice(
        &u16::try_from(handshake.len())
            .map_err(|_| "TLS key exchange is too large")?
            .to_be_bytes(),
    );
    flight.extend_from_slice(&handshake);
    flight.extend_from_slice(&CHANGE_CIPHER_SPEC);
    flight.extend_from_slice(&send.seal(22, &finished)?);
    stream
        .write_all(&flight)
        .map_err(|_| "Unable to send the TLS key exchange")?;
    let expected = prf(
        &master,
        b"server finished",
        &session.transcript.clone().finalize(),
        12,
    );
    master.fill(0);
    let mut change = None;
    for _ in 0..16 {
        let (header, payload) = read_record(stream)?;
        if header[0] != 21 {
            change = Some((header[0], payload));
            break;
        }
        legacy_alert(&payload, certificate_requested)?;
    }
    if change != Some((20, vec![1])) {
        return Err("TLS ChangeCipherSpec expected".into());
    }
    let message = read_legacy_finished(stream, &mut receive, certificate_requested)?;
    if !constant_time_eq(&expected, &message[4..]) {
        return Err("TLS Finished authentication failed".into());
    }
    Ok((send, receive))
}

/// An alert in reply to the client's flight. A server that asked for a
/// certificate refuses the empty one with one of these (RFC 5246 7.4.6).
fn legacy_alert(payload: &[u8], certificate_requested: bool) -> Result<()> {
    if certificate_requested && matches!(payload, [2, 40 | 42 | 116]) {
        return Err(CERTIFICATE_REQUIRED.into());
    }
    handshake_alert(payload, false)
}

/// The server's Finished. A server may send an alert in its place, under the
/// new keys: that alert is the reason the handshake failed.
fn read_legacy_finished(
    stream: &mut impl Read,
    receive: &mut LegacyKeys,
    certificate_requested: bool,
) -> Result<Vec<u8>> {
    let mut message = Vec::with_capacity(16);
    for _ in 0..64 {
        let (header, payload) = read_record(stream)?;
        let (kind, fragment) = receive.open(&header, &payload)?;
        if kind == 21 {
            legacy_alert(&fragment, certificate_requested)?;
            continue;
        }
        if kind != 22 || fragment.is_empty() || message.len() + fragment.len() > 16 {
            return Err("Invalid TLS Finished message".into());
        }
        message.extend_from_slice(&fragment);
        if message.len() >= 4 && message[..4] != [20, 0, 0, 12] {
            return Err("Invalid TLS Finished message".into());
        }
        if message.len() == 16 {
            return Ok(message);
        }
    }
    Err("Incomplete TLS Finished message".into())
}

/// A TLS 1.2 Certificate message: certificates without per-entry extensions.
fn parse_legacy_certificates(body: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut data = Decoder::new(body);
    let length = data.u24()?;
    let entries = data.bytes(length)?;
    data.finish()?;
    let mut data = Decoder::new(entries);
    let mut chain = Vec::new();
    while !data.empty() {
        let length = data.u24()?;
        if length == 0 || length > 65_536 || chain.len() >= 8 {
            return Err("TLS certificate chain exceeds the limit".into());
        }
        chain.push(data.bytes(length)?.to_vec());
    }
    if chain.is_empty() {
        return Err("Missing TLS server certificate".into());
    }
    Ok(chain)
}

/// A TLS 1.2 CertificateRequest (RFC 5246 7.4.4). A client without a
/// certificate answers every request alike, so only its framing matters.
fn parse_legacy_certificate_request(body: &[u8]) -> Result<()> {
    let mut data = Decoder::new(body);
    let length = data.u8()? as usize;
    let types = data.bytes(length)?;
    let length = data.u16()? as usize;
    let algorithms = data.bytes(length)?;
    let length = data.u16()? as usize;
    let mut authorities = Decoder::new(data.bytes(length)?);
    data.finish()?;
    if types.is_empty() || algorithms.is_empty() || !algorithms.len().is_multiple_of(2) {
        return Err("Invalid TLS CertificateRequest".into());
    }
    while !authorities.empty() {
        let length = authorities.u16()? as usize;
        if length == 0 {
            return Err("Invalid TLS CertificateRequest".into());
        }
        authorities.bytes(length)?;
    }
    Ok(())
}

/// A TLS 1.3 CertificateRequest (RFC 8446 4.3.2): its context, which the
/// client's empty Certificate echoes. Its extensions only guide a client
/// that has a certificate, so they are checked for framing alone.
fn parse_certificate_request(body: &[u8]) -> Result<Vec<u8>> {
    let mut data = Decoder::new(body);
    let length = data.u8()? as usize;
    let context = data.bytes(length)?.to_vec();
    let length = data.u16()? as usize;
    let mut extensions = Decoder::new(data.bytes(length)?);
    data.finish()?;
    let mut kinds = Vec::new();
    while !extensions.empty() {
        kinds.push(extensions.u16()?);
        let length = extensions.u16()? as usize;
        extensions.bytes(length)?;
    }
    let count = kinds.len();
    kinds.sort_unstable();
    kinds.dedup();
    if kinds.len() != count {
        return Err("Duplicate TLS extension".into());
    }
    Ok(context)
}

/// A TLS 1.3 Certificate with no certificate, echoing the request's context.
fn empty_certificate(context: &[u8]) -> Result<Vec<u8>> {
    let mut body = vec![u8::try_from(context.len()).map_err(|_| "Invalid TLS context")?];
    body.extend_from_slice(context);
    body.extend_from_slice(&[0, 0, 0]);
    handshake_message(11, &body)
}

/// The server's ephemeral key share.
enum Share {
    X25519([u8; 32]),
    P256(Vec<u8>),
}

/// Checks the signed key share of a ServerKeyExchange and returns it.
fn verify_key_exchange(key: &PublicKey, session: &Legacy, body: &[u8]) -> Result<Share> {
    let mut data = Decoder::new(body);
    let peer = match data.bytes(4)? {
        [3, 0, 29, 32] => Share::X25519(
            data.bytes(32)?
                .try_into()
                .map_err(|_| "Invalid TLS X25519 key")?,
        ),
        [3, 0, 23, 65] => Share::P256(data.bytes(65)?.to_vec()),
        _ => return Err("TLS server key exchange must use X25519 or P-256".into()),
    };
    let parameters = data.position;
    let scheme = data.u16()?;
    let length = data.u16()? as usize;
    let signature = data.bytes(length)?;
    data.finish()?;
    let mut signed = session.client_random.to_vec();
    signed.extend_from_slice(&session.server_random);
    signed.extend_from_slice(&body[..parameters]);
    let rsa_suite = matches!(session.suite, ECDHE_RSA_AES_128_GCM | ECDHE_RSA_CHACHA20);
    match (scheme, key) {
        (0x0401, PublicKey::Rsa { modulus, exponent }) if rsa_suite => {
            verify_pkcs1_sha256(modulus, exponent, &signed, signature)
        }
        (0x0501, PublicKey::Rsa { modulus, exponent }) if rsa_suite => {
            verify_pkcs1_sha384(modulus, exponent, &signed, signature)
        }
        (0x0804, PublicKey::Rsa { modulus, exponent }) if rsa_suite => {
            verify_pss_sha256(modulus, exponent, &signed, signature)
        }
        (0x0805, PublicKey::Rsa { modulus, exponent }) if rsa_suite => {
            verify_pss_sha384(modulus, exponent, &signed, signature)
        }
        (0x0403, PublicKey::EcdsaP256 { point }) if !rsa_suite => {
            verify_ecdsa_p256_sha256(point, &signed, signature)
        }
        (0x0503, PublicKey::EcdsaP384 { point }) if !rsa_suite => {
            verify_ecdsa_p384_sha384(point, &signed, signature)
        }
        (0x0503, PublicKey::EcdsaP256 { .. }) | (0x0403, PublicKey::EcdsaP384 { .. })
            if !rsa_suite =>
        {
            verify_ecdsa_cross_hash(key, &signed, signature)
        }
        _ => Err("Unsupported TLS ServerKeyExchange signature".into()),
    }?;
    Ok(peer)
}

/// The server's extensions: ALPN only if the client offered it, with the
/// protocol offered (RFC 7301 3.1).
fn parse_encrypted_extensions(body: &[u8], alpn: Option<&[u8]>) -> Result<()> {
    let mut data = Decoder::new(body);
    let length = data.u16()? as usize;
    let extensions = data.bytes(length)?;
    data.finish()?;
    let alpn = alpn.map(alpn_list).transpose()?;
    let mut data = Decoder::new(extensions);
    let mut seen = Vec::new();
    while !data.empty() {
        let kind = data.u16()?;
        let length = data.u16()? as usize;
        let value = data.bytes(length)?;
        if seen.contains(&kind) {
            return Err("Duplicate TLS extension".into());
        }
        seen.push(kind);
        match kind {
            0 if value.is_empty() => {}
            10 => {
                let mut groups = Decoder::new(value);
                let size = groups.u16()? as usize;
                if size == 0 || !size.is_multiple_of(2) {
                    return Err("Invalid TLS supported groups".into());
                }
                groups.bytes(size)?;
                groups.finish()?;
            }
            16 if alpn.as_deref() == Some(value) => {}
            _ => return Err("Unsolicited or invalid TLS encrypted extension".into()),
        }
    }
    Ok(())
}

fn parse_certificates(body: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut data = Decoder::new(body);
    if data.u8()? != 0 {
        return Err("Invalid TLS server certificate context".into());
    }
    let length = data.u24()?;
    let entries = data.bytes(length)?;
    data.finish()?;
    let mut data = Decoder::new(entries);
    let mut chain = Vec::new();
    while !data.empty() {
        let length = data.u24()?;
        if length == 0 || length > 65_536 || chain.len() >= 8 {
            return Err("TLS certificate chain exceeds the limit".into());
        }
        chain.push(data.bytes(length)?.to_vec());
        let length = data.u16()? as usize;
        let mut extensions = Decoder::new(data.bytes(length)?);
        let mut seen = Vec::new();
        while !extensions.empty() {
            let kind = extensions.u16()?;
            let length = extensions.u16()? as usize;
            extensions.bytes(length)?;
            if !matches!(kind, 5 | 18) || seen.contains(&kind) {
                return Err("Unsolicited or duplicate TLS certificate extension".into());
            }
            seen.push(kind);
        }
    }
    if chain.is_empty() {
        return Err("Missing TLS server certificate".into());
    }
    Ok(chain)
}

fn verify_certificate_signature(key: &PublicKey, body: &[u8], transcript: &Sha256) -> Result<()> {
    let mut data = Decoder::new(body);
    let scheme = data.u16()?;
    let length = data.u16()? as usize;
    let signature = data.bytes(length)?;
    data.finish()?;
    let mut signed = vec![b' '; 64];
    signed.extend_from_slice(b"TLS 1.3, server CertificateVerify");
    signed.push(0);
    signed.extend_from_slice(&transcript.clone().finalize());
    match (scheme, key) {
        (0x0804, PublicKey::Rsa { modulus, exponent }) => {
            verify_pss_sha256(modulus, exponent, &signed, signature)
        }
        (0x0805, PublicKey::Rsa { modulus, exponent }) => {
            verify_pss_sha384(modulus, exponent, &signed, signature)
        }
        (0x0403, PublicKey::EcdsaP256 { point }) => {
            verify_ecdsa_p256_sha256(point, &signed, signature)
        }
        (0x0503, PublicKey::EcdsaP384 { point }) => {
            verify_ecdsa_p384_sha384(point, &signed, signature)
        }
        _ => Err("Unsupported TLS CertificateVerify signature".into()),
    }
}

fn validate_ticket(body: &[u8]) -> Result<()> {
    let mut data = Decoder::new(body);
    data.bytes(8)?;
    let length = data.u8()? as usize;
    data.bytes(length)?;
    let length = data.u16()? as usize;
    if length == 0 {
        return Err("Empty TLS session ticket".into());
    }
    data.bytes(length)?;
    let length = data.u16()? as usize;
    let mut extensions = Decoder::new(data.bytes(length)?);
    let mut seen = Vec::new();
    while !extensions.empty() {
        let kind = extensions.u16()?;
        let size = extensions.u16()? as usize;
        let value = extensions.bytes(size)?;
        if kind != 42 || value.len() != 4 || seen.contains(&kind) {
            return Err("Invalid TLS session ticket extension".into());
        }
        seen.push(kind);
    }
    data.finish()
}

fn u24(data: &[u8]) -> usize {
    ((data[0] as usize) << 16) | ((data[1] as usize) << 8) | data[2] as usize
}

struct Decoder<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }
    fn bytes(&mut self, length: usize) -> Result<&'a [u8]> {
        let end = self
            .position
            .checked_add(length)
            .ok_or("TLS length exceeds the limit")?;
        let value = self
            .data
            .get(self.position..end)
            .ok_or("Truncated TLS message")?;
        self.position = end;
        Ok(value)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let value = self.bytes(2)?;
        Ok(u16::from_be_bytes([value[0], value[1]]))
    }
    fn u24(&mut self) -> Result<usize> {
        Ok(u24(self.bytes(3)?))
    }
    fn empty(&self) -> bool {
        self.position == self.data.len()
    }
    fn finish(&self) -> Result<()> {
        if self.empty() {
            Ok(())
        } else {
            Err("Trailing TLS data".into())
        }
    }
}

/// Fuzzing entry: `data` as each server message the client parses before or
/// without keys. See `crate::fuzzing`.
#[doc(hidden)]
pub(crate) fn fuzz(data: &[u8]) {
    let _ = read_record(&mut io::Cursor::new(data));
    let _ = read_server_hello(&mut io::Cursor::new(data));
    let _ = message_has_tls13(data);
    for alpn in [None, Some(HTTP_1_1)] {
        let _ = parse_server_hello(data, &[7; 32], alpn);
        let _ = parse_encrypted_extensions(data, alpn);
    }
    // The same message as a HelloRetryRequest, which no mutation would find.
    if data.len() >= 38 {
        let mut retry = data.to_vec();
        retry[6..38].copy_from_slice(&RETRY);
        let _ = parse_server_hello(&retry, &[7; 32], None);
    }
    let _ = handshake_alert(data, false);
    let _ = parse_certificates(data);
    let _ = parse_legacy_certificates(data);
    let _ = parse_certificate_request(data);
    let _ = parse_legacy_certificate_request(data);
    let _ = validate_ticket(data);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pki::{sign_pss_sha256_for_test, test_fixture};
    use std::net::{SocketAddr, TcpListener};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    #[derive(Clone, Copy)]
    pub(crate) enum Fault {
        None,
        CertificateVerify,
        Finished,
        Application,
        HttpOk,
        HttpDowngrade,
        /// An encrypted alert in place of the server's Certificate.
        HandshakeAlert,
        /// This alert after the client's data, then "pong" and close_notify.
        Alert([u8; 2]),
        /// ALPN in EncryptedExtensions, whatever the client offered.
        Alpn,
        /// After the HTTP request, no answer until the client leaves.
        Silent,
        /// After the HTTP request, TCP closes without close_notify.
        Hangup,
        /// After the HTTP request, close_notify.
        CloseNotify,
    }

    /// Whether the synthetic server asks for a client certificate, and what
    /// it does with the empty answer.
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum ClientCertificate {
        NotRequested,
        /// Asked for and optional, as on IRC networks: the server goes on.
        Optional,
        /// The server then aborts with certificate_required.
        Required,
        /// The server then reads the HTTP request and closes the connection
        /// without an alert.
        Dropped,
        /// Asked for after the server's Certificate, out of order.
        Misplaced,
        /// Asked for twice.
        Repeated,
    }

    /// The synthetic server's HelloRetryRequest.
    #[derive(Clone, Copy, PartialEq)]
    enum Retry {
        None,
        /// With a cookie, which the client echoes; the server goes on.
        Cookie,
        /// For this group.
        Group(u16),
        /// With a cookie, then a second one.
        Twice,
    }

    /// How the synthetic TLS 1.3 server behaves.
    #[derive(Clone, Copy)]
    struct Peer {
        fault: Fault,
        certificate: ClientCertificate,
        /// The ALPN protocol the client must offer, which the server selects.
        /// None when the client must offer nothing.
        alpn: Option<&'static [u8]>,
        suite: u16,
        retry: Retry,
    }

    impl Peer {
        fn new(fault: Fault) -> Self {
            Self {
                fault,
                certificate: ClientCertificate::NotRequested,
                alpn: None,
                suite: TLS13_CHACHA20,
                retry: Retry::None,
            }
        }
    }

    fn local_server(fault: Fault) -> (SocketAddr, JoinHandle<Result<()>>) {
        local_peer(Peer::new(fault))
    }

    fn local_server_with(
        fault: Fault,
        certificate: ClientCertificate,
    ) -> (SocketAddr, JoinHandle<Result<()>>) {
        local_peer(Peer {
            certificate,
            ..Peer::new(fault)
        })
    }

    fn local_peer(peer: Peer) -> (SocketAddr, JoinHandle<Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = thread::spawn(move || {
            let (stream, _) = listener.accept().map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .map_err(|e| e.to_string())?;
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .map_err(|e| e.to_string())?;
            serve_fixture_inner(stream, peer, None, None)
        });
        (address, thread)
    }

    /// The original authenticated synthetic TLS server on any supplied
    /// stream, for an HTTPS client.
    pub(crate) fn serve_fixture<S: Read + Write>(
        mut stream: S,
        fault: Fault,
        http: Option<(&[u8], &[u8])>,
    ) -> Result<()> {
        let peer = Peer {
            alpn: Some(HTTP_1_1),
            ..Peer::new(fault)
        };
        serve_fixture_inner(&mut stream, peer, http, None)
    }

    /// An HTTPS dialogue.
    pub(crate) fn serve_dialogue<S: Read + Write>(
        mut stream: S,
        dialogue: &[(&[u8], &[u8])],
    ) -> Result<()> {
        let peer = Peer {
            alpn: Some(HTTP_1_1),
            ..Peer::new(Fault::HttpOk)
        };
        serve_fixture_inner(&mut stream, peer, None, Some(dialogue))
    }

    /// An IRC dialogue, whose client must offer no ALPN.
    pub(crate) fn serve_irc<S: Read + Write>(
        mut stream: S,
        dialogue: &[(&[u8], &[u8])],
        certificate: ClientCertificate,
    ) -> Result<()> {
        let peer = Peer {
            certificate,
            ..Peer::new(Fault::HttpOk)
        };
        serve_fixture_inner(&mut stream, peer, None, Some(dialogue))
    }

    /// What the synthetic server reads in a ClientHello.
    struct Hello {
        random: Vec<u8>,
        session: Vec<u8>,
        suites: Vec<u16>,
        share: Option<[u8; 32]>,
        alpn: Option<Vec<u8>>,
        cookie: Option<Vec<u8>>,
    }

    fn parse_client_hello(header: &[u8; 5], client: &[u8]) -> Result<Hello> {
        if header[0] != 22 || client.first() != Some(&1) {
            return Err("ClientHello expected".into());
        }
        let mut data = Decoder::new(&client[4..]);
        data.bytes(2)?;
        let random = data.bytes(32)?.to_vec();
        let length = data.u8()? as usize;
        let session = data.bytes(length)?.to_vec();
        let length = data.u16()? as usize;
        let mut list = Decoder::new(data.bytes(length)?);
        let mut suites = Vec::new();
        while !list.empty() {
            suites.push(list.u16()?);
        }
        let length = data.u8()? as usize;
        data.bytes(length)?;
        let length = data.u16()? as usize;
        let mut extensions = Decoder::new(data.bytes(length)?);
        let (mut share, mut alpn, mut cookie) = (None, None, None);
        while !extensions.empty() {
            let kind = extensions.u16()?;
            let length = extensions.u16()? as usize;
            let value = extensions.bytes(length)?;
            match kind {
                51 if value.len() == 38 => {
                    share = Some(value[6..].try_into().map_err(|_| "Invalid client key")?);
                }
                16 => alpn = Some(value.to_vec()),
                44 => cookie = Some(value.to_vec()),
                _ => {}
            }
        }
        Ok(Hello {
            random,
            session,
            suites,
            share,
            alpn,
            cookie,
        })
    }

    /// A ServerHello, or a HelloRetryRequest with its special random.
    fn server_hello(
        random: &[u8; 32],
        session: &[u8],
        suite: u16,
        extensions: &[u8],
    ) -> Result<Vec<u8>> {
        let mut hello = vec![3, 3];
        hello.extend_from_slice(random);
        hello.push(session.len() as u8);
        hello.extend_from_slice(session);
        hello.extend_from_slice(&suite.to_be_bytes());
        hello.push(0);
        hello.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
        hello.extend_from_slice(extensions);
        handshake_message(2, &hello)
    }

    fn serve_fixture_inner<S: Read + Write>(
        mut stream: S,
        peer: Peer,
        http: Option<(&[u8], &[u8])>,
        dialogue: Option<&[(&[u8], &[u8])]>,
    ) -> Result<()> {
        let (fault, certificate) = (peer.fault, peer.certificate);
        let (header, mut client) = read_record(&mut stream)?;
        let mut hello = parse_client_hello(&header, &client)?;
        if hello.session.len() != 32 {
            return Err("A session ID is expected for middlebox compatibility".into());
        }
        let offered = peer.alpn.map(alpn_list).transpose()?;
        if hello.alpn != offered {
            return Err("Unexpected ALPN offer".into());
        }
        if !hello.suites.contains(&peer.suite) || hello.cookie.is_some() {
            return Err("Unexpected ClientHello".into());
        }
        let mut transcript = Sha256::new();
        if peer.retry != Retry::None {
            let mut extensions = Vec::new();
            extension(&mut extensions, 43, &[3, 4])?;
            match peer.retry {
                Retry::Group(group) => extension(&mut extensions, 51, &group.to_be_bytes())?,
                _ => extension(&mut extensions, 44, &[0, 3, 1, 2, 3])?,
            }
            let retry = server_hello(&RETRY, &hello.session, peer.suite, &extensions)?;
            stream
                .write_all(&plain_record(22, &retry)?)
                .map_err(|e| e.to_string())?;
            // One dummy ChangeCipherSpec, then the same ClientHello with
            // the cookie, in a record of version 3.3.
            let (header, change) = read_record(&mut stream)?;
            if header[0] != 20 || change != [1] {
                return Err("ChangeCipherSpec expected before the second ClientHello".into());
            }
            let (header, second) = read_record(&mut stream)?;
            let again = parse_client_hello(&header, &second)?;
            if header[1..3] != [3, 3]
                || again.random != hello.random
                || again.session != hello.session
                || again.suites != hello.suites
                || again.share != hello.share
                || again.alpn != hello.alpn
                || again.cookie.as_deref() != Some(&[0, 3, 1, 2, 3][..])
            {
                return Err("The second ClientHello must only add the cookie".into());
            }
            transcript.update(&handshake_message(254, &sha256(&client))?);
            transcript.update(&retry);
            if peer.retry == Retry::Twice {
                stream
                    .write_all(&plain_record(22, &retry)?)
                    .map_err(|e| e.to_string())?;
                return Ok(());
            }
            (client, hello) = (second, again);
        }
        transcript.update(&client);
        let secret = [0x42; 32];
        let public = x25519_public_key(secret);
        let shared = x25519(secret, hello.share.ok_or("Missing client key")?)?;
        let mut ext = Vec::new();
        extension(&mut ext, 43, &[3, 4])?;
        let mut share = vec![0, 29, 0, 32];
        share.extend_from_slice(&public);
        extension(&mut ext, 51, &share)?;
        let hello = server_hello(&[0x73; 32], &hello.session, peer.suite, &ext)?;
        write_plain_record(&mut stream, 22, &hello)?;
        transcript.update(&hello);
        // TLS 1.3 without a PSK starts with the specified all-zero value,
        // not secret key material. Match the client key schedule explicitly.
        let zeros = [0; 32];
        let early = hkdf_extract(&zeros, &zeros);
        let derived = derive_secret(&early, "derived", &sha256(&[]))?;
        let handshake = hkdf_extract(&derived, &shared);
        let send_secret =
            derive_secret(&handshake, "s hs traffic", &transcript.clone().finalize())?;
        let receive_secret =
            derive_secret(&handshake, "c hs traffic", &transcript.clone().finalize())?;
        let mut send_hs = RecordKeys::new(peer.suite, send_secret)?;
        let mut receive_hs = RecordKeys::new(peer.suite, receive_secret)?;
        let selected = match fault {
            Fault::Alpn => Some(alpn_list(HTTP_1_1)?),
            _ => offered,
        };
        let mut extensions = Vec::new();
        if let Some(list) = selected {
            extension(&mut extensions, 16, &list)?;
        }
        let mut ee = (extensions.len() as u16).to_be_bytes().to_vec();
        ee.extend_from_slice(&extensions);
        let ee = handshake_message(8, &ee)?;
        transcript.update(&ee);
        if matches!(fault, Fault::HandshakeAlert) {
            for (kind, data) in [(22, &ee[..]), (21, &[2, 40][..])] {
                stream
                    .write_all(&send_hs.seal(kind, data)?)
                    .map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        let mut flight = ee;
        // A request as servers send it: signature algorithms and an authority.
        let mut extensions = Vec::new();
        extension(&mut extensions, 13, &[0, 4, 8, 4, 4, 3])?;
        extension(&mut extensions, 47, &[0, 4, 0, 2, 0x30, 0])?;
        let mut request = vec![0];
        request.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
        request.extend_from_slice(&extensions);
        let request = handshake_message(13, &request)?;
        let (early, late) = match certificate {
            ClientCertificate::NotRequested => (0, 0),
            ClientCertificate::Optional
            | ClientCertificate::Required
            | ClientCertificate::Dropped => (1, 0),
            ClientCertificate::Repeated => (2, 0),
            ClientCertificate::Misplaced => (0, 1),
        };
        for _ in 0..early {
            transcript.update(&request);
            flight.extend_from_slice(&request);
        }
        let mut cert_entries = Vec::new();
        let length = (test_fixture::LEAF_DER.len() as u32).to_be_bytes();
        cert_entries.extend_from_slice(&length[1..]);
        cert_entries.extend_from_slice(test_fixture::LEAF_DER);
        cert_entries.extend_from_slice(&[0, 0]);
        let mut certificates = vec![0];
        let length = (cert_entries.len() as u32).to_be_bytes();
        certificates.extend_from_slice(&length[1..]);
        certificates.extend_from_slice(&cert_entries);
        let certificates = handshake_message(11, &certificates)?;
        transcript.update(&certificates);
        flight.extend_from_slice(&certificates);
        for _ in 0..late {
            transcript.update(&request);
            flight.extend_from_slice(&request);
        }
        let mut signed = vec![b' '; 64];
        signed.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        signed.extend_from_slice(&transcript.clone().finalize());
        let mut signature = sign_pss_sha256_for_test(
            test_fixture::MODULUS,
            test_fixture::PRIVATE_EXPONENT,
            &signed,
        )?;
        if matches!(fault, Fault::CertificateVerify) {
            signature[0] ^= 1;
        }
        let mut cv = vec![8, 4];
        cv.extend_from_slice(&(signature.len() as u16).to_be_bytes());
        cv.extend_from_slice(&signature);
        let cv = handshake_message(15, &cv)?;
        transcript.update(&cv);
        let key = expand_label(&send_secret, "finished", &[], 32)?;
        let mut verify = hmac_sha256(&key, &transcript.clone().finalize());
        if matches!(fault, Fault::Finished) {
            verify[0] ^= 1;
        }
        let finished = handshake_message(20, &verify)?;
        transcript.update(&finished);
        flight.extend_from_slice(&cv);
        flight.extend_from_slice(&finished);
        let server_finished = transcript.clone().finalize();
        // Split messages across authenticated records, including a split header.
        for fragment in flight.chunks(73) {
            stream
                .write_all(&send_hs.seal(22, fragment)?)
                .map_err(|e| e.to_string())?;
        }
        // Without a certificate, a requested client sends an empty one that
        // echoes the request's empty context, then its Finished.
        let empty = handshake_message(11, &[0, 0, 0, 0])?;
        let expected = if certificate == ClientCertificate::NotRequested {
            Vec::new()
        } else {
            empty
        };
        // Middlebox compatibility: one dummy ChangeCipherSpec before the
        // client's second flight, which after a retry was its ClientHello.
        if peer.retry == Retry::None {
            let (header, change) = read_record(&mut stream)?;
            if header[0] != 20 || change != [1] {
                return Err("ChangeCipherSpec expected before the client's flight".into());
            }
        }
        let mut client_flight = Vec::new();
        while client_flight.len() < expected.len() + 36 {
            let (header, payload) = read_record(&mut stream)?;
            let (kind, fragment) = receive_hs.open(&header, &payload)?;
            if kind != 22 || client_flight.len() + fragment.len() > expected.len() + 36 {
                return Err("Invalid client handshake flight".into());
            }
            client_flight.extend(fragment);
        }
        let (client_certificate, client_finish) = client_flight.split_at(expected.len());
        if client_certificate != expected {
            return Err("Client must answer the request with an empty Certificate".into());
        }
        transcript.update(client_certificate);
        if client_finish[..4] != [20, 0, 0, 32] {
            return Err("Invalid client Finished".into());
        }
        let finish_key = expand_label(&receive_secret, "finished", &[], 32)?;
        if !constant_time_eq(
            &client_finish[4..],
            &hmac_sha256(&finish_key, &transcript.clone().finalize()),
        ) {
            return Err("Client Finished authentication failed".into());
        }
        // Application secrets end at the server's Finished, whatever the
        // client sent after it.
        let derived = derive_secret(&handshake, "derived", &sha256(&[]))?;
        let master = hkdf_extract(&derived, &[0; 32]);
        let server_secret = derive_secret(&master, "s ap traffic", &server_finished)?;
        let client_secret = derive_secret(&master, "c ap traffic", &server_finished)?;
        let mut send = RecordKeys::new(peer.suite, server_secret)?;
        let mut receive = RecordKeys::new(peer.suite, client_secret)?;
        if certificate == ClientCertificate::Required {
            // certificate_required under the application keys, as a TLS 1.3
            // server sends it once it has read the empty Certificate. Wait
            // for the client to leave, so that nothing resets the alert.
            stream
                .write_all(&send.seal(21, &[2, 116])?)
                .map_err(|e| e.to_string())?;
            let mut rest = [0; 512];
            while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
            return Ok(());
        }
        if let Some(dialogue) = dialogue {
            let mut pending = Vec::new();
            for (expected, reply) in dialogue {
                while pending.len() < expected.len() {
                    let (header, payload) = read_record(&mut stream)?;
                    let (kind, fragment) = receive.open(&header, &payload)?;
                    if kind != 23 || pending.len() + fragment.len() > 65536 {
                        return Err("Invalid fixture dialogue".into());
                    }
                    pending.extend(fragment);
                }
                if !pending.starts_with(expected) {
                    return Err("Unexpected fixture dialogue".into());
                }
                pending.drain(..expected.len());
                if !reply.is_empty() {
                    stream
                        .write_all(&send.seal(23, reply)?)
                        .map_err(|e| e.to_string())?;
                }
            }
            return Ok(());
        }
        if http.is_some()
            || matches!(
                fault,
                Fault::HttpOk
                    | Fault::HttpDowngrade
                    | Fault::Silent
                    | Fault::Hangup
                    | Fault::CloseNotify
            )
        {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let (header, payload) = read_record(&mut stream)?;
                let (kind, fragment) = receive.open(&header, &payload)?;
                if kind != 23 || request.len() + fragment.len() > 65_536 {
                    return Err("Invalid synthetic HTTPS request".into());
                }
                request.extend(fragment);
            }
            if !request.starts_with(
                http.map_or(b"GET /private HTTP/1.1\r\n".as_slice(), |(target, _)| {
                    target
                }),
            ) {
                return Err("Unexpected synthetic HTTPS target".into());
            }
            // A server that drops the connection once it has the request,
            // so that the client is not writing into a closed connection.
            if matches!(fault, Fault::Hangup) || certificate == ClientCertificate::Dropped {
                return Ok(());
            }
            if matches!(fault, Fault::CloseNotify) {
                stream
                    .write_all(&send.seal(21, &[1, 0])?)
                    .map_err(|e| e.to_string())?;
            }
            if matches!(fault, Fault::Silent | Fault::CloseNotify) {
                let mut rest = [0; 512];
                while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
                return Ok(());
            }
            let response: &[u8] = if let Some((_, response)) = http {
                response
            } else if matches!(fault, Fault::HttpDowngrade) {
                b"HTTP/1.1 302 Found\r\nLocation: http://downgrade.invalid/\r\nContent-Length: 0\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong"
            };
            stream
                .write_all(&send.seal(23, response)?)
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
        let (header, payload) = read_record(&mut stream)?;
        let (kind, request) = receive.open(&header, &payload)?;
        if kind != 23 || request != b"ping" {
            return Err("Invalid client data".into());
        }
        if matches!(fault, Fault::Application) {
            let mut record = send.seal(23, b"pong")?;
            record[5] ^= 1;
            stream.write_all(&record).map_err(|e| e.to_string())?;
            return Ok(());
        }
        if let Fault::Alert(alert) = fault {
            for (kind, data) in [(21, &alert[..]), (23, &b"pong"[..]), (21, &[1, 0][..])] {
                stream
                    .write_all(&send.seal(kind, data)?)
                    .map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        let ticket = handshake_message(4, &[0, 0, 0, 60, 0, 0, 0, 1, 0, 0, 1, 9, 0, 0])?;
        stream
            .write_all(&send.seal(22, &ticket)?)
            .map_err(|e| e.to_string())?;
        stream
            .write_all(&send.seal(22, &[24, 0, 0, 1, 1])?)
            .map_err(|e| e.to_string())?;
        send.update()?;
        stream
            .write_all(&send.seal(23, b"pong")?)
            .map_err(|e| e.to_string())?;
        stream
            .write_all(&send.seal(21, &[1, 0])?)
            .map_err(|e| e.to_string())?;
        let (header, payload) = read_record(&mut stream)?;
        let (kind, reply) = receive.open(&header, &payload)?;
        if kind != 22 || reply != [24, 0, 0, 1, 0] {
            return Err("Missing KeyUpdate acknowledgment".into());
        }
        Ok(())
    }

    fn connect_local(address: SocketAddr, hostname: &str, roots: &[u8]) -> Result<TlsStream> {
        let stream = TcpStream::connect(address).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        // Trust anchors that do not parse fail once connected, as a wrong
        // root does, so that the synthetic server does not wait forever.
        TlsStream::connect_with_roots(
            DeadlineStream::new(stream, Instant::now() + Duration::from_secs(10)),
            hostname,
            &TrustAnchors::from_pem(roots)?,
            None,
        )
    }

    // A custom stream has no TcpStream API; deliberately fragment I/O so TLS
    // must use the supplied Read/Write implementation throughout the session.
    struct Fragmented(TcpStream);

    impl Read for Fragmented {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            let count = data.len().min(7);
            self.0.read(&mut data[..count])
        }
    }

    impl Write for Fragmented {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.write(&data[..data.len().min(11)])
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    impl crate::net::NetworkStream for Fragmented {
        fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(timeout)
        }

        fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_write_timeout(timeout)
        }
    }

    fn connect_custom(address: SocketAddr, hostname: &str, roots: &[u8]) -> Result<TlsStream> {
        connect_offering(address, hostname, roots, None)
    }

    fn connect_offering(
        address: SocketAddr,
        hostname: &str,
        roots: &[u8],
        alpn: Option<&[u8]>,
    ) -> Result<TlsStream> {
        let stream = TcpStream::connect(address).map_err(|e| e.to_string())?;
        TlsStream::connect_with_roots(
            DeadlineStream::from_stream(
                Box::new(Fragmented(stream)),
                Instant::now() + Duration::from_secs(10),
            ),
            hostname,
            &TrustAnchors::from_pem(roots)?,
            alpn,
        )
    }

    #[test]
    fn supplied_stream_authenticates_and_handles_application_data_and_key_updates() {
        let (address, server) = local_server(Fault::None);
        let mut stream = connect_custom(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        stream.write_all(b"ping").unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"pong");
        server.join().unwrap().unwrap();
    }

    #[test]
    fn supplied_stream_rejects_forged_handshakes_wrong_names_and_untrusted_roots() {
        for fault in [Fault::CertificateVerify, Fault::Finished] {
            let (address, server) = local_server(fault);
            assert!(connect_custom(address, "localhost", test_fixture::ROOT_PEM).is_err());
            let _ = server.join().unwrap();
        }
        let (address, server) = local_server(Fault::None);
        assert!(connect_custom(address, "other.test", test_fixture::ROOT_PEM).is_err());
        let _ = server.join().unwrap();
        let (address, server) = local_server(Fault::None);
        assert!(connect_custom(address, "localhost", b"untrusted").is_err());
        let _ = server.join().unwrap();
    }

    #[test]
    fn https_connector_authenticates_the_url_host_and_rejects_downgrades() {
        use crate::net::{HttpClient, HttpConnector, NetworkStream};
        use crate::store::GatedOutput;
        use std::sync::{Arc, Mutex};
        const CHILD: &str = "MYNOU_HTTPS_CONNECTOR_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tls::tests::https_connector_authenticates_the_url_host_and_rejects_downgrades",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(
                    "MYNOU_CA_FILE",
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("src/pki/fixtures/rsa-root.pem"),
                )
                .gated_output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        struct Mapped {
            address: SocketAddr,
            hosts: Mutex<Vec<String>>,
        }
        impl HttpConnector for Mapped {
            fn connect(
                &self,
                host: &str,
                _port: u16,
                deadline: Instant,
            ) -> Result<Box<dyn NetworkStream>> {
                self.hosts.lock().unwrap().push(host.into());
                let timeout = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or("Synthetic connect deadline expired")?;
                let stream = TcpStream::connect_timeout(&self.address, timeout)
                    .map_err(|e| e.to_string())?;
                Ok(Box::new(Fragmented(stream)))
            }
        }
        let silent = ClientCertificate::NotRequested;
        let optional = ClientCertificate::Optional;
        let required = ClientCertificate::Required;
        for (fault, host, expected, certificate) in [
            (Fault::HttpOk, "localhost", None, silent),
            (
                Fault::HttpDowngrade,
                "localhost",
                Some("HTTPS to HTTP redirect rejected"),
                silent,
            ),
            (Fault::HttpOk, "wrong.invalid", Some("hostname"), silent),
            // A server asking for an optional client certificate.
            (Fault::HttpOk, "localhost", None, optional),
            (Fault::HttpOk, "wrong.invalid", Some("hostname"), optional),
            // A server that requires one: its alert reaches the caller, and
            // a server that just drops the connection gets a hint.
            (
                Fault::HttpOk,
                "localhost",
                Some(CERTIFICATE_REQUIRED),
                required,
            ),
            (
                Fault::HttpOk,
                "localhost",
                Some("may require one"),
                ClientCertificate::Dropped,
            ),
            // A deadline, a dropped connection and a clean close differ.
            (
                Fault::Silent,
                "localhost",
                Some("HTTP deadline exceeded while reading the response"),
                silent,
            ),
            (
                Fault::Hangup,
                "localhost",
                Some("HTTP response: Server closed the TLS connection without close_notify"),
                silent,
            ),
            (
                Fault::CloseNotify,
                "localhost",
                Some("Server closed the connection before the end of the HTTP response"),
                silent,
            ),
        ] {
            // The server checks that the client offers ALPN for HTTP/1.1.
            let (address, server) = local_peer(Peer {
                certificate,
                alpn: Some(HTTP_1_1),
                ..Peer::new(fault)
            });
            let connector = Arc::new(Mapped {
                address,
                hosts: Mutex::new(Vec::new()),
            });
            let result = HttpClient::new()
                .with_timeout(Duration::from_secs(5))
                .with_connector(connector.clone())
                .get(&format!("https://{host}/private"));
            if let Some(message) = expected {
                assert!(result.unwrap_err().contains(message));
            } else {
                assert_eq!(result.unwrap().body, b"pong");
            }
            assert_eq!(*connector.hosts.lock().unwrap(), vec![host]);
            let outcome = server.join().unwrap();
            if host == "localhost" {
                outcome.unwrap();
            }
        }
    }

    #[test]
    fn authenticates_local_handshake_and_key_updates() {
        let (address, server) = local_server(Fault::None);
        let mut stream = connect_local(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        stream.write_all(b"ping").unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"pong");
        server.join().unwrap().unwrap();
    }

    #[test]
    fn rejects_forged_handshake_hostname_and_trust() {
        for fault in [Fault::CertificateVerify, Fault::Finished] {
            let (address, server) = local_server(fault);
            assert!(connect_local(address, "localhost", test_fixture::ROOT_PEM).is_err());
            let _ = server.join().unwrap();
        }
        let (address, server) = local_server(Fault::None);
        assert!(connect_local(address, "other.test", test_fixture::ROOT_PEM).is_err());
        let _ = server.join().unwrap();
        let (address, server) = local_server(Fault::None);
        assert!(connect_local(address, "localhost", b"untrusted").is_err());
        let _ = server.join().unwrap();
    }

    #[test]
    fn rejects_forged_application_and_poisons_connection() {
        let (address, server) = local_server(Fault::Application);
        let mut stream = connect_local(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        stream.write_all(b"ping").unwrap();
        assert!(stream.read(&mut [0; 4]).is_err());
        assert_eq!(stream.read(&mut [0; 4]).unwrap(), 0);
        assert!(stream.write_all(b"again").is_err());
        server.join().unwrap().unwrap();
    }

    type Connect = fn(SocketAddr, &str, &[u8]) -> Result<TlsStream>;

    #[test]
    fn tls13_answers_a_certificate_request_with_an_empty_certificate() {
        let connects: [Connect; 2] = [connect_local, connect_custom];
        for connect in connects {
            let (address, server) = local_server_with(Fault::None, ClientCertificate::Optional);
            let mut stream = connect(address, "localhost", test_fixture::ROOT_PEM).unwrap();
            stream.write_all(b"ping").unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            assert_eq!(response, b"pong");
            server.join().unwrap().unwrap();
        }
        // A request does not relax the server's authentication.
        let (address, server) = local_server_with(Fault::None, ClientCertificate::Optional);
        assert!(connect_local(address, "other.test", test_fixture::ROOT_PEM).is_err());
        let _ = server.join().unwrap();
        let (address, server) =
            local_server_with(Fault::CertificateVerify, ClientCertificate::Optional);
        assert!(connect_local(address, "localhost", test_fixture::ROOT_PEM).is_err());
        let _ = server.join().unwrap();
    }

    #[test]
    fn tls13_reports_a_server_that_requires_a_client_certificate() {
        let (address, server) = local_server_with(Fault::None, ClientCertificate::Required);
        let mut stream = connect_local(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        let started = Instant::now();
        let error = stream.read(&mut [0; 4]).unwrap_err();
        assert_eq!(error.to_string(), CERTIFICATE_REQUIRED);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(stream.write_all(b"ping").is_err());
        drop(stream);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn tls13_refuses_a_misplaced_or_repeated_certificate_request() {
        for certificate in [ClientCertificate::Misplaced, ClientCertificate::Repeated] {
            let (address, server) = local_server_with(Fault::None, certificate);
            assert_eq!(
                connect_local(address, "localhost", test_fixture::ROOT_PEM)
                    .err()
                    .as_deref(),
                Some("Invalid TLS handshake order or type")
            );
            let _ = server.join().unwrap();
        }
    }

    /// Writes "ping" and reads the server's answer to the end.
    fn ping(stream: &mut TlsStream) -> io::Result<Vec<u8>> {
        stream.write_all(b"ping")?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        Ok(response)
    }

    #[test]
    fn alerts_are_named_and_warnings_ignored_only_where_tls_allows() {
        assert_eq!(alert_name(40), "handshake_failure");
        assert_eq!(alert_name(116), "certificate_required");
        assert_eq!(alert_name(120), "no_application_protocol");
        assert_eq!(alert_name(200), "unknown alert 200");
        // TLS 1.3: only the closure alerts are not errors, whatever the level.
        assert_eq!(alert(&[1, 0], true), Alert::Close);
        assert_eq!(alert(&[1, 90], true), Alert::Ignore);
        assert_eq!(
            alert(&[1, 112], true),
            Alert::Fatal("TLS alert from server: unrecognized_name".into())
        );
        assert_eq!(
            alert(&[2, 116], true),
            Alert::Fatal(CERTIFICATE_REQUIRED.into())
        );
        // TLS 1.2: any warning may be ignored.
        assert_eq!(alert(&[1, 0], false), Alert::Close);
        assert_eq!(alert(&[1, 112], false), Alert::Ignore);
        assert_eq!(
            alert(&[2, 20], false),
            Alert::Fatal("TLS alert from server: bad_record_mac".into())
        );
        for invalid in [&[][..], &[2], &[2, 40, 0]] {
            assert_eq!(
                alert(invalid, false),
                Alert::Fatal("Invalid TLS alert".into())
            );
        }
        // A closure ends a handshake.
        assert_eq!(handshake_alert(&[1, 112], false), Ok(()));
        assert_eq!(
            handshake_alert(&[1, 90], true).unwrap_err(),
            "TLS alert from server: user_canceled"
        );
        assert_eq!(
            handshake_alert(&[1, 0], false).unwrap_err(),
            "Server closed the connection during the TLS handshake"
        );
        assert_eq!(
            handshake_alert(&[2, 47], true).unwrap_err(),
            "TLS alert from server: illegal_parameter"
        );
    }

    #[test]
    fn tls13_reports_alerts_by_name_and_ignores_user_canceled() {
        // user_canceled, then close_notify (RFC 8446 6.1).
        let (address, server) = local_server(Fault::Alert([1, 90]));
        let mut stream = connect_local(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        assert_eq!(ping(&mut stream).unwrap(), b"pong");
        server.join().unwrap().unwrap();
        // Any other alert ends the connection, a warning included.
        for (alert, expected) in [
            ([2, 80], "TLS alert from server: internal_error"),
            ([1, 112], "TLS alert from server: unrecognized_name"),
            ([2, 116], CERTIFICATE_REQUIRED),
        ] {
            let (address, server) = local_server(Fault::Alert(alert));
            let mut stream = connect_local(address, "localhost", test_fixture::ROOT_PEM).unwrap();
            let error = ping(&mut stream).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), expected);
            server.join().unwrap().unwrap();
        }
        // An alert in place of the server's Certificate.
        let (address, server) = local_server(Fault::HandshakeAlert);
        assert_eq!(
            connect_local(address, "localhost", test_fixture::ROOT_PEM)
                .err()
                .as_deref(),
            Some("TLS alert from server: handshake_failure")
        );
        server.join().unwrap().unwrap();
    }

    /// A server that answers the ClientHello with these records and closes.
    fn answering_server(records: Vec<u8>) -> (SocketAddr, JoinHandle<Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .map_err(|e| e.to_string())?;
            read_record(&mut stream)?;
            stream.write_all(&records).map_err(|e| e.to_string())
        });
        (address, thread)
    }

    #[test]
    fn alerts_before_the_server_hello_are_named() {
        for (records, expected) in [
            (
                &[21, 3, 3, 0, 2, 2, 40][..],
                "Server rejected every TLS version and algorithm offered: handshake_failure",
            ),
            (
                &[21, 3, 1, 0, 2, 2, 70][..],
                "Server rejected every TLS version and algorithm offered: protocol_version",
            ),
            // A warning is skipped; the fatal alert after it is the reason.
            (
                &[21, 3, 3, 0, 2, 1, 112, 21, 3, 3, 0, 2, 2, 80][..],
                "TLS alert from server: internal_error",
            ),
            (
                &[21, 3, 3, 0, 2, 1, 0][..],
                "Server closed the connection during the TLS handshake",
            ),
            (
                &[][..],
                "Server closed the connection during the TLS handshake",
            ),
        ] {
            let (address, server) = answering_server(records.to_vec());
            assert_eq!(
                connect_local(address, "localhost", test_fixture::ROOT_PEM)
                    .err()
                    .as_deref(),
                Some(expected)
            );
            server.join().unwrap().unwrap();
        }
    }

    #[test]
    fn handshake_deadlines_are_reported_as_such() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut rest = [0; 512];
            while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
        });
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let roots = TrustAnchors::from_pem(test_fixture::ROOT_PEM).unwrap();
        assert_eq!(
            TlsStream::connect_with_roots(
                DeadlineStream::new(stream, Instant::now() + Duration::from_millis(200)),
                "localhost",
                &roots,
                None,
            )
            .err()
            .as_deref(),
            Some("TLS handshake timed out or deadline exceeded")
        );
        server.join().unwrap();
    }

    #[test]
    fn timeouts_are_told_from_other_failures() {
        use crate::net::timed_out;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let error = stream.read(&mut [0; 1]).unwrap_err();
        assert!(timed_out(&error), "{error:?}");
        assert!(timed_out(&io::Error::new(
            io::ErrorKind::TimedOut,
            "Network deadline exceeded"
        )));
        // A full tunnel queue also says WouldBlock, without a system error.
        assert!(!timed_out(&io::Error::new(
            io::ErrorKind::WouldBlock,
            "Tunnel command queue is full",
        )));
        assert!(!timed_out(&io::Error::from(io::ErrorKind::UnexpectedEof)));
        assert!(!timed_out(&io_error(CERTIFICATE_REQUIRED.into())));
    }

    #[test]
    fn alpn_is_offered_only_when_asked_and_must_match_the_offer() {
        let offer = |alpn: Option<&[u8]>| {
            let hello = client_hello("a.test", &[1; 32], &[2; 32], &[3; 32], alpn, None).unwrap();
            parse_client_hello(&[22, 3, 1, 0, 0], &hello).unwrap().alpn
        };
        assert_eq!(offer(None), None);
        assert_eq!(offer(Some(HTTP_1_1)), Some(b"\0\x09\x08http/1.1".to_vec()));
        let selection = |protocol: &[u8]| {
            let mut extensions = Vec::new();
            extension(&mut extensions, 16, &alpn_list(protocol).unwrap()).unwrap();
            [&(extensions.len() as u16).to_be_bytes()[..], &extensions].concat()
        };
        parse_encrypted_extensions(&selection(HTTP_1_1), Some(HTTP_1_1)).unwrap();
        // A server may ignore ALPN, but not select what was not offered.
        parse_encrypted_extensions(&[0, 0], Some(HTTP_1_1)).unwrap();
        assert!(parse_encrypted_extensions(&selection(b"h2"), Some(HTTP_1_1)).is_err());
        assert!(parse_encrypted_extensions(&selection(HTTP_1_1), None).is_err());
        // The synthetic server checks the offer, then selects it.
        let (address, server) = local_peer(Peer {
            alpn: Some(HTTP_1_1),
            ..Peer::new(Fault::None)
        });
        let roots = test_fixture::ROOT_PEM;
        let mut stream = connect_offering(address, "localhost", roots, Some(HTTP_1_1)).unwrap();
        assert_eq!(ping(&mut stream).unwrap(), b"pong");
        server.join().unwrap().unwrap();
        // Without an offer, a selection is refused.
        let (address, server) = local_server(Fault::Alpn);
        assert_eq!(
            connect_custom(address, "localhost", test_fixture::ROOT_PEM)
                .err()
                .as_deref(),
            Some("Unsolicited or invalid TLS encrypted extension")
        );
        let _ = server.join().unwrap();
    }

    #[test]
    fn tls13_carries_data_with_aes_128_gcm() {
        let connects: [Connect; 2] = [connect_local, connect_custom];
        for connect in connects {
            let (address, server) = local_peer(Peer {
                suite: TLS13_AES_128_GCM,
                ..Peer::new(Fault::None)
            });
            let mut stream = connect(address, "localhost", test_fixture::ROOT_PEM).unwrap();
            assert_eq!(ping(&mut stream).unwrap(), b"pong");
            server.join().unwrap().unwrap();
        }
    }

    /// The synthetic server also checks the middlebox compatibility mode: a
    /// 32-byte session ID, then exactly one ChangeCipherSpec, before the
    /// second ClientHello after a retry, or else before the client's flight.
    #[test]
    fn tls13_follows_a_cookie_retry_and_refuses_other_retries() {
        for suite in [TLS13_CHACHA20, TLS13_AES_128_GCM] {
            let (address, server) = local_peer(Peer {
                suite,
                retry: Retry::Cookie,
                certificate: ClientCertificate::Optional,
                ..Peer::new(Fault::None)
            });
            let mut stream = connect_custom(address, "localhost", test_fixture::ROOT_PEM).unwrap();
            assert_eq!(ping(&mut stream).unwrap(), b"pong");
            server.join().unwrap().unwrap();
        }
        for (retry, expected) in [
            (
                Retry::Group(23),
                "TLS 1.3 server requires P-256, supported only for TLS 1.2",
            ),
            (
                Retry::Group(29),
                "TLS HelloRetryRequest asks again for the X25519 share",
            ),
            (
                Retry::Group(24),
                "TLS HelloRetryRequest selects a group that was not offered",
            ),
            (Retry::Twice, "TLS server sent a second HelloRetryRequest"),
        ] {
            let (address, server) = local_peer(Peer {
                retry,
                ..Peer::new(Fault::None)
            });
            assert_eq!(
                connect_local(address, "localhost", test_fixture::ROOT_PEM)
                    .err()
                    .as_deref(),
                Some(expected)
            );
            let _ = server.join().unwrap();
        }
    }

    #[test]
    fn hello_retry_requests_are_parsed_strictly() {
        fn retry(suite: u16, extensions: &[(u16, &[u8])]) -> Vec<u8> {
            let mut data = Vec::new();
            for (kind, value) in extensions {
                extension(&mut data, *kind, value).unwrap();
            }
            server_hello(&RETRY, &[7; 32], suite, &data).unwrap()
        }
        let version: (u16, &[u8]) = (43, &[3, 4]);
        let parsed = parse_server_hello(
            &retry(TLS13_AES_128_GCM, &[version, (44, &[0, 2, 9, 9])]),
            &[7; 32],
            None,
        );
        let Ok(ServerHello::Retry { suite, cookie }) = parsed else {
            panic!("HelloRetryRequest expected");
        };
        assert_eq!((suite, cookie), (TLS13_AES_128_GCM, vec![9, 9]));
        for (suite, extensions, expected) in [
            (
                TLS13_CHACHA20,
                vec![version],
                "TLS HelloRetryRequest changes nothing",
            ),
            (
                TLS13_CHACHA20,
                vec![version, (44, &[0, 0][..])],
                "Invalid TLS cookie",
            ),
            (
                TLS13_CHACHA20,
                vec![version, (44, &[0, 1, 9][..]), (44, &[0, 1, 9][..])],
                "Duplicate TLS extension",
            ),
            (
                0x1302,
                vec![version, (44, &[0, 1, 9][..])],
                "Server selected a TLS 1.3 suite that was not offered",
            ),
        ] {
            assert_eq!(
                parse_server_hello(&retry(suite, &extensions), &[7; 32], None)
                    .err()
                    .as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn trust_anchors_are_cached_until_their_file_changes() {
        const OTHER: &[u8] = include_bytes!("pki/fixtures/ec384-root.pem");
        let directory = crate::pack::tunnel_tests::Directory::new();
        let path = directory.0.join("roots.pem");
        let other = String::from_utf8(OTHER.to_vec()).unwrap();
        let cache = RootsCache::new();
        std::fs::write(&path, test_fixture::ROOT_PEM).unwrap();
        let first = cache.load(&path).unwrap();
        assert_eq!(first.len(), 1);
        // The same file: its anchors are not read again.
        assert!(Arc::ptr_eq(&first, &cache.load(&path).unwrap()));
        // Written to, with another length.
        let both = [test_fixture::ROOT_PEM, other.as_bytes()].concat();
        std::fs::write(&path, &both).unwrap();
        let second = cache.load(&path).unwrap();
        assert_eq!(second.len(), 2);
        assert!(Arc::ptr_eq(&second, &cache.load(&path).unwrap()));
        // Written to, with the same length: the modification time tells.
        let hidden = other.replace("BEGIN CERTIFICATE", "BEGIN CERTIFICATX");
        let same = [test_fixture::ROOT_PEM, hidden.as_bytes()].concat();
        assert_eq!(same.len(), both.len());
        std::fs::write(&path, same.as_slice()).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        let third = cache.load(&path).unwrap();
        assert_eq!(third.len(), 1);
        // Replaced by another file, as a package update does.
        let staged = directory.0.join("staged.pem");
        std::fs::write(&staged, both.as_slice()).unwrap();
        std::fs::rename(staged.as_path(), &path).unwrap();
        let fourth = cache.load(&path).unwrap();
        assert_eq!(fourth.len(), 2);
        assert!(!Arc::ptr_eq(&second, &fourth));
        // Another file is read on its own; a missing one fails.
        let single = directory.0.join("single.pem");
        std::fs::write(&single, other.as_bytes()).unwrap();
        assert_eq!(cache.load(&single).unwrap().len(), 1);
        std::fs::remove_file(&path).unwrap();
        assert!(cache.load(&path).is_err());
    }

    #[test]
    fn certificate_requests_are_framed_strictly_and_answered_empty() {
        let mut extensions = Vec::new();
        extension(&mut extensions, 13, &[0, 2, 8, 4]).unwrap();
        extension(&mut extensions, 0x1a1a, &[]).unwrap();
        let length = (extensions.len() as u16).to_be_bytes();
        let request = [&[3, 7, 8, 9][..], &length, &extensions].concat();
        assert_eq!(parse_certificate_request(&request).unwrap(), [7, 8, 9]);
        assert!(parse_certificate_request(&[0, 0, 0]).unwrap().is_empty());
        for invalid in [
            &[0, 0, 0, 0][..],
            &[3, 7],
            &[0, 0, 4, 0, 13, 0, 9],
            &[0, 0, 8, 0, 13, 0, 0, 0, 13, 0, 0],
        ] {
            assert!(parse_certificate_request(invalid).is_err());
        }
        assert_eq!(
            empty_certificate(&[7, 8, 9]).unwrap(),
            [11, 0, 0, 7, 3, 7, 8, 9, 0, 0, 0]
        );
        assert_eq!(empty_certificate(&[]).unwrap(), [11, 0, 0, 4, 0, 0, 0, 0]);
        for valid in [
            &[1, 1, 0, 2, 8, 4, 0, 0][..],
            &[2, 1, 64, 0, 4, 8, 4, 4, 1, 0, 4, 0, 2, 0x30, 0],
        ] {
            parse_legacy_certificate_request(valid).unwrap();
        }
        for invalid in [
            &[0, 0, 2, 8, 4, 0, 0][..],
            &[1, 1, 0, 0, 0, 0],
            &[1, 1, 0, 1, 8, 0, 0],
            &[1, 1, 0, 2, 8, 4, 0, 2, 0, 0],
            &[1, 1, 0, 2, 8, 4, 0, 3, 0, 2, 0x30],
            &[1, 1, 0, 2, 8, 4, 0, 0, 0],
        ] {
            assert!(parse_legacy_certificate_request(invalid).is_err());
        }
    }

    #[test]
    fn authenticates_rsa384_and_both_ecdsa_certificate_verify_schemes() {
        let mut transcript = Sha256::new();
        transcript.update(b"Mynou TLS CertificateVerify fixture");
        let p256 = crate::pki::parse_certificate(include_bytes!("pki/fixtures/ec256-leaf.der"))
            .unwrap()
            .public_key;
        let p384 = crate::pki::parse_certificate(include_bytes!("pki/fixtures/ec384-leaf.der"))
            .unwrap()
            .public_key;
        let rsa = PublicKey::Rsa {
            modulus: test_fixture::MODULUS.to_vec(),
            exponent: vec![1, 0, 1],
        };
        let fixtures: [(u16, PublicKey, &[u8]); 3] = [
            (
                0x0403,
                p256,
                include_bytes!("pki/fixtures/tls-certverify-256.der"),
            ),
            (
                0x0503,
                p384,
                include_bytes!("pki/fixtures/tls-certverify-384.der"),
            ),
            (
                0x0805,
                rsa,
                include_bytes!("pki/fixtures/tls-certverify-rsa384.bin"),
            ),
        ];
        for (scheme, key, signature) in fixtures {
            let mut body = Vec::new();
            body.extend_from_slice(&scheme.to_be_bytes());
            body.extend_from_slice(&(signature.len() as u16).to_be_bytes());
            body.extend_from_slice(signature);
            verify_certificate_signature(&key, &body, &transcript).unwrap();
            assert!(verify_certificate_signature(&key, &body, &Sha256::new()).is_err());
            *body.last_mut().unwrap() ^= 1;
            assert!(verify_certificate_signature(&key, &body, &transcript).is_err());
        }
    }

    #[test]
    fn authenticated_record_round_trip_and_tamper() {
        for suite in [TLS13_CHACHA20, TLS13_AES_128_GCM] {
            let mut send = RecordKeys::new(suite, [7; 32]).unwrap();
            let mut receive = RecordKeys::new(suite, [7; 32]).unwrap();
            for data in [&b"hello"[..], &b"second"[..]] {
                let record = send.seal(23, data).unwrap();
                let header = record[..5].try_into().unwrap();
                let (kind, plaintext) = receive.open(&header, &record[5..]).unwrap();
                assert_eq!(kind, 23);
                assert_eq!(plaintext, data);
            }
            let mut corrupt = send.seal(23, b"changed").unwrap();
            corrupt[5] ^= 1;
            assert!(
                receive
                    .open(&corrupt[..5].try_into().unwrap(), &corrupt[5..])
                    .is_err()
            );
        }
    }

    #[test]
    fn record_replay_and_key_update() {
        for suite in [TLS13_CHACHA20, TLS13_AES_128_GCM] {
            let mut send = RecordKeys::new(suite, [3; 32]).unwrap();
            let mut receive = RecordKeys::new(suite, [3; 32]).unwrap();
            let record = send.seal(23, b"first").unwrap();
            let header = record[..5].try_into().unwrap();
            receive.open(&header, &record[5..]).unwrap();
            assert!(receive.open(&header, &record[5..]).is_err());
            send.update().unwrap();
            receive.update().unwrap();
            let record = send.seal(23, b"new key").unwrap();
            assert_eq!(
                receive
                    .open(&record[..5].try_into().unwrap(), &record[5..])
                    .unwrap()
                    .1,
                b"new key"
            );
        }
    }

    /// TLS_AES_128_GCM_SHA256 records against the traces of RFC 8448
    /// section 3: keys from a traffic secret, then the application data
    /// that each side sends, the 50 bytes 0 to 49.
    #[test]
    fn tls13_aes_128_gcm_records_match_rfc_8448() {
        fn bytes(hex: &str) -> Vec<u8> {
            hex.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        }
        fn secret(hex: &str) -> [u8; 32] {
            bytes(hex).try_into().unwrap()
        }
        let server_handshake = RecordKeys::new(
            TLS13_AES_128_GCM,
            secret("b67b7d690cc16c4e75e54213cb2d37b4e9c912bcded9105d42befd59d391ad38"),
        )
        .unwrap();
        assert_eq!(
            server_handshake.iv.to_vec(),
            bytes("5d313eb2671276ee13000b30")
        );
        let payload: Vec<u8> = (0..50).collect();
        for (traffic, sequence, record) in [
            (
                "9e40646ce79a7f9dc05af8889bce6552875afa0b06df0087f792ebb7c17504a5",
                0,
                concat!(
                    "1703030043a23f7054b62c94d0affafe8228ba55cbefacea42f914aa66bcab3f",
                    "2b9819a8a5b46b395bd54a9a20441e2b62974e1f5a6292a2977014bd1e3deae6",
                    "3aeebb21694915e4"
                ),
            ),
            (
                "a11af9f05531f856ad47116b45a950328204b4f44bfb6b3a4b4f1f3fcb631643",
                1,
                concat!(
                    "17030300432e937e11ef4ac740e538ad36005fc4a46932fc3225d05f82aa1b36",
                    "e30efaf97d90e6dffc602dcb501a59a8fcc49c4bf2e5f0a21c0047c2abf33254",
                    "0dd032e167c2955d"
                ),
            ),
        ] {
            let mut send = RecordKeys::new(TLS13_AES_128_GCM, secret(traffic)).unwrap();
            let mut receive = RecordKeys::new(TLS13_AES_128_GCM, secret(traffic)).unwrap();
            send.sequence = sequence;
            receive.sequence = sequence;
            let record = bytes(record);
            assert_eq!(send.seal(23, &payload).unwrap(), record);
            let header = record[..5].try_into().unwrap();
            assert_eq!(
                receive.open(&header, &record[5..]).unwrap(),
                (23, payload.clone())
            );
        }
    }

    #[test]
    fn malformed_tls_messages_are_bounded() {
        assert!(parse_server_hello(&[2, 0, 0, 0], &[0; 32], None).is_err());
        assert!(parse_encrypted_extensions(&[0, 5, 0, 16, 0, 0, 0], None).is_err());
        assert!(parse_certificates(&[0, 0, 0, 0]).is_err());
        assert!(validate_ticket(&[0; 8]).is_err());
        assert!(handshake_message(1, &vec![0; MAX_HANDSHAKE + 1]).is_err());
    }

    #[test]
    fn tls12_prf_matches_the_published_vector() {
        let output = prf(
            &[
                0x9b, 0xbe, 0x43, 0x6b, 0xa9, 0x40, 0xf0, 0x17, 0xb1, 0x76, 0x52, 0x84, 0x9a, 0x71,
                0xdb, 0x35,
            ],
            b"test label",
            &[
                0xa0, 0xba, 0x9f, 0x93, 0x6c, 0xda, 0x31, 0x18, 0x27, 0xa6, 0xf7, 0x96, 0xff, 0xd5,
                0x19, 0x8c,
            ],
            100,
        );
        assert_eq!(output.len(), 100);
        assert_eq!(
            output[..8],
            [0xe3, 0xf2, 0x29, 0xba, 0x72, 0x7b, 0xe1, 0x7b]
        );
        assert_eq!(
            output[92..],
            [0x10, 0xff, 0xf7, 0x01, 0x87, 0x34, 0x7b, 0x66]
        );
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Legacy12 {
        Aes,
        FragmentedFinished,
        FragmentedBadFinished,
        OversizedFinished,
        ChaChaWithoutExtendedSecret,
        Downgrade,
        NoRenegotiationInfo,
        KeyExchangeSignature,
        Finished,
        /// Asks for an optional client certificate and goes on without one.
        RequestCertificate,
        /// Asks for a client certificate, then rejects the empty answer.
        RequireCertificate,
        /// Warnings before the ServerHello and before the data, which TLS 1.2
        /// lets the client ignore.
        WarningAlerts,
        /// An encrypted alert in place of the server's Finished.
        AlertForFinished,
        /// Selects HTTP/1.1 through ALPN, whatever the client offered.
        Alpn,
    }

    #[test]
    fn tls12_finished_reassembles_authenticated_records_with_bounded_framing() {
        for suite in [ECDHE_RSA_AES_128_GCM, ECDHE_RSA_CHACHA20] {
            let (key, iv) = if suite == ECDHE_RSA_AES_128_GCM {
                (16, 4)
            } else {
                (32, 12)
            };
            let finished = handshake_message(20, &[0x5a; 12]).unwrap();
            for size in 1..=finished.len() {
                let mut send = LegacyKeys::new(suite, &vec![7; key], &vec![8; iv]).unwrap();
                let mut receive = LegacyKeys::new(suite, &vec![7; key], &vec![8; iv]).unwrap();
                let mut records = Vec::new();
                for fragment in finished.chunks(size) {
                    records.extend(send.seal(22, fragment).unwrap());
                }
                assert_eq!(
                    read_legacy_finished(&mut records.as_slice(), &mut receive, false).unwrap(),
                    finished
                );
            }
            for (kind, message) in [
                (23, finished.clone()),
                (22, vec![20, 0, 0, 13]),
                (22, vec![20; 17]),
                (22, Vec::new()),
            ] {
                let mut send = LegacyKeys::new(suite, &vec![7; key], &vec![8; iv]).unwrap();
                let mut receive = LegacyKeys::new(suite, &vec![7; key], &vec![8; iv]).unwrap();
                let records = send.seal(kind, &message).unwrap();
                assert!(
                    read_legacy_finished(&mut records.as_slice(), &mut receive, false).is_err()
                );
            }
            // A warning before the Finished is ignored; an alert in its
            // place is reported by name, or as the refusal of the empty
            // certificate when one was asked for.
            let key_bytes = crate::crypto::random_bytes::<32>().unwrap();
            let iv_bytes = crate::crypto::random_bytes::<12>().unwrap();
            let keys = || LegacyKeys::new(suite, &key_bytes[..key], &iv_bytes[..iv]).unwrap();
            for (alert, requested, expected) in [
                ([1, 112], false, None),
                (
                    [2, 80],
                    false,
                    Some("TLS alert from server: internal_error"),
                ),
                ([2, 40], true, Some(CERTIFICATE_REQUIRED)),
                (
                    [2, 40],
                    false,
                    Some("TLS alert from server: handshake_failure"),
                ),
            ] {
                let (mut send, mut receive) = (keys(), keys());
                let mut records = send.seal(21, &alert).unwrap();
                records.extend(send.seal(22, &finished).unwrap());
                let result = read_legacy_finished(&mut records.as_slice(), &mut receive, requested);
                assert_eq!(result.err().as_deref(), expected);
            }
        }
    }

    #[test]
    fn tls12_key_exchange_accepts_cross_hash_ecdsa_without_relaxing_tls13() {
        fn bytes(hex: &str) -> Vec<u8> {
            hex.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        }
        // OpenSSL signatures over the two randoms and X25519 parameters below.
        let cases = [
            (
                0x0503u16,
                PublicKey::EcdsaP256 {
                    point: bytes(
                        "042a6e80feb9b5bfe64b050f1ac2a7ba56041e4edddd24176b36d3bff0db621b0fb6f372400bc998fec744ce97693487ed0188c7136fb6558059dc8bb0f178fcff",
                    ),
                },
                bytes(
                    "3045022052d54b30f2cf637e6c218887a4d894c4ae7442cb4b1426695bfef1d53e12ec460221008cf7ef62095d76bdafd9987dbcb6b253ad05a669dc0c5668601a6574ec8d039f",
                ),
            ),
            (
                0x0403u16,
                PublicKey::EcdsaP384 {
                    point: bytes(
                        "04bc500ebb9f4e9896ba27225945a7ed94861df67fe8b28c03dba95cdbf6f6294e03c29bd9599f3b721b3c4fd62725441450e1b5f1963b5958f8c3615de4b7b8deb86af3e470b3794053c83aebc0982cc8208482f4eeca5994560855dad5fc80db",
                    ),
                },
                bytes(
                    "30640230579db4bbd5906a78b572c31cdd2b6b7cb597e98a6624523b9d5bfdf685c50a6fd00fb4b72052000aec6bf6605987e42502302d38851705d5df3b90b5c8621af4e7176f833708f37bf3b51fcd56f7c40cbdca562c6309d8a51f53544e0291604f6065",
                ),
            ),
        ];
        let anchors = TrustAnchors::from_pem(test_fixture::ROOT_PEM).unwrap();
        let mut session = Legacy {
            hostname: "localhost",
            roots: &anchors,
            buffered: Vec::new(),
            transcript: Sha256::new(),
            client_random: [1; 32],
            server_random: [2; 32],
            secret: [0; 32],
            suite: ECDHE_ECDSA_AES_128_GCM,
            stapled: false,
            extended: true,
        };
        for (scheme, key, signature) in cases {
            let mut body = vec![3, 0, 29, 32];
            body.extend_from_slice(&[3; 32]);
            body.extend_from_slice(&scheme.to_be_bytes());
            body.extend_from_slice(&(signature.len() as u16).to_be_bytes());
            body.extend_from_slice(&signature);
            assert!(
                matches!(verify_key_exchange(&key, &session, &body).unwrap(), Share::X25519(peer) if peer == [3; 32])
            );
            session.suite = ECDHE_RSA_AES_128_GCM;
            assert!(verify_key_exchange(&key, &session, &body).is_err());
            session.suite = ECDHE_ECDSA_AES_128_GCM;
            body[4] ^= 1;
            assert!(verify_key_exchange(&key, &session, &body).is_err());
            let mut certificate_verify = scheme.to_be_bytes().to_vec();
            certificate_verify.extend_from_slice(&(signature.len() as u16).to_be_bytes());
            certificate_verify.extend_from_slice(&signature);
            assert!(
                verify_certificate_signature(&key, &certificate_verify, &session.transcript)
                    .unwrap_err()
                    .contains("Unsupported")
            );
        }
    }

    /// A synthetic TLS 1.2 server: RSA certificate, X25519, PSS-signed share.
    fn serve_legacy(mut stream: TcpStream, fault: Legacy12) -> Result<()> {
        let (_, client) = read_record(&mut stream)?;
        let client_random: [u8; 32] = client[6..38].try_into().map_err(|_| "Short hello")?;
        if fault == Legacy12::WarningAlerts {
            // unrecognized_name, as some servers warn about the SNI name.
            stream
                .write_all(&[21, 3, 3, 0, 2, 1, 112])
                .map_err(|e| e.to_string())?;
        }
        let mut server_random = [0x5a; 32];
        if fault == Legacy12::Downgrade {
            server_random[24..].copy_from_slice(b"DOWNGRD\x01");
        }
        let suite = if fault == Legacy12::ChaChaWithoutExtendedSecret {
            ECDHE_RSA_CHACHA20
        } else {
            ECDHE_RSA_AES_128_GCM
        };
        let extended = fault != Legacy12::ChaChaWithoutExtendedSecret;
        let mut hello = vec![3, 3];
        hello.extend_from_slice(&server_random);
        hello.push(0);
        hello.extend_from_slice(&suite.to_be_bytes());
        hello.push(0);
        let mut ext = Vec::new();
        if fault != Legacy12::NoRenegotiationInfo {
            extension(&mut ext, 0xff01, &[0])?;
        }
        if extended {
            extension(&mut ext, 23, &[])?;
        }
        if fault == Legacy12::Alpn {
            extension(&mut ext, 16, &alpn_list(HTTP_1_1)?)?;
        }
        hello.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        hello.extend_from_slice(&ext);
        let hello = handshake_message(2, &hello)?;
        let mut certificate = Vec::new();
        let length = (test_fixture::LEAF_DER.len() as u32).to_be_bytes();
        certificate
            .extend_from_slice(&((test_fixture::LEAF_DER.len() + 3) as u32).to_be_bytes()[1..]);
        certificate.extend_from_slice(&length[1..]);
        certificate.extend_from_slice(test_fixture::LEAF_DER);
        let certificate = handshake_message(11, &certificate)?;
        let secret = [0x24; 32];
        let mut parameters = vec![3, 0, 29, 32];
        parameters.extend_from_slice(&x25519_public_key(secret));
        let mut signed = client_random.to_vec();
        signed.extend_from_slice(&server_random);
        signed.extend_from_slice(&parameters);
        let mut signature = sign_pss_sha256_for_test(
            test_fixture::MODULUS,
            test_fixture::PRIVATE_EXPONENT,
            &signed,
        )?;
        if fault == Legacy12::KeyExchangeSignature {
            signature[0] ^= 1;
        }
        let mut exchange = parameters;
        exchange.extend_from_slice(&[8, 4]);
        exchange.extend_from_slice(&(signature.len() as u16).to_be_bytes());
        exchange.extend_from_slice(&signature);
        let exchange = handshake_message(12, &exchange)?;
        let requested = matches!(
            fault,
            Legacy12::RequestCertificate | Legacy12::RequireCertificate
        );
        // RSA and ECDSA signing, two signature schemes and one authority.
        let request = if requested {
            handshake_message(13, &[2, 1, 64, 0, 4, 8, 4, 4, 1, 0, 4, 0, 2, 0x30, 0])?
        } else {
            Vec::new()
        };
        let done = handshake_message(14, &[])?;
        let mut transcript = Sha256::new();
        transcript.update(&client);
        let mut flight = Vec::new();
        for message in [&hello, &certificate, &exchange, &request, &done] {
            transcript.update(message);
            flight.extend_from_slice(message);
        }
        // Coalesced and split messages, as servers send them.
        for fragment in flight.chunks(700) {
            let mut record = vec![22, 3, 3];
            record.extend_from_slice(&(fragment.len() as u16).to_be_bytes());
            record.extend_from_slice(fragment);
            stream.write_all(&record).map_err(|e| e.to_string())?;
        }
        let (header, mut key_exchange) = read_record(&mut stream)?;
        if requested {
            // An empty Certificate, then the key exchange, in one record.
            let empty = [11, 0, 0, 3, 0, 0, 0];
            if !key_exchange.starts_with(&empty) {
                return Err("Empty client Certificate expected".into());
            }
            transcript.update(&empty);
            key_exchange.drain(..empty.len());
        }
        if header[0] != 22 || key_exchange.len() != 37 || key_exchange[..5] != [16, 0, 0, 33, 32] {
            return Err("ClientKeyExchange expected".into());
        }
        transcript.update(&key_exchange);
        let peer: [u8; 32] = key_exchange[5..].try_into().map_err(|_| "Bad share")?;
        let shared = x25519(secret, peer)?;
        let master = if extended {
            prf(
                &shared,
                b"extended master secret",
                &transcript.clone().finalize(),
                48,
            )
        } else {
            prf(
                &shared,
                b"master secret",
                &[client_random, server_random].concat(),
                48,
            )
        };
        let (key, iv) = if extended { (16, 4) } else { (32, 12) };
        let block = prf(
            &master,
            b"key expansion",
            &[server_random, client_random].concat(),
            2 * (key + iv),
        );
        let mut receive = LegacyKeys::new(suite, &block[..key], &block[2 * key..2 * key + iv])?;
        let mut send = LegacyKeys::new(suite, &block[key..2 * key], &block[2 * key + iv..])?;
        let (header, change) = read_record(&mut stream)?;
        if header[0] != 20 || change != [1] {
            return Err("ChangeCipherSpec expected".into());
        }
        let expected = prf(
            &master,
            b"client finished",
            &transcript.clone().finalize(),
            12,
        );
        let (header, payload) = read_record(&mut stream)?;
        let (kind, finished) = receive.open(&header, &payload)?;
        if kind != 22 || finished[..4] != [20, 0, 0, 12] || finished[4..] != expected[..] {
            return Err("Client Finished authentication failed".into());
        }
        if fault == Legacy12::RequireCertificate {
            // A fatal handshake_failure in the clear, as a TLS 1.2 server
            // answers an empty Certificate it does not accept. Wait for the
            // client to leave, so that nothing resets the alert.
            stream
                .write_all(&[21, 3, 3, 0, 2, 2, 40])
                .map_err(|e| e.to_string())?;
            let mut rest = [0; 512];
            while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
            return Ok(());
        }
        if fault == Legacy12::AlertForFinished {
            // decrypt_error under the new keys, as a server that could not
            // check the client's Finished sends it.
            stream
                .write_all(&[20, 3, 3, 0, 1, 1])
                .map_err(|e| e.to_string())?;
            stream
                .write_all(&send.seal(21, &[2, 51])?)
                .map_err(|e| e.to_string())?;
            let mut rest = [0; 512];
            while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
            return Ok(());
        }
        transcript.update(&finished);
        let mut verify = prf(
            &master,
            b"server finished",
            &transcript.clone().finalize(),
            12,
        );
        if matches!(fault, Legacy12::Finished | Legacy12::FragmentedBadFinished) {
            verify[0] ^= 1;
        }
        stream
            .write_all(&[20, 3, 3, 0, 1, 1])
            .map_err(|e| e.to_string())?;
        let mut finished = handshake_message(20, &verify)?;
        if fault == Legacy12::OversizedFinished {
            finished[3] = 13;
            finished.push(0);
        }
        let size = if matches!(
            fault,
            Legacy12::FragmentedFinished | Legacy12::FragmentedBadFinished
        ) {
            3
        } else {
            finished.len()
        };
        for fragment in finished.chunks(size) {
            stream
                .write_all(&send.seal(22, fragment)?)
                .map_err(|e| e.to_string())?;
        }
        let (header, payload) = read_record(&mut stream)?;
        let (kind, request) = receive.open(&header, &payload)?;
        if kind != 23 || request != b"ping" {
            return Err("Application data expected".into());
        }
        // A HelloRequest is ignored: the client never renegotiates.
        stream
            .write_all(&send.seal(22, &[0, 0, 0, 0])?)
            .map_err(|e| e.to_string())?;
        if fault == Legacy12::WarningAlerts {
            stream
                .write_all(&send.seal(21, &[1, 100])?)
                .map_err(|e| e.to_string())?;
        }
        stream
            .write_all(&send.seal(23, b"pong")?)
            .map_err(|e| e.to_string())?;
        stream
            .write_all(&send.seal(21, &[1, 0])?)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn legacy_server(fault: Legacy12) -> (SocketAddr, JoinHandle<Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = thread::spawn(move || {
            let (stream, _) = listener.accept().map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .map_err(|e| e.to_string())?;
            serve_legacy(stream, fault)
        });
        (address, thread)
    }

    #[test]
    fn tls12_requires_server_hello_done_before_client_key_exchange() {
        struct Flight {
            input: io::Cursor<Vec<u8>>,
            output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        }
        impl Read for Flight {
            fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
                self.input.read(data)
            }
        }
        impl Write for Flight {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.output.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl crate::net::NetworkStream for Flight {
            fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
                Ok(())
            }
            fn set_write_timeout(&self, _: Option<Duration>) -> io::Result<()> {
                Ok(())
            }
        }
        let mut certificate = Vec::new();
        let length = (test_fixture::LEAF_DER.len() as u32).to_be_bytes();
        certificate
            .extend_from_slice(&((test_fixture::LEAF_DER.len() + 3) as u32).to_be_bytes()[1..]);
        certificate.extend_from_slice(&length[1..]);
        certificate.extend_from_slice(test_fixture::LEAF_DER);
        let certificate = handshake_message(11, &certificate).unwrap();
        let mut parameters = vec![3, 0, 29, 32];
        parameters.extend_from_slice(&x25519_public_key([0x24; 32]));
        let signed = [&[1; 32][..], &[2; 32][..], &parameters].concat();
        let signature = sign_pss_sha256_for_test(
            test_fixture::MODULUS,
            test_fixture::PRIVATE_EXPONENT,
            &signed,
        )
        .unwrap();
        parameters.extend_from_slice(&[8, 4]);
        parameters.extend_from_slice(&(signature.len() as u16).to_be_bytes());
        parameters.extend_from_slice(&signature);
        let exchange = handshake_message(12, &parameters).unwrap();
        let done = handshake_message(14, &[]).unwrap();
        let request = handshake_message(13, &[1, 1, 0, 2, 8, 4, 0, 0]).unwrap();
        let anchors = TrustAnchors::from_pem(test_fixture::ROOT_PEM).unwrap();
        for (buffered, expected) in [
            (
                [certificate.clone(), exchange.clone(), vec![14, 0, 2, 0]].concat(),
                "Incomplete TLS 1.2 handshake",
            ),
            (
                [
                    certificate.clone(),
                    request.clone(),
                    exchange.clone(),
                    done.clone(),
                ]
                .concat(),
                "Invalid TLS handshake order or type",
            ),
            (
                [
                    certificate.clone(),
                    exchange.clone(),
                    request.clone(),
                    request,
                    done.clone(),
                ]
                .concat(),
                "Invalid TLS handshake order or type",
            ),
            (
                [certificate.clone(), done.clone()].concat(),
                "Invalid TLS handshake order or type",
            ),
            (
                [exchange.clone(), certificate.clone(), done.clone()].concat(),
                "Invalid TLS handshake order or type",
            ),
            (
                [certificate, exchange, done, vec![0]].concat(),
                "TLS data after ServerHelloDone",
            ),
        ] {
            let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut stream = DeadlineStream::from_stream(
                Box::new(Flight {
                    // Fragment an incomplete handshake message over the entire
                    // record budget after a valid certificate and signed share.
                    input: io::Cursor::new([22, 3, 3, 0, 1, 0].repeat(256)),
                    output: output.clone(),
                }),
                Instant::now() + Duration::from_secs(10),
            );
            let session = Legacy {
                hostname: "localhost",
                roots: &anchors,
                buffered,
                transcript: Sha256::new(),
                client_random: [1; 32],
                server_random: [2; 32],
                secret: [3; 32],
                suite: ECDHE_RSA_AES_128_GCM,
                stapled: false,
                extended: true,
            };
            assert_eq!(
                legacy_handshake(&mut stream, session).err().as_deref(),
                Some(expected)
            );
            assert!(
                output.lock().unwrap().is_empty(),
                "must not send ClientKeyExchange"
            );
        }
    }

    #[test]
    fn tls12_authenticates_both_suites_and_carries_data() {
        for fault in [
            Legacy12::Aes,
            Legacy12::ChaChaWithoutExtendedSecret,
            Legacy12::FragmentedFinished,
        ] {
            let (address, server) = legacy_server(fault);
            let mut stream = connect_custom(address, "localhost", test_fixture::ROOT_PEM).unwrap();
            assert!(matches!(stream.send, Protection::Tls12(_)));
            stream.write_all(b"ping").unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            assert_eq!(response, b"pong");
            server.join().unwrap().unwrap();
        }
    }

    #[test]
    fn tls12_rejects_downgrades_missing_protection_and_forgeries() {
        for fault in [
            Legacy12::Downgrade,
            Legacy12::NoRenegotiationInfo,
            Legacy12::KeyExchangeSignature,
            Legacy12::Finished,
            Legacy12::FragmentedBadFinished,
            Legacy12::OversizedFinished,
        ] {
            let (address, server) = legacy_server(fault);
            assert!(connect_custom(address, "localhost", test_fixture::ROOT_PEM).is_err());
            let _ = server.join().unwrap();
        }
        let (address, server) = legacy_server(Legacy12::Aes);
        assert!(connect_custom(address, "other.test", test_fixture::ROOT_PEM).is_err());
        let _ = server.join().unwrap();
    }

    #[test]
    fn tls12_answers_a_certificate_request_with_an_empty_certificate() {
        let (address, server) = legacy_server(Legacy12::RequestCertificate);
        let mut stream = connect_custom(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        assert!(matches!(stream.send, Protection::Tls12(_)));
        stream.write_all(b"ping").unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"pong");
        server.join().unwrap().unwrap();
        // A request does not relax the server's authentication.
        let (address, server) = legacy_server(Legacy12::RequestCertificate);
        assert!(connect_custom(address, "other.test", test_fixture::ROOT_PEM).is_err());
        let _ = server.join().unwrap();
    }

    #[test]
    fn tls12_reports_a_server_that_requires_a_client_certificate() {
        let (address, server) = legacy_server(Legacy12::RequireCertificate);
        let started = Instant::now();
        assert_eq!(
            connect_custom(address, "localhost", test_fixture::ROOT_PEM)
                .err()
                .as_deref(),
            Some(CERTIFICATE_REQUIRED)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        server.join().unwrap().unwrap();
    }

    #[test]
    fn tls12_ignores_warnings_and_reports_an_alert_in_place_of_finished() {
        let (address, server) = legacy_server(Legacy12::WarningAlerts);
        let mut stream = connect_custom(address, "localhost", test_fixture::ROOT_PEM).unwrap();
        assert!(matches!(stream.send, Protection::Tls12(_)));
        assert_eq!(ping(&mut stream).unwrap(), b"pong");
        server.join().unwrap().unwrap();
        let (address, server) = legacy_server(Legacy12::AlertForFinished);
        assert_eq!(
            connect_custom(address, "localhost", test_fixture::ROOT_PEM)
                .err()
                .as_deref(),
            Some("TLS alert from server: decrypt_error")
        );
        server.join().unwrap().unwrap();
    }

    #[test]
    fn tls12_accepts_only_the_alpn_protocol_offered() {
        let (address, server) = legacy_server(Legacy12::Alpn);
        let roots = test_fixture::ROOT_PEM;
        let mut stream = connect_offering(address, "localhost", roots, Some(HTTP_1_1)).unwrap();
        assert_eq!(ping(&mut stream).unwrap(), b"pong");
        server.join().unwrap().unwrap();
        let (address, server) = legacy_server(Legacy12::Alpn);
        assert_eq!(
            connect_custom(address, "localhost", test_fixture::ROOT_PEM)
                .err()
                .as_deref(),
            Some("Invalid or unsupported TLS ServerHello extension")
        );
        let _ = server.join().unwrap();
    }

    #[test]
    fn rfc8448_derived_secret() {
        fn decode(text: &str) -> Vec<u8> {
            text.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
                .collect()
        }
        let early = hkdf_extract(&[0; 32], &[0; 32]);
        assert_eq!(
            early.to_vec(),
            decode("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a")
        );
        assert_eq!(
            derive_secret(&early, "derived", &sha256(&[]))
                .unwrap()
                .to_vec(),
            decode("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba")
        );
    }
}
