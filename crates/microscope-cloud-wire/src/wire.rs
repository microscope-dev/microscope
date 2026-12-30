use std::{collections::BTreeMap, fmt, net::IpAddr, str::FromStr};

use aws_lc_rs::{
    digest::{Context, SHA256, digest},
    signature::{
        ED25519, Ed25519KeyPair, KeyPair as _, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair,
        UnparsedPublicKey,
    },
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use serde::{Deserialize, Serialize};

pub const SIGNATURE_HEADER: &str = "microscope-signature";
pub const NEW_SIGNATURE_HEADER: &str = "microscope-new-signature";
/// How far, in seconds, the server takes an agent's time to be from its own.
pub const CLOCK_WINDOW_SECS: i64 = 120;
pub const FLUSH_HEADER: &str = "x-microscope-flush";
pub const ENROLL_PATH: &str = "/api/agent/v1/enroll";
pub const REFRESH_PATH: &str = "/api/agent/v1/refresh";
pub const REKEY_PATH: &str = "/api/agent/v1/rekey";
pub const GOODBYE_PATH: &str = "/api/agent/v1/goodbye";
pub const INGEST_PATH: &str = "/api/agent/v1/ingest";
pub const INGEST_SYMBOLS_PATH: &str = "/api/agent/v1/ingest/symbols";
pub const POLL_PATH: &str = "/api/agent/v1/poll";
pub const SYMBOL_BUILD_ID_HEADER: &str = "x-microscope-symbol-build-id";
pub const SYMBOL_PART_HEADER: &str = "x-microscope-symbol-part";
pub const SYMBOL_TOTAL_PARTS_HEADER: &str = "x-microscope-symbol-total-parts";
pub const SYMBOL_TOTAL_BYTES_HEADER: &str = "x-microscope-symbol-total-bytes";
pub const SYMBOL_SHA256_HEADER: &str = "x-microscope-symbol-sha256";
pub const SYMBOL_ENCODING_HEADER: &str = "x-microscope-symbol-encoding";
pub const SYMBOL_UPLOAD_ID_HEADER: &str = "x-microscope-symbol-upload-id";
pub const SYMBOL_PROJECT_HEADER: &str = "x-microscope-symbol-project";
pub const SYMBOL_PROJECT_ID_HEADER: &str = "x-microscope-symbol-project-id";
pub const SYMBOL_SERVICE_HEADER: &str = "x-microscope-symbol-service";

const CONTEXT: &[u8] = b"microscope agent request v1";
const ED25519_ML_DSA_65: &str = "ed25519+ml-dsa-65";
const ED25519_SEED_LEN: usize = 32;
const HYBRID_SEED_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyAlg {
    Ed25519MlDsa65,
    #[cfg(feature = "test-alg")]
    TestEd25519,
}

impl KeyAlg {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519MlDsa65 => ED25519_ML_DSA_65,
            #[cfg(feature = "test-alg")]
            Self::TestEd25519 => "test-ed25519",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            ED25519_ML_DSA_65 => Some(Self::Ed25519MlDsa65),
            #[cfg(feature = "test-alg")]
            "test-ed25519" => Some(Self::TestEd25519),
            _ => None,
        }
    }

    #[must_use]
    pub const fn public_key_len(self) -> usize {
        match self {
            Self::Ed25519MlDsa65 => 32 + 1952,
            #[cfg(feature = "test-alg")]
            Self::TestEd25519 => 32,
        }
    }

    #[must_use]
    pub const fn signature_len(self) -> usize {
        match self {
            Self::Ed25519MlDsa65 => 64 + 3309,
            #[cfg(feature = "test-alg")]
            Self::TestEd25519 => 64,
        }
    }
}

impl fmt::Display for KeyAlg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for KeyAlg {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for KeyAlg {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("unsupported key algorithm {text:?}")))
    }
}

pub const ENROLL_KEY_PREFIX: &str = "mse_";
const ENROLL_KEY_RANDOM_BYTES: usize = 30;
const ENROLL_KEY_CHECK_BYTES: usize = 5;
const ENROLL_KEY_BODY: usize = ENROLL_KEY_RANDOM_BYTES * 8 / 5;
const ENROLL_KEY_CHECK: usize = ENROLL_KEY_CHECK_BYTES * 8 / 5;
pub const ENROLL_KEY_LEN: usize = ENROLL_KEY_PREFIX.len() + ENROLL_KEY_BODY + ENROLL_KEY_CHECK;
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("signed message origin and path must not contain NUL bytes")]
pub struct SignedMessageError;

