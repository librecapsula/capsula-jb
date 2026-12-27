//! BBT and good-run read path over the mock transport.

use amlogic::bbt::{
    BBT_RSV_LEN, BBT_RSV_OFF, BLOCK_COUNT, BLOCK_FACTORY_BAD, BadBlockTable, PEB_SIZE,
};
use amlogic::{AmlogicSession, Error, MockTransport, RAM_SCRATCH, Step, nand, req};

fn command(text: &str) -> Vec<u8> {
    let mut payload = vec![0u8; 64];
    payload[..text.len()].copy_from_slice(text.as_bytes());
    payload
}

fn cmd(text: &str) -> Vec<Step> {
    vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command(text)),
        Step::BulkIn(b"success\0".to_vec()),
    ]
}

fn failed_cmd(text: &str) -> Vec<Step> {
    vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command(text)),
        Step::BulkIn(b"failed:\0".to_vec()),
    ]
}

fn id() -> Vec<Step> {
    vec![Step::ControlIn(req::IDENTIFY_HOST, 0, 0, vec![0, 7, 0, 16])]
}

fn uploaded_bytes(data: &[u8]) -> Vec<Step> {
    let mut steps = cmd(&format!(
        "upload mem {RAM_SCRATCH:#x} normal {:#x}",
        data.len()
    ));
    let mut rest = data;
    while !rest.is_empty() {
        let n = rest.len().min(65536);
        let chunk = &rest[..n];
        let mut head = vec![0u8; 16];
        head[0..4].copy_from_slice(&0xefe8u32.to_le_bytes());
        head[4..8].copy_from_slice(&(n as u32).to_le_bytes());
        steps.push(Step::ControlIn(
            req::READ_MEDIA,
            4096,
            n.div_ceil(4096) as u16,
            head,
        ));
        steps.push(Step::BulkIn(chunk.to_vec()));
        rest = &rest[n..];
    }
    steps
}

fn session(steps: Vec<Step>) -> AmlogicSession<MockTransport> {
    AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02)
}

fn raw_bbt_with(entries: &[(usize, u8)]) -> Vec<u8> {
    let mut table = vec![0u8; BLOCK_COUNT];
    for &(peb, status) in entries {
        table[peb] = status;
    }
    let mut raw = vec![0xFFu8; BBT_RSV_LEN as usize];
    raw[..BLOCK_COUNT].copy_from_slice(&table);
    raw
}

#[test]
fn read_bbt_reads_each_peb_and_accepts_erased_pebs() {
    let len = PEB_SIZE as usize;
    let raw = raw_bbt_with(&[(290, BLOCK_FACTORY_BAD), (1536, BLOCK_FACTORY_BAD)]);
    let peb0 = &raw[..len];
    let all_ff = vec![0xFFu8; len];
    let mut steps = Vec::new();
    for i in 0..4u32 {
        let off = BBT_RSV_OFF + i * PEB_SIZE;
        steps.extend(id());
        steps.extend(cmd(&format!("echo; mw.b {RAM_SCRATCH:#x} 0xa5 {len:#x}")));
        steps.extend(cmd(&format!(
            "echo; nand read {RAM_SCRATCH:#x} {off:#x} {len:#x}"
        )));
        let content = if i == 0 {
            peb0.to_vec()
        } else {
            all_ff.clone()
        };
        steps.extend(uploaded_bytes(&content));
    }
    let mut s = session(steps);
    let bbt = s.read_bbt().unwrap();
    assert!(bbt.is_bad(290));
    assert!(bbt.is_factory_bad(1536));
    assert!(!bbt.is_bad(291));
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn read_bbt_rejects_a_failed_reserved_peb_read() {
    let len = PEB_SIZE as usize;
    let mut steps = id();
    steps.extend(cmd(&format!("echo; mw.b {RAM_SCRATCH:#x} 0xa5 {len:#x}")));
    steps.extend(failed_cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} {BBT_RSV_OFF:#x} {len:#x}"
    )));
    let mut s = session(steps);
    let err = s.read_bbt().unwrap_err();
    assert!(
        matches!(err, Error::CommandFailed(ref m) if m.contains("failed:")),
        "{err}"
    );
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn read_bbt_propagates_transport_errors() {
    let len = PEB_SIZE as usize;
    let mut steps = id();
    steps.extend(cmd(&format!("echo; mw.b {RAM_SCRATCH:#x} 0xa5 {len:#x}")));
    steps.push(Step::ControlOut(
        req::BULKCMD,
        0,
        2,
        command(&format!(
            "echo; nand read {RAM_SCRATCH:#x} {BBT_RSV_OFF:#x} {len:#x}"
        )),
    ));
    steps.push(Step::BulkError("link gone".into()));
    let mut s = session(steps);
    let err = s.read_bbt().unwrap_err();
    assert!(
        matches!(err, Error::Usb(ref m) if m.contains("link gone")),
        "{err}"
    );
}

