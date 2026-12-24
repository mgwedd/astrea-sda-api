//! Machine clients: the registry file and the RFC 7523 assertion checks.

use crate::auth::claims::UserRole;
use crate::auth::jwt::{rejection_reason, LEEWAY_SECS, TOKEN_AUDIENCE, TOKEN_ISSUER};
use crate::auth::keys::{parse_public_key, signing_keys};
use crate::auth::mtls::{check_certificate, CnfClaim, Thumbprint};
use crate::auth::ClientAssertionRequest;
use axum::http::HeaderMap;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

const ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const GRANT_TYPES: [&str; 2] = [
    "client_credentials",
    "urn:ietf:params:oauth:grant-type:jwt-bearer",
];
const MAX_ASSERTION_LIFETIME_SECS: u64 = 300;
const MAX_ASSERTION_BYTES: usize = 8 * 1024;
const MAX_ID_CHARS: usize = 128;
/// Unexpired assertion ids remembered per client. Beyond it the client is refused, because
/// forgetting an id early would let that assertion be replayed.
const MAX_REMEMBERED_ASSERTIONS: usize = 10_000;

/// One entry of the `M2M_CLIENTS_FILE` list. Unknown fields are errors: a misspelt
/// `certThumbprint` must not quietly register a client without certificate binding.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientEntry {
    client_id: String,
    public_key_pem: String,
    role: UserRole,
    cert_thumbprint: Option<String>,
}

struct Client {
    key: DecodingKey,
    role: UserRole,
    thumbprint: Option<Thumbprint>,
    used_assertions: ReplayCache,
}

/// Registered machine clients; empty unless `M2M_CLIENTS_FILE` is set.
#[derive(Default)]
pub struct ClientRegistry {
    clients: HashMap<String, Client>,
}

/// What a verified assertion entitles the client to.
pub(crate) struct Grant {
    pub(crate) client_id: String,
    pub(crate) role: UserRole,
    pub(crate) scope: String,
    pub(crate) cnf: Option<CnfClaim>,
}

