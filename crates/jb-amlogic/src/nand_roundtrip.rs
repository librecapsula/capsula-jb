//! Exercise the real transport commands and disk formats against a physical
//! NAND array. The reference placement below is independent of good_runs.
use super::*;
use crate::test_support::{mini_dtb, test_env};
use amlogic::{Error, Result as UsbResult, req};
use jb_core::overlay::OverlayFile;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::rc::Rc;

const SERIAL: &str = "0123456789ABCDEF";
const P: usize = 131072;

struct Flash {
    nand: Vec<u8>,
    bad: Vec<usize>,
    ranges: Vec<(&'static str, usize, usize)>,
    erases: usize,
    disconnect: Option<usize>,
    bl2_headers: bool,
    corrupt: bool,
    env: Vec<u8>,
    saves: usize,
}

impl Flash {
    fn new(stock: Option<&Path>, temp: &Path) -> Self {
        let mut nand = vec![0x99; 2048 * P];
        let (bad, start, boot_b, sys_a) = if stock.is_some() {
            (vec![1536, 1537], 1424, 272, 400)
        } else {
            (vec![219, 221, 1536, 1537], 1426, 274, 402)
        };
        let ranges = vec![
            ("bootloader", 0, 16),
            ("tpl", 64, 128),
            ("misc", 128, 144),
            ("boot_a", 144, boot_b),
            ("boot_b", boot_b, sys_a),
            ("system_a", sys_a, sys_a + 512),
            ("system_b", sys_a + 512, start),
            ("data", start, 2048),
        ];
        nand[20 * P..24 * P].fill(0xff);
        nand[20 * P..20 * P + 2048].fill(0);
        for &i in &bad {
            nand[20 * P + i] = 2;
        }
        if let Some(dir) = stock {
            assert!(std::fs::read(dir.join("rsv-bbt.bin")).unwrap() == nand[20 * P..24 * P]);
        }
        for &(name, first, end) in &ranges {
            let input = if let Some(dir) = stock {
                Some(std::fs::read(dir.join(format!("{name}.bin"))).unwrap())
            } else if name == "data" {
                let base = temp.join("base.ubi");
                let f = OverlayFile {
                    path: "/session".into(),
                    data: b"before".to_vec(),
                    mode: 0o640,
                };
                crate::data_image::build_image(None, &base, 620 * P as u64, &[f], &|_| {}).unwrap();
                Some(std::fs::read(base).unwrap())
            } else {
                None
            };
            let mut cursor = 0;
            for i in first..end {
                if bad.contains(&i) {
                    continue;
                }
                let block = &mut nand[i * P..(i + 1) * P];
                if let Some(bytes) = &input {
                    block.copy_from_slice(&bytes[cursor..cursor + P]);
                } else {
                    block[..8].copy_from_slice(&(i as u64).to_le_bytes());
                }
                cursor += P;
            }
            if let Some(bytes) = input {
                assert_eq!(cursor, bytes.len());
            }
        }
        Self {
            nand,
            bad,
            ranges,
            erases: 0,
            disconnect: Some(1602 * P),
            bl2_headers: true,
            corrupt: false,
            env: test_env(SERIAL),
            saves: 0,
        }
    }