/// Builds the NUL-delimited, domain-separated signing payload binding algorithm,
/// protocol context, origin, HTTP method/path, and body so signatures cannot be
/// replayed across endpoints or servers.
pub fn signed_message(
    alg: KeyAlg,
    origin: &str,
    path: &str,
    body: &[u8],
) -> Result<Vec<u8>, SignedMessageError> {
    if origin.contains('\0') || path.contains('\0') {
        return Err(SignedMessageError);
    }

    let alg_name = alg.as_str();
    let mut message = Vec::with_capacity(
        alg_name.len() + CONTEXT.len() + origin.len() + path.len() + body.len() + 9,
    );
    message.extend_from_slice(alg_name.as_bytes());
    message.push(0);
    message.extend_from_slice(CONTEXT);
    message.push(0);
    message.extend_from_slice(origin.as_bytes());
    message.push(0);
    message.extend_from_slice(b"POST ");
    message.extend_from_slice(path.as_bytes());
    message.push(0);
    message.extend_from_slice(body);
    Ok(message)
}

pub struct KeyPair {
    seed: [u8; HYBRID_SEED_LEN],
    ed25519: Ed25519KeyPair,
    ml_dsa: PqdsaKeyPair,
}

impl KeyPair {
    pub fn generate() -> anyhow::Result<Self> {
        Self::generate_alg(KeyAlg::Ed25519MlDsa65)
    }

    pub fn generate_alg(alg: KeyAlg) -> anyhow::Result<Self> {
        match alg {
            KeyAlg::Ed25519MlDsa65 => {
                let mut seed = [0; HYBRID_SEED_LEN];
                getrandom::fill(&mut seed)?;
                Self::from_seed(seed).ok_or_else(|| {
                    anyhow::anyhow!("aws-lc-rs refused a random Ed25519+ML-DSA-65 seed")
                })
            }
            #[cfg(feature = "test-alg")]
            KeyAlg::TestEd25519 => {
                anyhow::bail!("KeyPair::generate_alg does not support test-ed25519")
            }
        }
    }

    #[must_use]
    pub fn from_seed(seed: [u8; HYBRID_SEED_LEN]) -> Option<Self> {
        let (ed_seed, ml_seed) = seed.split_at(ED25519_SEED_LEN);
        let ed25519 = Ed25519KeyPair::from_seed_unchecked(ed_seed).ok()?;
        let ml_dsa = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, ml_seed).ok()?;
        Some(Self {
            seed,
            ed25519,
            ml_dsa,
        })
    }

    #[must_use]
    pub const fn alg(&self) -> KeyAlg {
        KeyAlg::Ed25519MlDsa65
    }

    #[must_use]
    pub const fn seed(&self) -> &[u8; HYBRID_SEED_LEN] {
        &self.seed
    }

    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        let ed_pub = self.ed25519.public_key();
        let ml_pub = self.ml_dsa.public_key();
        let mut bytes = Vec::with_capacity(ed_pub.as_ref().len() + ml_pub.as_ref().len());
        bytes.extend_from_slice(ed_pub.as_ref());
        bytes.extend_from_slice(ml_pub.as_ref());
        PublicKey {
            alg: self.alg(),
            bytes,
        }
    }

    pub fn signature_header(
        &self,
        origin: &str,
        path: &str,
        body: &[u8],
    ) -> anyhow::Result<String> {
        let alg = self.alg();
        let message = signed_message(alg, origin, path, body)?;
        let ed_sig = self.ed25519.sign(&message);
        let mut ml_sig = vec![0_u8; ML_DSA_65_SIGNING.signature_len()];
        let ml_len = self
            .ml_dsa
            .sign(&message, &mut ml_sig)
            .map_err(|_| anyhow::anyhow!("ML-DSA-65 signing failed"))?;
        ml_sig.truncate(ml_len);
        let mut combined = Vec::with_capacity(ed_sig.as_ref().len() + ml_sig.len());
        combined.extend_from_slice(ed_sig.as_ref());
        combined.extend_from_slice(&ml_sig);
        Ok(format!(
            "{} {}",
            alg.as_str(),
            URL_SAFE_NO_PAD.encode(&combined)
        ))
    }

    #[must_use]
    pub fn encode(&self) -> String {
        format!(
            "{} {}\n",
            self.alg().as_str(),
            URL_SAFE_NO_PAD.encode(self.seed)
        )
    }

    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        let (alg, encoded) = text.trim_end_matches('\n').split_once(' ')?;
        if KeyAlg::parse(alg) != Some(KeyAlg::Ed25519MlDsa65) {
            return None;
        }
        let seed = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        Self::from_seed(seed.try_into().ok()?)
    }
}

