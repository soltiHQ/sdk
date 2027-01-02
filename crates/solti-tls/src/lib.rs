//! Shared, transport-independent TLS client configuration.
//!
//! Select platform verification or explicit private roots, optionally supply
//! a client certificate, then hand the finished configuration to your adapter.
//! Hostname verification stays enabled. No global crypto provider is installed.

use std::fmt;

use rustls::{
    ClientConfig, ConfigBuilder, RootCertStore, WantsVerifier,
    client::WantsClientCert,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use rustls_platform_verifier::BuilderVerifierExt;
use thiserror::Error;
use zeroize::Zeroizing;

/// Configuration errors omit key material, certificates and file paths.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The platform verifier or TLS provider is unavailable.
    #[error("cannot initialize TLS verifier")]
    Verifier,
    /// Malformed or empty private trust store.
    #[error("invalid TLS trust anchor")]
    Trust,
    /// An empty chain, malformed key or incompatible key and certificate.
    #[error("invalid TLS client identity")]
    Identity,
}

/// One client certificate chain and private key. The leaf goes first.
///
/// Owned key bytes are zeroized on drop. The caller retains responsibility
/// for any input buffers. Private keys must be unencrypted.
pub struct Identity {
    chain: Vec<CertificateDer<'static>>,
    key: Zeroizing<PrivateKeyDer<'static>>,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity").finish_non_exhaustive()
    }
}

impl Identity {
    /// Loads one DER certificate and a DER private key.
    ///
    /// # Errors
    /// Returns [`Error::Identity`] for an unrecognized key format. The TLS
    /// provider checks compatibility when [`ClientTls::build`] is called.
    pub fn from_der(certificate: &[u8], key: &[u8]) -> Result<Self, Error> {
        let key = PrivateKeyDer::try_from(key).map_err(|_| Error::Identity)?;
        Ok(Self {
            chain: vec![certificate.to_owned().into()],
            key: Zeroizing::new(key.clone_key()),
        })
    }

    /// Loads a PEM certificate chain and one PEM private key.
    ///
    /// # Errors
    /// Returns [`Error::Identity`] for missing or malformed inputs.
    pub fn from_pem(chain: &[u8], key: &[u8]) -> Result<Self, Error> {
        let chain = certificates(chain).map_err(|_| Error::Identity)?;
        let mut keys = PrivateKeyDer::pem_slice_iter(key);
        let key = Zeroizing::new(
            keys.next()
                .ok_or(Error::Identity)?
                .map_err(|_| Error::Identity)?,
        );
        if let Some(extra) = keys.next() {
            drop(extra.map(Zeroizing::new));
            return Err(Error::Identity);
        }
        Ok(Self { chain, key })
    }
}

fn certificates(bytes: &[u8]) -> Result<Vec<CertificateDer<'static>>, Error> {
    let certs = CertificateDer::pem_slice_iter(bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Trust)?;
    if certs.is_empty() {
        return Err(Error::Trust);
    }
    Ok(certs)
}

/// Client trust policy ready for an optional mutual TLS identity.
pub struct ClientTls {
    builder: ConfigBuilder<ClientConfig, WantsClientCert>,
    identity: Option<Identity>,
}

impl fmt::Debug for ClientTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientTls")
            .field("client_auth", &self.identity.is_some())
            .finish_non_exhaustive()
    }
}

fn builder() -> Result<ConfigBuilder<ClientConfig, WantsVerifier>, Error> {
    ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::Verifier)
}

impl ClientTls {
    /// Uses the platform verifier.
    ///
    /// # Errors
    /// Returns [`Error::Verifier`] when platform trust cannot be initialized.
    pub fn system() -> Result<Self, Error> {
        let builder = builder()?
            .with_platform_verifier()
            .map_err(|_| Error::Verifier)?;
        Ok(Self {
            builder,
            identity: None,
        })
    }

    /// Trusts a single DER anchor, excluding platform roots.
    ///
    /// # Errors
    /// Returns an error for an invalid certificate or unavailable provider.
    pub fn private_der(root: &[u8]) -> Result<Self, Error> {
        Self::private([CertificateDer::from(root)])
    }

    /// Trusts every certificate in the PEM bundle, excluding platform roots.
    ///
    /// # Errors
    /// Returns an error for an empty bundle, invalid anchor or unavailable provider.
    pub fn private_pem(bundle: &[u8]) -> Result<Self, Error> {
        Self::private(certificates(bundle)?)
    }

    fn private<'a>(
        certificates: impl IntoIterator<Item = CertificateDer<'a>>,
    ) -> Result<Self, Error> {
        let mut roots = RootCertStore::empty();
        for cert in certificates {
            roots.add(cert).map_err(|_| Error::Trust)?;
        }
        Ok(Self {
            builder: builder()?.with_root_certificates(roots),
            identity: None,
        })
    }

    /// Supplies a certificate when the server requests client authentication.
    #[must_use]
    pub fn identity(mut self, identity: Identity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Builds a reusable `rustls` configuration.
    ///
    /// # Errors
    /// Returns [`Error::Identity`] if the provider rejects the key or certificate.
    pub fn build(self) -> Result<ClientConfig, Error> {
        match self.identity {
            None => Ok(self.builder.with_no_client_auth()),
            Some(id) => self
                .builder
                .with_client_auth_cert(id.chain, id.key.clone_key())
                .map_err(|_| Error::Identity),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_inputs_fail_closed() {
        assert_eq!(ClientTls::private_der(b"bad").unwrap_err(), Error::Trust);
        assert_eq!(ClientTls::private_pem(b"empty").unwrap_err(), Error::Trust);
        assert_eq!(
            Identity::from_der(b"cert", b"key").unwrap_err(),
            Error::Identity
        );
        assert_eq!(
            Identity::from_pem(b"cert", b"key").unwrap_err(),
            Error::Identity
        );
    }

    #[test]
    fn pem_inputs_validate_chain_and_single_key() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = cert.cert.pem();
        let key = cert.signing_key.serialize_pem();
        let id = Identity::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
        assert_eq!(format!("{id:?}"), "Identity { .. }");
        let client = ClientTls::private_pem(pem.as_bytes())
            .unwrap()
            .identity(id)
            .build()
            .unwrap();
        assert!(client.client_auth_cert_resolver.has_certs());
        let duplicate = key.repeat(2);
        assert_eq!(
            Identity::from_pem(pem.as_bytes(), duplicate.as_bytes()).unwrap_err(),
            Error::Identity
        );
    }

    #[test]
    fn mismatched_identity_is_rejected() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let wrong = rcgen::KeyPair::generate().unwrap();
        let identity = Identity::from_der(cert.cert.der(), &wrong.serialize_der()).unwrap();
        assert_eq!(
            ClientTls::private_der(cert.cert.der())
                .unwrap()
                .identity(identity)
                .build()
                .unwrap_err(),
            Error::Identity
        );
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;
