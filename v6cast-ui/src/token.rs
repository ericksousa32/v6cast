//! The group token: a new random one for each session, or a fixed one the
//! user sets and keeps.

use std::fmt;

use v6cast_net::MIN_TOKEN_LEN;
use v6cast_protocol::control::MAX_TOKEN_LEN;

/// Characters of a generated token: letters and digits without the ones
/// that look alike (0 O, 1 l I), so a token read aloud or retyped survives.
const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
/// A generated token is this many groups of [`GROUP`] characters joined by
/// `-`: 20 characters from 57, about 116 bits.
const GROUPS: usize = 5;
const GROUP: usize = 4;

/// A token kept in memory. `Debug` and `Display` never show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// A token the user typed: checked for its length.
    pub fn new(text: impl Into<String>) -> Result<Self, TokenError> {
        let text = text.into();
        check(&text)?;
        Ok(Self(text))
    }

    /// A new random token, `Abcd-2345-...`.
    pub fn generate() -> Self {
        Self(generate_with(|buf| {
            getrandom::fill(buf).expect("the system's random source failed")
        }))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The token with every character hidden, keeping the dashes.
    pub fn masked(&self) -> String {
        self.0
            .chars()
            .map(|c| if c == '-' { '-' } else { '•' })
            .collect()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Why a token cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenError {
    /// Fewer than 16 bytes.
    TooShort,
    /// More than 255 bytes.
    TooLong,
}

/// Checks a token's length in bytes, as the network layer requires.
pub fn check(token: &str) -> Result<(), TokenError> {
    match token.len() {
        n if n < MIN_TOKEN_LEN => Err(TokenError::TooShort),
        n if n > MAX_TOKEN_LEN => Err(TokenError::TooLong),
        _ => Ok(()),
    }
}

/// A token from the random bytes `fill` gives, without modulo bias.
fn generate_with(mut fill: impl FnMut(&mut [u8])) -> String {
    let limit = 256 - 256 % ALPHABET.len();
    let mut out = String::with_capacity(GROUPS * (GROUP + 1));
    let mut buf = [0u8; 32];
    let mut used = buf.len();
    let mut chars = 0;
    while chars < GROUPS * GROUP {
        if used == buf.len() {
            fill(&mut buf);
            used = 0;
        }
        let b = buf[used] as usize;
        used += 1;
        if b >= limit {
            continue;
        }
        if chars > 0 && chars % GROUP == 0 {
            out.push('-');
        }
        out.push(ALPHABET[b % ALPHABET.len()] as char);
        chars += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_token_has_five_groups_of_four() {
        let t = Secret::generate();
        let groups: Vec<_> = t.expose().split('-').collect();
        assert_eq!(groups.len(), GROUPS);
        for g in groups {
            assert_eq!(g.len(), GROUP);
            assert!(g.bytes().all(|b| ALPHABET.contains(&b)), "{g}");
        }
        assert!(check(t.expose()).is_ok());
    }

    #[test]
    fn generated_tokens_differ() {
        assert_ne!(Secret::generate(), Secret::generate());
    }

    #[test]
    fn bytes_past_the_last_whole_alphabet_are_skipped() {
        // 228 = 4 * 57 is the first byte that would bias the choice.
        let mut calls = 0;
        let t = generate_with(|buf| {
            calls += 1;
            buf.fill(if calls == 1 { 228 } else { 0 });
        });
        assert_eq!(t, "2222-2222-2222-2222-2222");
        assert_eq!(calls, 2);
    }

    #[test]
    fn length_limits() {
        assert_eq!(check(&"a".repeat(15)), Err(TokenError::TooShort));
        assert_eq!(check(&"a".repeat(16)), Ok(()));
        assert_eq!(check(&"a".repeat(255)), Ok(()));
        assert_eq!(check(&"a".repeat(256)), Err(TokenError::TooLong));
        // Bytes, not characters: 8 two-byte letters are 16 bytes.
        assert_eq!(check(&"é".repeat(8)), Ok(()));
    }

    #[test]
    fn the_secret_never_shows_in_debug() {
        let t = Secret::new("a very secret token").unwrap();
        assert_eq!(format!("{t:?}"), "Secret(..)");
        assert_eq!(
            Secret::new("abcd-efgh-ijkl-mnop").unwrap().masked(),
            "••••-••••-••••-••••"
        );
    }
}
