//! Wire-format tests of the Amlogic update protocol on MockTransport:
//! every step is checked byte-for-byte against the device side
//! (u-boot v2_burning usb_pcd.c) and pyamlboot.

use amlogic::req;
use amlogic::session::{BULK_REPLY_LEN, MEDIA_ACK_LEN, MEDIA_CHUNK};
use amlogic::{Error, Stage, Step};
use std::time::Duration;
pub mod common;
use common::{cmd, command, head, session};

/// identify: control IN 0x20, 8 bytes requested, reply parsed to SocId.
#[test]
fn identify_wire_format() {
    let mut s = session(vec![Step::ControlIn(
        req::IDENTIFY_HOST,
        0,
        0,
        vec![0x00, 0x20, 0x01, 0x10, 0, 0, 0, 0],
    )]);
    let id = s.identify().unwrap();
    assert_eq!(s.transport().last_timeout, Some(Duration::from_secs(5)));
    assert_eq!(id.stage(), Stage::Tpl);
    assert_eq!(id.version(), "0-32-1-16");
    assert!(s.transport().log[0].contains("ctrl-in 0x20 8b"));
}

#[test]
fn identify_rejects_zero_version() {
    let mut s = session(vec![Step::ControlIn(req::IDENTIFY_HOST, 0, 0, vec![0; 8])]);
    assert!(matches!(s.identify(), Err(Error::InvalidResponse(_))));
}

/// A four-byte BootROM reply is valid. Only TPL accepts the burning prime.
#[test]
fn bootrom_identification_does_not_send_burning_prime() {
    let mut s = session(vec![Step::ControlIn(
        req::IDENTIFY_HOST,
        0,
        0,
        vec![0, 9, 0, 0],
    )]);
    assert_eq!(s.identify_and_prime().unwrap().stage(), Stage::Ipl);
    assert_eq!(s.transport().pos, 1);
}

/// Simple memory write: wValue/wIndex carry the address, data rides the
/// EP0 stage; runs are chunked by 64.
#[test]
fn write_memory_chunks_wire_format() {
    let data: Vec<u8> = (0..100u8).collect();
    let mut steps = vec![];
    for (i, chunk) in data.chunks(64).enumerate() {
        let addr = 0xd9000010u32 + (i * 64) as u32;
        steps.push(Step::ControlOut(
            req::WRITE_MEM,
            (addr >> 16) as u16,
            addr as u16,
            chunk.to_vec(),
        ));
    }
    let mut s = session(steps);
    s.write_memory_chunks(0xd9000010, &data).unwrap();
    assert_eq!(s.transport().pos, 2); // both chunks consumed
}

/// Simple memory read: control IN 0x02 at the address.
#[test]
fn read_memory_wire_format() {
    let mut s = session(vec![Step::ControlIn(
        req::READ_MEM,
        0xc801,
        0x3c24,
        vec![0x11, 0x22, 0x33, 0x44],
    )]);
    let mut buf = [0u8; 4];
    let n = s.read_memory(0xc8013c24, &mut buf).unwrap();
    assert_eq!(n, 4);
    assert_eq!(buf, [0x11, 0x22, 0x33, 0x44]);
}

/// Run: 4-byte LE address in the EP0 data, keep-power flag ORed in.
#[test]
fn run_wire_format() {
    let mut s = session(vec![
        Step::ControlOut(
            req::RUN_IN_ADDR,
            0x0100,
            0x8000,
            0x01008010u32.to_le_bytes().to_vec(),
        ),
        Step::ControlOut(
            req::RUN_IN_ADDR,
            0x0100,
            0x8000,
            0x01008000u32.to_le_bytes().to_vec(),
        ),
    ]);
    s.run(0x01008000, true).unwrap();
    s.run(0x01008000, false).unwrap();
    assert_eq!(s.transport().last_timeout, Some(Duration::from_secs(50)));
}

/// Large write: control 0x11 with (block_len, block_count) and the
/// 16-byte head [addr, len], then the payload on bulk OUT.
#[test]
fn write_large_memory_wire_format() {
    let data: Vec<u8> = (0u32..0x200)
        .chain(0x200u32..0x400)
        .map(|b| b as u8)
        .chain([0x55])
        .collect();
    let mut s = session(vec![
        Step::ControlOut(req::WR_LARGE_MEM, 0x0200, 3, {
            let mut h = [0u8; 16];
            h[0..4].copy_from_slice(&0x01000000u32.to_le_bytes());
            h[4..8].copy_from_slice(&0x0401u32.to_le_bytes());
            h[8..12].copy_from_slice(&(amlogic::add_sum(&data) & 0xffff).to_le_bytes());
            h[12..16].copy_from_slice(&0x0200u32.to_le_bytes());
            h.to_vec()
        }),
        Step::BulkOut(data[..0x200].to_vec()),
        Step::BulkOut(data[0x200..0x400].to_vec()),
        // the final block MAY be shorter (§13.3); no zero padding
        Step::BulkOut(vec![0x55]),
    ]);
    s.write_large_memory(0x01000000, &data, 0x200).unwrap();
    assert_eq!(s.transport().pos, 4);
}

