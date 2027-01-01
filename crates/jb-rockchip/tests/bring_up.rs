//! Scenario tests for the bring_up state machine over a scripted bus
//! (Bus + MockTransport): the regular path, first generation, unknown
//! serials and a leftover usbplug. The platform tests cover rejected
//! downloads through the retry with the stock loader.

use jb_core::config::Config;
use jb_core::model::Model;
use jb_core::progress::Progress;
use jb_rockchip::session::{BringUpError, BroughtUp, Bus, Goal, bring_up, reattach};
use rockusb::DeviceMode;
use rockusb::mock::MockTransport;
use std::time::Duration;

#[path = "common/bus.rs"]
mod bus;
use bus::{FakeBus, signature_steps, stock_probe_steps, synth_loader};

const REGULAR_SERIAL: &str = "01139EB3613ABD80";
const GIFT_SERIAL: &str = "e5fe5a07c23ce39a";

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
    let mut bus = FakeBus::regular(REGULAR_SERIAL);
    bus.loader_scenarios.push_back(signature_steps(None));
    let up = run(&mut bus, Goal::Detect(Model::Capsula)).unwrap();
    assert!(!up.firstgen);
    assert_eq!(up.serial, REGULAR_SERIAL);
    assert_eq!(bus.serial_reads, 1);
    assert_eq!(
        bus.opened,
        [DeviceMode::Loader, DeviceMode::MaskRom, DeviceMode::UsbPlug]
    );
    assert!(bus.loader_scenarios.is_empty());
    assert!(bus.maskrom_scenario.is_empty());
}

#[test]
fn first_generation_requires_consent_before_any_loader_access() {
    let mut bus = FakeBus::new(vec![Some(DeviceMode::Loader)], GIFT_SERIAL);
    assert!(matches!(run(&mut bus, Goal::Detect(Model::Capsula)),
        Err(BringUpError::LimitedCompatibility { serial, .. }) if serial == GIFT_SERIAL));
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
        let up = run(&mut bus, Goal::StockLoader(Model::Capsula)).unwrap();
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

    for (model, initial) in [
        (Model::Capsula, MaskRom),
        (Model::Capsula, UsbPlug),
        (Model::Capsula, Loader),
        (Model::PrestigioSmartvoice, Loader),
    ] {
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
            Goal::StockLoader(model),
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
        if model == Model::PrestigioSmartvoice {
            assert!(hint.contains("Плей/пауза") && hint.contains("micro-USB"));
        }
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
            Goal::Detect(Model::Capsula),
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
        Goal::Detect(Model::Capsula),
        &|_| {},
    );
    assert!(matches!(result, Err(BringUpError::UnknownIdentity)));
    assert_eq!(bus.serial_reads, 0);
}

#[test]
fn either_wrong_dram_signature_is_fatal() {
    for index in [1, 2] {
        let mut bus = FakeBus::regular(REGULAR_SERIAL);
        bus.loader_scenarios.push_back(signature_steps(Some(index)));
        assert!(matches!(
            run(&mut bus, Goal::Detect(Model::Capsula)),
            Err(BringUpError::Usb(rockusb::Error::WrongMode(_)))
        ));
        assert!(bus.loader_scenarios.is_empty());
    }
}
