//! Windows Plug and Play, Driver Store and certificate operations.
use crate::{Package, Target};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, CR_SUCCESS, DIGCF_ALLCLASSES, DIGCF_PRESENT, DN_STARTED,
    INSTALLFLAG_FORCE, INSTALLFLAG_NONINTERACTIVE, SP_DEVINFO_DATA, SPDRP_SERVICE, SPOST_PATH,
    SetupCopyOEMInfW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW,
    UpdateDriverForPlugAndPlayDevicesW,
};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA, GetLastError, MAX_PATH,
};
use windows_sys::Win32::Security::Cryptography::{
    CERT_STORE_ADD_USE_EXISTING, CERT_STORE_NO_CRYPT_RELEASE_FLAG, CERT_STORE_PROV_SYSTEM_W,
    CERT_SYSTEM_STORE_LOCAL_MACHINE, CertAddEncodedCertificateToStore, CertCloseStore,
    CertOpenStore, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
};
use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

const POLL: Duration = Duration::from_millis(100);

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn narrow(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Binding {
    Ready,
    Starting,
    Missing,
    Other,
}

fn binding(service: &str, started: bool) -> Binding {
    if service.eq_ignore_ascii_case("usbccgp") {
        // Never replace a composite parent.
        Binding::Ready
    } else if service.eq_ignore_ascii_case("WinUSB") {
        if started {
            Binding::Ready
        } else {
            Binding::Starting
        }
    } else if service.is_empty() {
        Binding::Missing
    } else {
        Binding::Other
    }
}

struct Node<'a> {
    instance_id: String,
    package: &'a Package,
    binding: Binding,
}

/// Match the USB device component exactly. The instance suffix may be
/// a serial or a port path. Neither an &MI_nn child nor another PID
/// should start a bind or delay a connection.
fn package_for<'a>(packages: &[&'a Package], instance: &str) -> Option<&'a Package> {
    let (device, _) = instance.rsplit_once('\\')?;
    packages
        .iter()
        .copied()
        .find(|p| device.eq_ignore_ascii_case(p.hwid))
}

fn nodes<'a>(packages: &[&'a Package]) -> Vec<Node<'a>> {
    unsafe {
        let set = SetupDiGetClassDevsW(
            std::ptr::null(),
            windows_sys::w!("USB"),
            std::ptr::null_mut(),
            DIGCF_ALLCLASSES | DIGCF_PRESENT,
        );
        if set == -1 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for idx in 0.. {
            let mut dev: SP_DEVINFO_DATA = std::mem::zeroed();
            dev.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(set, idx, &mut dev) == 0 {
                break;
            }
            let mut buf = [0u16; MAX_PATH as usize];
            if SetupDiGetDeviceInstanceIdW(
                set,
                &dev,
                buf.as_mut_ptr(),
                buf.len() as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                continue;
            }
            let instance_id = narrow(&buf);
            let Some(package) = package_for(packages, &instance_id) else {
                continue;
            };
            let Some(service) = service_name(set, &dev) else {
                continue;
            };
            let (mut status, mut problem) = (0, 0);
            if CM_Get_DevNode_Status(&mut status, &mut problem, dev.DevInst, 0) != CR_SUCCESS {
                continue;
            }
            out.push(Node {
                instance_id,
                package,
                binding: binding(&service, status & DN_STARTED != 0),
            });
        }
        SetupDiDestroyDeviceInfoList(set);
        out
    }
}

/// A missing Service is normal on a fresh machine. Other errors (e.g.
/// removal during enumeration) must not trigger an install.
fn service_name(set: isize, dev: &SP_DEVINFO_DATA) -> Option<String> {
    read_service(|buf, needed| unsafe {
        if SetupDiGetDeviceRegistryPropertyW(
            set,
            dev,
            SPDRP_SERVICE,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(buf) as u32,
            needed,
        ) != 0
        {
            Ok(())
        } else {
            Err(GetLastError())
        }
    })
}

fn read_service(mut read: impl FnMut(&mut [u16], &mut u32) -> Result<(), u32>) -> Option<String> {
    let mut buf = vec![0u16; 64];
    for _ in 0..3 {
        let mut bytes = 0;
        match read(&mut buf, &mut bytes) {
            Ok(()) => return Some(narrow(&buf)),
            Err(ERROR_INVALID_DATA) => return Some(String::new()),
            Err(ERROR_INSUFFICIENT_BUFFER) => buf.resize((bytes as usize).div_ceil(2), 0),
            Err(_) => return None,
        }
    }
    None
}

