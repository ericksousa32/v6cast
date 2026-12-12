//! Proofs of the group token, bound to one TLS session.
//!
//! Neither side sends the token. Each proves that it knows it with an
//! HMAC-SHA256, keyed by the token's SHA-256, over a value that only the two
//! ends of this TLS session can derive (a TLS 1.3 exporter, RFC 8446 section
//! 7.5). The client proves first in [`Hello`](v6cast_protocol::Hello); the
//! server checks that proof before it answers, then proves itself in
//! [`HelloAck`](v6cast_protocol::HelloAck), which the client checks before it
//! trusts the session.
//!
//! What this protects:
//!
//! * A stranger who connects learns nothing: the server says nothing to a
//!   wrong proof but closes the connection.
//! * A server that does not know the token (an impostor at the host's
//!   address) cannot produce its proof, and the client refuses it.
//! * A man-in-the-middle has one TLS session with each side, so the exporters
//!   differ: the client's proof is worthless on the server, and the other way
//!   round.
//!
//! What it does not: an impostor server gets the client's proof, and can test
//! guesses of the token against it offline. The token must therefore not be
//! guessable. Generated tokens carry about 116 random bits, and
//! [`MIN_TOKEN_LEN`](crate::MIN_TOKEN_LEN) refuses short ones.

use quinn::Connection;
use v6cast_protocol::control::PROOF_LEN;

use crate::error::{NetError, Result};
use crate::token::GroupToken;

/// Exporter label (RFC 8446 section 7.5): the value is v6cast's own.
const EXPORTER_LABEL: &[u8] = b"EXPORTER-v6cast-group-token";

/// Which end of the connection a proof comes from. The two proofs differ,
/// so a server cannot echo the client's proof back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The connecting peer, in `Hello`.
    Client,
    /// The accepting peer, in `HelloAck`.
    Server,
}

impl Side {
    fn label(self) -> &'static [u8] {
        match self {
            Side::Client => b"v6cast client proof",
            Side::Server => b"v6cast server proof",
        }
    }
}

/// The value that both ends of `conn`'s TLS session derive, and nobody else.
fn binding(conn: &Connection) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, EXPORTER_LABEL, b"")
        .map_err(|_| NetError::Tls(rustls::Error::General("no TLS exporter".into())))?;
    Ok(out)
}

/// `side`'s proof of `token` on `conn`, for `Hello` or `HelloAck`.
pub fn proof(conn: &Connection, token: &GroupToken, side: Side) -> Result<[u8; PROOF_LEN]> {
    Ok(token.proof(side.label(), &binding(conn)?))
}

/// Whether `candidate` is `side`'s proof of `token` on `conn`. Constant time.
pub(crate) fn verify(
    conn: &Connection,
    token: &GroupToken,
    side: Side,
    candidate: &[u8; PROOF_LEN],
) -> Result<bool> {
    Ok(token.verify_proof(side.label(), &binding(conn)?, candidate))
}
