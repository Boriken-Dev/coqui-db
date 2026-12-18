// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! TLS for a PostgreSQL connection, through rustls with the ring provider.

use alloc::sync::Arc;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::io;
use std::path::PathBuf;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};

use crate::error::{Error, Result};
use crate::location::TlsMode;

/// The certificates a `verify-full` connection trusts, when the location names no
/// `sslrootcert`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Roots {
    /// The platform's own roots: the default.
    #[default]
    Platform,
    /// The certificates of a PEM file, and no others.
    File(PathBuf),
    /// These certificates, and no others.
    Certificates(Vec<CertificateDer<'static>>),
}

/// The rustls client configuration a connection needs; `None` without TLS.
///
/// `location_root` is the location's `sslrootcert`, which wins over `roots`; a `client_config`
/// the caller brings is used as it is for any mode but `disable`.
#[allow(
    deprecated,
    reason = "rustls deprecates the ring provider for lacking post-quantum key exchange; ring is the provider this crate is specified to use"
)]
pub(crate) fn config(
    mode: TlsMode,
    location_root: Option<&str>,
    roots: &Roots,
    client_config: Option<&Arc<ClientConfig>>,
) -> Result<Option<Arc<ClientConfig>>> {
    if mode == TlsMode::Disable {
        return Ok(None);
    }
    if let Some(config) = client_config {
        return Ok(Some(config.clone()));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|reason| Error::unsupported(format!("TLS protocol versions: {reason}")))?;
    let config = match mode {
        TlsMode::Require => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Unverified(provider)))
            .with_no_client_auth(),
        _ => {
            let mut store = RootCertStore::empty();
            // As libpq: a root certificate file is the only trust, unless it says `system`.
            match (location_root, roots) {
                (Some("system"), _) | (None, Roots::Platform) => add_platform(&mut store),
                (Some(path), _) => add_file(&mut store, path)?,
                (None, Roots::File(path)) => add_file(&mut store, &path.display().to_string())?,
                (None, Roots::Certificates(certificates)) => {
                    for certificate in certificates {
                        store.add(certificate.clone()).map_err(|reason| {
                            Error::invalid_location(format!("a trusted certificate: {reason}"))
                        })?;
                    }
                }
            }
            if store.is_empty() {
                return Err(Error::invalid_location(
                    "sslmode verify-full has no trusted root certificate: set sslrootcert",
                ));
            }
            builder.with_root_certificates(store).with_no_client_auth()
        }
    };
    Ok(Some(Arc::new(config)))
}

fn add_platform(store: &mut RootCertStore) {
    store.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
}

fn add_file(store: &mut RootCertStore, path: &str) -> Result<()> {
    let unreadable = |reason: &dyn core::fmt::Display| {
        Error::invalid_location(format!("sslrootcert {path}: {reason}"))
    };
    for certificate in CertificateDer::pem_file_iter(path).map_err(|reason| unreadable(&reason))? {
        let certificate = certificate.map_err(|reason| unreadable(&reason))?;
        store
            .add(certificate)
            .map_err(|reason| unreadable(&reason))?;
    }
    Ok(())
}

/// `sslmode=require`: any certificate is accepted, while the handshake signatures are still
/// checked, so the connection is encrypted but the server is not authenticated.
#[derive(Debug)]
struct Unverified(Arc<CryptoProvider>);

impl ServerCertVerifier for Unverified {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> core::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> core::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> core::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Clone)]
pub(crate) struct RustlsConnect(pub(crate) Arc<ClientConfig>);

impl<S> MakeTlsConnect<S> for RustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = RustlsStream<S>;
    type TlsConnect = RustlsConnector;
    type Error = io::Error;

    fn make_tls_connect(&mut self, domain: &str) -> io::Result<RustlsConnector> {
        let name = ServerName::try_from(domain.to_owned()).map_err(|reason| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("PostgreSQL host {domain:?}: {reason}"),
            )
        })?;
        Ok(RustlsConnector {
            config: self.0.clone(),
            name,
        })
    }
}

pub(crate) struct RustlsConnector {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
}

impl<S> TlsConnect<S> for RustlsConnector
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = RustlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<RustlsStream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            tokio_rustls::TlsConnector::from(self.config)
                .connect(self.name, stream)
                .await
                .map(RustlsStream)
        })
    }
}

pub(crate) struct RustlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(context, buffer)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for RustlsStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(context, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(context)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for RustlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}