/// Large read: control 0x12 announces, payload arrives on bulk IN.
#[test]
fn read_large_memory_wire_format() {
    let mut s = session(vec![
        Step::ControlOut(req::RD_LARGE_MEM, 0x0200, 2, {
            let mut h = [0u8; 16];
            h[0..4].copy_from_slice(&0xd9000000u32.to_le_bytes());
            h[4..8].copy_from_slice(&0x0400u32.to_le_bytes());
            h[12..16].copy_from_slice(&0x0200u32.to_le_bytes());
            h.to_vec()
        }),
        Step::BulkIn(vec![0x11; 0x200]),
        Step::BulkIn(vec![0x22; 0x200]),
    ]);
    let mut buf = vec![0u8; 0x400];
    s.read_large_memory(0xd9000000, &mut buf, 0x200).unwrap();
    assert_eq!(&buf[..0x200], &vec![0x11; 0x200][..]);
    assert_eq!(&buf[0x200..], &vec![0x22; 0x200][..]);
}

/// §13.2: the length need not be a multiple of the block size; the last
/// block is short.
#[test]
fn read_large_memory_accepts_a_short_final_block() {
    let mut s = session(vec![
        Step::ControlOut(req::RD_LARGE_MEM, 0x0200, 3, {
            let mut h = [0u8; 16];
            h[0..4].copy_from_slice(&0xd9000000u32.to_le_bytes());
            h[4..8].copy_from_slice(&0x0401u32.to_le_bytes());
            h[12..16].copy_from_slice(&0x0200u32.to_le_bytes());
            h.to_vec()
        }),
        Step::BulkIn(vec![0x33; 0x200]),
        Step::BulkIn(vec![0x44; 0x200]),
        Step::BulkIn(vec![0x55]),
    ]);
    let mut buf = vec![0u8; 0x401];
    s.read_large_memory(0xd9000000, &mut buf, 0x200).unwrap();
    assert_eq!(&buf[..0x200], &vec![0x33; 0x200][..]);
    assert_eq!(&buf[0x200..0x400], &vec![0x44; 0x200][..]);
    assert_eq!(buf[0x400], 0x55);
}

/// bulkcmd: NUL-terminated string in the EP0 stage (wValue=0, wIndex=2),
/// 512-byte status on bulk IN; `success` is accepted, other text is an
/// error.
#[test]
fn bulk_cmd_wire_format() {
    let mut s = session(vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command("low_power")),
        Step::BulkIn({
            let mut r = vec![0u8; BULK_REPLY_LEN];
            r[..7].copy_from_slice(b"success");
            r
        }),
    ]);
    assert_eq!(s.bulk_cmd("low_power").unwrap(), "success");
    assert_eq!(s.transport().last_timeout, Some(Duration::from_secs(50)));
}

#[test]
fn bulk_cmd_error_text_surfaces() {
    let mut s = session(vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command("store rom_write x")),
        Step::BulkIn({
            let mut r = vec![0u8; BULK_REPLY_LEN];
            r[..9].copy_from_slice(b"FAILED: 1");
            r
        }),
    ]);
    let err = s.bulk_cmd("store rom_write x").unwrap_err();
    assert!(err.to_string().contains("FAILED: 1"));
}

/// Spec §14.1 uses zero-padded 64-byte EP0 frames on both channels.
#[test]
fn both_command_channels_allow_63_bytes_but_reject_truncation_before_usb() {
    let max = "x".repeat(63);
    let mut steps = cmd(&max);
    steps.extend([
        Step::ControlOut(req::TPL_CMD, 0, 1, command(&max)),
        Step::ControlIn(req::TPL_STAT, 0, 0, b"success\0".to_vec()),
    ]);
    let mut s = session(steps);
    assert_eq!(s.bulk_cmd(&max).unwrap(), "success");
    assert_eq!(s.tpl_cmd(&max).unwrap(), "success");
    assert_eq!(s.transport().last_timeout, Some(Duration::from_secs(60)));

    let mut s = session(vec![]);
    let long = "x".repeat(64);
    assert!(matches!(
        s.send_bulk_cmd(&long),
        Err(Error::CommandTooLong(_))
    ));
    assert!(matches!(s.tpl_cmd(&long), Err(Error::CommandTooLong(_))));
    assert!(matches!(
        s.send_bulk_cmd("echo\0ignored"),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        s.tpl_cmd("echo\0ignored"),
        Err(Error::InvalidArgument(_))
    ));
    assert!(s.transport().last_timeout.is_none());
}

