mod common;

use common::synth_gpt;
use jb_rockchip::gpt::{Gpt, GptError};

fn capsule14_like() -> Vec<u8> {
    synth_gpt(&[
        ("uboot", 8192, 8192),
        ("trust", 16384, 8192),
        ("misc", 24576, 2048),
        ("boot_a", 26624, 32976),
        ("boot_b", 59600, 32976),
        ("system_a", 92576, 88064),
        ("system_b", 180640, 88064),
        ("userdata", 280992, 166463),
    ])
}

#[test]
fn capsule14_like_layout_parses() {
    let gpt = Gpt::parse(&capsule14_like()).expect("parse");
    assert_eq!(gpt.entries.len(), 8);
    // entries are ordered, ranges do not overlap
    assert_eq!(gpt.find("boot_a").map(|e| e.first_lba), Some(26624));
    assert_eq!(gpt.find("boot_a").map(|e| e.sectors), Some(32976));
    assert_eq!(gpt.find("userdata").map(|e| e.last_lba), Some(447454));
    assert_eq!(gpt.find("userdata").map(|e| e.idx), Some(8));
}

#[test]
fn corrupted_header_rejected() {
    let mut data = capsule14_like();
    data[20] ^= 0xff; // a field covered by the header CRC
    assert!(matches!(Gpt::parse(&data), Err(GptError::BadHeaderCrc)));
}

#[test]
fn corrupted_entries_rejected() {
    let mut data = capsule14_like();
    data[512 + 40] ^= 0xff; // corrupt the first entry
    assert!(matches!(Gpt::parse(&data), Err(GptError::BadEntriesCrc)));
}

#[test]
fn overlapping_partitions_rejected() {
    let data = synth_gpt(&[("a", 512, 512), ("b", 1023, 8)]); // b overlaps a
    assert!(matches!(Gpt::parse(&data), Err(GptError::Malformed(_))));
}

/// Rewrite a header field and re-sign the header CRC.
fn patch_header(data: &mut [u8], offset: usize, bytes: &[u8]) {
    let hdr = &mut data[..512];
    hdr[offset..offset + bytes.len()].copy_from_slice(bytes);
    hdr[16..20].fill(0);
    let hcrc = crc32fast::hash(&hdr[..92]);
    hdr[16..20].copy_from_slice(&hcrc.to_le_bytes());
}

#[test]
fn invalid_entry_lba_cannot_wrap_the_table_range() {
    // Invalid location, byte offset overflow, then table end overflow.
    for lba in [0, u64::MAX, 1 << 55] {
        let mut data = capsule14_like();
        patch_header(&mut data, 72, &lba.to_le_bytes());
        assert!(
            matches!(Gpt::parse(&data), Err(GptError::Malformed(_))),
            "{lba}"
        );
    }
}

#[test]
fn invalid_utf16_name_rejected() {
    // a lone surrogate in a partition name must not silently turn
    // into an empty name (two such partitions are indistinguishable)
    let mut data = capsule14_like();
    data[512 + 56..512 + 58].copy_from_slice(&0xD800u16.to_le_bytes());
    let crc = crc32fast::hash(&data[512..512 + 8 * 128]);
    patch_header(&mut data, 88, &crc.to_le_bytes());
    match Gpt::parse(&data) {
        Err(GptError::BadEntry { reason, .. }) => assert!(reason.contains("UTF-16")),
        other => panic!("expected BadEntry, got {other:?}"),
    }
}
