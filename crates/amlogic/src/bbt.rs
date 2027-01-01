//! Amlogic NAND bad-block table (BBT) support.
//!
//! The stock u-boot stores the bad-block table in the reserved area at
//! `BBT_RSV_OFF` (four PEBs). Each valid PEB copy holds a page of one
//! byte per physical erase block: 0 good, 1 used-bad, 2 factory-bad.
//! In discrete boot mode, bootloader and TPL have fixed physical ranges.
//! Normal partitions can grow around bad blocks. The last partition gets
//! the remaining physical space (`aml_nand_add_partition`). Reads and
//! writes must therefore translate logical partition offsets through
//! the BBT into physical good-PEB runs instead of using the nominal
//! offsets directly.

use crate::nand::{NAND_SIZE, PAGE_SIZE};
use crate::{Error, Result};

pub const PEB_SIZE: u32 = 128 * 1024;
pub const BLOCK_COUNT: usize = (NAND_SIZE / PEB_SIZE) as usize;
pub const BLOCK_GOOD: u8 = 0;
pub const BLOCK_USED_BAD: u8 = 1;
pub const BLOCK_FACTORY_BAD: u8 = 2;
pub const MAX_VALID_STATUS: u8 = BLOCK_FACTORY_BAD;
pub const BBT_RSV_OFF: u32 = 0x28_0000;
pub const BBT_RSV_LEN: u32 = 0x8_0000;

/// Parsed bad-block table: one status byte per physical erase block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadBlockTable {
    entries: Vec<u8>,
}

impl BadBlockTable {
    /// A table with every block good.
    pub fn empty() -> Self {
        BadBlockTable {
            entries: vec![BLOCK_GOOD; BLOCK_COUNT],
        }
    }

    /// Build a table from raw entry bytes (validated against the NAND
    /// geometry and status range).
    pub fn from_entries(entries: Vec<u8>) -> Result<Self> {
        if entries.len() != BLOCK_COUNT {
            return Err(Error::InvalidArgument(format!(
                "BBT has {} entries, expected {BLOCK_COUNT}",
                entries.len()
            )));
        }
        if let Some((i, v)) = entries
            .iter()
            .enumerate()
            .find(|(_, v)| **v > MAX_VALID_STATUS)
        {
            return Err(Error::InvalidResponse(format!(
                "BBT entry {i} has invalid status {v}"
            )));
        }
        Ok(BadBlockTable { entries })
    }

    /// Parse the raw reserved BBT area (up to four PEBs, page-by-page).
    ///
    /// A valid page is non-erased, has every byte within
    /// `0..=MAX_VALID_STATUS` and fewer than `BLOCK_COUNT / 4` non-zero
    /// entries. Valid pages inside one PEB must form a contiguous prefix
    /// (the last one is that PEB's copy). Every PEB copy that exists
    /// must be identical to every other one.
    pub fn parse_rsv(raw: &[u8]) -> Result<Self> {
        let peb = PEB_SIZE as usize;
        if raw.is_empty() || !raw.len().is_multiple_of(peb) || raw.len() > BBT_RSV_LEN as usize {
            return Err(Error::InvalidResponse(format!(
                "invalid BBT reserved area length {} (must be a non-zero multiple of {PEB_SIZE:#x}, at most {BBT_RSV_LEN:#x})",
                raw.len()
            )));
        }
        let page = PAGE_SIZE as usize;
        let mut chosen: Option<&[u8]> = None;
        for peb_index in 0..(raw.len() / peb) {
            let peb_raw = &raw[peb_index * peb..(peb_index + 1) * peb];
            let mut last_valid: Option<&[u8]> = None;
            let mut factory_mask: Option<Vec<bool>> = None;
            let mut saw_erased = false;
            for page_index in 0..(peb / page) {
                let p = &peb_raw[page_index * page..(page_index + 1) * page];
                if p.iter().all(|&b| b == 0xFF) {
                    saw_erased = true;
                    continue;
                }
                let status_ok = p.iter().all(|&b| b <= MAX_VALID_STATUS);
                let non_zero = p.iter().filter(|&&b| b != 0).count();
                if !status_ok || non_zero >= BLOCK_COUNT / 4 {
                    let detail = if !status_ok {
                        "status byte above MAX_VALID_STATUS"
                    } else {
                        "too many non-zero entries for a valid BBT page"
                    };
                    return Err(Error::InvalidResponse(format!(
                        "BBT PEB {peb_index} page {page_index} is corrupt: {detail}"
                    )));
                }
                if saw_erased {
                    return Err(Error::InvalidResponse(format!(
                        "BBT PEB {peb_index} is torn: valid page {page_index} follows an erased page"
                    )));
                }
                let mask: Vec<bool> = p
                    .iter()
                    .map(|&status| status == BLOCK_FACTORY_BAD)
                    .collect();
                match &factory_mask {
                    None => factory_mask = Some(mask),
                    Some(first) if *first == mask => {}
                    Some(_) => {
                        return Err(Error::InvalidResponse(format!(
                            "BBT PEB {peb_index} page {page_index} changes factory-bad markers within the PEB"
                        )));
                    }
                }
                last_valid = Some(p);
            }
            let Some(copy) = last_valid else {
                continue;
            };
            match chosen {
                None => chosen = Some(copy),
                Some(first) if first == copy => {}
                Some(_) => {
                    return Err(Error::InvalidResponse(format!(
                        "BBT PEB {peb_index} conflicts with an earlier valid BBT copy"
                    )));
                }
            }
        }
        let entries = chosen
            .ok_or_else(|| Error::InvalidResponse("no valid BBT page in reserved area".into()))?;
        Ok(BadBlockTable {
            entries: entries.to_vec(),
        })
    }

