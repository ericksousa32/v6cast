//! The invite: one line that holds the host's address, port and token, so a
//! viewer pastes a single thing.
//!
//! ```text
//! v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789-Jkmn
//! ```
//!
//! The token goes after `#`, percent-encoded where it has characters other
//! than letters, digits and `-._~`. The port may be left out (47600).

use std::fmt;
use std::net::{Ipv6Addr, SocketAddrV6};

use crate::token::{Secret, TokenError};

/// The port of `host` and `view` when none is given.
pub const DEFAULT_PORT: u16 = 47600;
const SCHEME: &str = "v6cast://";
/// How many dots stand for the hidden part of an invite, whatever its length.
const MASKED_LENGTH: usize = 40;

/// An invite to a host. `Debug` never shows the token.
#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    pub addr: SocketAddrV6,
    pub token: Secret,
}

/// Why a text is not an invite or an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteError {
    /// It does not start with `v6cast://`.
    NotAnInvite,
    /// The address is not an IPv6 address in brackets.
    BadAddress,
    /// The port is not a number from 1 to 65535.
    BadPort,
    /// Nothing after `#`.
    NoToken,
    /// The token has a broken `%` escape or is not UTF-8.
    BadEncoding,
    Token(TokenError),
}

impl Invite {
    pub fn new(addr: SocketAddrV6, token: Secret) -> Self {
        Self { addr, token }
    }

    /// The invite as one line, with the token.
    pub fn to_text(&self) -> String {
        format!("{}#{}", self.address_part(), encode(self.token.expose()))
    }

    /// The invite hidden but for its scheme, to show on screen: neither
    /// the address nor the token, nor their lengths, can be read from it.
    pub fn to_masked_text(&self) -> String {
        format!("{SCHEME}{}", "•".repeat(MASKED_LENGTH))
    }

    fn address_part(&self) -> String {
        format!("{SCHEME}[{}]:{}", self.addr.ip(), self.addr.port())
    }

    /// Reads an invite. Spaces around it, the scheme's letter case and a `/`
    /// before `#` do not matter.
    pub fn parse(text: &str) -> Result<Self, InviteError> {
        let text = text.trim();
        let rest = text
            .get(..SCHEME.len())
            .filter(|s| s.eq_ignore_ascii_case(SCHEME))
            .map(|_| &text[SCHEME.len()..])
            .ok_or(InviteError::NotAnInvite)?;
        let (host, token) = rest.split_once('#').ok_or(InviteError::NoToken)?;
        let host = host.strip_suffix('/').unwrap_or(host);
        if !host.starts_with('[') {
            return Err(InviteError::BadAddress);
        }
        let addr = parse_address(host)?;
        if token.is_empty() {
            return Err(InviteError::NoToken);
        }
        let token = Secret::new(decode(token)?).map_err(InviteError::Token)?;
        Ok(Self { addr, token })
    }
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invite")
            .field("addr", &self.addr)
            .field("token", &self.token)
            .finish()
    }
}

/// A host's address typed by hand: `[2001:db8::1]:47600`, `[2001:db8::1]`
/// or `2001:db8::1` (the last two on port 47600). A zone (`%eth0`) is not
/// taken: a host is reached on its global address.
pub fn parse_address(text: &str) -> Result<SocketAddrV6, InviteError> {
    let text = text.trim();
    let (ip, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (ip, after) = rest.split_once(']').ok_or(InviteError::BadAddress)?;
            let port = match after {
                "" => DEFAULT_PORT,
                p => p
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .filter(|&p| p != 0)
                    .ok_or(InviteError::BadPort)?,
            };
            (ip, port)
        }
        None => (text, DEFAULT_PORT),
    };
    let ip: Ipv6Addr = ip.parse().map_err(|_| InviteError::BadAddress)?;
    Ok(SocketAddrV6::new(ip, port, 0, 0))
}

fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(text: &str) -> Result<String, InviteError> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut it = text.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = [
                it.next().ok_or(InviteError::BadEncoding)?,
                it.next().ok_or(InviteError::BadEncoding)?,
            ];
            let hex = std::str::from_utf8(&hex).map_err(|_| InviteError::BadEncoding)?;
            bytes.push(u8::from_str_radix(hex, 16).map_err(|_| InviteError::BadEncoding)?);
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).map_err(|_| InviteError::BadEncoding)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddrV6 {
        text.parse().unwrap()
    }

    fn secret(text: &str) -> Secret {
        Secret::new(text).unwrap()
    }

    #[test]
    fn an_invite_round_trips() {
        let invite = Invite::new(
            addr("[2001:db8::1]:47600"),
            secret("Abcd-2345-Efgh-6789-Jkmn"),
        );
        let text = invite.to_text();
        assert_eq!(
            text,
            "v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789-Jkmn"
        );
        assert_eq!(Invite::parse(&text), Ok(invite));
    }

    #[test]
    fn a_typed_token_with_any_characters_round_trips() {
        let token = "correct horse #battery% staple ção";
        let invite = Invite::new(addr("[2001:db8::7]:5000"), secret(token));
        let text = invite.to_text();
        assert!(
            !text[text.find('#').unwrap() + 1..].contains([' ', '#']),
            "{text}"
        );
        assert_eq!(Invite::parse(&text).unwrap().token.expose(), token);
    }

    #[test]
    fn the_masked_invite_hides_the_address_and_the_token() {
        let short = Invite::new(
            addr("[2001:db8::1]:47600"),
            secret("Abcd-2345-Efgh-6789-Jkmn"),
        );
        let long = Invite::new(
            addr("[2001:db8:aaaa:bbbb:cccc:dddd:eeee:ffff]:5000"),
            secret(&"x".repeat(64)),
        );
        let masked = short.to_masked_text();
        assert_eq!(masked, format!("v6cast://{}", "•".repeat(40)));
        assert_eq!(long.to_masked_text(), masked);
        assert!(!format!("{short:?}").contains("Abcd"));
    }

    #[test]
    fn pasted_invites_are_forgiving() {
        for text in [
            "  v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789-Jkmn\n",
            "V6CAST://[2001:db8::1]:47600/#Abcd-2345-Efgh-6789-Jkmn",
        ] {
            let invite = Invite::parse(text).unwrap();
            assert_eq!(invite.addr, addr("[2001:db8::1]:47600"), "{text}");
        }
        let invite = Invite::parse("v6cast://[2001:db8::1]#Abcd-2345-Efgh-6789-Jkmn").unwrap();
        assert_eq!(invite.addr.port(), DEFAULT_PORT);
    }

    #[test]
    fn broken_invites_say_what_is_wrong() {
        use InviteError::*;
        let cases = [
            (
                "https://[2001:db8::1]:47600#Abcd-2345-Efgh-6789",
                NotAnInvite,
            ),
            ("[2001:db8::1]:47600", NotAnInvite),
            ("v6cast://[2001:db8::1]:47600", NoToken),
            ("v6cast://[2001:db8::1]:47600#", NoToken),
            ("v6cast://2001:db8::1#Abcd-2345-Efgh-6789", BadAddress),
            ("v6cast://[192.0.2.1]:47600#Abcd-2345-Efgh-6789", BadAddress),
            ("v6cast://[2001:db8::1]:0#Abcd-2345-Efgh-6789", BadPort),
            ("v6cast://[2001:db8::1]:99999#Abcd-2345-Efgh-6789", BadPort),
            (
                "v6cast://[2001:db8::1]:47600#short",
                Token(TokenError::TooShort),
            ),
            (
                "v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-678%",
                BadEncoding,
            ),
            (
                "v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789%FF",
                BadEncoding,
            ),
        ];
        for (text, err) in cases {
            assert_eq!(Invite::parse(text), Err(err), "{text}");
        }
    }

    #[test]
    fn addresses_typed_by_hand() {
        assert_eq!(
            parse_address("[2001:db8::1]:5000"),
            Ok(addr("[2001:db8::1]:5000"))
        );
        assert_eq!(
            parse_address(" [2001:db8::1] "),
            Ok(addr("[2001:db8::1]:47600"))
        );
        assert_eq!(
            parse_address("2001:db8::1"),
            Ok(addr("[2001:db8::1]:47600"))
        );
        assert_eq!(
            parse_address("[2001:db8::1]5000"),
            Err(InviteError::BadPort)
        );
        assert_eq!(parse_address("fe80::1%eth0"), Err(InviteError::BadAddress));
        assert_eq!(parse_address("example.com"), Err(InviteError::BadAddress));
    }
}