/// Media write (download packet): the 32-byte head — attempt, length,
/// chunk index at 0x08, add_sum at 0x0c (the live gadget reads it in
/// this order, confirmed on the wire 2026-10-31: a swapped head is
/// rejected with «genSum … != org … at seq …»), then u16
/// checksum-algorithm id (0xef = add_sum) + u16 announced ack length.
fn media_head(data: &[u8], seq: u32, attempt: u32) -> Vec<u8> {
    let mut head = [0u8; 0x20];
    head[0..4].copy_from_slice(&attempt.to_le_bytes());
    head[4..8].copy_from_slice(&(data.len() as u32).to_le_bytes());
    head[8..12].copy_from_slice(&seq.to_le_bytes());
    head[12..16].copy_from_slice(&amlogic::add_sum(data).to_le_bytes());
    head[16..18].copy_from_slice(&0x00efu16.to_le_bytes());
    head[18..20].copy_from_slice(&0x0100u16.to_le_bytes());
    head.to_vec()
}

fn media_ack(text: &str) -> Vec<u8> {
    let mut reply = vec![0u8; MEDIA_ACK_LEN];
    reply[..text.len()].copy_from_slice(text.as_bytes());
    reply
}

#[test]
fn write_media_wire_format() {
    let data = vec![0x42u8; 512];
    let mut s = session(vec![
        Step::ControlOut(req::WRITE_MEDIA, 1, 0xffff, media_head(&data, 7, 0)),
        Step::BulkOut(data.clone()),
        Step::BulkIn(media_ack("OK!!")),
    ]);
    s.write_media(&data, 7).unwrap();
    assert_eq!(s.transport().pos, 3);
}

/// Retry a rejected checksum or a missing ack with the same chunk index
/// and an incremented attempt counter.
#[test]
fn write_media_retries_failed_acks() {
    let data = vec![1u8; 16];
    for failure in [
        Step::BulkIn(media_ack("0x: genSum 5 !=")),
        Step::BulkError("iokit death".into()),
        Step::BulkIn(vec![]),
    ] {
        let mut s = session(vec![
            Step::ControlOut(req::WRITE_MEDIA, 1, 0xffff, media_head(&data, 3, 0)),
            Step::BulkOut(data.clone()),
            failure,
            Step::ControlOut(req::WRITE_MEDIA, 1, 0xffff, media_head(&data, 3, 1)),
            Step::BulkOut(data.clone()),
            Step::BulkIn(media_ack("OK!!")),
        ]);
        s.write_media(&data, 3).unwrap();
        assert_eq!(s.transport().pos, 6);
    }
}

#[test]
fn write_media_rejects_after_three_attempts() {
    let data = vec![1u8; 16];
    let mut steps = Vec::new();
    for attempt in 0..3 {
        steps.extend([
            Step::ControlOut(req::WRITE_MEDIA, 1, 0xffff, media_head(&data, 0, attempt)),
            Step::BulkOut(data.clone()),
            Step::BulkIn(media_ack("0x: genSum 5 !=")),
        ]);
    }
    let mut s = session(steps);
    let err = s.write_media(&data, 0).unwrap_err();
    assert!(err.to_string().contains("genSum"));
    assert_eq!(s.transport().pos, 9);
}