    /// Whether the physical erase block is bad in any way.
    pub fn is_bad(&self, peb: u32) -> bool {
        self.entries
            .get(peb as usize)
            .is_none_or(|&s| s != BLOCK_GOOD)
    }

    /// Whether the physical erase block was marked bad at the factory
    /// (the status that shifts the MTD partition layout).
    pub fn is_factory_bad(&self, peb: u32) -> bool {
        self.entries.get(peb as usize) == Some(&BLOCK_FACTORY_BAD)
    }

    /// Whether the table marks any block bad.
    pub fn has_any_bad_blocks(&self) -> bool {
        self.entries.iter().any(|&s| s != BLOCK_GOOD)
    }

    /// Number of good (logical) bytes in the physical range.
    pub fn good_bytes_in(&self, start_off: u32, phys_len: u32) -> Result<u32> {
        validate_range(start_off, phys_len, "BBT range")?;
        let mut good = 0u32;
        for peb in (start_off / PEB_SIZE)..((start_off + phys_len) / PEB_SIZE) {
            if !self.is_bad(peb) {
                good = good
                    .checked_add(PEB_SIZE)
                    .ok_or_else(|| Error::InvalidArgument("BBT byte count overflow".into()))?;
            }
        }
        Ok(good)
    }

    /// Factory-only variant of the MTD partition layout. The application
    /// validates this against the live store sizes before using it.
    pub fn resolve_partitions(
        &self,
        nominal: &[(String, u32, u32)],
        nand_size: u32,
    ) -> Result<Vec<ResolvedPartition>> {
        self.resolve_layout(nominal, nand_size, false)
    }

