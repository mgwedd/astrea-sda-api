//! RFC 8705 certificate-bound access tokens (`cnf` claim).
//!
//! The API never sees the TLS handshake: a proxy that terminates mTLS reports the client
//! certificate's SHA-256 thumbprint in `X-Client-Cert-Fingerprint` (or `X-Client-Cert-Hash`).
//! Anyone can send that header, so it counts only when `MTLS_TRUSTED_CERT_HEADER` says such a
//! proxy is in front.

use crate::auth::settings::AuthSettings;
use axum::http::{request::Parts, HeaderMap};
use axum::Extension;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

const CERT_HEADERS: [&str; 2] = ["x-client-cert-fingerprint", "x-client-cert-hash"];

/// RFC 8705 OIDC Confirmation Claim (`cnf`) containing SHA-256 certificate thumbprint (`x5t#S256`).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, ToSchema)]
pub struct CnfClaim {
    /// SHA-256 base64url-encoded client certificate thumbprint
    #[serde(rename = "x5t#S256")]
    pub x5t_s256: String,
}

impl CnfClaim {
    pub fn new(x5t_s256: String) -> Self {
        Self { x5t_s256 }
    }
}

/// Request extension telling the `Claims` extractor whether to believe the certificate header.
/// A request without it is treated as "not trusted".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientCertPolicy {
    pub trust_header: bool,
}

/// The layer that installs `ClientCertPolicy`; it has to wrap every route that takes `Claims`.
pub fn client_cert_policy_layer(settings: &AuthSettings) -> Extension<ClientCertPolicy> {
    Extension(ClientCertPolicy {
        trust_header: settings.trust_client_cert_header,
    })
}

/// A SHA-256 certificate thumbprint, compared as bytes whatever text form it arrived in.
#[derive(Clone, Copy)]
pub(crate) struct Thumbprint([u8; 32]);

impl Thumbprint {
    /// Accepts base64url (RFC 8705) and hex, with or without colons.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let hex: String = text.chars().filter(|c| *c != ':').collect();
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut bytes = [0u8; 32];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
            }
            return Some(Self(bytes));
        }
        let bytes = URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()?;
        bytes.try_into().ok().map(Self)
    }

    pub(crate) fn to_cnf(self) -> CnfClaim {
        CnfClaim::new(URL_SAFE_NO_PAD.encode(self.0))
    }

    /// Compares every byte regardless of where the first difference is.
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.0
            .iter()
            .zip(other.0)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    }
}

/// The certificate header's value when it is trusted, non-empty and unambiguous. More than one
/// value means the caller added its own next to the proxy's, and neither can be believed.
fn certificate_header(headers: &HeaderMap, trust_header: bool) -> Option<&str> {
    if !trust_header {
        return None;
    }
    let mut values = CERT_HEADERS
        .iter()
        .flat_map(|name| headers.get_all(*name))
        .map(|v| v.to_str().unwrap_or("").trim());
    match (values.next(), values.next()) {
        (Some(value), None) if !value.is_empty() => Some(value),
        _ => None,
    }
}

/// Checks that the request comes with the expected certificate; the error is an audit reason.
pub(crate) fn check_certificate(
    headers: &HeaderMap,
    trust_header: bool,
    expected: &Thumbprint,
) -> Result<(), &'static str> {
    if !trust_header {
        return Err("certificate_header_not_trusted");
    }
    let value = certificate_header(headers, trust_header).ok_or("certificate_missing")?;
    match Thumbprint::parse(value) {
        Some(presented) if presented.matches(expected) => Ok(()),
        _ => Err("certificate_mismatch"),
    }
}

/// Enforces the `cnf` claim of a certificate-bound token; the error is an audit reason.
pub(crate) fn verify_mtls_cert_binding(parts: &Parts, cnf: &CnfClaim) -> Result<(), &'static str> {
    let policy = parts
        .extensions
        .get::<ClientCertPolicy>()
        .copied()
        .unwrap_or_default();
    let expected = Thumbprint::parse(&cnf.x5t_s256).ok_or("certificate_binding_malformed")?;
    check_certificate(&parts.headers, policy.trust_header, &expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const HEX: &str = "8f3c7e91a02b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn hex_colon_hex_and_base64url_are_the_same_thumbprint() {
        let plain = Thumbprint::parse(HEX).unwrap();
        let colons: Vec<String> = HEX
            .to_uppercase()
            .as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8(c.to_vec()).unwrap())
            .collect();
        assert!(plain.matches(&Thumbprint::parse(&colons.join(":")).unwrap()));
        assert!(plain.matches(&Thumbprint::parse(&plain.to_cnf().x5t_s256).unwrap()));
        assert!(Thumbprint::parse("").is_none());
        assert!(Thumbprint::parse(&HEX[..62]).is_none());
    }

    #[test]
    fn only_a_single_trusted_header_value_is_believed() {
        let expected = Thumbprint::parse(HEX).unwrap();
        let check = |h: &HeaderMap, trust| check_certificate(h, trust, &expected);

        let good = headers(&[(CERT_HEADERS[0], HEX)]);
        assert_eq!(check(&good, true), Ok(()));
        assert!(check(&good, false).is_err());
        assert!(check(&headers(&[(CERT_HEADERS[0], "")]), true).is_err());
        assert!(check(&headers(&[]), true).is_err());
        // A caller-supplied value alongside the proxy's, in either header.
        for extra in CERT_HEADERS {
            let two = headers(&[(CERT_HEADERS[1], HEX), (extra, HEX)]);
            assert_eq!(check(&two, true), Err("certificate_missing"));
        }
    }
}
