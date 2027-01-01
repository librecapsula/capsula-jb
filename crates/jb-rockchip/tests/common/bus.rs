//! Scripted Rockchip bus for both bring-up and platform connection tests.
use rockusb::loader::{LoaderSession, opcode};
use rockusb::loader_container::{Entry, EntryKind};
use rockusb::mock::{MockTransport, Step, cbw, csw};
use rockusb::{DeviceMode, LoaderContainer};
use std::collections::VecDeque;
use std::time::Duration;

const EP_IN: u8 = 0x81;
const EP_OUT: u8 = 0x02;
const DDR: &[u8] = &[0x11; 8];
const USBPLUG: &[u8] = &[0x33; 16];

// The rockusb crate tests container parsing separately.
pub fn synth_loader() -> LoaderContainer {
    let stage = |kind, data_offset, len| Entry {
        kind,
        name: String::new(),
        data_offset,
        data_size: len as u32,
        data_delay: 0,
    };
    LoaderContainer {
        data: [DDR, USBPLUG].concat(),
        is_newidb: false,
        is_rc4on: false,
        is_signed: false,
        chiptype: u32::from_le_bytes(*b"8033"),
        entries: vec![
            stage(EntryKind::Code471, 0, DDR.len()),
            stage(EntryKind::Code472, DDR.len() as u32, USBPLUG.len()),
        ],
    }
}

fn maskrom_download_steps() -> Vec<Step> {
    let with_crc = |payload: &[u8]| {
        let crc = rockusb::util::crc16_xrock(0xffff, payload);
        [payload, &crc.to_be_bytes()].concat()
    };
    vec![
        Step::ControlOut(0x0c, 0, 0x0471, with_crc(DDR)),
        Step::ControlOut(0x0c, 0, 0x0472, with_crc(USBPLUG)),
    ]
}

fn probe_and_reset_steps() -> Vec<Step> {
    let mut steps = stock_probe_steps();
    let reset = cbw(0x5a5a0002, 0, false, 6, opcode::RESET_DEVICE, 0x03, 0, 0);
    steps.extend([Step::BulkOut(reset), Step::BulkIn(csw(0x5a5a0002))]);
    steps
}

pub fn signature_steps(bad_signature: Option<u32>) -> Vec<Step> {
    // Model the stock loader independently of the embedded configuration.
    let mut steps = Vec::new();
    for (index, address, signature) in [
        (1, 0x0301_2290, "29c54eb91f01096b02030054"),
        (2, 0x0301_2390, "29c54eb91f01096bc2000054"),
    ] {
        let mut data = hex::decode(signature).unwrap();
        if bad_signature == Some(index) {
            data[0] ^= 0xff;
        }
        let tag = 0x5a5a0000 + index;
        let cmd = cbw(
            tag,
            0,
            true,
            10,
            opcode::READ_SDRAM,
            0,
            address,
            data.len() as u16,
        );
        steps.extend([
            Step::BulkOut(cmd),
            Step::BulkIn(data),
            Step::BulkIn(csw(tag)),
        ]);
    }
    steps
}

pub fn stock_probe_steps() -> Vec<Step> {
    let tag = 0x5a5a0001;
    let ready = cbw(tag, 0, true, 6, opcode::TEST_UNIT_READY, 0, 0, 0);
    vec![Step::BulkOut(ready), Step::BulkIn(csw(tag))]
}

/// Scripted snapshots and USB transfers in the order they must be consumed.
pub struct FakeBus {
    pub polls: VecDeque<Option<DeviceMode>>,
    pub serials: VecDeque<String>,
    pub loader_scenarios: VecDeque<Vec<Step>>,
    pub opened: Vec<DeviceMode>,
    pub maskrom_scenario: Vec<Step>,
    /// wait_mode results in call order (empty = always Ok).
    pub wait_mode_results: VecDeque<bool>,
    pub serial_reads: usize,
}

impl FakeBus {
    pub fn new(polls: Vec<Option<DeviceMode>>, serial: &str) -> Self {
        FakeBus {
            polls: polls.into(),
            serials: VecDeque::from([serial.to_string()]),
            loader_scenarios: VecDeque::new(),
            opened: Vec::new(),
            maskrom_scenario: Vec::new(),
            wait_mode_results: VecDeque::new(),
            serial_reads: 0,
        }
    }

    pub fn with_loader(mut self, scenarios: Vec<Vec<Step>>) -> Self {
        self.loader_scenarios = scenarios.into();
        self
    }

    pub fn regular(serial: &str) -> Self {
        let mut bus = Self::new(vec![Some(DeviceMode::Loader)], serial)
            .with_loader(vec![probe_and_reset_steps()]);
        bus.maskrom_scenario = maskrom_download_steps();
        bus
    }
}

impl super::Bus for FakeBus {
    type T = MockTransport;

    fn poll(&mut self) -> rockusb::Result<Option<DeviceMode>> {
        Ok(self.polls.pop_front().expect("unexpected bus poll"))
    }

    fn loader_serial(&mut self) -> Option<String> {
        self.serial_reads += 1;
        self.serials.pop_front()
    }

    fn open_loader(&mut self, mode: DeviceMode) -> rockusb::Result<LoaderSession<MockTransport>> {
        self.opened.push(mode);
        let steps = self
            .loader_scenarios
            .pop_front()
            .expect("unexpected loader access");
        Ok(LoaderSession::new(MockTransport::new(steps), EP_IN, EP_OUT))
    }

    fn open_maskrom(&mut self) -> rockusb::Result<MockTransport> {
        self.opened.push(DeviceMode::MaskRom);
        Ok(MockTransport::new(std::mem::take(
            &mut self.maskrom_scenario,
        )))
    }

    fn wait_download_mode(
        &mut self,
        _timeout: Option<Duration>,
        _hint: &str,
    ) -> rockusb::Result<DeviceMode> {
        Ok(DeviceMode::Loader)
    }

    fn wait_mode(&mut self, _mode: DeviceMode, _timeout: Duration) -> rockusb::Result<()> {
        match self.wait_mode_results.pop_front() {
            Some(false) => Err(rockusb::Error::DeviceNotFound),
            _ => Ok(()),
        }
    }
}
