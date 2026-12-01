//! A join: the signed token that names a person, verified locally against the configured keys,
//! never by calling its issuer ([SPT-4](../../../tickets/SPT-4.md); SPEC R-SPT-9).
//!
//! A compact JWS: `base64url(header).base64url(claims).base64url(signature)`, EdDSA over
//! Ed25519, the key chosen by `kid` from the configuration only.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::Value;
use thiserror::Error;

use crate::authority::Mode;

/// A join lives at most this long (SPEC R-SPT-9).
pub const MAX_LIFETIME_S: u64 = 15 * 60;
/// How far `iat` may be ahead of the server's clock.
pub const MAX_CLOCK_AHEAD_S: u64 = 60;
/// A join's first frame, and so the token, is at most this long.
pub const MAX_FRAME_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    pub sub: String,
    pub mode: Mode,
    pub exp: u64,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum JoinError {
    #[error("not a compact JWS")]
    Malformed,
    #[error("header refused: {0}")]
    Header(&'static str),
    #[error("unknown key id")]
    UnknownKey,
    #[error("bad signature")]
    BadSignature,
    #[error("claim refused: {0}")]
    Claim(&'static str),
    #[error("the server's clock is behind the configuration's issue time")]
    ClockBehind,
    #[error("this join was already used")]
    Replayed,
}

pub struct JoinVerifier {
    keys: BTreeMap<String, VerifyingKey>,
    mux: String,
    nonce: String,
    issued_at: u64,
    seen: Mutex<HashSet<String>>,
}

/// Decode a configured public key: 32 bytes, base64url.
pub fn decode_key(text: &str) -> Result<VerifyingKey, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .map_err(|e| format!("not base64url: {e}"))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "an Ed25519 public key is 32 bytes".to_string())?;
    VerifyingKey::from_bytes(&bytes).map_err(|e| format!("not an Ed25519 public key: {e}"))
}

impl JoinVerifier {
    pub fn new(
        keys: &BTreeMap<String, String>,
        mux: &str,
        nonce: &str,
        issued_at: u64,
    ) -> Result<Self, String> {
        let keys = keys
            .iter()
            .map(|(kid, text)| {
                decode_key(text)
                    .map(|k| (kid.clone(), k))
                    .map_err(|e| format!("join key {kid:?}: {e}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            keys,
            mux: mux.to_string(),
            nonce: nonce.to_string(),
            issued_at,
            seen: Mutex::new(HashSet::new()),
        })
    }

    /// Verify a token at Unix time `now`. A verified join's `jti` is spent.
    pub fn verify(&self, token: &str, now: u64) -> Result<Join, JoinError> {
        if now < self.issued_at {
            return Err(JoinError::ClockBehind);
        }
        if token.len() > MAX_FRAME_BYTES {
            return Err(JoinError::Malformed);
        }
        let mut parts = token.split('.');
        let (Some(h), Some(c), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(JoinError::Malformed);
        };
        let header: Value = decode_json(h)?;
        let header = header.as_object().ok_or(JoinError::Malformed)?;
        if header.get("alg").and_then(Value::as_str) != Some("EdDSA") {
            return Err(JoinError::Header("alg must be EdDSA"));
        }
        for forbidden in ["jwk", "jku", "x5u", "x5c", "crit"] {
            if header.contains_key(forbidden) {
                return Err(JoinError::Header(
                    "a key may come only from the configuration",
                ));
            }
        }
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .ok_or(JoinError::Header("no kid"))?;
        let key = self.keys.get(kid).ok_or(JoinError::UnknownKey)?;
        let sig = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| JoinError::Malformed)?;
        let sig = Signature::from_slice(&sig).map_err(|_| JoinError::BadSignature)?;
        let signed = &token[..h.len() + 1 + c.len()];
        key.verify(signed.as_bytes(), &sig)
            .map_err(|_| JoinError::BadSignature)?;

        let claims: Value = decode_json(c)?;
        let text = |name: &str| claims.get(name).and_then(Value::as_str);
        let number = |name: &str| claims.get(name).and_then(Value::as_u64);
        let sub = text("sub")
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or(JoinError::Claim("sub"))?;
        if text("mux") != Some(self.mux.as_str()) {
            return Err(JoinError::Claim("mux is not this server's"));
        }
        if text("aud") != Some(self.nonce.as_str()) {
            return Err(JoinError::Claim("aud is not this run's nonce"));
        }
        let mode = match text("mode") {
            Some("view") => Mode::View,
            Some("steer") => Mode::Steer,
            _ => return Err(JoinError::Claim("mode must be view or steer")),
        };
        let iat = number("iat").ok_or(JoinError::Claim("iat"))?;
        let exp = number("exp").ok_or(JoinError::Claim("exp"))?;
        if exp <= now {
            return Err(JoinError::Claim("expired"));
        }
        if exp.saturating_sub(iat) > MAX_LIFETIME_S || exp <= iat {
            return Err(JoinError::Claim("lifetime over 15 minutes"));
        }
        if iat > now + MAX_CLOCK_AHEAD_S {
            return Err(JoinError::Claim("iat in the future"));
        }
        if iat + MAX_LIFETIME_S < self.issued_at {
            return Err(JoinError::Claim("iat before this run"));
        }
        let jti = text("jti")
            .filter(|j| !j.is_empty() && j.len() <= 128)
            .ok_or(JoinError::Claim("jti"))?;
        let mut seen = self.seen.lock().expect("jti set");
        if !seen.insert(jti.to_string()) {
            return Err(JoinError::Replayed);
        }
        Ok(Join {
            sub: sub.to_string(),
            mode,
            exp,
        })
    }
}

fn decode_json(part: &str) -> Result<Value, JoinError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| JoinError::Malformed)?;
    serde_json::from_slice(&bytes).map_err(|_| JoinError::Malformed)
}

