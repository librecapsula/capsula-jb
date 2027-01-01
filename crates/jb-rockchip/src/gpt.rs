//! GPT header and partition table parser (raw sectors from LBA1 plus
//! the entries that follow — as `flash read 0x1 0x21` returns them).
//! Validation follows LibreRD (CRC32 of header/entries, bounds,
//! overlaps); output is TSV-compatible with the legacy gpt_parts.py
//! (`idx\tname\tstart\tsectors`, idx from 1).

use crc32fast::hash as crc32;
use thiserror::Error;

pub const LBA_SIZE: usize = 512;

#[derive(Debug, Error)]
pub enum GptError {
    #[error("no EFI PART signature at LBA 1")]
    NoSignature,
    #[error("GPT header CRC32 mismatch (corrupted data?)")]
    BadHeaderCrc,
    #[error("GPT entries CRC32 mismatch")]
    BadEntriesCrc,
    #[error("data shorter than the header requires ({0} bytes needed)")]
    TooShort(usize),
    #[error("partition #{idx} \"{name}\": {reason}")]
    BadEntry {
        idx: usize,
        name: String,
        reason: String,
    },
    #[error("GPT: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptEntry {
    /// Partition number in the table (from 1, like /dev/rkflash0pN and
    /// the legacy TSV).
    pub idx: u32,
    pub name: String,
    pub first_lba: u64,
    pub last_lba: u64,
    /// last - first + 1.
    pub sectors: u64,
}

#[derive(Debug, Clone)]
pub struct Gpt {
    pub entries: Vec<GptEntry>,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    /// LBA just past the entry table.
    pub entries_end_lba: u64,
}

fn u32le(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn u64le(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

impl Gpt {
    /// Parse an "LBA1 + entries" buffer (usually 34 sectors = 17 KiB).
    pub fn parse(data: &[u8]) -> Result<Self, GptError> {
        if data.len() < LBA_SIZE {
            return Err(GptError::TooShort(LBA_SIZE));
        }
        if &data[0..8] != b"EFI PART" {
            return Err(GptError::NoSignature);
        }
        let header_size = u32le(data, 12) as usize;
        if !(92..=LBA_SIZE).contains(&header_size) {
            return Err(GptError::Malformed(format!(
                "header_size={header_size} out of range"
            )));
        }
        // header CRC: the CRC field is zeroed before computing
        let mut hdr = data[..header_size].to_vec();
        let stored_crc = u32le(&hdr, 16);
        hdr[16..20].fill(0);
        if crc32(&hdr) != stored_crc {
            return Err(GptError::BadHeaderCrc);
        }

        let first_usable = u64le(data, 40);
        let last_usable = u64le(data, 48);
        let entry_lba = u64le(data, 72);
        let num_entries = u32le(data, 80);
        let entry_size = u32le(data, 84);
        let entries_crc = u32le(data, 88);
        if entry_size < 128 || !entry_size.is_multiple_of(8) {
            return Err(GptError::Malformed(format!(
                "entry_size={entry_size} is invalid"
            )));
        }
        // The GPT comes raw from the device and may be garbage: every
        // field feeding slice arithmetic must be bounds-checked here,
        // never trusted (an entry_lba of 0 would underflow below).
        if entry_lba < 2 {
            return Err(GptError::Malformed(format!(
                "entry_lba={entry_lba} is invalid (entries must follow LBA1)"
            )));
        }
        let table_len = u64::from(num_entries) * u64::from(entry_size);
        let entries_off = (entry_lba - 1)
            .checked_mul(LBA_SIZE as u64)
            .ok_or_else(|| GptError::Malformed("entry offset overflow".into()))?;
        let need = entries_off
            .checked_add(table_len)
            .ok_or_else(|| GptError::Malformed("entry table end overflow".into()))?;
        if (data.len() as u64) < need {
            return Err(GptError::TooShort(need as usize));
        }
        let entries_blob = &data[entries_off as usize..need as usize];
        if crc32(entries_blob) != entries_crc {
            return Err(GptError::BadEntriesCrc);
        }

        let mut entries = Vec::new();
        for (i, e) in entries_blob.chunks_exact(entry_size as usize).enumerate() {
            if e[..16].iter().all(|&b| b == 0) {
                continue; // empty entry (type GUID = 0)
            }
            let first = u64le(e, 32);
            let last = u64le(e, 40);
            let name_raw: Vec<u16> = e[56..128]
                .as_chunks::<2>()
                .0
                .iter()
                .take_while(|c| **c != [0, 0])
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let name = match String::from_utf16(&name_raw) {
                Ok(n) => n,
                Err(_) => {
                    return Err(GptError::BadEntry {
                        idx: i + 1,
                        name: String::new(),
                        reason: "invalid UTF-16 name".into(),
                    });
                }
            };
            let idx = (i + 1) as u32;
            if first == 0 || last < first {
                return Err(GptError::BadEntry {
                    idx: i + 1,
                    name,
                    reason: format!("invalid LBA range {first}..{last}"),
                });
            }
            if first < first_usable || last > last_usable {
                return Err(GptError::BadEntry {
                    idx: i + 1,
                    name,
                    reason: format!(
                        "range {first}..{last} outside usable {first_usable}..{last_usable}"
                    ),
                });
            }
            entries.push(GptEntry {
                idx,
                name,
                first_lba: first,
                last_lba: last,
                sectors: last - first + 1,
            });
        }
        if entries.is_empty() {
            return Err(GptError::Malformed("entry table is empty".into()));
        }
        // overlaps (entries are already in order)
        for w in entries.windows(2) {
            if w[0].last_lba >= w[1].first_lba {
                return Err(GptError::Malformed(format!(
                    "partitions overlap: {} and {}",
                    w[0].name, w[1].name
                )));
            }
        }
        Ok(Gpt {
            entries,
            first_usable_lba: first_usable,
            last_usable_lba: last_usable,
            entries_end_lba: entry_lba + table_len.div_ceil(LBA_SIZE as u64),
        })
    }

    pub fn find(&self, name: &str) -> Option<&GptEntry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// "idx\tname\tstart\tsectors" — byte-compatible with the legacy
    /// gpt_parts.py / partition_table.tsv in backups.
    pub fn to_tsv(&self) -> String {
        let mut s = String::new();
        for e in &self.entries {
            s.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                e.idx, e.name, e.first_lba, e.sectors
            ));
        }
        s
    }
}