    /// Discrete boot fixes both bootloader and TPL, including their bad
    /// blocks. The normal partition loop in aml_nand_add_partition may
    /// compensate all non-zero _block_isbad results, including used-bad.
    pub fn resolve_layout(
        &self,
        nominal: &[(String, u32, u32)],
        nand_size: u32,
        compensate_used: bool,
    ) -> Result<Vec<ResolvedPartition>> {
        if nominal.len() < 2 {
            return Err(Error::InvalidArgument(
                "nominal partition map must have bootloader and data".into(),
            ));
        }
        if nand_size == 0
            || !nand_size.is_multiple_of(PEB_SIZE)
            || nand_size > NAND_SIZE
            || nand_size / PEB_SIZE > BLOCK_COUNT as u32
        {
            return Err(Error::InvalidArgument(format!(
                "invalid NAND size {nand_size:#x} for BBT resolution"
            )));
        }
        let mut out = Vec::with_capacity(nominal.len());
        let (boot_name, boot_off, boot_phys) = &nominal[0];
        if *boot_off != 0 {
            return Err(Error::InvalidArgument(format!(
                "partition {boot_name} does not start at zero"
            )));
        }
        let boot_logical = self.good_bytes_in(*boot_off, *boot_phys)?;
        out.push(ResolvedPartition {
            name: boot_name.clone(),
            off: *boot_off,
            physical_size: *boot_phys,
            logical_size: boot_logical,
        });

        let mut cur_off = nominal[1].1;
        if !cur_off.is_multiple_of(PEB_SIZE) || cur_off > nand_size {
            return Err(Error::InvalidArgument(format!(
                "nominal partition start {cur_off:#x} is not PEB-aligned or is past NAND"
            )));
        }
        let last_index = nominal.len() - 1;
        for (name, _nom_off, nom_size) in nominal.iter().take(last_index).skip(1) {
            if *nom_size == 0 || !nom_size.is_multiple_of(PEB_SIZE) {
                return Err(Error::InvalidArgument(format!(
                    "partition {name}: nominal size {nom_size:#x} is not a positive PEB multiple"
                )));
            }
            let start_off = cur_off;
            let target_pebs = *nom_size / PEB_SIZE;
            let mut counted = 0u32;
            while counted < target_pebs {
                if cur_off
                    .checked_add(PEB_SIZE)
                    .is_none_or(|end| end > nand_size)
                {
                    return Err(Error::InvalidArgument(format!(
                        "partition {name}: nominal capacity overflows NAND at {cur_off:#x}"
                    )));
                }
                let peb = cur_off / PEB_SIZE;
                if name == "tpl"
                    || !(self.is_factory_bad(peb) || compensate_used && self.is_bad(peb))
                {
                    counted += 1;
                }
                cur_off += PEB_SIZE;
            }
            let physical_size = cur_off - start_off;
            let logical_size = self.good_bytes_in(start_off, physical_size)?;
            out.push(ResolvedPartition {
                name: name.clone(),
                off: start_off,
                physical_size,
                logical_size,
            });
        }

        let (last_name, _nom_off, _nom_size) = &nominal[last_index];
        let start_off = cur_off;
        let physical_size = nand_size.checked_sub(start_off).ok_or_else(|| {
            Error::InvalidArgument("last partition starts past the NAND end".into())
        })?;
        if physical_size == 0 || !physical_size.is_multiple_of(PEB_SIZE) {
            return Err(Error::InvalidArgument(format!(
                "partition {last_name}: invalid physical size {physical_size:#x}"
            )));
        }
        let logical_size = self.good_bytes_in(start_off, physical_size)?;
        out.push(ResolvedPartition {
            name: last_name.clone(),
            off: start_off,
            physical_size,
            logical_size,
        });

        // Final shape validation: strictly ordered, non-overlapping,
        // PEB-aligned, non-zero logical capacities, covering the NAND.
        let mut prev_end: Option<u32> = None;
        let mut prev_off: Option<u32> = None;
        for p in &out {
            if !p.off.is_multiple_of(PEB_SIZE) || !p.physical_size.is_multiple_of(PEB_SIZE) {
                return Err(Error::InvalidArgument(format!(
                    "partition {} is not PEB-aligned",
                    p.name
                )));
            }
            if p.logical_size == 0 {
                return Err(Error::InvalidArgument(format!(
                    "partition {} has no good blocks",
                    p.name
                )));
            }
            let end = p.off.checked_add(p.physical_size).ok_or_else(|| {
                Error::InvalidArgument(format!("partition {} overflows NAND", p.name))
            })?;
            if prev_end.is_some_and(|pe| p.off < pe) {
                return Err(Error::InvalidArgument(format!(
                    "partition {} overlaps the previous partition",
                    p.name
                )));
            }
            if prev_off.is_some_and(|po| p.off <= po) {
                return Err(Error::InvalidArgument(format!(
                    "partition {} is out of order",
                    p.name
                )));
            }
            prev_end = Some(end);
            prev_off = Some(p.off);
        }
        if prev_end != Some(nand_size) {
            return Err(Error::InvalidArgument(
                "resolved partitions do not cover the NAND".into(),
            ));
        }
        Ok(out)
    }