pub(super) fn binding_pending(pkg: &Package) -> bool {
    nodes(&[pkg]).iter().any(|n| n.binding != Binding::Ready)
}

pub(super) fn wait_for_driver(pkg: &Package, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    let mut last_seen = start;
    loop {
        let current = nodes(&[pkg]);
        if !current.is_empty() {
            if current.iter().all(|n| n.binding == Binding::Ready) {
                return Ok(());
            }
            last_seen = Instant::now();
        } else if last_seen.elapsed() >= Duration::from_secs(3) {
            bail!("устройство {} отключилось при установке WinUSB", pkg.hwid);
        }
        ensure!(
            start.elapsed() < timeout,
            "Windows не запустила WinUSB для {}. Журнал в {}",
            pkg.hwid,
            log_path().display()
        );
        std::thread::sleep(POLL);
    }
}

/// Install the self-signed signer certificate into the LOCAL MACHINE
/// Root and TrustedPublisher stores so the catalog signature validates
/// for the driver installation. Machine stores are opened explicitly:
/// `CertOpenSystemStore` maps to the CURRENT USER stores, where a Root
/// add from an interactive process pops a modal Windows confirmation
/// dialog (and the wrong store scope for driver validation anyway).
fn install_cert(cer: &[u8]) -> Result<(), String> {
    unsafe {
        for name in ["Root", "TrustedPublisher"] {
            let name_w = wide(name.as_ref());
            let store = CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                0,
                0,
                CERT_STORE_NO_CRYPT_RELEASE_FLAG | CERT_SYSTEM_STORE_LOCAL_MACHINE,
                name_w.as_ptr().cast(),
            );
            if store.is_null() {
                return Err(format!(
                    "CertOpenStore({name}, machine) failed: {}",
                    GetLastError()
                ));
            }
            let ok = CertAddEncodedCertificateToStore(
                store,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                cer.as_ptr(),
                cer.len() as u32,
                CERT_STORE_ADD_USE_EXISTING,
                std::ptr::null_mut(),
            );
            let err = GetLastError();
            CertCloseStore(store, 0);
            if ok == 0 {
                return Err(format!(
                    "CertAddEncodedCertificateToStore({name}, machine) failed: {err}"
                ));
            }
        }
    }
    Ok(())
}

/// SetupCopyOEMInf stages the whole signed package even when there is
/// no matching device. Reusing an identical package is a success.
fn stage(pkg: &Package, dir: &Path) -> Result<()> {
    install_cert(pkg.cer).map_err(anyhow::Error::msg)?;
    let path = dir.join(pkg.inf_name);
    std::fs::write(&path, pkg.inf)?;
    std::fs::write(dir.join(pkg.cat_name), pkg.cat)?;
    let ok = unsafe {
        SetupCopyOEMInfW(
            wide(path.as_os_str()).as_ptr(),
            std::ptr::null(),
            SPOST_PATH,
            0,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("SetupCopyOEMInfW");
    }
    Ok(())
}

fn force_bind(dir: &Path, pkg: &Package) -> Result<()> {
    let path = dir.join(pkg.inf_name);
    let mut reboot = 0;
    let ok = unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            std::ptr::null_mut(),
            wide(pkg.hwid.as_ref()).as_ptr(),
            wide(path.as_os_str()).as_ptr(),
            INSTALLFLAG_FORCE | INSTALLFLAG_NONINTERACTIVE,
            &mut reboot,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("UpdateDriverForPlugAndPlayDevicesW");
    }
    ensure!(
        reboot == 0,
        "Windows требует перезагрузку для установки WinUSB"
    );
    Ok(())
}

fn log_path() -> PathBuf {
    std::env::temp_dir()
        .join(format!("capsula-jb-winusb-{}", std::process::id()))
        .join("session.log")
}

fn log_line(log: &Path, msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let _ = writeln!(f, "[{}] {msg}", now.as_secs());
    }
}

