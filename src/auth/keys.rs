//! RSA signing keys.
//!
//! Loaded, parsed and checked once per process. Production needs an explicit pair
//! (`RSA_PRIVATE_KEY`/`RSA_PUBLIC_KEY` as PEM text, or the `_FILE` variants); only development
//! falls back to local key files and then to an ephemeral pair.

use crate::config::Environment;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey};
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs8::{DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use std::path::Path;
use std::sync::OnceLock;

const LOCAL_PRIVATE: &str = ".keys/rsa_private.pem";
const LOCAL_PUBLIC: &str = ".keys/rsa_public.pem";
const MIN_RSA_BITS: usize = 2048;

pub(crate) struct SigningKeys {
    pub(crate) encoding: EncodingKey,
    pub(crate) decoding: DecodingKey,
    pub(crate) public: RsaPublicKey,
    private_pem: String,
}

static KEYS: OnceLock<SigningKeys> = OnceLock::new();

/// Loads the signing keys. The binary calls this at startup so that missing, unreadable or
/// mismatched keys stop it before it serves a request.
pub fn init(environment: Environment) -> Result<(), String> {
    if KEYS.get().is_none() {
        let keys = load(environment, |k| std::env::var(k).ok())?;
        // Losing a race here only means another caller stored keys from the same sources.
        let _ = KEYS.set(keys);
    }
    Ok(())
}

/// The process-wide keys, loading them on first use when `init` was not called (tests).
pub(crate) fn signing_keys() -> &'static SigningKeys {
    KEYS.get_or_init(|| {
        Environment::from_env()
            .and_then(|environment| load(environment, |k| std::env::var(k).ok()))
            .unwrap_or_else(|e| panic!("cannot load the JWT signing keys: {e}"))
    })
}

/// PEM of the private key that signs access tokens.
pub fn get_rsa_private_key_pem() -> String {
    signing_keys().private_pem.clone()
}

/// Parses an RSA public key PEM (SPKI or PKCS#1) and enforces the minimum key size.
pub(crate) fn parse_public_key(pem: &str) -> Result<RsaPublicKey, String> {
    let key = RsaPublicKey::from_public_key_pem(pem.trim())
        .or_else(|_| RsaPublicKey::from_pkcs1_pem(pem.trim()))
        .map_err(|_| "not an RSA public key in PEM form".to_string())?;
    if key.n().bits() < MIN_RSA_BITS {
        return Err(format!(
            "RSA key is {} bits; at least {MIN_RSA_BITS} are required",
            key.n().bits()
        ));
    }
    Ok(key)
}

fn load(
    environment: Environment,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<SigningKeys, String> {
    let set = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());

    // One half of the pair from `VAR` (PEM text) or `VAR_FILE` (path).
    let configured = |var: &str| -> Result<Option<String>, String> {
        let file_var = format!("{var}_FILE");
        match (set(var), set(&file_var)) {
            (Some(_), Some(_)) => Err(format!("{var} and {file_var} are both set; use one")),
            (Some(pem), None) => Ok(Some(pem)),
            (None, Some(path)) => read_key_file(&file_var, &path).map(Some),
            (None, None) => Ok(None),
        }
    };

    match (
        configured("RSA_PRIVATE_KEY")?,
        configured("RSA_PUBLIC_KEY")?,
    ) {
        (Some(private), Some(public)) => return build(private, &public),
        (Some(_), None) => return Err("the RSA private key is set but not the public key".into()),
        (None, Some(_)) => return Err("the RSA public key is set but not the private key".into()),
        (None, None) if environment.is_production() => {
            return Err(
                "no signing keys: set RSA_PRIVATE_KEY and RSA_PUBLIC_KEY (PEM text), or \
                        RSA_PRIVATE_KEY_FILE and RSA_PUBLIC_KEY_FILE"
                    .into(),
            )
        }
        (None, None) => {}
    }

    let (private_var, public_var) = (
        "LOCAL_DEV_RSA_PRIVATE_KEY_FILE",
        "LOCAL_DEV_RSA_PUBLIC_KEY_FILE",
    );
    match (set(private_var), set(public_var)) {
        (Some(private), Some(public)) => {
            return build(
                read_key_file(private_var, &private)?,
                &read_key_file(public_var, &public)?,
            )
        }
        (None, None) => {}
        _ => {
            return Err(format!(
                "set both {private_var} and {public_var}, or neither"
            ))
        }
    }

    if Path::new(LOCAL_PRIVATE).exists() || Path::new(LOCAL_PUBLIC).exists() {
        return build(
            read_key_file("local key", LOCAL_PRIVATE)?,
            &read_key_file("local key", LOCAL_PUBLIC)?,
        );
    }

    tracing::warn!("no signing keys configured: using an ephemeral pair (development only)");
    let (private, public) = generate_pair()?;
    build(private, &public)
}

