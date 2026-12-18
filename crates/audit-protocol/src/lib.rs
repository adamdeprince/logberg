use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};
use ciborium::Value;
use tiny_keccak::{Hasher, Sha3};
use uuid::Uuid;

mod signing;
pub mod traffic;
pub use signing::{OpenSsl, Signer};

pub const PUBLIC_KEY_BYTES: usize = 2592;
pub const SIGNATURE_BYTES: usize = 4627;
// Algorithm IDs are scoped to their field in the v1 profile.
const VERSION: u64 = 1;
const SHA3_512: u64 = 1;
const ML_DSA_87: u64 = 1;

pub type Digest = [u8; 64];
pub type PublicKey = [u8; PUBLIC_KEY_BYTES];

pub const CHECKPOINT_CONTEXT: &str = "GR-MUNICIPAL-CHECKPOINT-v1";
pub const MANIFEST_CONTEXT: &str = "GR-MUNICIPAL-DOCUMENT-MANIFEST-v1";
pub const TRANSITION_CONTEXT: &str = "GR-MUNICIPAL-KEY-TRANSITION-v1";
pub const RECEIPT_CONTEXT: &str = "GR-MUNICIPAL-WITNESS-RECEIPT-v1";
pub const VERIFICATION_CONTEXT: &str = "GR-MUNICIPAL-VERIFICATION-RESPONSE-v1";
pub const PAYLOAD_CONTEXT: &str = "GR-MUNICIPAL-SITE-PAYLOAD-v1";

pub fn hash_reader(reader: &mut impl Read) -> Result<(u64, Digest)> {
    let mut writer = HashWriter::new(std::io::sink());
    std::io::copy(reader, &mut writer)?;
    let (_, result) = writer.finish();
    Ok((result.length, result.digest))
}

pub struct HashWriter<W> {
    output: W,
    hash: Sha3,
    length: u64,
}

impl<W> HashWriter<W> {
    pub fn new(output: W) -> Self {
        Self {
            output,
            hash: Sha3::v512(),
            length: 0,
        }
    }

