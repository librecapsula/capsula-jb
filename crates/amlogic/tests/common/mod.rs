//! USB scripts shared by the wire-format, NAND and BBT integration tests.
//! Specify the frames independently of the session encoder.

use amlogic::{AmlogicSession, MockTransport, Step, req};

pub fn session(steps: Vec<Step>) -> AmlogicSession<MockTransport> {
    AmlogicSession::new(MockTransport::new(steps), 0x81, 0x02)
}

pub fn command(text: &str) -> Vec<u8> {
    let mut payload = vec![0; 64];
    payload[..text.len()].copy_from_slice(text.as_bytes());
    payload
}

pub fn cmd(text: &str) -> Vec<Step> {
    vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command(text)),
        Step::BulkIn(b"success\0".to_vec()),
    ]
}

pub fn failed_cmd(text: &str) -> Vec<Step> {
    vec![
        Step::ControlOut(req::BULKCMD, 0, 2, command(text)),
        Step::BulkIn(b"failed:\0".to_vec()),
    ]
}

/// TPL identify keepalive before each read stage.
pub fn id() -> Vec<Step> {
    vec![Step::ControlIn(req::IDENTIFY_HOST, 0, 0, vec![0, 7, 0, 16])]
}

pub fn head(bytes: u32) -> Vec<u8> {
    let mut data = vec![0; 16];
    data[0..4].copy_from_slice(&0xefe8u32.to_le_bytes());
    data[4..8].copy_from_slice(&bytes.to_le_bytes());
    data
}

/// One arm for the entire staging range and a sequence of 64 KiB bursts.
pub fn uploaded_bytes(data: &[u8]) -> Vec<Step> {
    let mut steps = cmd(&format!("upload mem 0x1080000 normal {:#x}", data.len()));
    for (seq, chunk) in data.chunks(65536).enumerate() {
        let mut header = head(chunk.len() as u32);
        header[8..12].copy_from_slice(&(seq as u32).to_le_bytes());
        steps.push(Step::ControlIn(
            req::READ_MEDIA,
            4096,
            chunk.len().div_ceil(4096) as u16,
            header,
        ));
        steps.push(Step::BulkIn(chunk.to_vec()));
    }
    steps
}