impl fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "key pair {}", self.public_key().fingerprint())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey {
    alg: KeyAlg,
    bytes: Vec<u8>,
}

impl PublicKey {
    #[must_use]
    pub fn new(alg: KeyAlg, bytes: Vec<u8>) -> Option<Self> {
        (bytes.len() == alg.public_key_len()).then_some(Self { alg, bytes })
    }

    #[must_use]
    pub const fn alg(&self) -> KeyAlg {
        self.alg
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn verify(&self, message_for: impl Fn(KeyAlg) -> Vec<u8>, signature: &Signature) -> bool {
        if signature.alg != self.alg {
            return false;
        }
        let message = message_for(self.alg);
        match self.alg {
            KeyAlg::Ed25519MlDsa65 => {
                let (Some(ed_pub), Some(ml_pub)) = (self.bytes.get(..32), self.bytes.get(32..))
                else {
                    return false;
                };
                let (Some(ed_sig), Some(ml_sig)) =
                    (signature.bytes.get(..64), signature.bytes.get(64..))
                else {
                    return false;
                };
                UnparsedPublicKey::new(&ED25519, ed_pub)
                    .verify(&message, ed_sig)
                    .is_ok()
                    && UnparsedPublicKey::new(&ML_DSA_65, ml_pub)
                        .verify(&message, ml_sig)
                        .is_ok()
            }
            #[cfg(feature = "test-alg")]
            KeyAlg::TestEd25519 => UnparsedPublicKey::new(&ED25519, &self.bytes)
                .verify(&message, &signature.bytes)
                .is_ok(),
        }
    }

    #[must_use]
    pub fn fingerprint(&self) -> String {
        fingerprint(self.alg, &self.bytes)
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.alg, self.fingerprint())
    }
}

#[derive(Serialize, Deserialize)]
struct RawPublicKey {
    alg: String,
    key: String,
}

impl Serialize for PublicKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawPublicKey {
            alg: self.alg.as_str().to_owned(),
            key: URL_SAFE_NO_PAD.encode(&self.bytes),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let raw = RawPublicKey::deserialize(deserializer)?;
        let alg = KeyAlg::parse(&raw.alg)
            .ok_or_else(|| D::Error::custom(format!("unsupported key algorithm {:?}", raw.alg)))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(raw.key.as_bytes())
            .map_err(|_| D::Error::custom("the key is not unpadded base64url"))?;
        Self::new(alg, bytes).ok_or_else(|| D::Error::custom("the key has the wrong length"))
    }
}

#[must_use]
pub fn fingerprint(alg: KeyAlg, key: &[u8]) -> String {
    let mut context = Context::new(&SHA256);
    context.update(alg.as_str().as_bytes());
    context.update(&[0]);
    context.update(key);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(context.finish()))
}

#[derive(Clone, PartialEq, Eq)]
pub struct Signature {
    alg: KeyAlg,
    bytes: Vec<u8>,
}

impl Signature {
    #[must_use]
    pub fn new(alg: KeyAlg, bytes: Vec<u8>) -> Option<Self> {
        (bytes.len() == alg.signature_len()).then_some(Self { alg, bytes })
    }

    #[must_use]
    pub const fn alg(&self) -> KeyAlg {
        self.alg
    }

    #[must_use]
    pub fn parse_header(text: &str) -> Option<Self> {
        let (alg, encoded) = text.split_once(' ')?;
        let alg = KeyAlg::parse(alg)?;
        let bytes = URL_SAFE_NO_PAD.decode(encoded.as_bytes()).ok()?;
        Self::new(alg, bytes)
    }

    #[must_use]
    pub fn header_value(&self) -> String {
        format!("{} {}", self.alg, URL_SAFE_NO_PAD.encode(&self.bytes))
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} signature", self.alg)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct EnrollKey(String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EnrollKeyError {
    #[error("that is not an enrollment key; they start with mse_ and are 60 characters")]
    NotAKey,
    #[error("the enrollment key is mistyped")]
    Mistyped,
}

