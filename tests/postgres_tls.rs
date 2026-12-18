//! TLS to PostgreSQL: who is trusted, what each `sslmode` accepts, and the hook for a caller's
//! own verifier.
#![cfg(feature = "testing")]

mod support;

use std::sync::Arc;

use coqui_sql::tls::rustls::pki_types::pem::PemObject;
use coqui_sql::tls::{Roots, rustls};
use coqui_sql::{Database, Location};

/// The TLS server's location without its `sslrootcert` and `sslmode`, with `extra` added.
fn location(extra: &[(&str, &str)]) -> Location {
    let url = support::required(support::POSTGRES_TLS_URL);
    let (base, query) = url.split_once('?').unwrap_or((&url, ""));
    let mut pairs: Vec<String> = query
        .split('&')
        .filter(|pair| {
            !pair.is_empty() && !pair.starts_with("sslrootcert=") && !pair.starts_with("sslmode=")
        })
        .map(str::to_owned)
        .collect();
    pairs.extend(extra.iter().map(|(key, value)| format!("{key}={value}")));
    let text = if pairs.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", pairs.join("&"))
    };
    Location::parse(&text).unwrap()
}

/// The path of the CA the test server's certificate is signed by.
fn ca_path() -> String {
    let url = support::required(support::POSTGRES_TLS_URL);
    url.split_once("sslrootcert=")
        .expect("a sslrootcert")
        .1
        .split('&')
        .next()
        .unwrap()
        .to_owned()
}

fn refusal(location: Location) -> String {
    Database::builder(location).open().unwrap_err().to_string()
}

fn reads_one(database: &Database) {
    let row = database.read_one("SELECT 1", &[]).unwrap();
    assert_eq!(row[0].int(0).unwrap(), 1);
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn verify_full_with_the_servers_own_ca_connects() {
    let url = Location::parse(&support::required(support::POSTGRES_TLS_URL)).unwrap();
    reads_one(&Database::builder(url).open().unwrap());
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn the_platform_roots_do_not_trust_a_private_ca() {
    let message = refusal(location(&[]));
    assert!(message.contains("certificate"), "{message}");
    let message = refusal(location(&[("sslrootcert", "system")]));
    assert!(message.contains("certificate"), "{message}");
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn another_ca_is_not_the_one_the_location_trusts() {
    let directory = tempfile::tempdir().unwrap();
    let stranger = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let file = directory.path().join("stranger.pem");
    std::fs::write(&file, stranger.cert.pem()).unwrap();
    let message = refusal(location(&[("sslrootcert", &file.display().to_string())]));
    assert!(message.contains("certificate"), "{message}");
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn require_encrypts_and_accepts_any_certificate() {
    reads_one(
        &Database::builder(location(&[("sslmode", "require")]))
            .open()
            .unwrap(),
    );
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn disable_is_refused_by_a_server_that_takes_tls_only() {
    let message = refusal(location(&[("sslmode", "disable")]));
    assert!(message.contains("no encryption"), "{message}");
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn roots_from_a_file_behave_as_sslrootcert() {
    let database = Database::builder(location(&[]))
        .tls_roots(Roots::File(ca_path().into()))
        .open()
        .unwrap();
    reads_one(&database);
    let directory = tempfile::tempdir().unwrap();
    let stranger = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let file = directory.path().join("stranger.pem");
    std::fs::write(&file, stranger.cert.pem()).unwrap();
    let failure = Database::builder(location(&[]))
        .tls_roots(Roots::File(file))
        .open()
        .unwrap_err();
    assert!(failure.to_string().contains("certificate"), "{failure}");
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn roots_given_as_certificates_behave_as_a_file() {
    let pem = std::fs::read(ca_path()).unwrap();
    let certificates: Vec<_> = rustls::pki_types::CertificateDer::pem_slice_iter(&pem)
        .map(|certificate| certificate.unwrap())
        .collect();
    assert!(!certificates.is_empty());
    let database = Database::builder(location(&[]))
        .tls_roots(Roots::Certificates(certificates))
        .open()
        .unwrap();
    reads_one(&database);
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn the_locations_sslrootcert_wins_over_the_roots_the_builder_gives() {
    let directory = tempfile::tempdir().unwrap();
    let stranger = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let file = directory.path().join("stranger.pem");
    std::fs::write(&file, stranger.cert.pem()).unwrap();
    let database = Database::builder(location(&[("sslrootcert", &ca_path())]))
        .tls_roots(Roots::File(file))
        .open()
        .unwrap();
    reads_one(&database);
}

#[derive(Debug)]
struct RefuseEverything;

#[allow(deprecated, reason = "the ring provider is the one this crate uses")]
impl rustls::client::danger::ServerCertVerifier for RefuseEverything {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Err(rustls::Error::General(
            "refused by the test's verifier".to_owned(),
        ))
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _certificate: &rustls::pki_types::CertificateDer<'_>,
        _signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "refused by the test's verifier".to_owned(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _certificate: &rustls::pki_types::CertificateDer<'_>,
        _signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "refused by the test's verifier".to_owned(),
        ))
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated, reason = "the ring provider is the one this crate uses")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_TLS_URL"]
fn a_client_config_with_a_verifier_that_refuses_everything_is_refused() {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(RefuseEverything))
    .with_no_client_auth();
    // The location trusts the right CA, so only the caller's verifier can refuse.
    let failure = Database::builder(location(&[("sslrootcert", &ca_path())]))
        .tls_client_config(Arc::new(config))
        .open()
        .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("refused by the test's verifier"),
        "{failure}"
    );
}