#[test]
fn read_nand_good_runs_uses_physical_offsets_across_a_bad_peb() {
    let mut entries = vec![0u8; BLOCK_COUNT];
    entries[65] = BLOCK_FACTORY_BAD;
    let table = BadBlockTable::from_entries(entries).unwrap();
    let part_off = 64 * PEB_SIZE;
    let part_phys = 3 * PEB_SIZE;
    let logical_len = 2 * PEB_SIZE;
    let run1 = vec![0x11u8; PEB_SIZE as usize];
    let run2 = vec![0x22u8; PEB_SIZE as usize];
    let mut steps = Vec::new();
    // logical PEB 0 -> physical PEB 64 (0x800000)
    steps.extend(id());
    steps.extend(cmd(&format!(
        "echo; mw.b {RAM_SCRATCH:#x} 0xa5 {PEB_SIZE:#x}"
    )));
    steps.extend(cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} {:#x} {PEB_SIZE:#x}",
        64 * PEB_SIZE
    )));
    steps.extend(uploaded_bytes(&run1));
    // logical PEB 1 -> physical PEB 66 (skipping bad PEB 65)
    steps.extend(id());
    steps.extend(cmd(&format!(
        "echo; mw.b {RAM_SCRATCH:#x} 0xa5 {PEB_SIZE:#x}"
    )));
    steps.extend(cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} {:#x} {PEB_SIZE:#x}",
        66 * PEB_SIZE
    )));
    steps.extend(uploaded_bytes(&run2));
    let mut s = session(steps);
    let mut out = Vec::new();
    let progress = std::cell::RefCell::new(Vec::new());
    let written = s
        .read_nand_good_runs(
            &table,
            part_off,
            part_phys,
            0,
            logical_len,
            &mut out,
            &|n| progress.borrow_mut().push(n),
        )
        .unwrap();
    assert_eq!(written, logical_len as usize);
    assert_eq!(&out[..run1.len()], &run1[..]);
    assert_eq!(&out[run1.len()..], &run2[..]);
    assert_eq!(
        *progress.borrow(),
        vec![PEB_SIZE as usize, 2 * PEB_SIZE as usize]
    );
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn read_nand_good_runs_treats_command_failed_as_error() {
    let entries = vec![0u8; BLOCK_COUNT];
    let table = BadBlockTable::from_entries(entries).unwrap();
    let part_off = 64 * PEB_SIZE;
    let mut steps = id();
    steps.extend(cmd(&format!(
        "echo; mw.b {RAM_SCRATCH:#x} 0xa5 {PEB_SIZE:#x}"
    )));
    steps.extend(failed_cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} {part_off:#x} {PEB_SIZE:#x}"
    )));
    let mut s = session(steps);
    let mut out = Vec::new();
    let err = s
        .read_nand_good_runs(&table, part_off, PEB_SIZE, 0, PEB_SIZE, &mut out, &|_| {})
        .unwrap_err();
    assert!(
        matches!(err, Error::CommandFailed(ref m) if m.contains("failed:")),
        "{err}"
    );
    assert!(out.is_empty());
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

fn header_read(off: u32, marker: u8, raw: &[u8]) -> Vec<Step> {
    let mut steps = id();
    steps.extend(cmd(&format!(
        "echo; mw.b {RAM_SCRATCH:#x} {marker:#x} 0x840"
    )));
    steps.extend(cmd(&format!(
        "echo; nand read.raw {RAM_SCRATCH:#x} {off:#x} 0x1"
    )));
    steps.extend(uploaded_bytes(raw));
    steps
}

