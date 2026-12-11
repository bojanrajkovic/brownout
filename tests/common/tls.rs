//! Generates a throwaway CA and certificates, so that the repository doesn't store keys.

use std::fs;
use std::path::{Path, PathBuf};

use brownout::grpc::client::ClientTls;
use rcgen::{
    BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
    SignatureAlgorithm,
};

/// A CA that signs the certificates of one test.
pub struct Ca {
    issuer: Issuer<'static, KeyPair>,
    pem: String,
    /// The algorithm of the CA's key and of the key in every certificate that the CA signs.
    algorithm: &'static SignatureAlgorithm,
}

/// A certificate and its private key, both as PEM.
pub struct Signed {
    pub cert: String,
    pub key: String,
}

impl Ca {
    /// Returns a CA that uses ECDSA P-256 keys.
    pub fn new() -> Self {
        Self::with_algorithm(&PKCS_ECDSA_P256_SHA256)
    }

    /// Returns a CA that uses `algorithm` for its own key and for the key in every certificate that
    /// it signs.
    pub fn with_algorithm(algorithm: &'static SignatureAlgorithm) -> Self {
        let key = KeyPair::generate_for(algorithm).unwrap();
        let mut params = CertificateParams::new([]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let pem = params.self_signed(&key).unwrap().pem();

        Self {
            issuer: Issuer::new(params, key),
            pem,
            algorithm,
        }
    }

    /// Signs a certificate that has `dns_name` as its only DNS name.
    pub fn sign(&self, dns_name: &str) -> Signed {
        let key = KeyPair::generate_for(self.algorithm).unwrap();
        let params = CertificateParams::new([dns_name.to_owned()]).unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();

        Signed {
            cert: cert.pem(),
            key: key.serialize_pem(),
        }
    }

    /// Returns the certificate, key, and CA certificate that a client with the DNS name
    /// `dns_name` needs to connect.
    pub fn client(&self, dns_name: &str) -> ClientTls {
        let signed = self.sign(dns_name);

        ClientTls {
            cert: signed.cert.into_bytes(),
            key: signed.key.into_bytes(),
            ca: self.pem.clone().into_bytes(),
        }
    }

    /// Returns the CA's certificate as PEM.
    #[allow(dead_code, reason = "only some test binaries read the CA certificate")]
    pub fn pem(&self) -> &str {
        &self.pem
    }

    /// Writes the CA's certificate and a server certificate for `localhost` to `directory`.
    pub fn write_server_files(&self, directory: &Path) -> ServerFiles {
        let signed = self.sign("localhost");
        let files = ServerFiles {
            cert: directory.join("server.crt"),
            key: directory.join("server.key"),
            ca: directory.join("ca.crt"),
        };
        fs::write(&files.cert, signed.cert).unwrap();
        fs::write(&files.key, signed.key).unwrap();
        fs::write(&files.ca, &self.pem).unwrap();

        files
    }
}

/// The paths of the TLS files that the `[grpc]` table refers to.
pub struct ServerFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub ca: PathBuf,
}