    fn logical(&self, name: &str) -> Vec<u8> {
        let &(_, start, end) = self.ranges.iter().find(|r| r.0 == name).unwrap();
        let mut out = Vec::new();
        for i in start..end {
            if !self.bad.contains(&i) {
                out.extend_from_slice(&self.nand[i * P..(i + 1) * P]);
            }
        }
        out
    }
}

struct Gadget {
    flash: Rc<RefCell<Flash>>,
    ram: Vec<u8>,
    pos: usize,
    payload: bool,
    ack: bool,
}

fn number(n: &str) -> usize {
    usize::from_str_radix(n.trim_start_matches("0x"), 16).unwrap()
}

impl Transport for Gadget {
    fn control_out(&mut self, r: u8, _: u16, _: u16, bytes: &[u8]) -> UsbResult<()> {
        if r == req::WRITE_MEDIA {
            return Ok(());
        }
        assert!(matches!(r, req::BULKCMD | req::TPL_CMD));
        let text = std::str::from_utf8(bytes).unwrap().trim_end_matches('\0');
        let cmd: Vec<_> = text
            .trim_start_matches("echo; ")
            .split_whitespace()
            .collect();
        let mut f = self.flash.borrow_mut();
        match cmd.as_slice() {
            ["mw.b", _, byte, len] => self.ram = vec![number(byte) as u8; number(len)],
            ["env", "export", "-t", _] => self.ram = f.env.clone(),
            ["setenv", key, ..] => {
                assert_eq!(*key, "bootcmd");
                let mut lines: Vec<_> = capture::environment_text(&f.env)
                    .unwrap()
                    .lines()
                    .filter(|l| !l.starts_with(&format!("{key}=")))
                    .map(str::to_owned)
                    .collect();
                if let Some(value) = text.strip_prefix(&format!("echo; setenv {key} ")) {
                    lines.push(format!("{key}={}", value.trim_matches('\'')));
                }
                f.env = crate::test_support::env_bytes(&lines.join("\n"));
            }
            ["saveenv"] => {
                assert_eq!(f.erases, 5);
                f.saves += 1;
            }
            ["imgread", "dtb", _, _] => {
                self.ram = mini_dtb();
                self.ram.resize(65536, 0);
            }
            ["store", "size", name, _] => {
                let &(_, a, b) = f.ranges.iter().find(|r| r.0 == *name).unwrap();
                let good = (a..b).filter(|i| !f.bad.contains(i)).count();
                self.ram = ((good * P) as u64).to_le_bytes().to_vec();
            }
            ["nand", "erase", off, len] => {
                let a = number(off) / P;
                let b = a + number(len) / P;
                assert!(f.ranges.iter().any(|r| (r.1, r.2) == (a, b)));
                for i in a..b {
                    if !f.bad.contains(&i) {
                        f.nand[i * P..(i + 1) * P].fill(0xff);
                    }
                }
                f.erases += 1;
            }
            ["nand", "read.raw", _, off, "0x1"] => {
                let a = number(off);
                assert!(a < 16 * P && a.is_multiple_of(2 * P));
                assert!(!f.bad.contains(&(a / P)));
                assert_eq!(self.ram.len(), 2112);
                for i in 0..4 {
                    let src = a + 512 * i;
                    let dst = 528 * i;
                    self.ram[dst..dst + 512].copy_from_slice(&f.nand[src..src + 512]);
                    self.ram[dst + 512..dst + 528].fill(0xdd);
                }
            }
            ["nand", op, _, off, len] => {
                let a = number(off);
                let b = a + number(len);
                assert!(!f.bad.iter().any(|i| (a..b).contains(&(i * P))));
                assert_eq!(self.ram.len(), b - a);
                if *op == "read" {
                    if f.bl2_headers && (0..16 * P).step_by(2 * P).any(|h| (a..b).contains(&h)) {
                        return Err(Error::CommandFailed("failed:".into()));
                    }
                    if f.disconnect == Some(a) {
                        f.disconnect = None;
                        return Err(Error::Usb("injected disconnect".into()));
                    }
                    self.ram.copy_from_slice(&f.nand[a..b]);
                    if f.corrupt && a >= 1424 * P {
                        self.ram[0] ^= 1;
                    }
                } else {
                    assert_eq!(*op, "write");
                    assert!(f.nand[a..b].iter().all(|&b| b == 0xff));
                    f.nand[a..b].copy_from_slice(&self.ram);
                }
            }
            ["upload", "mem", _, "normal", n] => {
                self.pos = 0;
                assert_eq!(self.ram.len(), number(n));
            }
            ["download", "mem", _, "normal", _] => self.ram.clear(),
            ["download", "get_status"] => {}
            _ => panic!("unexpected command {text}"),
        }
        Ok(())
    }
    fn control_in(&mut self, r: u8, _: u16, _: u16, out: &mut [u8]) -> UsbResult<usize> {
        let data: &[u8] = match r {
            req::IDENTIFY_HOST => &[0, 7, 0, 16],
            req::TPL_STAT => b"success\0",
            req::READ_MEDIA => {
                let n = (self.ram.len() - self.pos).min(amlogic::UPLOAD_SLOT);
                out[4..8].copy_from_slice(&(n as u32).to_le_bytes());
                self.payload = true;
                return Ok(16);
            }
            _ => panic!("unexpected request {r}"),
        };
        out[..data.len()].copy_from_slice(data);
        Ok(data.len())
    }
    fn bulk_write(&mut self, _: u8, data: &[u8]) -> UsbResult<()> {
        self.ram.extend_from_slice(data);
        self.ack = true;
        Ok(())
    }
    fn bulk_read(&mut self, _: u8, _: &mut [u8]) -> UsbResult<()> {
        unreachable!()
    }
    fn bulk_read_upto(&mut self, _: u8, out: &mut [u8]) -> UsbResult<usize> {
        if std::mem::take(&mut self.payload) {
            out.copy_from_slice(&self.ram[self.pos..self.pos + out.len()]);
            self.pos += out.len();
            return Ok(out.len());
        }
        let reply: &[u8] = if std::mem::take(&mut self.ack) {
            b"OK!!\0"
        } else {
            b"success\0"
        };
        out[..reply.len()].copy_from_slice(reply);
        Ok(reply.len())
    }
}

#[test]
fn live_system_read_resumes_across_a_bad_block_without_touching_flash() -> Result<()> {
    let mut nand = vec![0xff; 5 * P];
    nand[2 * P..3 * P].fill(0x21);
    nand[4 * P..].fill(0x43);
    let flash = Rc::new(RefCell::new(Flash {
        nand,
        bad: vec![3],
        ranges: vec![],
        erases: 0,
        disconnect: Some(4 * P),
        bl2_headers: false,
        corrupt: false,
        env: test_env(SERIAL),
        saves: 0,
    }));
    let gadget = Gadget {
        flash: flash.clone(),
        ram: vec![],
        pos: 0,
        payload: false,
        ack: false,
    };
    let live = LiveLayout {
        source: LayoutSource::Device,
        bbt: BadBlockTable::parse_rsv(&crate::test_support::bbt_raw_with(&[(3, 2)]))?,
        partitions: vec![ResolvedPartition {
            name: "system_b".into(),
            off: (2 * P) as u32,
            physical_size: (3 * P) as u32,
            logical_size: (2 * P) as u32,
        }],
    };
    let mut retries = 0;
    let image = read_live_partition(
        &mut Some(AmlogicSession::new(gadget, 0x81, 2)),
        &live,
        "system_b",
        &|_| {},
        |s| {
            retries += 1;
            // A completed run must not be read again on the next pass.
            flash.borrow_mut().nand[2 * P..3 * P].fill(0x99);
            Ok(s)
        },
    )?;
    assert_eq!(retries, 1);
    assert_eq!(image.len(), 2 * P);
    assert!(image[..P].iter().all(|&b| b == 0x21));
    assert!(image[P..].iter().all(|&b| b == 0x43));
    assert_eq!(flash.borrow().erases, 0);
    Ok(())
}

#[test]
fn backup_modify_fresh_and_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stock = std::env::var_os("CAPSULA_TEST_STOCK").map(PathBuf::from);
    let flash = Rc::new(RefCell::new(Flash::new(stock.as_deref(), tmp.path())));
    let original = Sha256::digest(&flash.borrow().nand);
    let gadget = || Gadget {
        flash: flash.clone(),
        ram: vec![],
        pos: 0,
        payload: false,
        ack: false,
    };
    let mut s = AmlogicSession::new(gadget(), 0x81, 2);
    let env = test_env(SERIAL);
    let live = live_layout_once_with(&env, &mut s).map_err(|e| match e {
        PreflightError::Fatal(e) | PreflightError::Window(e) => e,
    })?;
    let OpenedCapture::Run(dir) = capture::open_or_start(tmp.path(), &env)? else {
        panic!()
    };
    assert!(matches!(
        capture::capture_pass(&mut s, &dir, &|_| {})?,
        Pass::Interrupted(_)
    ));
    assert!(!dir.join("backup.json").exists());
    assert!(dir.join("08_data.img.partial").metadata()?.len() > 8 * 1024 * 1024);
    assert!(matches!(
        capture::capture_pass(&mut s, &dir, &|_| {})?,
        Pass::Done(_)
    ));
    let entry = jb_core::backup_catalog::read(&dir).unwrap();
    let (plan, RestoreSet { items, skipped }) = RestorePlan::prepare(entry, SERIAL)?;
    assert!(skipped.is_empty());
    assert_eq!(items.len(), 8);
    assert_eq!(items.last().unwrap().partition, "bootloader");
    for item in &items {
        assert!(
            std::fs::read(&item.image)? == flash.borrow().logical(&item.partition),
            "{}",
            item.partition
        );
    }
    let data = live.partition("data").unwrap();
    let base = dir.join(capture::image_file("data"));
    let files = Overlay::new("roundtrip\n".into(), &Default::default());
    let save = |name: &str, bytes: &[u8]| -> Result<()> {
        if let Some(out) = std::env::var_os("CAPSULA_TEST_OUTPUT") {
            use std::io::Write;
            std::fs::File::create_new(Path::new(&out).join(name))?.write_all(bytes)?;
        }
        Ok(())
    };
    for (name, input) in [("modified.ubi", Some(base.as_path())), ("fresh.ubi", None)] {
        let out = tmp.path().join(name);
        let app = Amlogic::new();
        app.build_data_image(input, &out, data.logical_size.into(), &files, &|_| {})?;
        let image = read_verified(
            &out,
            data.logical_size.into(),
            &hex::encode(app.built_digest.take().unwrap()),
        )?;
        flash.borrow_mut().disconnect = Some(data.off as usize + 64 * P);
        let before = flash.borrow().erases;
        let mut retries = 0;
        s = Amlogic::program(s, &live, data, &image, &|_| {}, |s| {
            retries += 1;
            Ok(s)
        })?;
        assert_eq!((flash.borrow().erases - before, retries), (1, 1));
        let bytes = flash.borrow().logical("data");
        assert!(bytes == image);
        save(name, &bytes)?;
    }
    let erases = flash.borrow().erases;
    for name in ["bootloader", "tpl"] {
        let bytes = flash.borrow().logical(name);
        s = Amlogic::program(
            s,
            &live,
            live.partition(name).unwrap(),
            &bytes,
            &|_| {},
            |_| panic!("unexpected reconnect"),
        )?;
    }
    assert_eq!(flash.borrow().erases, erases);
    // A changed BL2 with special headers must still fail the original
    // ordinary ECC check before erase, even if raw reads are stable.
    let mut different = flash.borrow().logical("bootloader");
    different[2048] ^= 1;
    let err = Amlogic::program(
        AmlogicSession::new(gadget(), 0x81, 2),
        &live,
        live.partition("bootloader").unwrap(),
        &different,
        &|_| {},
        |_| panic!("unexpected reconnect"),
    )
    .err()
    .unwrap();
    assert!(matches!(
        err.downcast_ref::<Error>(),
        Some(Error::CommandFailed(_))
    ));
    assert_eq!(flash.borrow().erases, erases);
    // Destroy the modeled contents of every restorable partition first.
    // The final digest also covers reserved areas and all bad PEBs.
    {
        let mut f = flash.borrow_mut();
        f.bl2_headers = false;
        for (_, start, end) in f.ranges.clone() {
            for i in start..end {
                if !f.bad.contains(&i) {
                    f.nand[i * P..(i + 1) * P].fill(0x33);
                }
            }
        }
    }
    for (rp, bytes) in plan.load(&live, &items)? {
        s = Amlogic::program(s, &live, rp, &bytes, &|_| {}, |_| {
            panic!("unexpected reconnect")
        })?;
    }
    assert_eq!(flash.borrow().erases, erases + 8);
    assert_eq!(Sha256::digest(&flash.borrow().nand), original);
    save("restored.ubi", &flash.borrow().logical("data"))?;
    flash.borrow_mut().corrupt = true;
    let image = flash.borrow().logical("data");
    let before = flash.borrow().erases;
    let err = Amlogic::program(s, &live, data, &image, &|_| {}, |_| {
        panic!("must not retry")
    })
    .err()
    .unwrap();
    assert!(format!("{err:#}").contains("отличается"));
    assert_eq!(flash.borrow().erases, before + 1);
    Ok(())
}

