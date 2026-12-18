//! Packed traffic counts and the daily witness dictionary.
use anyhow::{Context, Result, ensure};
use uuid::Uuid;

pub const NAMES: [&str; 3] = ["page", "document", "original"];

pub fn pack(counts: &[u64]) -> Result<(bool, Vec<u8>)> {
    let mut bytes = Vec::new();
    bytes.try_reserve(counts.len())?;
    for &count in counts {
        let mut n = count;
        while n >= 128 {
            bytes.try_reserve(1)?;
            bytes.push(n as u8 | 128);
            n >>= 7;
        }
        bytes.try_reserve(1)?;
        bytes.push(n as u8);
    }
    let frame = zstd::bulk::compress(&bytes, 3)?;
    Ok(if frame.len() < bytes.len() {
        (true, frame)
    } else {
        (false, bytes)
    })
}

pub fn unpack_values(length: usize, compressed: bool, bytes: Vec<u8>) -> Result<Vec<u64>> {
    // Unsigned LEB128 carries seven bits per byte.
    let max = length
        .checked_mul(u64::BITS.div_ceil(7) as usize)
        .context("Traffic day too large")?;
    let bytes = if compressed {
        zstd::bulk::decompress(&bytes, max)?
    } else {
        bytes
    };
    ensure!(
        (length..=max).contains(&bytes.len()),
        "Invalid traffic block length"
    );
    let mut counts = Vec::new();
    counts.try_reserve_exact(length)?;
    let mut bytes = bytes.into_iter();
    for _ in 0..length {
        let mut n = 0u64;
        let mut shift = 0;
        loop {
            let b = bytes.next().context("Incomplete traffic count")?;
            ensure!(shift < 63 || b <= 1, "Traffic count overflow");
            n |= u64::from(b & 127) << shift;
            if b < 128 {
                break;
            }
            shift += 7;
        }
        counts.push(n);
    }
    ensure!(bytes.next().is_none(), "Excess traffic data");
    Ok(counts)
}

/// An empty scope is the original dictionary. Never attribute old mixed
/// counters to an individual hostname. Virtual host UUIDs survive renames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Host {
    #[default]
    Unscoped,
    Primary,
    Virtual(Uuid),
}

impl Host {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Unscoped => &[],
            Self::Primary => &[1],
            Self::Virtual(id) => id.as_bytes(),
        }
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(match bytes {
            [] => Self::Unscoped,
            [1] => Self::Primary,
            _ => Self::Virtual(Uuid::from_slice(bytes)?),
        })
    }
    pub fn encode(self, block: &mut Vec<u8>, action: u8) -> Result<()> {
        ensure!(usize::from(action) < NAMES.len(), "Unknown traffic action");
        block.try_reserve(1 + self.bytes().len())?;
        match self {
            Self::Unscoped => block.push(action),
            Self::Primary => block.push(0x40 | action),
            Self::Virtual(id) => {
                block.push(0x80 | action);
                block.extend_from_slice(id.as_bytes());
            }
        }
        Ok(())
    }
}
impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unscoped => f.write_str("unscoped"),
            Self::Primary => f.write_str("primary"),
            Self::Virtual(id) => id.fmt(f),
        }
    }
}

pub fn decode(
    bytes: &[u8],
    known: usize,
    mut introduce: impl FnMut(usize, Uuid, &'static str) -> Result<()>,
) -> Result<Vec<u64>> {
    decode_scoped(bytes, known, |index, host, id, action| {
        ensure!(host == Host::Unscoped, "Use the host-aware traffic decoder");
        introduce(index, id, action)
    })
}

pub fn decode_scoped(
    bytes: &[u8],
    known: usize,
    mut introduce: impl FnMut(usize, Host, Uuid, &'static str) -> Result<()>,
) -> Result<Vec<u64>> {
    ensure!(
        bytes.len() >= 17 && bytes[16] <= 1,
        "Invalid traffic header"
    );
    let prefix = usize::try_from(u64::from_be_bytes(bytes[..8].try_into()?))?;
    let size = usize::try_from(u64::from_be_bytes(bytes[8..16].try_into()?))?;
    ensure!(prefix == known.min(size), "Traffic dictionary mismatch");
    let mut tail = &bytes[17..];
    for i in prefix..size {
        let key = tail.split_off(..17).context("Missing traffic dictionary")?;
        let action = NAMES
            .get((key[16] & 0x3f) as usize)
            .context("Unknown traffic action")?;
        let host = match key[16] >> 6 {
            0 => Host::Unscoped,
            1 => Host::Primary,
            2 => Host::Virtual(Uuid::from_slice(
                tail.split_off(..16).context("Missing virtual host")?,
            )?),
            _ => anyhow::bail!("Unknown traffic scope"),
        };
        introduce(i + 1, host, Uuid::from_slice(&key[..16])?, action)?;
    }
    unpack_values(size, bytes[16] == 1, tail.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_is_backward_readable_and_rejects_incomplete_scopes() -> Result<()> {
        let mut block = Vec::new();
        block.extend(0u64.to_be_bytes());
        block.extend(1u64.to_be_bytes());
        block.push(0);
        let id = Uuid::from_u128(3);
        block.extend(id.as_bytes());
        Host::Unscoped.encode(&mut block, 2)?;
        block.push(7);
        assert_eq!(
            decode(&block, 0, |i, key, action| {
                assert_eq!((i, key, action), (1, id, "original"));
                Ok(())
            })?,
            [7]
        );
        block.truncate(block.len() - 2);
        let host = Host::Virtual(Uuid::from_u128(4));
        host.encode(&mut block, 1)?;
        block.push(42);
        for n in 0..block.len() {
            assert!(decode_scoped(&block[..n], 0, |_, _, _, _| Ok(())).is_err());
        }
        assert_eq!(
            decode_scoped(&block, 0, |i, scope, key, action| {
                assert_eq!((i, scope, key, action), (1, host, id, "document"));
                Ok(())
            })?,
            [42]
        );
        assert!(decode(&block, 0, |_, _, _| Ok(())).is_err());
        block[33] = 0xc0;
        assert!(decode_scoped(&block, 0, |_, _, _, _| Ok(())).is_err());
        Ok(())
    }
}