/// Media streaming chunks a large buffer into MEDIA_CHUNK packets.
#[test]
fn write_media_all_chunks() {
    let data = vec![0x77u8; MEDIA_CHUNK + 128];
    let mut steps = vec![];
    for (seq, part) in [(0u32, &data[..MEDIA_CHUNK]), (1u32, &data[MEDIA_CHUNK..])] {
        steps.push(Step::ControlOut(
            req::WRITE_MEDIA,
            1,
            0xffff,
            media_head(part, seq, 0),
        ));
        steps.push(Step::BulkOut(part.to_vec()));
        steps.push(Step::BulkIn(media_ack("OK!!")));
    }
    let mut s = session(steps);
    s.write_media_all(&data).unwrap();
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

/// Upload burst: 16-byte EP0 head announces the burst size (device
/// slot, min(left, 64 KiB) — usb_pcd.c), payload of EXACTLY the
/// announced size follows on bulk IN; wValue/wIndex are ignored.
#[test]
fn upload_fetch_wire_format() {
    let mut s = session(vec![
        Step::ControlIn(req::READ_MEDIA, 0x1000, 8, head(4)),
        Step::BulkIn(0x12345678u32.to_le_bytes().to_vec()),
    ]);
    // The hint sets wIndex, but the four bytes announced in the head
    // are the entire burst. An overread would exhaust the script.
    let (data, h) = s.upload_fetch(0x8000).unwrap();
    assert_eq!(data, 0x12345678u32.to_le_bytes());
    assert_eq!(&h[4..8], &4u32.to_le_bytes());
    assert!(s.transport().log[0].contains("ctrl-in 0x33"));
    assert_eq!(s.transport().pos, 2);
}

/// fill memory: pairs of (addr, value) LE words in the EP0 stage.
#[test]
fn fill_memory_wire_format() {
    let mut s = session(vec![Step::ControlOut(req::FILL_MEM, 0, 0, {
        let mut d = Vec::new();
        d.extend_from_slice(&0xffd00000u32.to_le_bytes());
        d.extend_from_slice(&0x1234u32.to_le_bytes());
        d
    })]);
    s.fill_memory(&[(0xffd00000, 0x1234)]).unwrap();
    assert_eq!(s.transport().pos, 1);
}

/// Read DRAM with one arm and report cumulative progress across bursts.
#[test]
fn read_dram_one_arm() {
    let mut steps = cmd("upload mem 0x2000000 normal 0x10004");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 0x1000, 16, head(0x10000)),
        Step::BulkIn(vec![0x11; 0x10000]),
        Step::ControlIn(req::READ_MEDIA, 0x1000, 1, head(4)),
        Step::BulkIn(vec![0x22; 4]),
    ]);
    let mut s = session(steps);
    let progress = std::cell::RefCell::new(Vec::new());
    let data = s
        .read_dram(amlogic::ENV_ADDR, 0x10004, &|n| {
            progress.borrow_mut().push(n)
        })
        .unwrap();
    assert!(data[..0x10000].iter().all(|&b| b == 0x11));
    assert_eq!(&data[0x10000..], &[0x22; 4]);
    assert_eq!(*progress.borrow(), [0x10000, 0x10004]);
}

/// A SHORT status reply (a `Continue:34` tick or a short error text
/// arrives as a short packet) must be consumed without waiting for the
/// full 512-byte frame — blocking on read_exact here wedged the pipe
/// and killed the session (the session-killer of the earlier
/// revisions).
#[test]
fn bulk_cmd_short_reply_accepted() {
    let mut s = session(vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command("low_power")),
        Step::BulkIn(b"Continue:34\0".to_vec()),
        Step::BulkIn(b"success\0".to_vec()),
    ]);
    let status = s.bulk_cmd("low_power").unwrap();
    assert_eq!(status, "success");
}

/// The prime ignores reply text after the pipe answers. An empty packet
/// must re-read the reply without re-sending the command.
#[test]
fn prime_repolls_the_pipe_on_an_empty_status() {
    let mut s = session(vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command("echo")),
        Step::BulkIn(vec![]),
        Step::BulkIn(b"garbage\0".to_vec()),
    ]);
    s.prime().unwrap();
    assert_eq!(s.transport().pos, 3);
}

/// Password: wValue is the 16-bit sum of the bytes, wIndex 0, and the
/// data phase carries the plaintext bytes (spec §10).
#[test]
fn password_wire_format() {
    let password = b"secret";
    let mut s = session(vec![Step::ControlOut(
        req::PASSWORD,
        646, // byte sum of "secret"
        0,
        password.to_vec(),
    )]);
    s.send_password(password).unwrap();
    assert_eq!(s.transport().pos, 1);
    assert_eq!(s.transport().last_timeout, Some(Duration::from_secs(8)));
}

#[test]
fn password_length_is_checked_before_usb() {
    let mut s = session(vec![]);
    for password in [&[][..], &[0; 65]] {
        assert!(matches!(
            s.send_password(password),
            Err(Error::InvalidArgument(_))
        ));
    }
    assert!(s.transport().last_timeout.is_none());
}

/// A TPL that still reports PWD_REQ=1 must not be sent the prime
/// command; the caller needs to authenticate first.
#[test]
fn identify_and_prime_refuses_a_locked_tpl() {
    let mut s = session(vec![Step::ControlIn(
        req::IDENTIFY_HOST,
        0,
        0,
        vec![0, 7, 0, 16, 1, 0, 0, 0],
    )]);
    assert!(matches!(
        s.identify_and_prime(),
        Err(Error::PasswordRequired)
    ));
    assert_eq!(s.transport().pos, 1);
}

/// A short TPL reply and an already-authenticated TPL (PWD_REQ and
/// PWD_OK both set) need the same quick, sacrificial prime.
#[test]
fn unlocked_tpl_is_primed_with_a_short_deadline() {
    for reply in [vec![0, 7, 0, 16], vec![0, 7, 0, 16, 1, 1, 0, 0]] {
        let mut steps = vec![Step::ControlIn(req::IDENTIFY_HOST, 0, 0, reply)];
        steps.extend(cmd("echo"));
        let mut s = session(steps);
        assert_eq!(s.identify_and_prime().unwrap().stage(), Stage::Tpl);
        assert_eq!(s.transport().pos, 3);
        assert_eq!(s.transport().last_timeout, Some(Duration::from_secs(5)));
    }
}