#[test]
#[ignore = "real Mini OTA from CAPSULA_TEST_MINI_OTA or VK CDN, simulated NAND, no USB"]
fn real_stock_layout_recovery() -> Result<()> {
    use crate::test_support::{env_bytes, mini_env};
    use jb_core::ota::Package;
    let tmp = tempfile::tempdir()?;
    let mut device = Flash::new(None, tmp.path());
    let original = Sha256::digest(&device.nand[..144 * P]);
    device.nand[144 * P..].fill(0x33);
    // Drop the second 8 MiB data verification stage.
    device.disconnect = Some((1426 + 64) * P);
    let original_env = mini_env(SERIAL, Some("run custom_boot"));
    let raw = env_bytes(&format!(
        "{}custom_boot=reset\nbootdelay=5\n",
        capture::environment_text(&original_env)?
    ));
    device.env = raw.clone();
    let flash = Rc::new(RefCell::new(device));
    let gadget = Gadget {
        flash: flash.clone(),
        ram: vec![],
        pos: 0,
        payload: false,
        ack: false,
    };
    let mut s = AmlogicSession::new(gadget, 0x81, 2);
    let live = live_layout_once_with(&raw, &mut s).map_err(|e| match e {
        PreflightError::Fatal(e) | PreflightError::Window(e) => e,
    })?;
    assert_eq!(live.source, LayoutSource::Recovery);
    let package = Package::new(Model::CapsulaMiniAmlogic, "Capsula-mini-6")?;
    let bytes = match std::env::var_os("CAPSULA_TEST_MINI_OTA") {
        Some(path) => package.receive(std::fs::File::open(path)?, &|_| {})?,
        None => package.download(&|_| {})?,
    };
    let images = live.recovery_images(
        recovery::Inputs::Ota(&package, &bytes),
        BootSlot::B,
        &|_| {},
    )?;
    assert_eq!(
        images
            .iter()
            .map(|(p, _)| p.name.as_str())
            .collect::<Vec<_>>(),
        ["system_a", "boot_a", "data", "system_b", "boot_b"]
    );
    drop(bytes);
    assert_eq!(flash.borrow().erases, 0);
    let mut retries = 0;
    recovery::install(s, &raw, &live, images, &|_| {}, |mut s| {
        retries += 1;
        verify_reconnect_identity_bbt_with(&raw, &mut s, Some(&live.bbt)).map_err(|e| match e {
            PreflightError::Fatal(e) | PreflightError::Window(e) => e,
        })?;
        Ok(s)
    })?;
    let f = flash.borrow();
    assert_eq!((f.erases, f.saves, retries), (5, 1, 1));
    assert_eq!(Sha256::digest(&f.nand[..144 * P]), original);
    let env = capture::environment_text(&f.env)?;
    assert_eq!(env::value(env, "bootcmd"), Some("run storeboot"));
    assert_eq!(env::require_mini(&f.env)?, BootSlot::B);
    assert_eq!(env::value(env, "custom_boot"), Some("reset"));
    assert_eq!(env::value(env, "bootdelay"), Some("5"));
    for slot in [BootSlot::A, BootSlot::B] {
        assert!(f.logical(slot.boot_partition()).starts_with(b"ANDROID!"));
        let system = f.logical(slot.system_partition());
        let info = FirmwareInfo::from_device(slot, &system, crate::firmware::read_devinfo)?;
        assert_eq!(
            (info.platform.as_str(), info.fw_version.as_str()),
            ("Capsula-mini-6", "44.90")
        );
    }
    let data = f.logical("data");
    let dump = crate::data_image::parse_data_dump(&data)?;
    let fs = ubifs::reader::Ubifs::new_with_volume_size(
        dump.volume_lebs(0),
        dump.vtbl[0].reserved_pebs,
    )?;
    assert!(fs.lookup("/overlay/upper")?.is_some());
    assert!(fs.lookup("/overlay/upper/etc/jailbreak")?.is_none());
    assert!(fs.lookup("/overlay/upper/usr/bin/adbd")?.is_none());
    Ok(())
}

