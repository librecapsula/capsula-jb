/// Synthetic GPT image (LBA1 + entries), built in code: no real
/// device dumps live in the repository. The layout mirrors a
/// Capsule-14 partition table.
pub fn synth_gpt(entries: &[(&str, u64, u64)]) -> Vec<u8> {
    // (name, first_lba, sectors); entries start at LBA2, 128 bytes each
    let mut data = vec![0u8; 34 * 512];
    let mut blob = vec![0u8; entries.len().max(4) * 128];
    for (i, (name, first, sectors)) in entries.iter().enumerate() {
        let e = &mut blob[i * 128..(i + 1) * 128];
        e[..16].copy_from_slice(&[0xaf; 16]); // type guid != 0
        e[32..40].copy_from_slice(&first.to_le_bytes());
        let last = first + sectors - 1;
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (j, ch) in name.encode_utf16().enumerate() {
            e[56 + j * 2..58 + j * 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
    let hdr = &mut data[..512];
    hdr[..8].copy_from_slice(b"EFI PART");
    hdr[12..16].copy_from_slice(&92u32.to_le_bytes()); // header size
    hdr[72..80].copy_from_slice(&2u64.to_le_bytes()); // entry lba
    hdr[80..84].copy_from_slice(&(entries.len().max(4) as u32).to_le_bytes());
    hdr[84..88].copy_from_slice(&128u32.to_le_bytes()); // entry size
    let ecrc = crc32fast::hash(&blob);
    hdr[88..92].copy_from_slice(&ecrc.to_le_bytes());
    hdr[40..48].copy_from_slice(&34u64.to_le_bytes()); // first usable
    // last usable: past the last partition, within the flash
    let last_usable = entries.last().map(|(_, f, n)| f + n + 16).unwrap_or(4000);
    hdr[48..56].copy_from_slice(&last_usable.to_le_bytes());
    hdr[16..20].fill(0);
    let hcrc = crc32fast::hash(&hdr[..92]);
    hdr[16..20].copy_from_slice(&hcrc.to_le_bytes());
    data[512..512 + blob.len()].copy_from_slice(&blob);
    data
}