    pub fn finish(self) -> (W, DocumentHash) {
        let mut digest = [0; 64];
        self.hash.finalize(&mut digest);
        (
            self.output,
            DocumentHash {
                length: self.length,
                digest,
            },
        )
    }
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let count = self.output.write(bytes)?;
        self.length = self
            .length
            .checked_add(count as u64)
            .ok_or_else(|| std::io::Error::other("Hashed byte length overflow"))?;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

fn hash_domain(domain: &[u8], canonical: &[u8]) -> Digest {
    let mut state = Sha3::v512();
    state.update(domain);
    state.update(&[0]);
    state.update(canonical);
    let mut digest = [0; 64];
    state.finalize(&mut digest);
    digest
}

pub fn event_digest(canonical: &[u8]) -> Digest {
    hash_domain(b"GR-MUNICIPAL-AUDIT-EVENT-v1", canonical)
}

pub fn key_fingerprint(key: &PublicKey) -> Result<Digest> {
    Ok(hash_domain(
        b"GR-MUNICIPAL-SIGNING-KEY-v1",
        &encode(vec![ML_DSA_87.into(), Value::Bytes(key.to_vec())])?,
    ))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Identity {
    pub municipality: Uuid,
    pub chain: Uuid,
    pub key: Digest,
}

impl Identity {
    fn encode(&self, structure: u64) -> Vec<Value> {
        vec![
            VERSION.into(),
            structure.into(),
            SHA3_512.into(),
            ML_DSA_87.into(),
            uuid(self.municipality),
            uuid(self.chain),
            bytes(&self.key),
        ]
    }

    fn decode(record: &mut Fields, structure: u64) -> Result<Self> {
        ensure!(record.number()? == VERSION, "Unsupported audit version");
        ensure!(
            record.number()? == structure,
            "Unexpected audit record type"
        );
        ensure!(
            record.number()? == SHA3_512,
            "Unsupported audit hash algorithm"
        );
        ensure!(
            record.number()? == ML_DSA_87,
            "Unsupported audit signature algorithm"
        );
        Ok(Self {
            municipality: record.uuid()?,
            chain: record.uuid()?,
            key: record.binary()?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
pub enum Resource {
    Settings = 1,
    Page = 2,
    Document = 3,
    Record = 4,
    OrdinanceItem = 5,
    VirtualHost = 6,
}

impl Resource {
    fn decode(value: u64) -> Result<Self> {
        Ok(match value {
            1 => Self::Settings,
            2 => Self::Page,
            3 => Self::Document,
            4 => Self::Record,
            5 => Self::OrdinanceItem,
            6 => Self::VirtualHost,
            _ => anyhow::bail!("Unknown public resource type"),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocumentHash {
    pub length: u64,
    pub digest: Digest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    Genesis,
    Publish {
        resource: Resource,
        target: Uuid,
        document: Option<DocumentHash>,
    },
    Remove {
        resource: Resource,
        target: Uuid,
    },
    DailyTraffic {
        day: u64,
        part: u64,
        last: bool,
        data: Vec<u8>,
    },
    EditorialMode {
        epoch: Uuid,
        enabled: bool,
    },
    EditorialBatch {
        batch: Uuid,
        part: u64,
        last: bool,
        data: Vec<u8>,
    },
}

impl Action {
    pub fn captures_site(&self) -> bool {
        matches!(
            self,
            Self::Genesis | Self::Publish { .. } | Self::Remove { .. }
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub identity: Identity,
    pub sequence: u64,
    pub previous: Digest,
    pub id: Uuid,
    pub utc_millis: u64,
    pub employee: Option<Uuid>,
    pub action: Action,
}

impl Event {
    pub fn canonical(&self) -> Result<Vec<u8>> {
        let mut record = self.identity.encode(1);
        record.extend([
            self.sequence.into(),
            bytes(&self.previous),
            uuid(self.id),
            self.utc_millis.into(),
            self.employee.map_or(Value::Null, uuid),
        ]);
        let null = Value::Null;
        record.extend(match &self.action {
            Action::Genesis => {
                ensure!(
                    self.sequence == 0 && self.previous == [0; 64] && self.employee.is_none(),
                    "Invalid genesis"
                );
                [0u64.into(), null.clone(), null.clone(), null]
            }
            Action::Publish {
                resource,
                target,
                document,
            } => {
                ensure!(self.sequence > 0, "Genesis is required");
                ensure!(
                    (*resource == Resource::Document) == document.is_some(),
                    "Document publications require a fingerprint"
                );
                [
                    1u64.into(),
                    (*resource as u64).into(),
                    uuid(*target),
                    document.as_ref().map_or(Value::Null, |document| {
                        Value::Array(vec![document.length.into(), bytes(&document.digest)])
                    }),
                ]
            }
            Action::Remove { resource, target } => {
                ensure!(self.sequence > 0, "Genesis is required");
                [2u64.into(), (*resource as u64).into(), uuid(*target), null]
            }
            Action::DailyTraffic {
                day,
                part,
                last,
                data,
            } => {
                ensure!(
                    self.sequence > 0 && self.employee.is_none() && !data.is_empty(),
                    "Invalid daily traffic"
                );
                [
                    5u64.into(),
                    (*day).into(),
                    (*part).into(),
                    Value::Array(vec![Value::Bool(*last), bytes(data)]),
                ]
            }
            Action::EditorialMode { epoch, enabled } => {
                ensure!(self.sequence > 0, "Genesis is required");
                [3u64.into(), null, uuid(*epoch), Value::Bool(*enabled)]
            }
            Action::EditorialBatch {
                batch,
                part,
                last,
                data,
            } => {
                ensure!(
                    self.sequence > 0 && !data.is_empty(),
                    "Invalid editorial batch"
                );
                [
                    4u64.into(),
                    null,
                    uuid(*batch),
                    Value::Array(vec![(*part).into(), Value::Bool(*last), bytes(data)]),
                ]
            }
        });
        encode(record)
    }

    pub fn parse(input: &[u8]) -> Result<Self> {
        let mut record = Fields::parse(input)?;
        let identity = Identity::decode(&mut record, 1)?;
        let sequence = record.number()?;
        let previous = record.binary()?;
        let id = record.uuid()?;
        let utc_millis = record.number()?;
        let employee = match record.value()? {
            Value::Null => None,
            value => Some(Uuid::from_bytes(binary(value)?)),
        };
        let action = match record.number()? {
            0 => {
                record.null()?;
                record.null()?;
                record.null()?;
                Action::Genesis
            }
            1 => {
                let resource = Resource::decode(record.number()?)?;
                let target = record.uuid()?;
                let document = match record.value()? {
                    Value::Null => None,
                    Value::Array(values) => {
                        let mut fields = Fields(values.into_iter());
                        let result = DocumentHash {
                            length: fields.number()?,
                            digest: fields.binary()?,
                        };
                        fields.finish()?;
                        Some(result)
                    }
                    _ => anyhow::bail!("Invalid document fingerprint"),
                };
                Action::Publish {
                    resource,
                    target,
                    document,
                }
            }
            2 => {
                let resource = Resource::decode(record.number()?)?;
                let target = record.uuid()?;
                record.null()?;
                Action::Remove { resource, target }
            }
            3 => {
                record.null()?;
                Action::EditorialMode {
                    epoch: record.uuid()?,
                    enabled: record
                        .value()?
                        .into_bool()
                        .ok()
                        .context("Expected an editorial mode")?,
                }
            }
            4 => {
                record.null()?;
                let batch = record.uuid()?;
                let mut fields = Fields(
                    record
                        .value()?
                        .into_array()
                        .ok()
                        .context("Expected an editorial batch")?
                        .into_iter(),
                );
                let part = fields.number()?;
                let last = fields
                    .value()?
                    .into_bool()
                    .ok()
                    .context("Expected an editorial batch boundary")?;
                let data = fields
                    .value()?
                    .into_bytes()
                    .ok()
                    .context("Expected editorial batch bytes")?;
                fields.finish()?;
                Action::EditorialBatch {
                    batch,
                    part,
                    last,
                    data,
                }
            }
            5 => {
                let day = record.number()?;
                let part = record.number()?;
                let mut fields = Fields(
                    record
                        .value()?
                        .into_array()
                        .ok()
                        .context("Expected a traffic block")?
                        .into_iter(),
                );
                let last = fields
                    .value()?
                    .into_bool()
                    .ok()
                    .context("Expected traffic boundary")?;
                let data = fields
                    .value()?
                    .into_bytes()
                    .ok()
                    .context("Expected traffic bytes")?;
                fields.finish()?;
                Action::DailyTraffic {
                    day,
                    part,
                    last,
                    data,
                }
            }
            _ => anyhow::bail!("Unknown audit action"),
        };
        record.finish()?;
        let event = Event {
            identity,
            sequence,
            previous,
            id,
            utc_millis,
            employee,
            action,
        };
        ensure!(event.canonical()? == input, "Noncanonical audit event");
        Ok(event)
    }

    pub fn check_next(&self, identity: &Identity, prior: Option<(u64, Digest)>) -> Result<()> {
        ensure!(
            self.identity == *identity,
            "Unexpected municipality, chain, or signing key"
        );
        match prior {
            None => ensure!(
                self.action == Action::Genesis && self.sequence == 0,
                "Missing genesis"
            ),
            Some((sequence, digest)) => {
                ensure!(
                    sequence.checked_add(1) == Some(self.sequence),
                    "Audit sequence gap or rollback"
                );
                ensure!(digest == self.previous, "Audit predecessor mismatch");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pub identity: Identity,
    pub sequence: u64,
    pub event: Digest,
    pub utc_millis: u64,
}

impl Checkpoint {
    pub fn canonical(&self) -> Result<Vec<u8>> {
        let mut record = self.identity.encode(2);
        record.extend([
            self.sequence.into(),
            bytes(&self.event),
            self.utc_millis.into(),
        ]);
        encode(record)
    }

    pub fn parse(input: &[u8]) -> Result<Self> {
        let mut fields = Fields::parse(input)?;
        let checkpoint = Self {
            identity: Identity::decode(&mut fields, 2)?,
            sequence: fields.number()?,
            event: fields.binary()?,
            utc_millis: fields.number()?,
        };
        fields.finish()?;
        ensure!(checkpoint.canonical()? == input, "Noncanonical checkpoint");
        Ok(checkpoint)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SitePayload {
    pub identity: Identity,
    pub sequence: u64,
    pub checkpoint_digest: Digest,
    pub metadata: DocumentHash,
}

impl SitePayload {
    pub fn canonical(&self) -> Result<Vec<u8>> {
        let mut record = self.identity.encode(4);
        record.extend([
            self.sequence.into(),
            bytes(&self.checkpoint_digest),
            self.metadata.length.into(),
            bytes(&self.metadata.digest),
        ]);
        encode(record)
    }

    pub fn parse(input: &[u8]) -> Result<Self> {
        let mut fields = Fields::parse(input)?;
        let value = Self {
            identity: Identity::decode(&mut fields, 4)?,
            sequence: fields.number()?,
            checkpoint_digest: fields.binary()?,
            metadata: DocumentHash {
                length: fields.number()?,
                digest: fields.binary()?,
            },
        };
        fields.finish()?;
        ensure!(value.canonical()? == input, "Noncanonical site payload");
        Ok(value)
    }

    pub fn check_checkpoint(&self, canonical: &[u8]) -> Result<()> {
        let checkpoint = Checkpoint::parse(canonical)?;
        ensure!(
            checkpoint.identity == self.identity
                && checkpoint.sequence == self.sequence
                && hash_domain(b"GR-MUNICIPAL-SITE-PAYLOAD-CHECKPOINT-v1", canonical)
                    == self.checkpoint_digest,
            "Site payload does not match the signed checkpoint"
        );
        Ok(())
    }

    pub fn from_checkpoint(canonical: &[u8], metadata: DocumentHash) -> Result<Self> {
        let checkpoint = Checkpoint::parse(canonical)?;
        Ok(Self {
            identity: checkpoint.identity,
            sequence: checkpoint.sequence,
            checkpoint_digest: hash_domain(b"GR-MUNICIPAL-SITE-PAYLOAD-CHECKPOINT-v1", canonical),
            metadata,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    pub identity: Identity,
    pub document: Uuid,
    pub version: Uuid,
    pub media_type: String,
    pub bytes: DocumentHash,
    pub sequence: u64,
    pub event: Digest,
}

impl Manifest {
    pub fn canonical(&self) -> Result<Vec<u8>> {
        let mut record = self.identity.encode(3);
        record.extend([
            uuid(self.document),
            uuid(self.version),
            Value::Text(self.media_type.clone()),
            self.bytes.length.into(),
            bytes(&self.bytes.digest),
            self.sequence.into(),
            bytes(&self.event),
        ]);
        encode(record)
    }

    pub fn parse(input: &[u8]) -> Result<Self> {
        let mut fields = Fields::parse(input)?;
        let manifest = Self {
            identity: Identity::decode(&mut fields, 3)?,
            document: fields.uuid()?,
            version: fields.uuid()?,
            media_type: fields
                .value()?
                .into_text()
                .ok()
                .context("Invalid manifest media type")?,
            bytes: DocumentHash {
                length: fields.number()?,
                digest: fields.binary()?,
            },
            sequence: fields.number()?,
            event: fields.binary()?,
        };
        fields.finish()?;
        ensure!(manifest.canonical()? == input, "Noncanonical manifest");
        Ok(manifest)
    }

    pub fn verify_document(&self, exact: &mut impl Read, event: &[u8]) -> Result<()> {
        let commitment = Event::parse(event)?;
        ensure!(
            commitment.identity == self.identity
                && commitment.id == self.version
                && commitment.sequence == self.sequence
                && event_digest(event) == self.event
                && commitment.action
                    == (Action::Publish {
                        resource: Resource::Document,
                        target: self.document,
                        document: Some(self.bytes.clone())
                    }),
            "Manifest does not match its publication event",
        );
        let (length, digest) = hash_reader(exact)?;
        ensure!(
            self.bytes == (DocumentHash { length, digest }),
            "Document bytes do not match manifest"
        );
        Ok(())
    }
}

fn bytes(bytes: &[u8]) -> Value {
    Value::Bytes(bytes.to_vec())
}
fn uuid(id: Uuid) -> Value {
    bytes(id.as_bytes())
}

fn encode(value: Vec<Value>) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    ciborium::ser::into_writer(&value, &mut output)?;
    Ok(output)
}

fn binary<const N: usize>(value: Value) -> Result<[u8; N]> {
    value
        .into_bytes()
        .ok()
        .and_then(|value| value.try_into().ok())
        .context("Invalid audit byte string")
}

struct Fields(std::vec::IntoIter<Value>);

impl Fields {
    fn parse(bytes: &[u8]) -> Result<Self> {
        // V1 uses flat tuples with at most one nested tuple.
        let value: Value = ciborium::de::from_reader_with_recursion_limit(bytes, 4)?;
        Ok(Self(
            value
                .into_array()
                .ok()
                .context("Expected an audit tuple")?
                .into_iter(),
        ))
    }

    fn value(&mut self) -> Result<Value> {
        self.0.next().context("Missing audit field")
    }

    fn number(&mut self) -> Result<u64> {
        self.value()?
            .into_integer()
            .ok()
            .and_then(|n| n.try_into().ok())
            .context("Invalid audit integer")
    }

    fn binary<const N: usize>(&mut self) -> Result<[u8; N]> {
        binary(self.value()?)
    }

    fn uuid(&mut self) -> Result<Uuid> {
        Ok(Uuid::from_bytes(self.binary()?))
    }

    fn null(&mut self) -> Result<()> {
        ensure!(
            self.value()? == Value::Null,
            "Expected an empty audit field"
        );
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        ensure!(self.0.next().is_none(), "Unexpected audit fields");
        Ok(())
    }
}

pub mod wire;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha3_512_known_answer() -> Result<()> {
        let (length, digest) = hash_reader(&mut b"abc".as_slice())?;
        assert_eq!(length, 3);
        assert_eq!(
            hex::encode(digest),
            concat!(
                "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e",
                "10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"
            )
        );
        Ok(())
    }

    fn genesis() -> Event {
        Event {
            identity: Identity {
                municipality: Uuid::from_bytes([0x11; 16]),
                chain: Uuid::from_bytes([0x22; 16]),
                key: [0x33; 64],
            },
            sequence: 0,
            previous: [0; 64],
            id: Uuid::from_bytes([0x44; 16]),
            utc_millis: 0,
            employee: None,
            action: Action::Genesis,
        }
    }

    #[test]
    fn canonical_genesis_and_noncanonical_input() -> Result<()> {
        let event = genesis();
        let canonical = event.canonical()?;
        let expected = [
            "900101010150".into(),
            "11".repeat(16),
            "50".into(),
            "22".repeat(16),
            "5840".into(),
            "33".repeat(64),
            "005840".into(),
            "00".repeat(64),
            "50".into(),
            "44".repeat(16),
            "00f600f6f6f6".into(),
        ]
        .concat();
        assert_eq!(hex::encode(&canonical), expected);
        assert_eq!(Event::parse(&canonical)?, event);

        let mut long_version = canonical.clone();
        long_version.splice(1..2, [0x18, 0x01]);
        assert!(Event::parse(&long_version).is_err());
        let mut trailing = canonical.clone();
        trailing.push(0xf6);
        assert!(Event::parse(&trailing).is_err());
        let mut wrong_algorithm = canonical;
        wrong_algorithm[3] = 2;
        assert!(Event::parse(&wrong_algorithm).is_err());
        let mut wrong_identity = event.identity.clone();
        wrong_identity.municipality = Uuid::nil();
        assert!(event.check_next(&wrong_identity, None).is_err());
        Ok(())
    }

    #[test]
    fn ml_dsa_87_context_identity_and_tamper_checks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let openssl =
            OpenSsl::new(std::env::var_os("MUNI_OPENSSL").unwrap_or_else(|| "openssl".into()));
        let key = openssl.generate(&temp.path().join("a.pem"))?;
        let other = openssl.generate(&temp.path().join("b.pem"))?;
        let event = genesis();
        let canonical = event.canonical()?;
        let checkpoint = Checkpoint {
            identity: Identity {
                key: key_fingerprint(key.public_key())?,
                ..event.identity
            },
            sequence: 0,
            event: event_digest(&canonical),
            utc_millis: 0,
        }
        .canonical()?;
        let signature = key.sign(CHECKPOINT_CONTEXT, &checkpoint)?;
        openssl.verify(
            key.public_key(),
            CHECKPOINT_CONTEXT,
            &checkpoint,
            &signature,
        )?;
        assert!(
            openssl
                .verify(key.public_key(), MANIFEST_CONTEXT, &checkpoint, &signature)
                .is_err()
        );
        assert!(
            openssl
                .verify(
                    other.public_key(),
                    CHECKPOINT_CONTEXT,
                    &checkpoint,
                    &signature
                )
                .is_err()
        );
        let mut changed = checkpoint;
        changed[12] ^= 1;
        assert!(
            openssl
                .verify(key.public_key(), CHECKPOINT_CONTEXT, &changed, &signature)
                .is_err()
        );
        Ok(())
    }
}