#[test]
#[ignore = "read-only CAPSULA_TEST_MINI_BACKUP, simulated NAND, no USB"]
fn real_backup_layout_recovery() -> Result<()> {
    // Derive the fake NAND's independent physical boundaries from the capture.
    #[derive(serde::Deserialize)]
    struct Layout {
        layout: Vec<capture::PartitionRecord>,
    }
    let dir = PathBuf::from(
        std::env::var_os("CAPSULA_TEST_MINI_BACKUP").context("CAPSULA_TEST_MINI_BACKUP")?,
    );
    let entry = jb_core::backup_catalog::read(&dir).context("backup.json")?;
    let layout: Layout = serde_json::from_slice(&std::fs::read(dir.join("manifest.json"))?)?;
    let tmp = tempfile::tempdir()?;
    let mut device = Flash::new(None, tmp.path());
    for (name, start, end) in &mut device.ranges {
        let rec = layout.layout.iter().find(|r| r.name == *name).unwrap();
        *start = rec.off as usize / P;
        *end = *start + rec.physical_size as usize / P;
    }
    let raw_bbt = std::fs::read(dir.join("reserved-bbt.bin"))?;
    let bbt = BadBlockTable::parse_rsv(&raw_bbt)?;
    device.bad = (0..2048).filter(|i| bbt.is_bad(*i as u32)).collect();
    device.nand[20 * P..24 * P].copy_from_slice(&raw_bbt);
    device.nand[144 * P..].fill(0x33);
    let original = Sha256::digest(&device.nand[..144 * P]);
    device.disconnect = None;
    let saved = std::fs::read(dir.join("env-export.bin"))?;
    let raw = crate::test_support::env_bytes(
        &capture::environment_text(&saved)?.replace("bootcmd=run storeboot", ""),
    );
    let active = env::require_mini(&raw)?;
    device.env = raw.clone();
    let flash = Rc::new(RefCell::new(device));
    let gadget = Gadget {
        flash: flash.clone(),
        ram: vec![],
        pos: 0,
        payload: false,
        ack: false,
    };
    let mut s = AmlogicSession::new(gadget, 0x81, 2);
    let live = live_layout_once_with(&raw, &mut s).map_err(|e| match e {
        PreflightError::Fatal(e) | PreflightError::Window(e) => e,
    })?;
    assert_eq!(live.source, LayoutSource::Recovery);
    let saved_info = crate::firmware::read(&entry)?;
    let mut backend = Amlogic::new();
    backend.env_raw = Some(raw.clone());
    backend.last_live = Some(live.clone());
    backend.verify_recovery_backup(&entry, &saved_info)?;
    let mut changed = live.clone();
    changed
        .partitions
        .iter_mut()
        .find(|p| p.name == "data")
        .unwrap()
        .off += P as u32;
    assert!(changed.verify_backup(&entry, &raw).is_err());
    // The last file in write order is still pinned before the first erase.
    let mut stale = entry.clone();
    let last = stale
        .manifest
        .images
        .iter_mut()
        .find(|i| i.partition == active.boot_partition())
        .unwrap();
    last.sha256 = "00".repeat(32);
    let error = live
        .recovery_images(recovery::Inputs::Backup(&stale), active, &|_| {})
        .unwrap_err();
    assert!(error.to_string().contains("SHA256"));
    let images = live.recovery_images(recovery::Inputs::Backup(&entry), active, &|_| {})?;
    assert_eq!(images.last().unwrap().0.name, active.boot_partition());
    assert_eq!(flash.borrow().erases, 0);
    recovery::install(s, &raw, &live, images, &|_| {}, |_| {
        panic!("unexpected reconnect")
    })?;
    let f = flash.borrow();
    assert_eq!((f.erases, f.saves), (5, 1));
    assert_eq!(Sha256::digest(&f.nand[..144 * P]), original);
    assert_eq!(
        env::value(capture::environment_text(&f.env)?, "bootcmd"),
        Some(env::STOCK_BOOT)
    );
    assert_eq!(env::require_mini(&f.env)?, active);
    for name in ["boot_a", "boot_b", "system_a", "system_b", "data"] {
        let expected = entry
            .manifest
            .images
            .iter()
            .find(|i| i.partition == name)
            .unwrap();
        assert_eq!(
            hex::encode(Sha256::digest(f.logical(name))),
            expected.sha256,
            "{name}"
        );
    }
    Ok(())
}