/// Why an exchange was refused. `reason` goes to the audit log, not to the caller.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) kind: RefusalKind,
    pub(crate) client_id: String,
    pub(crate) reason: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RefusalKind {
    /// The request itself is wrong; the message is safe to return.
    BadRequest(&'static str),
    /// The client is not authenticated.
    Unauthorized,
    /// The replay cache is full.
    Overloaded,
}

#[derive(Deserialize)]
struct UnverifiedIssuer {
    iss: String,
}

#[derive(Deserialize)]
struct AssertionClaims {
    exp: u64,
    iat: u64,
    jti: String,
}

impl ClientRegistry {
    /// Reads the file named by `M2M_CLIENTS_FILE`; unset means no clients.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let Some(path) = lookup("M2M_CLIENTS_FILE").filter(|p| !p.trim().is_empty()) else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path.trim())
            .map_err(|e| format!("M2M_CLIENTS_FILE: cannot read {path:?}: {e}"))?;
        Self::from_json(&text).map_err(|e| format!("M2M_CLIENTS_FILE {path:?}: {e}"))
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let entries: Vec<ClientEntry> =
            serde_json::from_str(text).map_err(|e| format!("invalid client list: {e}"))?;
        let mut clients = HashMap::new();
        for entry in entries {
            let id = entry.client_id;
            let fail = |what: &str| Err(format!("client {id:?}: {what}"));

            if id.is_empty()
                || id.chars().count() > MAX_ID_CHARS
                || id.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return fail("clientId must be 1 to 128 characters without spaces");
            }
            if id == TOKEN_ISSUER {
                return fail("clientId is the name of the API itself");
            }
            let public = parse_public_key(&entry.public_key_pem)
                .map_err(|e| format!("client {id:?}: publicKeyPem: {e}"))?;
            // Otherwise anything the API signs would be a candidate assertion.
            if public == signing_keys().public {
                return fail("publicKeyPem is the API's own signing key");
            }
            let key = DecodingKey::from_rsa_pem(entry.public_key_pem.trim().as_bytes())
                .map_err(|_| format!("client {id:?}: publicKeyPem is not usable for RS256"))?;
            let thumbprint = match entry.cert_thumbprint.as_deref().map(Thumbprint::parse) {
                Some(None) => {
                    return fail("certThumbprint must be a SHA-256 in base64url or hex");
                }
                Some(parsed) => parsed,
                None => None,
            };
            let client = Client {
                key,
                role: entry.role,
                thumbprint,
                used_assertions: ReplayCache::new(MAX_REMEMBERED_ASSERTIONS),
            };
            if clients.insert(id.clone(), client).is_some() {
                return fail("registered twice");
            }
        }
        Ok(Self { clients })
    }

    pub fn len(&self) -> usize {
        self.clients.len()
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// True when at least one client can only authenticate with a client certificate.
    pub(crate) fn needs_certificates(&self) -> bool {
        self.clients.values().any(|c| c.thumbprint.is_some())
    }

    /// Verifies an assertion with the key registered for the client it names. The assertion id
    /// is spent last, so a request refused for any other reason does not use it up.
    pub(crate) fn authenticate(
        &self,
        request: &ClientAssertionRequest,
        headers: &HeaderMap,
        trust_cert_header: bool,
        now: u64,
    ) -> Result<Grant, Refusal> {
        let refuse = |kind, client_id: &str, reason| {
            Err(Refusal {
                kind,
                client_id: client_id.to_string(),
                reason,
            })
        };
        use RefusalKind::{BadRequest, Overloaded, Unauthorized};

        if self.is_empty() {
            return refuse(Unauthorized, "", "no_registered_clients");
        }
        if !GRANT_TYPES.contains(&request.grant_type.as_str()) {
            let message = "Unsupported grant_type. Expected 'client_credentials'";
            return refuse(BadRequest(message), "", "unsupported_grant_type");
        }
        if request.client_assertion_type != ASSERTION_TYPE {
            let message = "Unsupported client_assertion_type. Expected 'urn:ietf:params:oauth:client-assertion-type:jwt-bearer'";
            return refuse(BadRequest(message), "", "unsupported_assertion_type");
        }

        let Some(id) = claimed_client_id(&request.client_assertion) else {
            return refuse(Unauthorized, "", "malformed");
        };
        let Some(client) = self.clients.get(&id) else {
            return refuse(Unauthorized, &id, "unknown_client");
        };

        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = LEEWAY_SECS;
        validation.validate_nbf = true;
        validation.set_issuer(&[&id]);
        validation.sub = Some(id.clone());
        validation.set_audience(&[TOKEN_AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "iss", "sub", "aud"]);
        let claims =
            match decode::<AssertionClaims>(&request.client_assertion, &client.key, &validation) {
                Ok(data) => data.claims,
                Err(e) => return refuse(Unauthorized, &id, rejection_reason(&e)),
            };
        if claims.iat > now + LEEWAY_SECS {
            return refuse(Unauthorized, &id, "issued_in_the_future");
        }
        if claims.exp.saturating_sub(claims.iat) > MAX_ASSERTION_LIFETIME_SECS {
            return refuse(Unauthorized, &id, "lifetime_too_long");
        }
        if claims.jti.is_empty() || claims.jti.chars().count() > MAX_ID_CHARS {
            return refuse(Unauthorized, &id, "bad_jti");
        }

        if let Some(expected) = &client.thumbprint {
            if let Err(reason) = check_certificate(headers, trust_cert_header, expected) {
                return refuse(Unauthorized, &id, reason);
            }
        }

        let Some(scope) = narrowed_scope(client.role, request.scope.as_deref()) else {
            let message = "Requested scope is empty or exceeds what the client may use";
            return refuse(BadRequest(message), &id, "scope_not_allowed");
        };

        // Remembered for as long as `decode` above would still accept it.
        match client
            .used_assertions
            .spend(&claims.jti, claims.exp + LEEWAY_SECS, now)
        {
            Spend::Fresh => {}
            Spend::Replayed => return refuse(Unauthorized, &id, "replayed"),
            Spend::Full => return refuse(Overloaded, &id, "replay_cache_full"),
        }

        Ok(Grant {
            role: client.role,
            scope,
            cnf: client.thumbprint.map(Thumbprint::to_cnf),
            client_id: id,
        })
    }
}