impl EnrollKey {
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut random = [0; ENROLL_KEY_RANDOM_BYTES];
        getrandom::fill(&mut random)?;
        Ok(Self::from_random(&random))
    }

    #[must_use]
    pub fn from_seed_bytes(random: &[u8; ENROLL_KEY_RANDOM_BYTES]) -> Self {
        Self::from_random(random)
    }

    #[must_use]
    pub fn from_random(random: &[u8; ENROLL_KEY_RANDOM_BYTES]) -> Self {
        let mut text = String::with_capacity(ENROLL_KEY_LEN);
        text.push_str(ENROLL_KEY_PREFIX);
        base32(random, &mut text);
        let check = checksum(&text);
        base32(&check, &mut text);
        debug_assert_eq!(text.len(), ENROLL_KEY_LEN);
        Self(text)
    }

    pub fn parse(text: &str) -> Result<Self, EnrollKeyError> {
        let rest = text
            .strip_prefix(ENROLL_KEY_PREFIX)
            .ok_or(EnrollKeyError::NotAKey)?;
        if text.len() != ENROLL_KEY_LEN || !rest.bytes().all(|byte| BASE32.contains(&byte)) {
            return Err(EnrollKeyError::NotAKey);
        }

        let (body, check) = text.split_at(ENROLL_KEY_PREFIX.len() + ENROLL_KEY_BODY);
        let mut expected = String::with_capacity(ENROLL_KEY_CHECK);
        base32(&checksum(body), &mut expected);
        if expected != check {
            return Err(EnrollKeyError::Mistyped);
        }
        Ok(Self(text.to_owned()))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        let sum = digest(&SHA256, self.0.as_bytes());
        sum.as_ref().try_into().unwrap_or([0; 32])
    }
}

impl fmt::Debug for EnrollKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("mse_[redacted]")
    }
}

fn checksum(text: &str) -> [u8; ENROLL_KEY_CHECK_BYTES] {
    let sum = digest(&SHA256, text.as_bytes());
    let mut check = [0; ENROLL_KEY_CHECK_BYTES];
    if let Some(prefix) = sum.as_ref().get(..ENROLL_KEY_CHECK_BYTES) {
        check.copy_from_slice(prefix);
    }
    check
}

fn base32(bytes: &[u8], out: &mut String) {
    debug_assert_eq!(bytes.len() % 5, 0);
    for group in bytes.as_chunks::<5>().0 {
        let bits = group
            .iter()
            .fold(0_u64, |bits, byte| bits << 8 | u64::from(*byte));
        for shift in (0..8).rev() {
            let index = usize::try_from(bits >> (shift * 5) & 31).unwrap_or_default();
            out.push(BASE32.get(index).map_or('?', |byte| char::from(*byte)));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct BootId([u8; 16]);

impl BootId {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl FromStr for BootId {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const ERROR: &str =
            "a boot id is a lowercase UUID such as 0c4f8e57-2b8a-4d3e-9f61-0d2c5a1b7e93";
        let bytes = text.as_bytes();
        if bytes.len() != 36 {
            return Err(ERROR);
        }

        let mut out = [0_u8; 16];
        let mut nibbles = 0_usize;
        for (index, byte) in bytes.iter().enumerate() {
            if matches!(index, 8 | 13 | 18 | 23) {
                if *byte != b'-' {
                    return Err(ERROR);
                }
                continue;
            }
            let value = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => return Err(ERROR),
            };
            if let Some(slot) = out.get_mut(nibbles / 2) {
                *slot |= value << if nibbles.is_multiple_of(2) { 4 } else { 0 };
            }
            nibbles += 1;
        }

        if nibbles != 32 {
            return Err(ERROR);
        }
        Ok(Self(out))
    }
}

impl fmt::Display for BootId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for BootId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for BootId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for BootId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InventoryHash(pub [u8; 32]);

impl InventoryHash {
    #[must_use]
    pub fn of(inventory_json: &[u8]) -> Self {
        let sum = digest(&SHA256, inventory_json);
        Self(sum.as_ref().try_into().unwrap_or([0; 32]))
    }
}

impl fmt::Debug for InventoryHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0.iter().take(6) {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for InventoryHash {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for InventoryHash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        URL_SAFE_NO_PAD
            .decode(text.as_bytes())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("an inventory hash is 32 bytes of base64url"))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Server {
    origin: String,
    loopback: bool,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ServerError {
    #[error("the server URL must start with https://")]
    Scheme,
    #[error("the server URL has no host")]
    NoHost,
    #[error("the server URL must be just a scheme and host, with no path, query, or fragment")]
    Path,
}

impl Server {
    pub fn parse(url: &str) -> Result<(Self, Option<String>), ServerError> {
        let (scheme, rest) = url.split_once("://").ok_or(ServerError::Scheme)?;
        let (authority, path) = rest
            .find(['/', '?', '#'])
            .map_or((rest, ""), |at| rest.split_at(at));
        if !path.is_empty() && path != "/" {
            return Err(ServerError::Path);
        }

        let (key, host) = match authority.rsplit_once('@') {
            Some((key, host)) => (Some(key.to_owned()), host),
            None => (None, authority),
        };
        if host.is_empty() || host.contains(char::is_whitespace) {
            return Err(ServerError::NoHost);
        }

        let name = host
            .strip_prefix('[')
            .and_then(|bracketed| bracketed.split_once(']'))
            .map_or_else(|| host.split(':').next().unwrap_or(host), |(name, _)| name);
        let loopback = name == "localhost"
            || name
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        match scheme {
            "https" => {}
            "http" if loopback => {}
            _ => return Err(ServerError::Scheme),
        }

        let origin = format!("{scheme}://{}", host.to_ascii_lowercase());
        Ok((Self { origin, loopback }, key))
    }

    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    #[must_use]
    pub const fn loopback(&self) -> bool {
        self.loopback
    }
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.origin)
    }
}

impl fmt::Display for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.origin)
    }
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        for nibble in [byte >> 4, byte & 15] {
            text.push(char::from(
                DIGITS.get(usize::from(nibble)).copied().unwrap_or(b'0'),
            ));
        }
    }
    text
}

