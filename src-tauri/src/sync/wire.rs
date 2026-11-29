//! What travels between the laptop and the phone: every request and reply after
//! pairing is sealed with AES-256-GCM under the pair's shared secret, so nobody else
//! on the Wi-Fi can read or forge it. Each sealed message carries the time it was
//! made, and stale ones are refused.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;

use crate::error::{AppError, AppResult};

pub const PORT: u16 = 47863;
/// How far apart the two clocks (plus the trip) may be.
const MAX_SKEW_MS: i64 = 15 * 60 * 1000;

pub type Key = [u8; 32];

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn random<const N: usize>() -> AppResult<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).map_err(|e| AppError::msg(format!("random: {e}")))?;
    Ok(b)
}

pub fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

pub fn unb64(s: &str) -> AppResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|_| AppError::msg("bad base64"))
}

pub fn key_from(b: &[u8]) -> AppResult<Key> {
    b.try_into().map_err(|_| AppError::msg("bad key length"))
}

/// nonce (12) ‖ ciphertext of (time ms, 8 bytes BE ‖ payload). `aad` binds it to one purpose.
pub fn seal(key: &Key, aad: &str, payload: &[u8]) -> AppResult<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| AppError::msg("bad key"))?;
    let nonce = random::<12>()?;
    let mut pt = Vec::with_capacity(8 + payload.len());
    pt.extend_from_slice(&now_ms().to_be_bytes());
    pt.extend_from_slice(payload);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: &pt, aad: aad.as_bytes() })
        .map_err(|_| AppError::msg("encrypt failed"))?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn open(key: &Key, aad: &str, data: &[u8]) -> AppResult<Vec<u8>> {
    if data.len() < 12 + 16 + 8 {
        return Err(AppError::msg("message too short"));
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| AppError::msg("bad key"))?;
    let pt = cipher
        .decrypt(Nonce::from_slice(&data[..12]), Payload { msg: &data[12..], aad: aad.as_bytes() })
        .map_err(|_| AppError::msg("This device isn't paired with the other one any more"))?;
    let ts = i64::from_be_bytes(pt[..8].try_into().unwrap());
    if (now_ms() - ts).abs() > MAX_SKEW_MS {
        return Err(AppError::msg("The laptop's and phone's clocks are too far apart"));
    }
    Ok(pt[8..].to_vec())
}

/// A payload made of a JSON header and raw bytes (a database copy, a file).
pub fn frame(header: &serde_json::Value, bytes: &[u8]) -> AppResult<Vec<u8>> {
    let h = serde_json::to_vec(header)?;
    let mut out = (h.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&h);
    out.extend_from_slice(bytes);
    Ok(out)
}

pub fn unframe(data: &[u8]) -> AppResult<(serde_json::Value, &[u8])> {
    if data.len() < 4 {
        return Err(AppError::msg("bad frame"));
    }
    let n = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
    if data.len() < 4 + n {
        return Err(AppError::msg("bad frame"));
    }
    Ok((serde_json::from_slice(&data[4..4 + n])?, &data[4 + n..]))
}

/// Key both sides derive from the pairing PIN (SPAKE2: someone watching the Wi-Fi
/// can't test PINs offline, and each wrong guess costs one of five tries).
pub mod pake {
    use spake2::{Ed25519Group, Identity, Password, Spake2};

    use crate::error::{AppError, AppResult};

    const PHONE: &[u8] = b"studymed-phone";
    const LAPTOP: &[u8] = b"studymed-laptop";

    pub struct Start(Spake2<Ed25519Group>);

    pub fn phone(pin: &str) -> (Start, Vec<u8>) {
        let (s, msg) = Spake2::<Ed25519Group>::start_a(&Password::new(pin.as_bytes()), &Identity::new(PHONE), &Identity::new(LAPTOP));
        (Start(s), msg)
    }

    pub fn laptop(pin: &str) -> (Start, Vec<u8>) {
        let (s, msg) = Spake2::<Ed25519Group>::start_b(&Password::new(pin.as_bytes()), &Identity::new(PHONE), &Identity::new(LAPTOP));
        (Start(s), msg)
    }

    impl Start {
        pub fn finish(self, other: &[u8]) -> AppResult<super::Key> {
            let k = self.0.finish(other).map_err(|_| AppError::msg("pairing failed"))?;
            super::key_from(&k)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_messages_open_only_with_the_same_key_and_purpose() {
        let k = random::<32>().unwrap();
        let sealed = seal(&k, "push", b"hello").unwrap();
        assert_eq!(open(&k, "push", &sealed).unwrap(), b"hello");
        assert!(open(&k, "snapshot", &sealed).is_err());
        let other = random::<32>().unwrap();
        assert!(open(&other, "push", &sealed).is_err());
    }

    #[test]
    fn same_pin_gives_same_key() {
        let (a, ma) = pake::phone("123456");
        let (b, mb) = pake::laptop("123456");
        assert_eq!(a.finish(&mb).unwrap(), b.finish(&ma).unwrap());
        let (a, ma) = pake::phone("123456");
        let (b, mb) = pake::laptop("654321");
        assert_ne!(a.finish(&mb).unwrap(), b.finish(&ma).unwrap());
    }
}