/// Sign a join, for tests and for embeddings written in Rust.
pub fn sign(key: &ed25519_dalek::SigningKey, kid: &str, claims: &Value) -> String {
    use ed25519_dalek::Signer;
    let header =
        URL_SAFE_NO_PAD.encode(serde_json::json!({"alg": "EdDSA", "kid": kid}).to_string());
    let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
    let signed = format!("{header}.{claims}");
    let sig = key.sign(signed.as_bytes());
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use serde_json::json;

    const NOW: u64 = 1_764_590_000;
    const ISSUED: u64 = 1_764_583_200;

    fn setup() -> (SigningKey, JoinVerifier) {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let mut keys = BTreeMap::new();
        keys.insert(
            "k1".to_string(),
            URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes()),
        );
        let verifier = JoinVerifier::new(&keys, "leg-1", &"ab".repeat(32), ISSUED).unwrap();
        (key, verifier)
    }

    fn claims(jti: &str) -> Value {
        json!({"sub":"alice","mux":"leg-1","aud":"ab".repeat(32),"mode":"steer","iat":NOW,"exp":NOW+600,"jti":jti})
    }

    #[test]
    fn a_valid_join_verifies_once() {
        let (key, v) = setup();
        let token = sign(&key, "k1", &claims("j1"));
        assert_eq!(
            v.verify(&token, NOW).unwrap(),
            Join {
                sub: "alice".into(),
                mode: Mode::Steer,
                exp: NOW + 600
            }
        );
        assert_eq!(v.verify(&token, NOW), Err(JoinError::Replayed));
    }

    #[test]
    fn every_claim_is_checked() {
        let (key, v) = setup();
        let with = |patch: Value, jti: &str| {
            let mut c = claims(jti);
            for (k, val) in patch.as_object().unwrap() {
                c[k] = val.clone();
            }
            v.verify(&sign(&key, "k1", &c), NOW)
        };
        assert_eq!(
            with(json!({"exp": NOW - 1}), "a"),
            Err(JoinError::Claim("expired"))
        );
        assert_eq!(
            with(json!({"mux": "other"}), "b"),
            Err(JoinError::Claim("mux is not this server's"))
        );
        assert_eq!(
            with(json!({"aud": "cd".repeat(32)}), "c"),
            Err(JoinError::Claim("aud is not this run's nonce"))
        );
        assert_eq!(
            with(json!({"mode": "admin"}), "d"),
            Err(JoinError::Claim("mode must be view or steer"))
        );
        assert_eq!(
            with(json!({"exp": NOW + 3600}), "e"),
            Err(JoinError::Claim("lifetime over 15 minutes"))
        );
        assert_eq!(
            with(json!({"iat": NOW + 300, "exp": NOW + 600}), "f"),
            Err(JoinError::Claim("iat in the future"))
        );
        assert_eq!(
            with(
                json!({"iat": ISSUED - 2000, "exp": ISSUED - 1500 + 600}),
                "g"
            ),
            Err(JoinError::Claim("expired"))
        );
        assert_eq!(with(json!({"sub": ""}), "h"), Err(JoinError::Claim("sub")));
    }

    #[test]
    fn signatures_keys_and_headers_are_checked() {
        let (key, v) = setup();
        let other = SigningKey::from_bytes(&[9u8; 32]);
        assert_eq!(
            v.verify(&sign(&other, "k1", &claims("x")), NOW),
            Err(JoinError::BadSignature)
        );
        assert_eq!(
            v.verify(&sign(&key, "k2", &claims("y")), NOW),
            Err(JoinError::UnknownKey)
        );
        // A header that brings its own key is refused, whatever it signs.
        let header = URL_SAFE_NO_PAD.encode(json!({"alg":"EdDSA","kid":"k1","jwk":{}}).to_string());
        let body = URL_SAFE_NO_PAD.encode(claims("z").to_string());
        assert_eq!(
            v.verify(&format!("{header}.{body}.AA"), NOW),
            Err(JoinError::Header(
                "a key may come only from the configuration"
            ))
        );
        let none = URL_SAFE_NO_PAD.encode(json!({"alg":"none","kid":"k1"}).to_string());
        assert_eq!(
            v.verify(&format!("{none}.{body}."), NOW),
            Err(JoinError::Header("alg must be EdDSA"))
        );
        assert_eq!(v.verify("not.a.jws.at.all", NOW), Err(JoinError::Malformed));
    }

    #[test]
    fn no_join_is_accepted_while_the_clock_is_behind() {
        let (key, v) = setup();
        assert_eq!(
            v.verify(&sign(&key, "k1", &claims("c")), ISSUED - 1),
            Err(JoinError::ClockBehind)
        );
    }
}
