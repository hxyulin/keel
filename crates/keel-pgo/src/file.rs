use keel_ir::Target;
use std::collections::BTreeMap;

const MAGIC: &[u8; 8] = b"KEELPGO\0";
const VERSION: u32 = 1;

#[derive(Debug, Default)]
pub(crate) struct Profile {
    pub(super) records: BTreeMap<String, BTreeMap<u64, Vec<u64>>>,
}

pub(super) struct Record<'a> {
    pub(super) name: &'a str,
    pub(super) hash: u64,
    pub(super) counters: usize,
}

fn target_id(target: Target) -> Result<u32, String> {
    match target {
        Target::Aarch64AppleDarwin => Ok(1),
        Target::X86_64LinuxGnu => Ok(2),
        _ => Err(format!("PGO does not support target {}", target.triple())),
    }
}

pub(super) fn target_supported(target: Target) -> Result<(), String> {
    target_id(target).map(|_| ())
}

fn push_size(bytes: &mut Vec<u8>, size: usize) -> Result<(), String> {
    let size: u32 = size.try_into().map_err(|_| "profile record is too large")?;
    bytes.extend(size.to_le_bytes());
    Ok(())
}

pub(super) fn header<'a>(
    target: Target,
    records: impl ExactSizeIterator<Item = Record<'a>>,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    bytes.extend(MAGIC);
    bytes.extend(VERSION.to_le_bytes());
    bytes.extend(target_id(target)?.to_le_bytes());
    push_size(&mut bytes, records.len())?;
    for record in records {
        push_size(&mut bytes, record.name.len())?;
        push_size(&mut bytes, record.counters)?;
        bytes.extend(record.hash.to_le_bytes());
        bytes.extend(record.name.as_bytes());
    }
    Ok(bytes)
}

fn consume<'a>(bytes: &mut &'a [u8], size: usize) -> Result<&'a [u8], String> {
    let (head, tail) = bytes.split_at_checked(size).ok_or("truncated profile")?;
    *bytes = tail;
    Ok(head)
}

fn number<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], String> {
    Ok(consume(bytes, N)?
        .try_into()
        .expect("slice has the requested size"))
}

impl Profile {
    pub(super) fn decode(mut bytes: &[u8]) -> Result<(Target, Self), String> {
        if consume(&mut bytes, MAGIC.len())? != MAGIC {
            return Err("invalid profile magic".into());
        }
        if u32::from_le_bytes(number(&mut bytes)?) != VERSION {
            return Err("unsupported profile version".into());
        }
        let target = match u32::from_le_bytes(number(&mut bytes)?) {
            1 => Target::Aarch64AppleDarwin,
            2 => Target::X86_64LinuxGnu,
            _ => return Err("unknown profile target".into()),
        };
        let count = u32::from_le_bytes(number(&mut bytes)?) as usize;
        if count > bytes.len() / 16 {
            return Err("truncated profile record headers".into());
        }
        let mut metadata = Vec::with_capacity(count);
        for _ in 0..count {
            let name_size = u32::from_le_bytes(number(&mut bytes)?) as usize;
            let counters = u32::from_le_bytes(number(&mut bytes)?) as usize;
            let hash = u64::from_le_bytes(number(&mut bytes)?);
            let name = std::str::from_utf8(consume(&mut bytes, name_size)?)
                .map_err(|_| "invalid profile function name")?;
            metadata.push(Record {
                name,
                hash,
                counters,
            });
        }
        let mut profile = Self::default();
        for Record {
            name,
            hash,
            counters,
        } in metadata
        {
            let size = counters
                .checked_mul(8)
                .ok_or("profile counter length overflow")?;
            let payload = consume(&mut bytes, size)?;
            let values = payload
                .as_chunks::<8>()
                .0
                .iter()
                .copied()
                .map(u64::from_le_bytes)
                .collect();
            let variants = profile.records.entry(name.to_owned()).or_default();
            if variants.insert(hash, values).is_some() {
                return Err("duplicate function and CFG hash in profile".into());
            }
        }
        if !bytes.is_empty() {
            return Err("trailing bytes in profile".into());
        }
        Ok((target, profile))
    }

    pub(super) fn encode(&self, target: Target) -> Result<Vec<u8>, String> {
        let records: Vec<_> = self
            .records
            .iter()
            .flat_map(|(name, variants)| {
                variants
                    .iter()
                    .map(move |(&hash, values)| (name, hash, values))
            })
            .collect();
        let mut bytes = header(
            target,
            records.iter().map(|&(name, hash, values)| Record {
                name,
                hash,
                counters: values.len(),
            }),
        )?;
        for (_, _, counters) in records {
            for &count in counters {
                bytes.extend(count.to_le_bytes());
            }
        }
        Ok(bytes)
    }

    pub(super) fn merge(&mut self, input: Self) -> Result<(), String> {
        for (name, variants) in input.records {
            let destination = self.records.entry(name).or_default();
            for (hash, counts) in variants {
                use std::collections::btree_map::Entry;
                match destination.entry(hash) {
                    Entry::Vacant(entry) => {
                        entry.insert(counts);
                    }
                    Entry::Occupied(mut entry) => {
                        let totals = entry.get_mut();
                        if totals.len() != counts.len() {
                            return Err("conflicting counter lengths for the same CFG hash".into());
                        }
                        for (total, count) in totals.iter_mut().zip(counts) {
                            *total = total.saturating_add(count);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_round_trip_merge_and_truncation() {
        let mut profile = Profile::default();
        profile.records.insert(
            "file.c\0foo".into(),
            BTreeMap::from([(7, vec![u64::MAX, 13]), (11, vec![42])]),
        );
        let target = Target::X86_64LinuxGnu;
        let encoded = profile.encode(target).unwrap();
        let (decoded_target, decoded) = Profile::decode(&encoded).unwrap();
        assert_eq!(decoded_target, target);
        assert_eq!(decoded.records, profile.records);
        assert!(Profile::decode(&encoded[..encoded.len() - 1]).is_err());
        let mut wrong_version = encoded;
        wrong_version[8] ^= 1;
        assert!(Profile::decode(&wrong_version).is_err());
        profile.merge(decoded).unwrap();
        assert_eq!(profile.records["file.c\0foo"][&7], [u64::MAX, 26]);
        assert_eq!(profile.records["file.c\0foo"][&11], [84]);
    }
}
