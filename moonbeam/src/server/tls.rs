//! TLS config helper module.
use futures_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use std::fs::File;
use std::io::{BufReader, Error, ErrorKind, Result};
use std::path::Path;
use std::sync::Arc;

/// Resolve the cryptographic provider to use for TLS configs.
///
/// For backward compatibility, we install a process-default provider via
/// [`CryptoProvider::install_default`] if none has been installed by the application. This
/// preserves rustls' previous auto-install behavior for applications that don't call
/// `install_default` themselves.
pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
	if let Some(provider) = CryptoProvider::get_default() {
		return provider.clone();
	}

	// No application-installed provider: fall back to the built-in one and install it as the
	// process default, matching the old `builder()` auto-install behavior.
	let r = CryptoProvider::install_default(rustls::crypto::aws_lc_rs::default_provider());
	match r {
		Ok(()) => CryptoProvider::get_default()
			.cloned()
			.expect("CryptoProvider should return a default after successful install"),
		Err(c) => c,
	}
}

/// Configuration for TLS encryption.
///
/// Create one via [`TlsConfig::from_pem`] to load from files, or [`TlsConfig::from_raw`] to
/// construct programmatically.
#[derive(PartialEq, Eq)]
pub struct TlsConfig {
	certs: Vec<CertificateDer<'static>>,
	key: PrivateKeyDer<'static>,
}

impl TlsConfig {
	/// Load TLS configuration from PEM-encoded certificate chain and private key files.
	///
	/// `cert_path` should point to a PEM file containing the server certificate, optionally
	/// followed by any intermediate CA certificates.
	///
	/// `key_path` should point to a PEM file containing the private key (PKCS#8 or RSA).
	pub fn from_pem(cert_path: impl AsRef<Path>, key_path: impl AsRef<Path>) -> Result<Self> {
		let cert_file = File::open(cert_path)?;
		let mut cert_reader = BufReader::new(cert_file);
		let certs = rustls_pemfile::certs(&mut cert_reader).collect::<Result<Vec<_>>>()?;

		if certs.is_empty() {
			return Err(Error::new(
				ErrorKind::InvalidInput,
				"No certificates found in the file",
			));
		}

		let key_file = File::open(key_path)?;
		let mut key_reader = BufReader::new(key_file);
		let key = rustls_pemfile::private_key(&mut key_reader)?
			.ok_or_else(|| Error::new(ErrorKind::NotFound, "No private key found in the file"))?;

		Ok(TlsConfig { certs, key })
	}

	/// Construct a `TlsConfig` from raw DER-encoded certificate(s) and private key.
	///
	/// The first certificate in `certs` must be the server certificate; any subsequent entries are
	/// intermediate CA certificates.
	pub fn from_raw(certs: Vec<Vec<u8>>, key: Vec<u8>) -> Self {
		TlsConfig {
			certs: certs.into_iter().map(CertificateDer::from).collect(),
			key: PrivateKeyDer::Pkcs8(key.into()),
		}
	}

	/// Convert this configuration into an [`ServerConfig`] for use with
	/// [`futures_rustls::TlsAcceptor`].
	pub fn into_server_config(self) -> Result<ServerConfig> {
		let mut config = ServerConfig::builder_with_provider(crypto_provider())
			.with_safe_default_protocol_versions()
			.map_err(|e| Error::new(ErrorKind::InvalidInput, e))?
			.with_no_client_auth()
			.with_single_cert(self.certs, self.key)
			.map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;

		config.alpn_protocols = vec![b"http/1.1".to_vec()];

		Ok(config)
	}
}