    /// Map a logical byte range of a physical partition to contiguous
    /// good-PEB physical runs, each at most `max_run_bytes` long.
    pub fn good_runs(
        &self,
        part_off: u32,
        part_phys_len: u32,
        logical_start: u32,
        logical_len: u32,
        max_run_bytes: u32,
    ) -> Result<Vec<PhysicalRun>> {
        validate_range(part_off, part_phys_len, "partition")?;
        let page = PAGE_SIZE;
        if max_run_bytes == 0 || !max_run_bytes.is_multiple_of(page) {
            return Err(Error::InvalidArgument(format!(
                "max run size {max_run_bytes:#x} is not a positive page multiple"
            )));
        }
        if !logical_start.is_multiple_of(page) || !logical_len.is_multiple_of(page) {
            return Err(Error::InvalidArgument(
                "logical range is not page-aligned".into(),
            ));
        }
        let logical_end = logical_start
            .checked_add(logical_len)
            .ok_or_else(|| Error::InvalidArgument("logical range overflow".into()))?;
        let capacity = self.good_bytes_in(part_off, part_phys_len)?;
        if logical_end > capacity {
            return Err(Error::InvalidArgument(format!(
                "logical range {logical_start:#x}+{logical_len:#x} exceeds capacity {capacity:#x}"
            )));
        }
        let mut runs: Vec<PhysicalRun> = Vec::new();
        let mut logical_base = 0u32;
        for peb in (part_off / PEB_SIZE)..((part_off + part_phys_len) / PEB_SIZE) {
            if self.is_bad(peb) {
                continue;
            }
            let peb_logical_end = logical_base
                .checked_add(PEB_SIZE)
                .ok_or_else(|| Error::InvalidArgument("partition logical size overflow".into()))?;
            let start = logical_base.max(logical_start);
            let end = peb_logical_end.min(logical_end);
            if start < end {
                let phys_base = peb * PEB_SIZE;
                let mut cursor_logical = start;
                let mut cursor_phys = phys_base + (start - logical_base);
                let mut left = end - start;
                while left > 0 {
                    let len = left.min(max_run_bytes);
                    let merge = runs.last_mut().is_some_and(|last| {
                        last.phys_off.checked_add(last.len) == Some(cursor_phys)
                            && last.logical_off.checked_add(last.len) == Some(cursor_logical)
                            && last
                                .len
                                .checked_add(len)
                                .is_some_and(|n| n <= max_run_bytes)
                    });
                    if merge {
                        let last = runs.last_mut().expect("checked above");
                        last.len += len;
                    } else {
                        runs.push(PhysicalRun {
                            phys_off: cursor_phys,
                            logical_off: cursor_logical,
                            len,
                        });
                    }
                    cursor_logical += len;
                    cursor_phys += len;
                    left -= len;
                }
            }
            logical_base = peb_logical_end;
        }
        if logical_end > logical_base {
            return Err(Error::InvalidArgument(
                "logical range exceeds the good bytes of the partition".into(),
            ));
        }
        Ok(runs)
    }
}

fn validate_range(start_off: u32, phys_len: u32, what: &str) -> Result<()> {
    if !start_off.is_multiple_of(PEB_SIZE)
        || phys_len == 0
        || !phys_len.is_multiple_of(PEB_SIZE)
        || start_off
            .checked_add(phys_len)
            .is_none_or(|end| end > NAND_SIZE)
    {
        return Err(Error::InvalidArgument(format!(
            "{what} {start_off:#x}+{phys_len:#x} is misaligned or outside NAND"
        )));
    }
    Ok(())
}

/// One physical partition after factory-bad-block shifting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPartition {
    pub name: String,
    pub off: u32,
    pub physical_size: u32,
    pub logical_size: u32,
}

