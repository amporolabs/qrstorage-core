use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt;
use std::ops::Deref;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::seq::SliceRandom;
use rand::Rng;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;

/// Standard URL-safe Base64 alphabet (`0..63`, no padding).
pub const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Unambiguous 32-character uppercase shelf-code alphabet (`HUMAN32`).
/// Zero lowercase, zero `0/O`, zero `1/I/L`.
pub const HUMAN32: &str = "23456789ABCDEFGHJKMNPQRSTUVWXYZ#";
pub const HUMAN32_BYTES: &[u8; 32] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ#";

/// Returns the `0..64` index of a URL-safe Base64 ASCII byte, or `None` if invalid.
#[inline]
pub const fn b64url_index(b: u8) -> Option<usize> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as usize),
        b'a'..=b'z' => Some((b - b'a' + 26) as usize),
        b'0'..=b'9' => Some((b - b'0' + 52) as usize),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Returns current UTC Unix epoch milliseconds.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 16-char Base64url ULID (`8`-char 48-bit ms timestamp + `8`-char 48-bit CSPRNG).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityId16(String);

impl EntityId16 {
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let s = value.into();
        if s.len() != 16 || !s.bytes().all(|b| b64url_index(b).is_some()) {
            return Err(CoreError::validation(format!(
                "Invalid EntityId16 '{}': must match ^[A-Za-z0-9_-]{{16}}$",
                s
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    pub fn timestamp_ms(&self) -> u64 {
        entity_id_timestamp_ms(self)
    }
}

impl AsRef<str> for EntityId16 {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for EntityId16 {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for EntityId16 {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for EntityId16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for EntityId16 {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for EntityId16 {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl Serialize for EntityId16 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for EntityId16 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// 6-char Base64url primary QR lookup key (`^[A-Za-z0-9_-]{6}$`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QrToken6(String);

impl QrToken6 {
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let s = value.into();
        if s.len() != 6 || !s.bytes().all(|b| b64url_index(b).is_some()) {
            return Err(CoreError::validation(format!(
                "Invalid QrToken6 '{}': must match ^[A-Za-z0-9_-]{{6}}$",
                s
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn short_label(&self) -> ShortLabel3 {
        qr_token_to_short_label(self)
    }
}

impl AsRef<str> for QrToken6 {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for QrToken6 {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for QrToken6 {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for QrToken6 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for QrToken6 {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for QrToken6 {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl Serialize for QrToken6 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for QrToken6 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// 3-char uppercase shelf code from `HUMAN32` (`^[2-9A-HJ-NP-Z#]{3}$`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShortLabel3(String);

impl ShortLabel3 {
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let s = value.into();
        if s.len() != 3 || !s.bytes().all(|b| HUMAN32_BYTES.contains(&b)) {
            return Err(CoreError::validation(format!(
                "Invalid ShortLabel3 '{}': must match ^[2-9A-HJ-NP-Z#]{{3}}$",
                s
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Formats the 3-character code with wide tracking spaces (e.g., `"V 3 Z"`).
    pub fn spaced(&self) -> String {
        let bytes = self.0.as_bytes();
        format!(
            "{} {} {}",
            bytes[0] as char, bytes[1] as char, bytes[2] as char
        )
    }
}

impl AsRef<str> for ShortLabel3 {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ShortLabel3 {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for ShortLabel3 {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for ShortLabel3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ShortLabel3 {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl From<String> for ShortLabel3 {
    /// Converts a string assumed valid; panics if invalid. Prefer `ShortLabel3::new` for untrusted input.
    fn from(value: String) -> Self {
        Self::new(value).expect("ShortLabel3::from called with invalid label")
    }
}

impl Serialize for ShortLabel3 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ShortLabel3 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// 22-char Base64url workspace invite token (`^[A-Za-z0-9_-]{22}$`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InviteToken(String);

impl InviteToken {
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let s = value.into();
        if s.len() != 22 || !s.bytes().all(|b| b64url_index(b).is_some()) {
            return Err(CoreError::validation(
                "Invalid InviteToken: must match ^[A-Za-z0-9_-]{22}$",
            ));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for InviteToken {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for InviteToken {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for InviteToken {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for InviteToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for InviteToken {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for InviteToken {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for InviteToken {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// User ID (`1..=128` non-control ASCII chars).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UserId(String);

impl UserId {
    pub fn new(value: impl Into<String>) -> Result<Self, CoreError> {
        let s = value.into();
        if s.is_empty()
            || s.len() > 128
            || !s.bytes().all(|b| b.is_ascii() && !b.is_ascii_control())
        {
            return Err(CoreError::validation(
                "Invalid UserId: must be 1..=128 printable ASCII chars",
            ));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for UserId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for UserId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for UserId {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for UserId {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for UserId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for UserId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// Mints a new `EntityId16` encoding the lower 48 bits of `now_ms` + 48 random bits.
pub fn mint_entity_id(now_ms: u64) -> EntityId16 {
    let mut rng = rand::thread_rng();
    let ts48 = now_ms & 0x0000_FFFF_FFFF_FFFF;
    let mut buf = [0u8; 16];
    for (i, slot) in buf[..8].iter_mut().enumerate() {
        let shift = 42 - (i * 6);
        let idx = ((ts48 >> shift) & 0x3F) as usize;
        *slot = B64URL_ALPHABET[idx];
    }
    for slot in &mut buf[8..] {
        let idx = rng.gen_range(0..64);
        *slot = B64URL_ALPHABET[idx];
    }
    // Safety: all bytes are valid ASCII from B64URL_ALPHABET.
    let s = String::from_utf8(buf.to_vec()).expect("valid ASCII Base64url");
    EntityId16(s)
}

/// Decodes the 48-bit millisecond timestamp prefix from an `EntityId16`.
pub fn entity_id_timestamp_ms(id: &EntityId16) -> u64 {
    let mut ts: u64 = 0;
    for &b in &id.as_bytes()[..8] {
        let idx = b64url_index(b).expect("validated EntityId16") as u64;
        ts = (ts << 6) | idx;
    }
    ts
}

/// Mints a new cryptographically random `QrToken6`.
pub fn mint_qr_token() -> QrToken6 {
    let mut rng = rand::thread_rng();
    let mut buf = [0u8; 6];
    for slot in &mut buf {
        *slot = B64URL_ALPHABET[rng.gen_range(0..64)];
    }
    let s = String::from_utf8(buf.to_vec()).expect("valid ASCII Base64url");
    QrToken6(s)
}

/// Mints a new cryptographically random `InviteToken`.
pub fn mint_invite_token() -> InviteToken {
    let mut rng = rand::thread_rng();
    let mut buf = [0u8; 22];
    for slot in &mut buf {
        *slot = B64URL_ALPHABET[rng.gen_range(0..64)];
    }
    let s = String::from_utf8(buf.to_vec()).expect("valid ASCII Base64url");
    InviteToken(s)
}

/// Pure 1-line shelf label derivation: `HUMAN32[b64url_index(c) % 32]` on `qr[0..3]`.
pub fn qr_token_to_short_label(qr: &QrToken6) -> ShortLabel3 {
    let mut out = [0u8; 3];
    for (i, &b) in qr.as_bytes()[..3].iter().enumerate() {
        let idx = b64url_index(b).expect("validated QrToken6");
        out[i] = HUMAN32_BYTES[idx % 32];
    }
    ShortLabel3(String::from_utf8(out.to_vec()).expect("valid ASCII HUMAN32"))
}

/// Mints `count` `QrToken6` values whose derived `ShortLabel3` values are staggered
/// without replacement (no duplicate `shortCode` within the same batch).
pub fn mint_staggered_qr_tokens(
    count: usize,
    existing_tokens: &HashSet<QrToken6>,
) -> Vec<(QrToken6, ShortLabel3)> {
    let mut rng = rand::thread_rng();
    // Build a shuffled pool of HUMAN32 indices when count <= 32768 (which is always true for <= 200).
    let mut used_short_codes = HashSet::with_capacity(count);
    let mut result = Vec::with_capacity(count);

    // Pre-shuffle indices for the 3 positions to avoid collisions even at high batch sizes.
    let mut combos: Vec<(usize, usize, usize)> = Vec::new();
    if count <= 200 {
        let mut a: Vec<usize> = (0..32).collect();
        let mut b: Vec<usize> = (0..32).collect();
        let mut c: Vec<usize> = (0..32).collect();
        a.shuffle(&mut rng);
        b.shuffle(&mut rng);
        c.shuffle(&mut rng);
        for i in 0..count {
            combos.push((a[i % 32], b[(i / 32 + i) % 32], c[(i / 1024 + i * 7) % 32]));
        }
    }

    for i in 0..count {
        loop {
            let token = if let Some(&(h0, h1, h2)) = combos.get(i) {
                let mut buf = [0u8; 6];
                buf[0] = B64URL_ALPHABET[h0 + if rng.gen_bool(0.5) { 32 } else { 0 }];
                buf[1] = B64URL_ALPHABET[h1 + if rng.gen_bool(0.5) { 32 } else { 0 }];
                buf[2] = B64URL_ALPHABET[h2 + if rng.gen_bool(0.5) { 32 } else { 0 }];
                for slot in &mut buf[3..] {
                    *slot = B64URL_ALPHABET[rng.gen_range(0..64)];
                }
                QrToken6(String::from_utf8(buf.to_vec()).expect("valid ASCII Base64url"))
            } else {
                mint_qr_token()
            };
            if existing_tokens.contains(&token) {
                continue;
            }
            let short = qr_token_to_short_label(&token);
            if count <= 32_768 && used_short_codes.contains(&short) {
                continue;
            }
            used_short_codes.insert(short.clone());
            result.push((token, short));
            break;
        }
    }
    result
}