#[must_use]
pub fn inventory_hash(inventory: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, inventory))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviousRun {
    Clean,
    AgentDied,
    HostDied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviousReason {
    Duplicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previous {
    pub agent_id: i64,
    pub reason: PreviousReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollRequest<I = Inventory> {
    pub public_key: PublicKey,
    pub time: i64,
    pub boot_id: BootId,
    pub inventory_hash: InventoryHash,
    pub inventory: I,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
    #[serde(default)]
    pub kind: AgentKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshRequest<I = Inventory> {
    pub agent_id: i64,
    pub time: i64,
    pub boot_id: BootId,
    pub inventory_hash: InventoryHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<I>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_run: Option<PreviousRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RekeyRequest {
    pub agent_id: i64,
    pub time: i64,
    pub new_key: PublicKey,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TokenResponse {
    pub agent_id: i64,
    pub token: String,
    pub expires_in: u32,
    pub refresh_after: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rekey: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct IngestResponse {
    pub last_chunk: u64,
    #[serde(default)]
    pub project_id: Option<i64>,
    #[serde(default)]
    pub missing_symbols: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct SymbolUploadResponse {
    #[serde(default)]
    pub upload_id: Option<i64>,
    pub status: String,
    #[serde(default)]
    pub next_part: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_time_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_remote_rules: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PollRequest {
    #[serde(default)]
    pub known_version: u64,
    #[serde(default)]
    pub last_flush_id: u64,
    #[serde(default)]
    pub empty_flush_id: u64,
    #[serde(default)]
    pub policy_version: u64,
    #[serde(default)]
    pub sanitizer_version: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<AgentLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_cpu_percent: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchDirective {
    pub interval_ms: u64,
    pub lease_ms: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushDirective {
    pub id: u64,
    pub deadline_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    #[default]
    Node,
    Cluster,
}

impl AgentKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Cluster => "cluster",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "node" => Some(Self::Node),
            "cluster" => Some(Self::Cluster),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingRuleDirective {
    pub id: i64,
    pub kind: String,
    pub pattern: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signals: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPolicyDirective {
    pub project: String,
    pub preset: String,
    pub time_unit: String,
}

pub use microscope_sanitize::{SanitizerPolicyDirective, SanitizerRuleDirective};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDirective {
    pub version: u64,
    pub sanitizer_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<RecordingRuleDirective>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_policies: Vec<ProjectPolicyDirective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sanitizer: Option<SanitizerPolicyDirective>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurstDirective {
    pub id: u64,
    pub duration_ms: u64,
    pub preset: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at_ns: Option<i64>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollResponse {
    pub version: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchDirective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flush: Option<FlushDirective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<PolicyDirective>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bursts: Vec<BurstDirective>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_projects: Vec<String>,
    #[serde(default)]
    pub poll_after_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    Signature,
    Clock,
    EnrollKey,
    Quota,
    Revoked,
    Reenroll,
    Inventory,
    Token,
    Throttled,
    Busy,
    Off,
    Internal,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorCode,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub hostname: String,
    pub agent_version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_algs: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<Cloud>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubernetes: Option<Kubernetes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cloud {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_ips: Vec<IpAddr>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_ips: Vec<IpAddr>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kubernetes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_ips: Vec<IpAddr>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Network {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interfaces: Vec<Interface>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<Primary>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interface {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Primary {
    pub address: IpAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
}

#[cfg(test)]
mod tests;
