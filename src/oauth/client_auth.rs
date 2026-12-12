//! Client credentials from an `Authorization: Basic` header (RFC 6749 §2.3.1).

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// A client id and secret presented with HTTP Basic. Debug never shows the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

impl fmt::Debug for ClientCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentials")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .finish()
    }
}

/// An `Authorization: Basic` header that cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("malformed Basic credentials")]
pub struct MalformedBasic;

impl ClientCredentials {
    /// Reads an `Authorization` header value. `None` when it is not a `Basic`
    /// credential; `Some(Err(MalformedBasic))` when it is one but cannot be read.
    pub fn from_authorization(value: &str) -> Option<Result<Self, MalformedBasic>> {
        let (scheme, encoded) = value.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        Some(Self::decode(encoded.trim()).ok_or(MalformedBasic))
    }

    fn decode(encoded: &str) -> Option<Self> {
        let decoded = STANDARD.decode(encoded).ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        let (id, secret) = decoded.split_once(':')?;
        let client_id = form_decode(id)?;
        (!client_id.is_empty()).then_some(())?;
        Some(Self {
            client_id,
            client_secret: form_decode(secret)?,
        })
    }
}

/// `application/x-www-form-urlencoded` decoding of one value.
fn form_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = value.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic(raw: &str) -> String {
        format!("Basic {}", STANDARD.encode(raw))
    }

    #[test]
    fn reads_id_and_secret() {
        let credentials = ClientCredentials::from_authorization(&basic("abc:s3cret"))
            .unwrap()
            .unwrap();
        assert_eq!(credentials.client_id, "abc");
        assert_eq!(credentials.client_secret, "s3cret");
    }

    #[test]
    fn form_decodes_both_parts() {
        let credentials = ClientCredentials::from_authorization(&basic("a%3Ab:x+y%25"))
            .unwrap()
            .unwrap();
        assert_eq!(credentials.client_id, "a:b");
        assert_eq!(credentials.client_secret, "x y%");
    }

    #[test]
    fn other_schemes_are_not_basic() {
        assert!(ClientCredentials::from_authorization("Bearer abc").is_none());
        assert!(ClientCredentials::from_authorization("Basic").is_none());
    }

    #[test]
    fn unreadable_basic_is_an_error() {
        assert_eq!(
            ClientCredentials::from_authorization("Basic !!!"),
            Some(Err(MalformedBasic))
        );
        assert_eq!(
            ClientCredentials::from_authorization(&basic("no-colon")),
            Some(Err(MalformedBasic))
        );
        assert_eq!(
            ClientCredentials::from_authorization(&basic(":secret")),
            Some(Err(MalformedBasic))
        );
        assert_eq!(
            ClientCredentials::from_authorization(&basic("a:%zz")),
            Some(Err(MalformedBasic))
        );
    }

    #[test]
    fn debug_redacts_the_secret() {
        let credentials = ClientCredentials {
            client_id: "abc".to_owned(),
            client_secret: "hunter2".to_owned(),
        };
        assert!(!format!("{credentials:?}").contains("hunter2"));
    }
}
