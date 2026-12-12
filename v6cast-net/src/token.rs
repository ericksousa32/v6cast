//! Group token: the pre-shared secret every peer of a group knows.

use std::fmt;

use ring::{digest, hmac};
use subtle::ConstantTimeEq;
use v6cast_protocol::control::{MAX_TOKEN_LEN, PROOF_LEN};

use crate::error::{NetError, Result};

/// Shortest accepted group token, in bytes.
///
/// The token is the only secret between peers, and the server answers every
/// guess with a full QUIC/TLS handshake but no rate limit (there is no
/// per-address backoff: on IPv6 an attacker can rotate through a whole /64,
/// and friends often share one). The length is therefore what makes guessing
/// impractical: 16 random bytes (128 bits) cannot be brute-forced. Shorter,
/// human-chosen passphrases are refused; generate tokens rather than type them.
pub const MIN_TOKEN_LEN: usize = 16;

/// A group token of [`MIN_TOKEN_LEN`] to 255 bytes. `Debug` never prints the secret.
#[derive(Clone)]
pub struct GroupToken {
    /// Zero-padded copy, so comparisons always touch the same number of bytes.
    padded: [u8; MAX_TOKEN_LEN],
    len: u8,
}

impl GroupToken {
    pub fn new(token: impl AsRef<[u8]>) -> Result<Self> {
        let token = token.as_ref();
        if token.len() < MIN_TOKEN_LEN {
            return Err(NetError::InvalidConfig(
                "group token is shorter than 16 bytes",
            ));
        }
        if token.len() > MAX_TOKEN_LEN {
            return Err(NetError::InvalidConfig(
                "group token is longer than 255 bytes",
            ));
        }
        let mut padded = [0u8; MAX_TOKEN_LEN];
        padded[..token.len()].copy_from_slice(token);
        Ok(Self {
            padded,
            len: token.len() as u8,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.padded[..usize::from(self.len)]
    }

    /// Compares `candidate` with the token in constant time.
    ///
    /// The time taken depends neither on where the bytes differ nor on the
    /// secret's length: both sides are compared as fixed 255-byte buffers and the
    /// lengths are compared separately. Empty or oversized candidates never match.
    pub fn verify(&self, candidate: &[u8]) -> bool {
        let mut other = [0u8; MAX_TOKEN_LEN];
        let fits = candidate.len() <= MAX_TOKEN_LEN;
        let n = candidate.len().min(MAX_TOKEN_LEN);
        other[..n].copy_from_slice(&candidate[..n]);
        let candidate_len = u16::try_from(candidate.len()).unwrap_or(u16::MAX);
        let same_len = u16::from(self.len).ct_eq(&candidate_len);
        let same_bytes = self.padded.ct_eq(&other);
        fits && bool::from(same_len & same_bytes)
    }

    /// HMAC-SHA256 of `label` and `binding`, keyed by the token: a proof that
    /// the token is known which does not reveal it.
    ///
    /// The key is the token's SHA-256, not the token: HMAC pads a short key
    /// with zero bytes, so a token and the same token with trailing zero bytes
    /// would give the same proof. A key of fixed length keeps them apart, as
    /// [`GroupToken::verify`] does.
    pub(crate) fn proof(&self, label: &[u8], binding: &[u8]) -> [u8; PROOF_LEN] {
        let key = hmac::Key::new(
            hmac::HMAC_SHA256,
            digest::digest(&digest::SHA256, self.as_bytes()).as_ref(),
        );
        let mut ctx = hmac::Context::with_key(&key);
        ctx.update(label);
        ctx.update(binding);
        let mut out = [0u8; PROOF_LEN];
        out.copy_from_slice(ctx.sign().as_ref());
        out
    }

    /// Whether `candidate` is [`GroupToken::proof`] of `label` and
    /// `binding`, compared in constant time.
    pub(crate) fn verify_proof(
        &self,
        label: &[u8],
        binding: &[u8],
        candidate: &[u8; PROOF_LEN],
    ) -> bool {
        self.proof(label, binding).ct_eq(candidate).into()
    }
}

impl fmt::Debug for GroupToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupToken")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_only_the_exact_token() {
        let t = GroupToken::new("friends-only-group").unwrap();
        assert!(t.verify(b"friends-only-group"));
        for wrong in [
            &b""[..],
            b"friends-only-grou",
            b"friends-only-group!",
            b"Friends-only-group",
            b"friends-only-group\0",
        ] {
            assert!(!t.verify(wrong), "{wrong:?}");
        }
        assert!(!t.verify(&[b'x'; 300]));
    }

    #[test]
    fn trailing_zero_bytes_do_not_match_the_padding() {
        let t = GroupToken::new([1u8; MIN_TOKEN_LEN]).unwrap();
        let mut padded = vec![1u8; MIN_TOKEN_LEN];
        padded.push(0);
        assert!(!t.verify(&padded));
        padded.extend([0, 0]);
        assert!(!t.verify(&padded));
    }

    #[test]
    fn length_limits() {
        assert!(GroupToken::new("").is_err());
        assert!(GroupToken::new([7u8; MIN_TOKEN_LEN - 1]).is_err());
        assert!(GroupToken::new([7u8; MIN_TOKEN_LEN]).is_ok());
        assert!(GroupToken::new([7u8; MAX_TOKEN_LEN]).is_ok());
        assert!(GroupToken::new([7u8; MAX_TOKEN_LEN + 1]).is_err());
        let max = GroupToken::new([7u8; MAX_TOKEN_LEN]).unwrap();
        assert!(max.verify(&[7u8; MAX_TOKEN_LEN]));
    }

    #[test]
    fn a_proof_holds_only_for_its_token_label_and_binding() {
        let t = GroupToken::new("friends-only-group").unwrap();
        let other = GroupToken::new("friends-only-grouq").unwrap();
        let p = t.proof(b"client", &[7; 32]);
        assert!(t.verify_proof(b"client", &[7; 32], &p));
        assert!(!t.verify_proof(b"server", &[7; 32], &p));
        assert!(!t.verify_proof(b"client", &[8; 32], &p));
        assert!(!other.verify_proof(b"client", &[7; 32], &p));
        // Trailing zero bytes are part of the token (HMAC would pad them away).
        let padded = GroupToken::new(b"friends-only-group\0").unwrap();
        assert!(!padded.verify_proof(b"client", &[7; 32], &p));
        let long = GroupToken::new([b'k'; MAX_TOKEN_LEN]).unwrap();
        let shorter = GroupToken::new([b'k'; MAX_TOKEN_LEN - 1]).unwrap();
        assert_ne!(long.proof(b"x", b""), shorter.proof(b"x", b""));
        // The proof does not carry the token.
        assert!(!p
            .windows(4)
            .any(|w| b"friends-only-group".windows(4).any(|t| t == w)));
    }

    #[test]
    fn debug_hides_the_secret() {
        let t = GroupToken::new("hunter2-hunter2-hunter2").unwrap();
        let shown = format!("{t:?}");
        assert!(!shown.contains("hunter2"));
        assert!(shown.contains("len: 23"));
    }
}