/// A contiguous physical run that carries a contiguous logical byte
/// range (no bad PEB inside).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRun {
    pub phys_off: u32,
    pub logical_off: u32,
    pub len: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peb_page(entries: &[u8]) -> Vec<u8> {
        assert_eq!(entries.len(), BLOCK_COUNT);
        entries.to_vec()
    }

    fn rsv_with_copies(copies: &[&[u8]]) -> Vec<u8> {
        let mut raw = vec![0xFFu8; BBT_RSV_LEN as usize];
        for (i, copy) in copies.iter().enumerate() {
            raw[i * PEB_SIZE as usize..i * PEB_SIZE as usize + copy.len()].copy_from_slice(copy);
        }
        raw
    }

    fn table_with(entries: &[(u32, u8)]) -> BadBlockTable {
        let mut t = BadBlockTable::empty();
        for &(peb, status) in entries {
            t.entries[peb as usize] = status;
        }
        t
    }

    fn nominal_mini() -> Vec<(String, u32, u32)> {
        crate::PARTITIONS
            .iter()
            .map(|(n, o, s)| (n.to_string(), *o, *s))
            .collect()
    }

    #[test]
    fn parse_all_good_table() {
        let entries = vec![0u8; BLOCK_COUNT];
        let raw = rsv_with_copies(&[&peb_page(&entries)]);
        let bbt = BadBlockTable::parse_rsv(&raw).unwrap();
        assert!(!bbt.has_any_bad_blocks());
        assert_eq!(bbt, BadBlockTable::empty());
    }

    #[test]
    fn parse_six_factory_bad_blocks() {
        let mut entries = vec![0u8; BLOCK_COUNT];
        for peb in [290, 1373, 1536, 1537, 1850, 1912] {
            entries[peb] = BLOCK_FACTORY_BAD;
        }
        let raw = rsv_with_copies(&[&peb_page(&entries)]);
        let bbt = BadBlockTable::parse_rsv(&raw).unwrap();
        assert!(bbt.has_any_bad_blocks());
        for peb in [290, 1373, 1536, 1537, 1850, 1912] {
            assert!(bbt.is_bad(peb));
            assert!(bbt.is_factory_bad(peb));
        }
        assert!(!bbt.is_bad(291));
    }

    #[test]
    fn parse_takes_last_page_of_a_contiguous_prefix() {
        let mut page0 = vec![0u8; BLOCK_COUNT];
        page0[10] = BLOCK_FACTORY_BAD;
        // Later copy keeps the factory-bad bit unchanged but records a
        // newly used-bad block; the last valid page is taken.
        let mut page1 = page0.clone();
        page1[20] = BLOCK_USED_BAD;
        let mut raw = vec![0xFFu8; PEB_SIZE as usize];
        raw[..PAGE_SIZE as usize].copy_from_slice(&page0);
        raw[PAGE_SIZE as usize..2 * PAGE_SIZE as usize].copy_from_slice(&page1);
        let bbt = BadBlockTable::parse_rsv(&raw).unwrap();
        assert!(bbt.is_factory_bad(10));
        assert!(bbt.is_bad(20));
        assert!(!bbt.is_factory_bad(20));
    }

    #[test]
    fn parse_rejects_factory_bad_marker_changes_within_a_peb() {
        let mut page0 = vec![0u8; BLOCK_COUNT];
        page0[10] = BLOCK_FACTORY_BAD;
        let removed = vec![0u8; BLOCK_COUNT];
        let mut added = page0.clone();
        added[20] = BLOCK_FACTORY_BAD;
        for second in [&removed, &added] {
            let mut raw = vec![0xFFu8; PEB_SIZE as usize];
            raw[..PAGE_SIZE as usize].copy_from_slice(&page0);
            raw[PAGE_SIZE as usize..2 * PAGE_SIZE as usize].copy_from_slice(second);
            assert!(BadBlockTable::parse_rsv(&raw).is_err());
        }
        // Identical factory masks across multiple pages are accepted.
        let mut raw = vec![0xFFu8; PEB_SIZE as usize];
        raw[..PAGE_SIZE as usize].copy_from_slice(&page0);
        raw[PAGE_SIZE as usize..2 * PAGE_SIZE as usize].copy_from_slice(&page0);
        let bbt = BadBlockTable::parse_rsv(&raw).unwrap();
        assert!(bbt.is_factory_bad(10));
    }

    #[test]
    fn parse_rejects_torn_gapped_and_corrupt_pebs() {
        let good = vec![0u8; BLOCK_COUNT];
        // valid page after an erased page in the same PEB
        let mut torn = vec![0xFFu8; PEB_SIZE as usize];
        torn[PAGE_SIZE as usize..2 * PAGE_SIZE as usize].copy_from_slice(&good);
        assert!(BadBlockTable::parse_rsv(&torn).is_err());
        // invalid status byte
        let mut bad_status = good.clone();
        bad_status[0] = MAX_VALID_STATUS + 1;
        let raw = rsv_with_copies(&[&bad_status]);
        assert!(BadBlockTable::parse_rsv(&raw).is_err());
        // too many non-zero bytes
        let dense = vec![1u8; BLOCK_COUNT];
        let raw = rsv_with_copies(&[&dense]);
        assert!(BadBlockTable::parse_rsv(&raw).is_err());
    }

    #[test]
    fn parse_rejects_empty_all_ff_and_conflicting_copies() {
        assert!(BadBlockTable::parse_rsv(&[]).is_err());
        assert!(BadBlockTable::parse_rsv(&vec![0xFFu8; PEB_SIZE as usize]).is_err());
        let a = vec![0u8; BLOCK_COUNT];
        let mut b = a.clone();
        b[290] = BLOCK_FACTORY_BAD;
        let raw = rsv_with_copies(&[&a, &b]);
        assert!(BadBlockTable::parse_rsv(&raw).is_err());
        // identical copies in multiple PEBs are fine
        let raw = rsv_with_copies(&[&a, &a]);
        assert_eq!(BadBlockTable::parse_rsv(&raw).unwrap().entries, a);
    }

    #[test]
    fn resolve_no_bad_blocks_matches_nominal() {
        let nominal = nominal_mini();
        let bbt = BadBlockTable::empty();
        let resolved = bbt.resolve_partitions(&nominal, NAND_SIZE).unwrap();
        assert_eq!(resolved.len(), nominal.len());
        for (p, (n, o, s)) in resolved.iter().zip(&nominal) {
            assert_eq!(&p.name, n);
            assert_eq!((p.off, p.physical_size, p.logical_size), (*o, *s, *s));
        }
    }

    #[test]
    fn resolve_six_factory_bad_blocks_matches_rev6_layout() {
        let nominal = nominal_mini();
        let bbt = table_with(&[
            (290, BLOCK_FACTORY_BAD),
            (1373, BLOCK_FACTORY_BAD),
            (1536, BLOCK_FACTORY_BAD),
            (1537, BLOCK_FACTORY_BAD),
            (1850, BLOCK_FACTORY_BAD),
            (1912, BLOCK_FACTORY_BAD),
        ]);
        let resolved = bbt.resolve_partitions(&nominal, NAND_SIZE).unwrap();
        let by = |n: &str| resolved.iter().find(|p| p.name == n).unwrap();
        assert_eq!(
            (by("boot_b").off, by("boot_b").physical_size),
            (0x0220_0000, 0x0102_0000)
        );
        assert_eq!(
            (by("system_a").off, by("system_a").physical_size),
            (0x0322_0000, 0x0400_0000)
        );
        assert_eq!(
            (by("system_b").off, by("system_b").physical_size),
            (0x0722_0000, 0x0402_0000)
        );
        let data = by("data");
        assert_eq!((data.off, data.physical_size), (0x0b24_0000, 0x04dc_0000));
        assert_eq!(data.logical_size, 81_002_496);
        assert_eq!(by("boot_b").logical_size, 0x0100_0000);
        assert_eq!(by("system_b").logical_size, 0x0400_0000);
    }

    #[test]
    fn resolve_iterates_when_an_added_peb_is_also_factory_bad() {
        let nominal = vec![
            ("bootloader".to_string(), 0, 2 * PEB_SIZE),
            ("tpl".to_string(), 4 * PEB_SIZE, 2 * PEB_SIZE),
            ("misc".to_string(), 6 * PEB_SIZE, 2 * PEB_SIZE),
            ("data".to_string(), 8 * PEB_SIZE, 0),
        ];
        // Factory-bad PEB 4 does not move misc. PEBs 6, 8 and 9
        // force misc to grow until it includes good PEBs 7 and 10.
        let bbt = table_with(&[(4, 2), (6, 2), (8, 2), (9, 2)]);
        let r = bbt.resolve_partitions(&nominal, 16 * PEB_SIZE).unwrap();
        assert_eq!(
            (r[1].physical_size, r[1].logical_size),
            (2 * PEB_SIZE, PEB_SIZE)
        );
        assert_eq!((r[2].off, r[2].physical_size), (6 * PEB_SIZE, 5 * PEB_SIZE));
        assert_eq!(r[3].off, 11 * PEB_SIZE);
    }

    #[test]
    fn mini_data_boundaries_and_last_peb() {
        for (extra, start) in [(vec![], 1424), (vec![738], 1425), (vec![219, 221], 1426)] {
            let entries: Vec<_> = extra
                .into_iter()
                .chain([1536, 1537])
                .map(|i| (i, 2))
                .collect();
            let bbt = table_with(&entries);
            let layout = bbt.resolve_partitions(&nominal_mini(), NAND_SIZE).unwrap();
            let data = layout.last().unwrap();
            assert_eq!(data.off, start * PEB_SIZE);
            assert_eq!(data.logical_size, (2046 - start) * PEB_SIZE);
            let runs = bbt
                .good_runs(
                    data.off,
                    data.physical_size,
                    0,
                    data.logical_size,
                    8 * PEB_SIZE,
                )
                .unwrap();
            let pebs: Vec<_> = runs
                .iter()
                .flat_map(|r| r.phys_off / PEB_SIZE..(r.phys_off + r.len) / PEB_SIZE)
                .collect();
            assert_eq!(pebs, (start..1536).chain(1538..2048).collect::<Vec<_>>());
        }
    }

    #[test]
    fn used_bad_shrinks_logical_capacity_without_shifting_layout() {
        let nominal = vec![
            ("bootloader".to_string(), 0, 2 * PEB_SIZE),
            ("tpl".to_string(), 4 * PEB_SIZE, 2 * PEB_SIZE),
            ("data".to_string(), 6 * PEB_SIZE, 0),
        ];
        let bbt = table_with(&[(4, BLOCK_USED_BAD)]);
        let resolved = bbt.resolve_partitions(&nominal, 8 * PEB_SIZE).unwrap();
        assert!(bbt.is_bad(4));
        assert!(!bbt.is_factory_bad(4));
        let tpl = &resolved[1];
        assert_eq!(tpl.off, 4 * PEB_SIZE);
        assert_eq!(tpl.physical_size, 2 * PEB_SIZE);
        assert_eq!(tpl.logical_size, PEB_SIZE);
        let data = &resolved[2];
        assert_eq!(data.off, 6 * PEB_SIZE);
        assert_eq!(data.physical_size, 2 * PEB_SIZE);
        assert_eq!(data.logical_size, 2 * PEB_SIZE);
    }

    #[test]
    fn resolve_rejects_overflow_past_nand() {
        let nominal = vec![
            ("bootloader".to_string(), 0, 2 * PEB_SIZE),
            ("tpl".to_string(), 4 * PEB_SIZE, 10 * PEB_SIZE),
            ("data".to_string(), 14 * PEB_SIZE, 0),
        ];
        let bbt = BadBlockTable::empty();
        assert!(bbt.resolve_partitions(&nominal, 8 * PEB_SIZE).is_err());
    }

    #[test]
    fn good_runs_maps_bad_blocks_boundaries_and_consecutive_bad() {
        // 8 PEB partition starting at PEB 4; bad at 4 (start), 6 (middle),
        // 7+8 consecutive, 11 (last). good PEBs: 5, 9, 10.
        let bbt = table_with(&[
            (4, BLOCK_FACTORY_BAD),
            (6, BLOCK_FACTORY_BAD),
            (7, BLOCK_FACTORY_BAD),
            (8, BLOCK_FACTORY_BAD),
            (11, BLOCK_FACTORY_BAD),
        ]);
        let off = 4 * PEB_SIZE;
        let phys = 8 * PEB_SIZE;
        assert_eq!(bbt.good_bytes_in(off, phys).unwrap(), 3 * PEB_SIZE);
        let runs = bbt
            .good_runs(off, phys, 0, 3 * PEB_SIZE, 2 * PEB_SIZE)
            .unwrap();
        assert_eq!(
            runs,
            vec![
                PhysicalRun {
                    phys_off: 5 * PEB_SIZE,
                    logical_off: 0,
                    len: PEB_SIZE
                },
                PhysicalRun {
                    phys_off: 9 * PEB_SIZE,
                    logical_off: PEB_SIZE,
                    len: 2 * PEB_SIZE
                },
            ]
        );
        // every run stays inside the partition and never covers a bad PEB
        for r in &runs {
            assert!(r.phys_off >= off && r.phys_off + r.len <= off + phys);
            for peb in (r.phys_off / PEB_SIZE)..((r.phys_off + r.len) / PEB_SIZE) {
                assert!(!bbt.is_bad(peb));
            }
        }
    }

    #[test]
    fn good_runs_handles_intra_peb_resume_and_chunk_boundaries() {
        // Partition PEBs 16..20 with PEB 17 bad: logical PEB 0 -> phys
        // 16, logical PEB 1 -> phys 18, logical PEB 2 -> phys 19.
        let bbt = table_with(&[(17, BLOCK_FACTORY_BAD)]);
        let off = 16 * PEB_SIZE;
        let phys = 4 * PEB_SIZE;
        assert_eq!(bbt.good_bytes_in(off, phys).unwrap(), 3 * PEB_SIZE);
        let logical_start = PEB_SIZE + 0x1_0000;
        let len = 2 * 0x1_0000;
        let runs = bbt
            .good_runs(off, phys, logical_start, len, 0x1_0000)
            .unwrap();
        assert_eq!(
            runs,
            vec![
                PhysicalRun {
                    phys_off: 18 * PEB_SIZE + 0x1_0000,
                    logical_off: logical_start,
                    len: 0x1_0000,
                },
                PhysicalRun {
                    phys_off: 19 * PEB_SIZE,
                    logical_off: 2 * PEB_SIZE,
                    len: 0x1_0000,
                },
            ]
        );
        // With a larger max run the two adjacent physical pieces merge.
        let merged = bbt
            .good_runs(off, phys, logical_start, len, PEB_SIZE)
            .unwrap();
        assert_eq!(
            merged,
            vec![PhysicalRun {
                phys_off: 18 * PEB_SIZE + 0x1_0000,
                logical_off: logical_start,
                len: 2 * 0x1_0000,
            }]
        );
    }

    #[test]
    fn good_runs_splits_at_a_bad_peb_on_a_chunk_boundary() {
        // Partition PEBs 8..12, bad PEB 10 is exactly at the 2-PEB chunk
        // boundary for max_run_bytes = 2 PEBs.
        let bbt = table_with(&[(10, BLOCK_FACTORY_BAD)]);
        let off = 8 * PEB_SIZE;
        let phys = 4 * PEB_SIZE;
        let runs = bbt
            .good_runs(off, phys, 0, 3 * PEB_SIZE, 2 * PEB_SIZE)
            .unwrap();
        assert_eq!(
            runs,
            vec![
                PhysicalRun {
                    phys_off: 8 * PEB_SIZE,
                    logical_off: 0,
                    len: 2 * PEB_SIZE,
                },
                PhysicalRun {
                    phys_off: 11 * PEB_SIZE,
                    logical_off: 2 * PEB_SIZE,
                    len: PEB_SIZE,
                },
            ]
        );
    }

    #[test]
    fn good_runs_rejects_overflows_and_insufficient_capacity() {
        let bbt = table_with(&[(2, BLOCK_FACTORY_BAD)]);
        let off = 0u32;
        let phys = 4 * PEB_SIZE;
        assert_eq!(bbt.good_bytes_in(off, phys).unwrap(), 3 * PEB_SIZE);
        // asking for more bytes than the good capacity
        assert!(
            bbt.good_runs(off, phys, 0, 3 * PEB_SIZE + PAGE_SIZE, PEB_SIZE)
                .is_err()
        );
        // logical end overflow
        assert!(
            bbt.good_runs(off, phys, u32::MAX - 0xFFF, PAGE_SIZE, PEB_SIZE)
                .is_err()
        );
        // unaligned logical start / physical range
        assert!(bbt.good_runs(off, phys, 512, PAGE_SIZE, PEB_SIZE).is_err());
        assert!(
            bbt.good_runs(off, phys + 512, 0, PAGE_SIZE, PEB_SIZE)
                .is_err()
        );
        // max_run_bytes must be page-aligned and non-zero
        assert!(bbt.good_runs(off, phys, 0, PAGE_SIZE, 0).is_err());
        assert!(bbt.good_runs(off, phys, 0, PAGE_SIZE, 512).is_err());
    }
}
