//! Windows stages the selected speaker's WinUSB packages before the
//! connection prompt. Plug and Play can then bind a new device even in
//! the short Amlogic download window. A session also handles an already
//! connected device or a higher-ranked vendor driver after a mode change.
//! No USB or certificate work is done for offline catalog operations.

use std::time::Duration;

/// An INF, its signed catalog and the public certificate of its signer.
/// Keep the original file names and bytes: the catalog covers the INF.
pub struct Package {
    pub hwid: &'static str,
    pub inf_name: &'static str,
    pub cat_name: &'static str,
    pub inf: &'static [u8],
    pub cat: &'static [u8],
    pub cer: &'static [u8],
}

pub const PACKAGE_330D: Package = Package {
    hwid: r"USB\VID_2207&PID_330D",
    inf_name: "usb_download_gadget.inf",
    cat_name: "USB_download_gadget.cat",
    inf: include_bytes!("../../../resources/drivers/winusb/capsula-330d/usb_download_gadget.inf"),
    cat: include_bytes!("../../../resources/drivers/winusb/capsula-330d/USB_download_gadget.cat"),
    cer: include_bytes!("../../../resources/drivers/winusb/capsula-330d/capsula-330d.cer"),
};

/// MaskROM and usbplug share the PID and differ only by iProduct.
pub const PACKAGE_330E: Package = Package {
    hwid: r"USB\VID_2207&PID_330E",
    inf_name: "usb-msc.inf",
    cat_name: "USB-MSC.cat",
    inf: include_bytes!("../../../resources/drivers/winusb/capsula-330e/usb-msc.inf"),
    cat: include_bytes!("../../../resources/drivers/winusb/capsula-330e/USB-MSC.cat"),
    cer: include_bytes!("../../../resources/drivers/winusb/capsula-330e/capsula-330e.cer"),
};

pub const PACKAGE_C003: Package = Package {
    hwid: r"USB\VID_1B8E&PID_C003",
    inf_name: "capsula-c003.inf",
    cat_name: "capsula-c003.cat",
    inf: include_bytes!("../../../resources/drivers/winusb/capsula-c003/capsula-c003.inf"),
    cat: include_bytes!("../../../resources/drivers/winusb/capsula-c003/capsula-c003.cat"),
    cer: include_bytes!("../../../resources/drivers/winusb/capsula-c003/capsula-c003.cer"),
};

/// Only download modes of the selected model. Never claim an ADB gadget.
#[derive(Clone, Copy)]
pub enum Target {
    Rockchip,
    Amlogic,
}

impl Target {
    pub fn packages(self) -> &'static [&'static Package] {
        match self {
            Self::Rockchip => &[&PACKAGE_330D, &PACKAGE_330E],
            Self::Amlogic => &[&PACKAGE_C003],
        }
    }
}

#[cfg(windows)]
mod sys;
#[cfg(windows)]
pub use sys::{Session, detach_own_console, fix_cwd_if_system32, pause_if_own_console};

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::{Session, fix_cwd_if_system32, pause_if_own_console};

impl Package {
    /// Check only a present download device, e.g. after a failed open.
    pub fn binding_pending(&self) -> bool {
        #[cfg(windows)]
        return sys::binding_pending(self);
        #[cfg(not(windows))]
        false
    }

    /// The mode was just detected. Wait for this specific driver to start,
    /// including the short disappearance while Windows restarts the node.
    pub fn wait_for_driver(&self, timeout: Duration) -> anyhow::Result<()> {
        #[cfg(windows)]
        return sys::wait_for_driver(self, timeout);
        #[cfg(not(windows))]
        {
            let _ = timeout;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stage_the_selected_models_download_ids() {
        for (target, ids) in [
            (
                Target::Rockchip,
                &["VID_2207&PID_330D", "VID_2207&PID_330E"][..],
            ),
            (Target::Amlogic, &["VID_1B8E&PID_C003"][..]),
        ] {
            assert_eq!(target.packages().len(), ids.len());
            for (pkg, id) in target.packages().iter().zip(ids) {
                assert_eq!(pkg.hwid, format!(r"USB\{id}"));
                assert_eq!(pkg.inf[..2], [0xff, 0xfe]);
                let inf = String::from_utf16(
                    &pkg.inf[2..]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_le_bytes)
                        .collect::<Vec<_>>(),
                )
                .unwrap();
                assert!(inf.contains(id) && inf.contains(pkg.cat_name));
                assert!(inf.contains("WINUSB.NT"));
                assert!(pkg.inf_name.ends_with(".inf") && !pkg.cer.is_empty());
                assert!(pkg.cat.windows(pkg.cer.len()).any(|data| data == pkg.cer));
            }
        }
    }
}