fn read_key_file(source: &str, path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{source}: cannot read {path:?}: {e}"))
}

fn generate_pair() -> Result<(String, String), String> {
    let private = RsaPrivateKey::new(&mut rand::rngs::OsRng, MIN_RSA_BITS)
        .map_err(|e| format!("cannot generate an RSA key: {e}"))?;
    let public_pem = RsaPublicKey::from(&private)
        .to_public_key_pem(LineEnding::LF)
        .map_err(|e| format!("cannot encode the public key: {e}"))?;
    let private_pem = private
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| format!("cannot encode the private key: {e}"))?;
    Ok((private_pem.to_string(), public_pem))
}

/// Parses both halves and proves they belong together by signing and verifying a probe.
fn build(private_pem: String, public_pem: &str) -> Result<SigningKeys, String> {
    const PROBE: &[u8] = b"astrea-sda-api key pair check";

    let public = parse_public_key(public_pem).map_err(|e| format!("RSA public key: {e}"))?;
    let encoding = EncodingKey::from_rsa_pem(private_pem.trim().as_bytes())
        .map_err(|_| "RSA private key: not an unencrypted RSA private key in PEM form")?;
    let decoding = DecodingKey::from_rsa_pem(public_pem.trim().as_bytes())
        .map_err(|_| "RSA public key: not usable for RS256")?;

    let signature = jsonwebtoken::crypto::sign(PROBE, &encoding, Algorithm::RS256)
        .map_err(|_| "RSA private key: cannot sign with RS256")?;
    match jsonwebtoken::crypto::verify(&signature, PROBE, &decoding, Algorithm::RS256) {
        Ok(true) => Ok(SigningKeys {
            encoding,
            decoding,
            public,
            private_pem,
        }),
        _ => Err("the RSA private and public keys are not a matching pair".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn try_load(environment: Environment, pairs: &[(&str, &str)]) -> Result<SigningKeys, String> {
        load(environment, |k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn production_without_a_complete_matching_pair_is_an_error() {
        use Environment::Production;
        let (private, public) = generate_pair().unwrap();
        let (_, other_public) = generate_pair().unwrap();

        assert!(try_load(Production, &[]).is_err());
        assert!(try_load(Production, &[("RSA_PRIVATE_KEY", "  ")]).is_err());
        assert!(try_load(Production, &[("RSA_PRIVATE_KEY", &private)]).is_err());
        assert!(try_load(Production, &[("RSA_PUBLIC_KEY", &public)]).is_err());
        assert!(try_load(
            Production,
            &[
                ("RSA_PRIVATE_KEY_FILE", "/nonexistent/a.pem"),
                ("RSA_PUBLIC_KEY_FILE", "/nonexistent/b.pem")
            ]
        )
        .is_err());
        // Development-only sources are not consulted.
        let error = try_load(
            Production,
            &[
                ("LOCAL_DEV_RSA_PRIVATE_KEY_FILE", "/nonexistent/a.pem"),
                ("LOCAL_DEV_RSA_PUBLIC_KEY_FILE", "/nonexistent/b.pem"),
            ],
        )
        .err()
        .unwrap();
        assert!(error.starts_with("no signing keys"), "{error}");

        let error = try_load(
            Production,
            &[
                ("RSA_PRIVATE_KEY", &private),
                ("RSA_PUBLIC_KEY", &other_public),
            ],
        )
        .err()
        .unwrap();
        assert!(error.contains("matching pair"), "{error}");

        assert!(try_load(
            Production,
            &[("RSA_PRIVATE_KEY", &private), ("RSA_PUBLIC_KEY", &public)]
        )
        .is_ok());
    }

    #[test]
    fn a_configured_half_pair_is_an_error_in_development_too() {
        let (private, _) = generate_pair().unwrap();
        assert!(try_load(Environment::Development, &[("RSA_PRIVATE_KEY", &private)]).is_err());
        assert!(try_load(
            Environment::Development,
            &[("LOCAL_DEV_RSA_PRIVATE_KEY_FILE", "/nonexistent/a.pem")]
        )
        .is_err());
    }

    #[test]
    fn keys_below_2048_bits_are_rejected() {
        let small = RsaPrivateKey::new(&mut rand::rngs::OsRng, 1024).unwrap();
        let pem = RsaPublicKey::from(&small)
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        assert!(parse_public_key(&pem).unwrap_err().contains("1024 bits"));
    }
}
