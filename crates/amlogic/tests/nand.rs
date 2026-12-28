use amlogic::{AmlogicSession, Error, RAM_SCRATCH, nand, req};
use amlogic::{MockTransport, Step};
pub mod common;
use common::{cmd, failed_cmd, head, id, session, uploaded_bytes};

fn read(
    s: &mut AmlogicSession<MockTransport>,
    off: u32,
    len: u32,
    raw: bool,
) -> amlogic::Result<Vec<u8>> {
    let mut out = Vec::new();
    let n = s.read_nand_range(off, len, raw, &mut out, &|_| {})?;
    assert_eq!(n, out.len());
    Ok(out)
}

#[test]
fn raw_geometry_includes_oob() {
    assert_eq!(nand::raw_bytes(0x800000).unwrap(), 0x840000);
    assert_eq!(nand::raw_bytes(0x10000000).unwrap(), 0x10800000);
    assert!(nand::raw_bytes(1).is_err());
}

#[test]
fn raw_read_uses_pages_not_bytes() {
    let mut steps = id();
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x1080"));
    steps.extend(cmd("echo; nand read.raw 0x1080000 0x800 0x2"));
    steps.extend(uploaded_bytes(&[0x37; 4224]));
    let mut s = session(steps);
    assert_eq!(read(&mut s, 0x800, 0x1000, true).unwrap(), vec![0x37; 4224]);
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn logical_read_uploads_region_once() {
    let mut steps = id();
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x80000"));
    steps.extend(cmd("echo; nand read 0x1080000 0x280000 0x80000"));
    let data: Vec<_> = (0..8u8)
        .flat_map(|i| std::iter::repeat_n(i, 65536))
        .collect();
    steps.extend(uploaded_bytes(&data));
    let mut s = session(steps);
    assert_eq!(read(&mut s, 0x280000, 0x80000, false).unwrap(), data);
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn nand_ranges_and_raw_alignment_are_checked_before_usb() {
    for (offset, len, raw) in [
        (0, 0, false),
        (0xfffff000, 0x2000, false),
        (0x10000000, 2048, false),
        (1, 2048, true),
        (0, 2049, true),
    ] {
        let mut s = session(vec![]);
        let result = read(&mut s, offset, len, raw);
        assert!(
            matches!(result, Err(Error::InvalidArgument(_))),
            "{offset} {len} {raw}"
        );
        assert_eq!(s.transport().pos, 0);
    }
}

#[test]
fn generic_ram_reads_still_cap_at_the_vendor_chunk() {
    let mut s = session(vec![]);
    assert!(s.upload_read(RAM_SCRATCH, 0x840000).is_err());
    assert!(s.transport().last_timeout.is_none());
    let mut s = session(uploaded_bytes(&vec![0x43; 0x800000]));
    let data = s.upload_read(RAM_SCRATCH, 0x800000).unwrap();
    assert_eq!(data.len(), 0x800000);
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn unchanged_sentinel_is_not_a_nand_capture() {
    let mut steps = id();
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x840"));
    steps.extend(cmd("echo; nand read.raw 0x1080000 0x0 0x1"));
    steps.extend(uploaded_bytes(&[0xa5; 2112]));
    let mut s = session(steps);
    let mut out = Vec::new();
    assert!(s.read_nand_range(0, 2048, true, &mut out, &|_| {}).is_err());
    assert!(out.is_empty());
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

/// A live A113X can skip a bad block and return real bytes with a
/// `failed:` status. Never trim a suffix that matches the RAM fill.
#[test]
fn failed_read_keeps_changed_stages_but_rejects_untouched_ram() {
    for suffix in [0, 1, 0x100, 0x200] {
        let mut payload = vec![0x42; 0x200];
        payload[0x200 - suffix..].fill(0xa5);
        let mut steps = id();
        steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x200"));
        steps.extend(failed_cmd("echo; nand read 0x1080000 0x0 0x200"));
        steps.extend(uploaded_bytes(&payload));
        let mut s = session(steps);
        let mut out = Vec::new();
        let progress = std::cell::RefCell::new(Vec::new());
        let res = s.read_nand_range(0, 0x200, false, &mut out, &|n| {
            progress.borrow_mut().push(n)
        });
        if suffix == 0x200 {
            assert!(matches!(res, Err(Error::CommandFailed(_))));
            assert!(out.is_empty());
            assert!(progress.borrow().is_empty());
        } else {
            assert_eq!(res.unwrap(), payload.len());
            assert_eq!(out, payload, "suffix={suffix}");
            assert_eq!(*progress.borrow(), [payload.len()]);
        }
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }
}

#[test]
fn failed_raw_read_preserves_oob_bytes() {
    let mut steps = id();
    steps.extend(cmd("echo; mw.b 0x1080000 0xa5 0x840"));
    steps.extend(failed_cmd("echo; nand read.raw 0x1080000 0x0 0x1"));
    steps.extend(uploaded_bytes(&[0x37; 2112]));
    let mut s = session(steps);
    assert_eq!(read(&mut s, 0, 2048, true).unwrap(), vec![0x37; 2112]);
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

/// A multi-stage read keeps the keepalive per stage and writes stages
/// to the sink as they complete.
#[test]
fn long_read_splits_into_stages_with_keepalive() {
    let len = nand::READ_STAGE_MAIN as u32 + 0x10_0000;
    let mut steps = Vec::new();
    // stage 1: full READ_STAGE_MAIN
    steps.extend(id());
    steps.extend(cmd(&format!(
        "echo; mw.b {RAM_SCRATCH:#x} 0xa5 {:#x}",
        nand::READ_STAGE_MAIN
    )));
    steps.extend(cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} 0x0 {:#x}",
        nand::READ_STAGE_MAIN
    )));
    steps.extend(uploaded_bytes(&vec![0x11; nand::READ_STAGE_MAIN]));
    // stage 2: tail of 1 MiB
    steps.extend(id());
    steps.extend(cmd(&format!("echo; mw.b {RAM_SCRATCH:#x} 0xa5 0x100000")));
    steps.extend(cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} {:#x} 0x100000",
        nand::READ_STAGE_MAIN
    )));
    steps.extend(uploaded_bytes(&vec![0x22; 0x10_0000]));
    let mut s = session(steps);
    let mut out = Vec::new();
    let progress = std::cell::RefCell::new(Vec::new());
    let n = s
        .read_nand_range(0, len, false, &mut out, &|p| progress.borrow_mut().push(p))
        .unwrap();
    assert_eq!(n, len as usize);
    assert_eq!(out.len(), n);
    assert!(out[..nand::READ_STAGE_MAIN].iter().all(|&b| b == 0x11));
    assert!(out[nand::READ_STAGE_MAIN..].iter().all(|&b| b == 0x22));
    assert_eq!(*progress.borrow(), [nand::READ_STAGE_MAIN, n]);
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

/// A transport error mid-stream still writes the received prefix of the
/// stage into the sink before propagating (checkpoint contract).
#[test]
fn transport_death_keeps_received_prefix() {
    let mut steps = id();
    steps.extend(cmd(&format!(
        "echo; mw.b {RAM_SCRATCH:#x} 0xa5 {:#x}",
        nand::READ_STAGE_MAIN
    )));
    steps.extend(cmd(&format!(
        "echo; nand read {RAM_SCRATCH:#x} 0x0 {:#x}",
        nand::READ_STAGE_MAIN
    )));
    // arm succeeds, then the stream dies after one burst
    steps.extend(cmd(&format!(
        "upload mem {RAM_SCRATCH:#x} normal {:#x}",
        nand::READ_STAGE_MAIN
    )));
    steps.push(Step::ControlIn(req::READ_MEDIA, 4096, 16, head(65536)));
    steps.push(Step::BulkIn(vec![0x55u8; 65536]));
    steps.push(Step::BulkError("killed".into()));
    let mut s = session(steps);
    let mut out = Vec::new();
    let err = s
        .read_nand_range(0, nand::READ_STAGE_MAIN as u32, false, &mut out, &|_| {})
        .unwrap_err();
    assert!(err.to_string().contains("killed"));
    assert_eq!(out, vec![0x55u8; 65536]);
}