/// The `iss` an assertion claims, read before verification only to find which key to verify with.
fn claimed_client_id(assertion: &str) -> Option<String> {
    if assertion.len() > MAX_ASSERTION_BYTES {
        return None;
    }
    let payload = assertion.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<UnverifiedIssuer>(&bytes)
        .ok()
        .map(|claims| claims.iss)
}

/// The role's scopes, or the requested subset; `None` if the request is empty or asks for more.
fn narrowed_scope(role: UserRole, requested: Option<&str>) -> Option<String> {
    let Some(requested) = requested else {
        return Some(role.scope().to_string());
    };
    let wanted: Vec<&str> = requested.split_whitespace().collect();
    let allowed = |scope: &&str| role.scope().split(' ').any(|s| s == *scope);
    (!wanted.is_empty() && wanted.iter().all(allowed)).then(|| wanted.join(" "))
}

#[derive(Debug, PartialEq, Eq)]
enum Spend {
    Fresh,
    Replayed,
    Full,
}

/// Assertion ids already used by one client, each kept until its assertion expires.
struct ReplayCache {
    seen: Mutex<HashMap<String, u64>>,
    capacity: usize,
}

impl ReplayCache {
    fn new(capacity: usize) -> Self {
        Self {
            seen: Mutex::new(HashMap::new()),
            capacity,
        }
    }

    fn spend(&self, jti: &str, valid_until: u64, now: u64) -> Spend {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.get(jti).is_some_and(|until| *until >= now) {
            return Spend::Replayed;
        }
        if seen.len() >= self.capacity {
            seen.retain(|_, until| *until >= now);
            if seen.len() >= self.capacity {
                return Spend::Full;
            }
        }
        seen.insert(jti.to_string(), valid_until);
        Spend::Fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_spent_until_it_expires_and_a_full_cache_refuses() {
        let cache = ReplayCache::new(2);
        assert_eq!(cache.spend("a", 100, 10), Spend::Fresh);
        assert_eq!(cache.spend("a", 100, 100), Spend::Replayed);
        assert_eq!(cache.spend("b", 200, 10), Spend::Fresh);
        assert_eq!(cache.spend("c", 200, 100), Spend::Full);
        assert_eq!(cache.spend("c", 200, 101), Spend::Fresh);
    }

    #[test]
    fn scope_can_only_be_narrowed() {
        let narrowed = |s| narrowed_scope(UserRole::Editor, s);
        assert_eq!(narrowed(None).unwrap(), "read:satellites write:satellites");
        assert_eq!(
            narrowed(Some("read:satellites")).unwrap(),
            "read:satellites"
        );
        assert_eq!(narrowed(Some("read:satellites admin:satellites")), None);
        assert_eq!(narrowed(Some(" ")), None);
    }

    #[test]
    fn registry_mistakes_are_startup_errors() {
        use rsa::pkcs8::{EncodePublicKey, LineEnding};
        let key = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
        let pem = key
            .to_public_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        let own = signing_keys()
            .public
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        let entry = |id: &str, pem: &str, role: &str| serde_json::json!({"clientId": id, "publicKeyPem": pem, "role": role});
        let load = |list: Vec<serde_json::Value>| {
            ClientRegistry::from_json(&serde_json::Value::from(list).to_string())
        };

        assert_eq!(load(vec![entry("a", &pem, "editor")]).unwrap().len(), 1);
        assert!(load(vec![entry("a", &pem, "editor"), entry("a", &pem, "viewer")]).is_err());
        assert!(load(vec![entry("a", &pem, "root")]).is_err());
        assert!(load(vec![entry("a", "not a key", "editor")]).is_err());
        assert!(load(vec![entry("a", &own, "editor")]).is_err());
        assert!(load(vec![entry("", &pem, "editor")]).is_err());
        assert!(load(vec![entry(TOKEN_ISSUER, &pem, "editor")]).is_err());
        let mut misspelt = entry("a", &pem, "editor");
        misspelt["certThumprint"] = "x".into();
        assert!(load(vec![misspelt]).is_err());
        let mut bad_thumbprint = entry("a", &pem, "editor");
        bad_thumbprint["certThumbprint"] = "x".into();
        assert!(load(vec![bad_thumbprint]).is_err());

        assert!(ClientRegistry::from_lookup(|_| None).unwrap().is_empty());
        assert!(ClientRegistry::from_lookup(|_| Some("/nonexistent/clients.json".into())).is_err());
    }
}
