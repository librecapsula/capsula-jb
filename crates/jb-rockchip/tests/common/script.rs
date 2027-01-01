//! Script the exchanges used by both backup and restore tests.
use rockusb::loader::{LoaderSession, opcode};
use rockusb::mock::{MockTransport, Step, cbw, csw};

#[derive(Default)]
pub struct Script {
    steps: Vec<Step>,
    tag: u32,
}

impl Script {
    /// An exchange includes the command, data and matching status.
    /// SDRAM sizes are in bytes, LBA sizes in sectors.
    pub fn transfer(&mut self, op: u8, address: u32, data: Vec<u8>) {
        use opcode::*;
        let bytes = data.len() as u32;
        let (cmdlen, length, size) = match op {
            READ_FLASH_INFO | READ_FLASH_ID => (6, bytes, 0),
            READ_SDRAM | WRITE_SDRAM => (10, 0, bytes),
            READ_LBA | WRITE_LBA => (10, bytes, bytes / 512),
            _ => panic!("unexpected loader command {op:#x}"),
        };
        let read = !matches!(op, WRITE_SDRAM | WRITE_LBA);
        self.tag += 1;
        let tag = 0x5a5a0000 + self.tag;
        let cmd = cbw(tag, length, read, cmdlen, op, 0, address, size as u16);
        self.steps.extend([
            Step::BulkOut(cmd),
            if read {
                Step::BulkIn(data)
            } else {
                Step::BulkOut(data)
            },
            Step::BulkIn(csw(tag)),
        ]);
    }

    pub fn read_lba(&mut self, sector: u32, data: Vec<u8>) {
        self.transfer(opcode::READ_LBA, sector, data);
    }

    pub fn session(self) -> LoaderSession<MockTransport> {
        LoaderSession::new(MockTransport::new(self.steps), 0x81, 0x02)
    }
}

pub const LIMIT_ADDR: u32 = 0x0334_3EC4;
pub const READ_LIMIT: u32 = 0x11000;

impl Script {
    pub fn flash_info(&mut self) {
        let mut info = READ_LIMIT.to_le_bytes().to_vec();
        info.extend_from_slice(&[0x00, 0x01, 4, 40, 25, 0x98, 0]);
        self.transfer(opcode::READ_FLASH_INFO, 0, info);
        self.transfer(opcode::READ_FLASH_ID, 0, vec![0x2c, 0x64, 0x90, 0xa5, 0x76]);
    }

    pub fn limit(&mut self, value: u32) {
        self.transfer(opcode::READ_SDRAM, LIMIT_ADDR, value.to_le_bytes().to_vec());
    }
}
