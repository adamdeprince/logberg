use anyhow::{Context, Result, ensure};
use ciborium::Value;
use uuid::Uuid;

use crate::{Digest, Fields, PublicKey, SIGNATURE_BYTES, VERSION, binary, bytes, encode, uuid};

// A v1 message carries at most one event and one checkpoint and signature.
// The frame limit bounds buffering from unauthenticated network peers.
pub const MAX_FRAME: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub canonical: Vec<u8>,
    pub signature: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    Hello {
        municipality: Uuid,
        chain: Uuid,
        position: Option<(u64, Digest)>,
    },
    Key {
        public: Box<PublicKey>,
    },
    Record {
        event: Vec<u8>,
        checkpoint: Option<Envelope>,
    },
    Head(Envelope),
    Divergence {
        reason: u64,
        head: Envelope,
    },
}

impl Envelope {
    fn value(&self) -> Result<Value> {
        ensure!(
            self.signature.len() == SIGNATURE_BYTES,
            "Wrong wire signature length"
        );
        Ok(Value::Array(vec![
            bytes(&self.canonical),
            bytes(&self.signature),
        ]))
    }

    fn parse(value: Value) -> Result<Self> {
        let mut fields = Fields(
            value
                .into_array()
                .ok()
                .context("Expected a signed tuple")?
                .into_iter(),
        );
        let canonical = raw(fields.value()?)?;
        let signature = raw(fields.value()?)?;
        ensure!(
            signature.len() == SIGNATURE_BYTES,
            "Wrong wire signature length"
        );
        fields.finish()?;
        Ok(Self {
            canonical,
            signature,
        })
    }
}

impl Wire {
    pub fn canonical(&self) -> Result<Vec<u8>> {
        let mut fields = vec![VERSION.into()];
        fields.extend(match self {
            Self::Hello {
                municipality,
                chain,
                position,
            } => vec![
                0u64.into(),
                uuid(*municipality),
                uuid(*chain),
                position.as_ref().map_or(Value::Null, |(seq, digest)| {
                    Value::Array(vec![(*seq).into(), bytes(digest)])
                }),
            ],
            Self::Key { public } => vec![1u64.into(), bytes(public.as_slice())],
            Self::Record { event, checkpoint } => vec![
                2u64.into(),
                bytes(event),
                checkpoint
                    .as_ref()
                    .map(Envelope::value)
                    .transpose()?
                    .unwrap_or(Value::Null),
            ],
            Self::Head(head) => vec![3u64.into(), head.value()?],
            Self::Divergence { reason, head } => vec![4u64.into(), (*reason).into(), head.value()?],
        });
        let canonical = encode(fields)?;
        ensure!(canonical.len() <= MAX_FRAME, "Oversized audit wire message");
        Ok(canonical)
    }

    pub fn parse(input: &[u8]) -> Result<Self> {
        ensure!(input.len() <= MAX_FRAME, "Oversized audit wire message");
        let mut fields = Fields::parse(input)?;
        ensure!(fields.number()? == VERSION, "Unsupported wire version");
        let record = match fields.number()? {
            0 => {
                let municipality = fields.uuid()?;
                let chain = fields.uuid()?;
                let position = match fields.value()? {
                    Value::Null => None,
                    Value::Array(values) => {
                        let mut pos = Fields(values.into_iter());
                        let pair = (pos.number()?, pos.binary()?);
                        pos.finish()?;
                        Some(pair)
                    }
                    _ => anyhow::bail!("Invalid resume position"),
                };
                Self::Hello {
                    municipality,
                    chain,
                    position,
                }
            }
            1 => Self::Key {
                public: Box::new(binary(fields.value()?)?),
            },
            2 => {
                let event = raw(fields.value()?)?;
                let checkpoint = match fields.value()? {
                    Value::Null => None,
                    signed => Some(Envelope::parse(signed)?),
                };
                Self::Record { event, checkpoint }
            }
            3 => Self::Head(Envelope::parse(fields.value()?)?),
            4 => {
                let reason = fields.number()?;
                ensure!((1..=3).contains(&reason), "Unknown divergence reason");
                Self::Divergence {
                    reason,
                    head: Envelope::parse(fields.value()?)?,
                }
            }
            _ => anyhow::bail!("Unknown audit wire message"),
        };
        fields.finish()?;
        ensure!(record.canonical()? == input, "Noncanonical wire message");
        Ok(record)
    }
}

fn raw(value: Value) -> Result<Vec<u8>> {
    value
        .into_bytes()
        .ok()
        .context("Expected a wire byte string")
}

/// A portable archive is a sequence of the same canonical wire messages, each
/// prefixed with its unsigned 32-bit big-endian byte length.
pub fn write_framed(writer: &mut impl std::io::Write, message: &Wire) -> Result<()> {
    let bytes = message.canonical()?;
    writer.write_all(&u32::try_from(bytes.len())?.to_be_bytes())?;
    writer.write_all(&bytes)?;
    Ok(())
}

pub fn read_framed(reader: &mut impl std::io::Read) -> Result<Option<Wire>> {
    let mut length = [0; 4]; // The archive header is an unsigned big-endian u32.
    if reader.read(&mut length[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut length[1..])?;
    let length = usize::try_from(u32::from_be_bytes(length))?;
    ensure!(
        (1..=MAX_FRAME).contains(&length),
        "Invalid audit archive frame length"
    );
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(Some(Wire::parse(&bytes)?))
}
