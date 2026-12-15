use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use crate::{PublicKey, SIGNATURE_BYTES};

/// OpenSSL 3.5+ implements pure ML-DSA. Commands use the provider's context parameter
/// and authenticate the exact message bytes supplied in a regular file.
#[derive(Clone)]
pub struct OpenSsl(PathBuf);

impl OpenSsl {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self(binary.into())
    }

    fn command(&self, operation: &str) -> Command {
        let mut command = Command::new(&self.0);
        command.arg(operation).stdin(Stdio::null());
        command
    }

    pub fn generate(&self, path: &Path) -> Result<Signer> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let temporary = NamedTempFile::new_in(parent)?;
        run(self
            .command("genpkey")
            .args(["-algorithm", "ML-DSA-87", "-out"])
            .arg(temporary.path()))?;
        self.signer(temporary.path())?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(path)?;
        fs::File::open(parent)?.sync_all()?;
        self.signer(path)
    }

    pub fn signer(&self, path: &Path) -> Result<Signer> {
        let path = path.canonicalize()?;
        let meta = fs::metadata(&path)?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o077 == 0,
            "The ML-DSA private key must be a regular file with owner-only permissions"
        );
        let der = run(self
            .command("pkey")
            .args(["-pubout", "-outform", "DER", "-in"])
            .arg(&path))?;
        let public = der
            .strip_prefix(SPKI_PREFIX)
            .and_then(|key| key.try_into().ok())
            .context("The private key is not ML-DSA-87")?;
        Ok(Signer {
            provider: self.clone(),
            path,
            public,
        })
    }

    pub fn verify(
        &self,
        key: &PublicKey,
        context: &str,
        message: &[u8],
        signature: &[u8],
    ) -> Result<()> {
        ensure!(
            signature.len() == SIGNATURE_BYTES,
            "Invalid ML-DSA-87 signature length"
        );
        let mut spki = Vec::from(SPKI_PREFIX);
        spki.extend_from_slice(key);
        let public = write_temp(&spki)?;
        let message = write_temp(message)?;
        let signature = write_temp(signature)?;
        run(self
            .command("pkeyutl")
            .args(["-verify", "-rawin", "-pubin", "-keyform", "DER", "-inkey"])
            .arg(public.path())
            .arg("-in")
            .arg(message.path())
            .arg("-sigfile")
            .arg(signature.path())
            .arg("-pkeyopt")
            .arg(format!("context-string:{context}")))?;
        Ok(())
    }
}

// RFC 9881 SubjectPublicKeyInfo for id-ml-dsa-87 with absent parameters and a
// 2,592-byte octet-aligned BIT STRING. The fixed DER header excludes the raw public key.
const SPKI_PREFIX: &[u8] = &[
    0x30, 0x82, 0x0a, 0x32, 0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03,
    0x13, 0x03, 0x82, 0x0a, 0x21, 0x00,
];

#[derive(Clone)]
pub struct Signer {
    provider: OpenSsl,
    path: PathBuf,
    public: PublicKey,
}

impl Signer {
    pub fn public_key(&self) -> &PublicKey {
        &self.public
    }

    pub fn sign(&self, context: &str, message: &[u8]) -> Result<Vec<u8>> {
        let input = write_temp(message)?;
        let signature = run(self
            .provider
            .command("pkeyutl")
            .args(["-sign", "-rawin", "-inkey"])
            .arg(&self.path)
            .arg("-in")
            .arg(input.path())
            .arg("-passin")
            .arg("pass:")
            .arg("-pkeyopt")
            .arg(format!("context-string:{context}")))?;
        // Detect provider errors and replacement of the key file before returning a signature.
        self.provider
            .verify(&self.public, context, message, &signature)?;
        Ok(signature)
    }
}

fn write_temp(bytes: &[u8]) -> Result<NamedTempFile> {
    let mut file = NamedTempFile::new()?;
    file.write_all(bytes)?;
    Ok(file)
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let Output {
        status,
        stdout,
        stderr,
    } = command
        .output()
        .context("Could not run OpenSSL ML-DSA provider")?;
    ensure!(
        status.success(),
        "OpenSSL ML-DSA operation failed: {}",
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(stdout)
}