/// Give PnP a chance to start the pre-staged driver. A forced update
/// restarts the node, so don't repeatedly interrupt it. A healthy or
/// disconnected instance clears the delay: MaskROM and usbplug can
/// reuse the very same instance ID within seconds.
#[derive(Default)]
struct Rebindings {
    next: HashMap<String, Instant>,
}

impl Rebindings {
    fn due(&mut self, nodes: &[Node], now: Instant) -> Vec<&'static str> {
        self.next.retain(|id, _| {
            nodes
                .iter()
                .any(|n| n.instance_id == *id && n.binding != Binding::Ready)
        });
        let mut due = Vec::new();
        for n in nodes {
            let delay = match n.binding {
                Binding::Ready | Binding::Starting => continue,
                Binding::Missing => Duration::from_millis(200),
                Binding::Other => Duration::ZERO,
            };
            let next = self
                .next
                .entry(n.instance_id.clone())
                .or_insert(now + delay);
            if now >= *next {
                *next = now + Duration::from_secs(5);
                // One newdev call handles all instances of a hardware ID.
                if !due.contains(&n.package.hwid) {
                    due.push(n.package.hwid);
                }
            }
        }
        due
    }
}

fn supervise(target: Target, dir: tempfile::TempDir, log: PathBuf, stop: mpsc::Receiver<()>) {
    let mut rb = Rebindings::default();
    loop {
        let snapshot = nodes(target.packages());
        let due = rb.due(&snapshot, Instant::now());
        for pkg in target.packages().iter().filter(|p| due.contains(&p.hwid)) {
            if stop.try_recv() != Err(mpsc::TryRecvError::Empty) {
                return;
            }
            log::info!("Устанавливаю WinUSB для {}", pkg.hwid);
            match force_bind(dir.path(), pkg) {
                Ok(()) => log_line(&log, &format!("{} → WinUSB", pkg.hwid)),
                Err(e) => {
                    let msg = format!("Не удалось установить WinUSB для {}: {e:#}", pkg.hwid);
                    log_line(&log, &msg);
                    log::warn!("{msg}");
                }
            }
        }
        if stop.recv_timeout(POLL) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
}

/// One worker per live session. A GUI can switch models or start
/// another session in the same process, so the stop signal must be
/// session-local and cannot be a file named after the process ID.
pub struct Session {
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    pub fn start(target: Target) -> Result<Self> {
        ensure!(
            unsafe { IsUserAnAdmin() } != 0,
            "Для установки WinUSB нужны права администратора"
        );
        let log = log_path();
        std::fs::create_dir_all(log.parent().unwrap())?;
        let dir = tempfile::Builder::new()
            .prefix("capsula-winusb-")
            .tempdir()?;
        for pkg in target.packages() {
            log::info!("Подготавливаю WinUSB для {}", pkg.hwid);
            if let Err(e) = stage(pkg, dir.path()) {
                log_line(&log, &format!("{}: {e:#}", pkg.hwid));
                return Err(e).with_context(|| {
                    format!(
                        "Не удалось подготовить WinUSB для {}. Журнал в {}",
                        pkg.hwid,
                        log.display()
                    )
                });
            }
            log_line(&log, &format!("{}: пакет в Driver Store", pkg.hwid));
        }
        let (stop, rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("winusb".into())
            .spawn(move || supervise(target, dir, log, rx))?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn owns_console() -> bool {
    let mut procs = [0u32; 2];
    unsafe { !GetConsoleWindow().is_null() && GetConsoleProcessList(procs.as_mut_ptr(), 2) == 1 }
}

/// A GUI launch from Explorer needs no extra console window. Leave
/// a shared terminal (and its redirected output) alone.
pub fn detach_own_console() {
    if owns_console() {
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
    }
}

/// Pause before exit when this console window was created for the
/// process alone — what happens when an unelevated console (or
/// Explorer) launches the tool and Windows elevates it into a NEW
/// console: without a pause the window (and all the output) would
/// vanish with the process. A shared terminal (two or more attached
/// processes) or no console at all gets no pause.
pub fn pause_if_own_console() {
    use std::io::{BufRead, Write};
    if !owns_console() {
        return;
    }
    let mut out = std::io::stdout();
    let _ = writeln!(out, "\nнажмите Enter, чтобы закрыть окно...");
    let _ = out.flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
}

/// An elevated relaunch may start with CWD = C:\Windows\System32 (the
/// elevation broker's default); the tool writes ota/backup/work
/// relative to the CWD, so move to the executable's directory in that
/// case. Returns the new CWD when it was changed.
pub fn fix_cwd_if_system32() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let cwd_s = cwd.to_string_lossy().to_lowercase();
    if !cwd_s.contains("\\windows\\system32") {
        return None;
    }
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    std::env::set_current_dir(&exe_dir).ok()?;
    Some(exe_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PACKAGE_330D, PACKAGE_330E};

    #[test]
    fn leave_post_boot_adb_devices_and_interfaces_alone() {
        for target in [Target::Amlogic, Target::Rockchip] {
            for id in [
                r"USB\VID_2207&PID_0006\ADB",
                r"USB\VID_2207&PID_0006&MI_00\child",
                r"USB\VID_18D1&PID_4E26\ADB",
                r"USB\VID_18D1&PID_4E26&MI_01\child",
            ] {
                assert!(package_for(target.packages(), id).is_none(), "{id}");
            }
        }
    }

    #[test]
    fn only_exact_download_device_ids_are_managed() {
        let rockchip = Target::Rockchip.packages();
        for id in [
            r"USB\VID_2207&PID_330D&MI_00\child",
            r"USB\VID_2207&PID_330E0\other",
            r"USB\VID_1B8E&PID_C003\mini",
        ] {
            assert!(package_for(rockchip, id).is_none());
        }
        let mini = r"usb\vid_1b8e&pid_c003\5&example&0&4";
        assert!(package_for(Target::Amlogic.packages(), mini).is_some());
        assert_eq!(
            package_for(rockchip, r"USB\VID_2207&PID_330D\serial")
                .unwrap()
                .hwid,
            PACKAGE_330D.hwid
        );
    }

    #[test]
    fn service_read_handles_size_changes_and_distinguishes_absence_from_failure() {
        let service = read_service(|buf, bytes| {
            if buf.len() < 128 {
                *bytes = 256;
                return Err(ERROR_INSUFFICIENT_BUFFER);
            }
            buf[..7].copy_from_slice(&wide("WinUSB".as_ref()));
            Ok(())
        });
        assert_eq!(service.as_deref(), Some("WinUSB"));
        assert_eq!(
            read_service(|_, _| Err(ERROR_INVALID_DATA)).as_deref(),
            Some("")
        );
        assert_eq!(read_service(|_, _| Err(5)), None);
    }

    #[test]
    fn new_modes_do_not_inherit_the_rebind_cooldown() {
        let mut rb = Rebindings::default();
        let now = Instant::now();
        let mut node = Node {
            instance_id: r"USB\VID_2207&PID_330E\port".into(),
            package: &PACKAGE_330E,
            binding: binding("", false),
        };
        assert!(rb.due(std::slice::from_ref(&node), now).is_empty());
        let later = now + Duration::from_millis(300);
        assert_eq!(
            rb.due(std::slice::from_ref(&node), later),
            [PACKAGE_330E.hwid]
        );
        assert!(rb.due(std::slice::from_ref(&node), later).is_empty());
        node.binding = binding("WinUSB", false);
        assert_eq!(node.binding, Binding::Starting);
        node.binding = binding("WINUSB", true);
        assert!(rb.due(std::slice::from_ref(&node), later).is_empty());
        node.binding = binding("Rockusb", true);
        assert_eq!(
            rb.due(std::slice::from_ref(&node), later),
            [PACKAGE_330E.hwid]
        );
        rb.due(&[], later);
        assert_eq!(
            rb.due(std::slice::from_ref(&node), later),
            [PACKAGE_330E.hwid]
        );
        node.binding = binding("usbccgp", true);
        assert!(rb.due(&[node], later).is_empty());
    }

    #[test]
    #[ignore = "installs certificates and packages machine-wide on an elevated disposable Windows runner"]
    fn stage_signed_packages_without_hardware() {
        let dir = tempfile::tempdir().unwrap();
        for target in [Target::Rockchip, Target::Amlogic] {
            for pkg in target.packages() {
                stage(pkg, dir.path()).unwrap();
            }
        }
    }
}
