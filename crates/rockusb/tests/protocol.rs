//! Bit-exact loader CBW/CSW sequences after rock.c of xrock.

use rockusb::loader::{LoaderSession, RESET_SUBCODE_MASKROM, opcode};
use rockusb::mock::{MockTransport, Step, cbw, csw};

const EP_IN: u8 = 0x81;
const EP_OUT: u8 = 0x02;

#[test]
fn ready_checks_the_status_and_matching_reply_tag() {
    fn ready(reply: Vec<u8>) -> rockusb::Result<()> {
        let request = cbw(0x5a5a0001, 0, true, 6, opcode::TEST_UNIT_READY, 0, 0, 0);
        let usb = MockTransport::new(vec![Step::BulkOut(request), Step::BulkIn(reply)]);
        LoaderSession::new(usb, EP_IN, EP_OUT).ready()
    }

    let mut reply = csw(0x5a5a0001);
    ready(reply.clone()).unwrap();
    reply[12] = 1;
    assert!(matches!(
        ready(reply),
        Err(rockusb::Error::CommandFailed(1))
    ));
    assert!(matches!(
        ready(csw(0x5a5a0002)),
        Err(rockusb::Error::BadResponse)
    ));
}

#[test]
fn loader_flash_detect_parses_info() {
    // 447455 sectors (Capsule-14), block 0x100, page 4, ecc 40...
    let mut info = Vec::new();
    info.extend_from_slice(&447455u32.to_le_bytes());
    info.extend_from_slice(&0x0100u16.to_le_bytes());
    info.extend_from_slice(&[4, 40, 25, 0x98, 0]);
    let t = MockTransport::new(vec![
        Step::BulkOut(cbw(
            0x5a5a0001,
            11,
            true,
            6,
            opcode::READ_FLASH_INFO,
            0,
            0,
            0,
        )),
        Step::BulkIn(info),
        Step::BulkIn(csw(0x5a5a0001)),
        Step::BulkOut(cbw(0x5a5a0002, 5, true, 6, opcode::READ_FLASH_ID, 0, 0, 0)),
        Step::BulkIn(vec![0x2c, 0x64, 0x90, 0xa5, 0x76]),
        Step::BulkIn(csw(0x5a5a0002)),
    ]);
    let mut s = LoaderSession::new(t, EP_IN, EP_OUT);
    let f = s.flash_detect().expect("flash_detect");
    assert_eq!(f.sector_total, 447455);
    assert_eq!(f.id, [0x2c, 0x64, 0x90, 0xa5, 0x76]);
}

#[test]
fn loader_read_lba_two_sectors() {
    let data = vec![0xA5u8; 1024];
    let t = MockTransport::new(vec![
        Step::BulkOut(cbw(
            0x5a5a0001,
            1024,
            true,
            10,
            opcode::READ_LBA,
            0,
            0x10000,
            2,
        )),
        Step::BulkIn(data.clone()),
        Step::BulkIn(csw(0x5a5a0001)),
    ]);
    let mut s = LoaderSession::new(t, EP_IN, EP_OUT);
    let mut buf = vec![0u8; 1024];
    s.read_lba(0x10000, &mut buf).expect("read_lba");
    assert_eq!(buf, data);
}

#[test]
fn loader_write_mem_limit_patch() {
    // usbplug read-limit patch: 4 bytes at 0x3343ec4.
    // length=0 (rock.c); the data follows the CBW.
    let val = 447455u32.to_le_bytes().to_vec();
    let t = MockTransport::new(vec![
        Step::BulkOut(cbw(
            0x5a5a0001,
            0,
            false,
            10,
            opcode::WRITE_SDRAM,
            0,
            0x03343ec4,
            4,
        )),
        Step::BulkOut(val),
        Step::BulkIn(csw(0x5a5a0001)),
    ]);
    let mut s = LoaderSession::new(t, EP_IN, EP_OUT);
    s.write_mem(0x03343ec4, &447455u32.to_le_bytes())
        .expect("write_mem");
}

#[test]
fn loader_read_mem_length_zero() {
    // READ_SDRAM with length=0, size=8 (rock_read_raw parity).
    let t = MockTransport::new(vec![
        Step::BulkOut(cbw(
            0x5a5a0001,
            0,
            true,
            10,
            opcode::READ_SDRAM,
            0,
            0x03012290,
            8,
        )),
        Step::BulkIn(vec![0x29, 0xc5, 0x4e, 0xb9, 0x1f, 0x01, 0x09, 0x6b]),
        Step::BulkIn(csw(0x5a5a0001)),
    ]);
    let mut s = LoaderSession::new(t, EP_IN, EP_OUT);
    let mut buf = [0u8; 8];
    s.read_mem(0x03012290, &mut buf).expect("read_mem");
    assert_eq!(buf[..6], [0x29, 0xc5, 0x4e, 0xb9, 0x1f, 0x01]);
}

#[test]
fn loader_reset_maskrom() {
    let t = MockTransport::new(vec![
        Step::BulkOut(cbw(
            0x5a5a0001,
            0,
            false,
            6,
            opcode::RESET_DEVICE,
            RESET_SUBCODE_MASKROM,
            0,
            0,
        )),
        Step::BulkIn(csw(0x5a5a0001)),
    ]);
    let mut s = LoaderSession::new(t, EP_IN, EP_OUT);
    s.reset(RESET_SUBCODE_MASKROM).expect("reset");
}

#[test]
fn loader_lba_rejects_unaligned_size() {
    // the library API reports an error instead of panicking; no transfer
    // is attempted, so the scenario is empty
    let mut s = LoaderSession::new(MockTransport::new(vec![]), EP_IN, EP_OUT);
    let err = s.read_lba(0, &mut [0u8; 100]).expect_err("must refuse");
    assert!(matches!(err, rockusb::Error::Loader(_)), "{err}");

    let err = s.write_lba(0, &[0u8; 100]).expect_err("must refuse");
    assert!(matches!(err, rockusb::Error::Loader(_)), "{err}");
}