#[test]
fn bl2_resume_uses_physical_copy_boundaries_and_removes_interleaved_oob() {
    // Resume one page before the first bad PEB. The next good page
    // starts copy #2 at physical page 128, logical page 64.
    let mut entries = vec![0; BLOCK_COUNT];
    entries[1] = BLOCK_FACTORY_BAD;
    let table = BadBlockTable::from_entries(entries).unwrap();
    let mut raw = Vec::new();
    let mut expected = vec![0xab; 2048];
    for sector in 1..=4 {
        raw.extend([sector; 512]);
        raw.extend([0xcc; 16]);
        expected.extend([sector; 512]);
    }
    expected.extend([0xcd; 2048]);
    let mut steps = id();
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x800"));
    steps.extend(cmd("echo; nand read 0x1080000 0x1f800 0x800"));
    steps.extend(uploaded_bytes(&[0xab; 2048]));
    steps.extend(header_read(0x40000, 0xa5, &raw));
    steps.extend(header_read(0x40000, 0x5a, &raw));
    steps.extend(id());
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x800"));
    steps.extend(cmd("echo; nand read 0x1080000 0x40800 0x800"));
    steps.extend(uploaded_bytes(&[0xcd; 2048]));
    let mut s = session(steps);
    let mut out = Vec::new();
    let progress = std::cell::RefCell::new(Vec::new());
    let n = s
        .read_bootloader(&table, 0x1f800, 3 * nand::PAGE_SIZE, &mut out, &|n| {
            progress.borrow_mut().push(n)
        })
        .unwrap();
    assert_eq!(out, expected);
    assert_eq!(n, expected.len());
    assert_eq!(*progress.borrow(), [2048, 4096, 6144]);
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn bl2_does_not_checkpoint_unstable_or_rejected_headers() {
    let mut rejected = id();
    rejected.extend(cmd("echo; mw.b 0x1080000 0xa5 0x840"));
    rejected.extend(failed_cmd("echo; nand read.raw 0x1080000 0x0 0x1"));
    let mut unstable = header_read(0, 0xa5, &[0xab; 2112]);
    let mut changed = [0xab; 2112];
    changed[528] ^= 1;
    unstable.extend(header_read(0, 0x5a, &changed));
    for steps in [rejected, unstable] {
        let mut s = session(steps);
        let mut out = Vec::new();
        let err = s
            .read_bootloader(
                &BadBlockTable::empty(),
                0,
                nand::PAGE_SIZE,
                &mut out,
                &|_| panic!("unexpected progress"),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            Error::CommandFailed(_) | Error::InvalidResponse(_)
        ));
        assert!(out.is_empty());
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }
}

#[test]
fn bl2_payload_rejection_never_falls_back_to_raw() {
    let mut steps = id();
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x3f800"));
    steps.extend(failed_cmd("echo; nand read 0x1080000 0x800 0x3f800"));
    let mut s = session(steps);
    let mut out = Vec::new();
    let err = s
        .read_bootloader(&BadBlockTable::empty(), 0x800, 0x3f800, &mut out, &|_| {})
        .unwrap_err();
    assert!(matches!(err, Error::CommandFailed(_)));
    assert!(out.is_empty());
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn good_runs_does_not_include_bad_blocks_and_validates_geometry() {
    let mut entries = vec![0u8; BLOCK_COUNT];
    entries[64] = BLOCK_FACTORY_BAD;
    entries[67] = BLOCK_FACTORY_BAD;
    let table = BadBlockTable::from_entries(entries).unwrap();
    let off = 64 * PEB_SIZE;
    let phys = 4 * PEB_SIZE;
    assert_eq!(table.good_bytes_in(off, phys).unwrap(), 2 * PEB_SIZE);
    let runs = table
        .good_runs(off, phys, 0, 2 * PEB_SIZE, PEB_SIZE)
        .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].phys_off, 65 * PEB_SIZE);
    assert_eq!(runs[1].phys_off, 66 * PEB_SIZE);
    for r in &runs {
        assert!(r.len <= PEB_SIZE);
        assert_eq!(r.len % nand::PAGE_SIZE, 0);
        assert!(r.phys_off >= off && r.phys_off + r.len <= off + phys);
    }
    assert!(
        table
            .good_runs(off, phys, 0, 3 * PEB_SIZE, PEB_SIZE)
            .is_err()
    );
}

#[test]
fn unchanged_marker_requires_confirmation_with_a_different_fill() {
    for confirmed in [true, false] {
        let mut steps = Vec::new();
        for marker in [0xa5, 0x5a] {
            steps.extend(id());
            steps.extend(cmd(&format!(
                "echo; mw.b {RAM_SCRATCH:#x} {marker:#x} {PEB_SIZE:#x}"
            )));
            steps.extend(cmd(&format!(
                "echo; nand read {RAM_SCRATCH:#x} 0x0 {PEB_SIZE:#x}"
            )));
            steps.extend(uploaded_bytes(&vec![
                if confirmed { 0xa5 } else { marker };
                PEB_SIZE as usize
            ]));
        }
        let mut s = session(steps);
        let mut out = Vec::new();
        let res = s.read_nand_good_runs(
            &BadBlockTable::empty(),
            0,
            PEB_SIZE,
            0,
            PEB_SIZE,
            &mut out,
            &|_| {},
        );
        assert_eq!(res.is_ok(), confirmed);
        assert_eq!(out.len(), if confirmed { PEB_SIZE as usize } else { 0 });
    }
}
