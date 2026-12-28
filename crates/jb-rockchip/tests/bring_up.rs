//! Scenario tests for the bring_up state machine over a scripted bus
//! (Bus + MockTransport): the regular path, first generation, unknown
//! serials, a leftover usbplug and a rejected usbplug —
//! no hardware.

use jb_core::config::Config;
use jb_core::progress::Progress;
use jb_rockchip::session::{BringUpError, BroughtUp, Bus, Goal, bring_up, reattach};
use rockusb::loader::{LoaderSession, opcode};
use rockusb::loader_container::{Entry, EntryKind};
use rockusb::mock::{MockTransport, Step, cbw, csw};
use rockusb::{DeviceMode, LoaderContainer};
use std::collections::VecDeque;
use std::time::Duration;

const EP_IN: u8 = 0x81;
const EP_OUT: u8 = 0x02;
const REGULAR_SERIAL: &str = "01139EB3613ABD80";
const GIFT_SERIAL: &str = "e5fe5a07c23ce39a";

const DDR: &[u8] = &[0x11; 8];
const USBPLUG: &[u8] = &[0x33; 16];

// The rockusb crate tests container parsing separately.
fn synth_loader() -> LoaderContainer {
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

fn signature_steps(bad_signature: Option<u32>) -> Vec<Step> {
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

fn stock_probe_steps() -> Vec<Step> {
    let tag = 0x5a5a0001;
    let ready = cbw(tag, 0, true, 6, opcode::TEST_UNIT_READY, 0, 0, 0);
    vec![Step::BulkOut(ready), Step::BulkIn(csw(tag))]
}

/// Scripted snapshots and USB transfers in the order they must be consumed.
struct FakeBus {
    polls: VecDeque<Option<DeviceMode>>,
    serials: VecDeque<String>,
    loader_scenarios: VecDeque<Vec<Step>>,
    maskrom_scenario: Vec<Step>,
    /// wait_mode results in call order (empty = always Ok).
    wait_mode_results: VecDeque<bool>,
    serial_reads: usize,
}

impl FakeBus {
    fn new(polls: Vec<Option<DeviceMode>>, serial: &str) -> Self {
        FakeBus {
            polls: polls.into(),
            serials: VecDeque::from([serial.to_string()]),
            loader_scenarios: VecDeque::new(),
            maskrom_scenario: Vec::new(),
            wait_mode_results: VecDeque::new(),
            serial_reads: 0,
        }
    }

    fn with_loader(mut self, scenarios: Vec<Vec<Step>>) -> Self {
        self.loader_scenarios = scenarios.into();
        self
    }

    fn regular() -> Self {
        let mut bus = Self::new(vec![Some(DeviceMode::Loader)], REGULAR_SERIAL)
            .with_loader(vec![probe_and_reset_steps()]);
        bus.maskrom_scenario = maskrom_download_steps();
        bus
    }
}

impl Bus for FakeBus {
    type T = MockTransport;

    fn poll(&mut self) -> rockusb::Result<Option<DeviceMode>> {
        Ok(self.polls.pop_front().expect("unexpected bus poll"))
    }

    fn loader_serial(&mut self) -> Option<String> {
        self.serial_reads += 1;
        self.serials.pop_front()
    }

    fn open_loader(&mut self) -> rockusb::Result<LoaderSession<MockTransport>> {
        let steps = self
            .loader_scenarios
            .pop_front()
            .expect("unexpected loader access");
        Ok(LoaderSession::new(MockTransport::new(steps), EP_IN, EP_OUT))
    }

    fn open_maskrom(&mut self) -> rockusb::Result<MockTransport> {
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

fn run(bus: &mut FakeBus, goal: Goal) -> Result<BroughtUp<MockTransport>, BringUpError> {
    bring_up(
        bus,
        Config::embedded(),
        &synth_loader(),
        Some(Duration::from_secs(2)),
        goal,
        &|_| {},
    )
}

#[test]
fn regular_column_goes_through_maskrom_to_usbplug() {
    let mut bus = FakeBus::regular();
    bus.loader_scenarios.push_back(signature_steps(None));
    let up = run(&mut bus, Goal::UsbPlug).unwrap();
    assert!(!up.firstgen);
    assert_eq!(up.serial, REGULAR_SERIAL);
    assert_eq!(bus.serial_reads, 1);
    assert!(bus.loader_scenarios.is_empty());
    assert!(bus.maskrom_scenario.is_empty());
}

#[test]
fn first_generation_requires_consent_before_any_loader_access() {
    let mut bus = FakeBus::new(vec![Some(DeviceMode::Loader)], GIFT_SERIAL);
    assert!(matches!(run(&mut bus, Goal::UsbPlug),
        Err(BringUpError::FirstGeneration { serial }) if serial == GIFT_SERIAL));
}

#[test]
fn stock_loader_identifies_the_generation_without_a_maskrom_reset() {
    for (serial, firstgen) in [
        (REGULAR_SERIAL, false),
        (GIFT_SERIAL, true),
        ("1234abcd", false),
        ("123a4567", true),
        ("123", false),
        ("ab1", true),
    ] {
        let mut bus = FakeBus::new(vec![Some(DeviceMode::Loader)], serial)
            .with_loader(vec![stock_probe_steps()]);
        let up = run(&mut bus, Goal::StockLoader).unwrap();
        assert_eq!(up.firstgen, firstgen, "{serial}");
        assert_eq!(up.serial, serial);
        assert!(bus.loader_scenarios.is_empty());
    }
}

#[test]
fn reattach_refuses_a_different_speaker_before_opening_the_loader() {
    let mut bus = FakeBus::new(vec![Some(DeviceMode::Loader)], REGULAR_SERIAL);
    let result = reattach(
        &mut bus,
        Config::embedded(),
        &synth_loader(),
        "another",
        false,
        &|_| {},
    );
    assert!(matches!(
        result,
        Err(BringUpError::Usb(rockusb::Error::WrongMode(_)))
    ));
}

#[test]
fn unknown_identity_waits_once_until_a_loader_has_a_real_serial() {
    use DeviceMode::{Loader, MaskRom, UsbPlug};

    for initial in [MaskRom, UsbPlug, Loader] {
        let initial_reads = usize::from(initial == Loader);
        let mut bus = FakeBus::new(
            vec![
                Some(initial),
                Some(UsbPlug),
                None,
                Some(MaskRom),
                Some(Loader),
                Some(Loader),
            ],
            "000000000",
        )
        .with_loader(vec![stock_probe_steps()]);
        if initial_reads > 0 {
            bus.serials.push_back("   ".into());
        }
        bus.serials.push_back(format!(" {REGULAR_SERIAL} "));
        let events = std::cell::RefCell::new(Vec::new());
        let up = bring_up(
            &mut bus,
            Config::embedded(),
            &synth_loader(),
            Some(Duration::from_secs(2)),
            Goal::StockLoader,
            &|p| events.borrow_mut().push(p),
        )
        .expect("should resume without a confirmation");
        assert_eq!(up.serial, REGULAR_SERIAL);
        assert!(!up.firstgen, "classify the trimmed serial");
        assert_eq!(bus.serial_reads, initial_reads + 2);
        let mut events = events
            .into_inner()
            .into_iter()
            .filter(|p| matches!(p, Progress::WaitingForDevice { .. } | Progress::DeviceFound));
        let Some(Progress::WaitingForDevice { hint, wait }) = events.next() else {
            panic!("expected loader wait");
        };
        assert!(!hint.is_empty());
        assert!(
            !wait.cancel(),
            "late cancellation must not interrupt preparation"
        );
        assert!(matches!(events.next(), Some(Progress::DeviceFound)));
        assert!(events.next().is_none());
    }
}

#[test]
fn cancel_during_disconnect_or_identification_stops_before_serial_read() {
    for initial in [None, Some(DeviceMode::UsbPlug)] {
        let mut bus = FakeBus::new(vec![initial, Some(DeviceMode::Loader)], REGULAR_SERIAL);
        let result = bring_up(
            &mut bus,
            Config::embedded(),
            &synth_loader(),
            None,
            Goal::UsbPlug,
            &|p| {
                let Progress::WaitingForDevice { hint, wait } = p else {
                    panic!("unexpected progress after cancellation");
                };
                assert!(!hint.is_empty());
                assert!(wait.cancel());
            },
        );
        assert!(matches!(result, Err(BringUpError::Cancelled)));
        assert_eq!(bus.serial_reads, 0);
    }
}

#[test]
fn loader_wait_honours_the_cli_deadline() {
    let mut bus = FakeBus::new(vec![Some(DeviceMode::MaskRom)], REGULAR_SERIAL);
    let result = bring_up(
        &mut bus,
        Config::embedded(),
        &synth_loader(),
        Some(Duration::ZERO),
        Goal::UsbPlug,
        &|_| {},
    );
    assert!(matches!(result, Err(BringUpError::UnknownIdentity)));
    assert_eq!(bus.serial_reads, 0);
}

#[test]
fn rejected_download_and_usbplug_timeout_require_the_same_consent() {
    let mut rejected = FakeBus::regular();
    rejected.maskrom_scenario.clear(); // reject the first control transfer
    let mut timeout = FakeBus::regular();
    timeout.wait_mode_results = [true, false].into(); // MaskROM appears, usbplug does not
    for mut bus in [rejected, timeout] {
        assert!(matches!(run(&mut bus, Goal::UsbPlug),
            Err(BringUpError::FirstGeneration { serial }) if serial == REGULAR_SERIAL));
        assert!(bus.wait_mode_results.is_empty());
    }
}

#[test]
fn either_wrong_dram_signature_is_fatal() {
    for index in [1, 2] {
        let mut bus = FakeBus::regular();
        bus.loader_scenarios.push_back(signature_steps(Some(index)));
        assert!(matches!(
            run(&mut bus, Goal::UsbPlug),
            Err(BringUpError::Usb(rockusb::Error::WrongMode(_)))
        ));
        assert!(bus.loader_scenarios.is_empty());
    }
}
