//! The overlay file set placed into the data partition. The set is
//! platform-independent (rockchip patches it into ext4 userdata, the
//! amlogic Mini into the UBIFS data volume); the per-platform builders
//! own the filesystem mechanics.

use crate::scenario::Params;
mod marker;
mod wifi;
pub(crate) use marker::overlay_marker;
pub use marker::{JailbreakStatus, MARKER_PATH, MAX_MARKER_SIZE};
pub use wifi::{MAX_WIFI_CONFIG, WIFI_CONFIG, WifiConfigError, WifiError, WifiNetwork};

/// Prefix inside the data partition: the overlayfs upper layer. Files
/// placed here show up at the root of the running system.
pub const UPPER_DIR: &str = "/overlay/upper";

/// Dirs the stock boot scripts expect to exist in the data partition:
/// overlayfs needs an EMPTY workdir next to the upper layer
/// (S23overlayfs.sh mounts workdir=/data/overlay/work). Created on
/// fresh images; on captures they already exist (mkdir is a no-op).
pub const LAYOUT_DIRS: &[&str] = &["/overlay", UPPER_DIR, "/overlay/work"];

/// adbd build (aarch64/glibc; built in docker/adbd, linked against
/// glibc 2.31 / OpenSSL 1.1 — runs on the stock rootfs). Listens on
/// USB and TCP:5555 at once (ADBD_TCP_PORT overrides the port).
pub const OVERLAY_ADBD: &[u8] = include_bytes!("../../../resources/overlay/usr/bin/adbd");
/// USB gadget flag for firmwares that parse it; harmless elsewhere.
pub const OVERLAY_USB_CONFIG: &[u8] =
    include_bytes!("../../../resources/overlay/etc/init.d/.usb_config");
const ADBD_PATH: &str = "/overlay/upper/usr/bin/adbd";
const VOICE_PATH: &str = "/overlay/upper/etc/init.d/S97voice-agent.sh";
const VOICE_STUB: &[u8] = b"#!/bin/sh\nexit 0\n";
const SELF_CHECK_PATH: &str = "/overlay/upper/etc/init.d/S98selfcheck.sh";

// Stock S98 can roll back and reboot after OTA, but it also marks the
// running slot successful on every boot. Keep that part even without S97.
const CONFIRM_SLOT: &[u8] = br#"#!/bin/sh
[ "$1" = start ] || exit 0

if [ -x /usr/bin/rkboot_control ]; then
    /usr/bin/rkboot_control now || exit 1
else
    /usr/bin/boot-control set-bootable now || exit 1
fi

if [ -f /data/update_successful ]; then
    rm -f /data/update_successful && sync
fi
"#;

const VOICE_OVERRIDES: [(&str, &[u8]); 2] =
    [(VOICE_PATH, VOICE_STUB), (SELF_CHECK_PATH, CONFIRM_SLOT)];

/// One overlay file (the path is inside the data partition).
pub struct OverlayFile {
    pub path: String,
    pub data: Vec<u8>,
    pub mode: u32,
}

/// Static files plus a profile to merge once the builder has opened the data filesystem.
#[derive(Default)]
pub struct Overlay {
    pub files: Vec<OverlayFile>,
    pub wifi: Option<WifiNetwork>,
}

impl Overlay {
    pub fn new(marker: String, params: &Params) -> Self {
        let mut files = Vec::with_capacity(3 + VOICE_OVERRIDES.len());
        if params.adbd {
            files.push(OverlayFile {
                path: ADBD_PATH.into(),
                data: OVERLAY_ADBD.to_vec(),
                mode: 0o755,
            });
        }
        files.push(OverlayFile {
            path: format!("{UPPER_DIR}/etc/init.d/.usb_config"),
            data: OVERLAY_USB_CONFIG.to_vec(),
            mode: 0o644,
        });
        files.push(OverlayFile {
            path: MARKER_PATH.into(),
            data: marker.into_bytes(),
            mode: 0o644,
        });
        if params.disable_voice_agent {
            // rcS sources each script in a separate subshell on both platforms.
            files.extend(VOICE_OVERRIDES.map(|(path, data)| OverlayFile {
                path: path.into(),
                data: data.to_vec(),
                mode: 0o755,
            }));
        }
        Self {
            files,
            wifi: params.wifi.clone(),
        }
    }
}

/// On a reinstall, remove only disabled overrides that still match our bytes.
/// The reader skips missing, non-regular and oversized files.
pub fn obsolete_overrides<E>(
    files: &[OverlayFile],
    read: impl Fn(&str, u64) -> Result<Option<Vec<u8>>, E>,
) -> Result<Vec<&'static str>, E> {
    let mut remove = Vec::new();
    if !files.iter().any(|f| f.path == MARKER_PATH) {
        return Ok(remove);
    }
    let marker = read(MARKER_PATH, MAX_MARKER_SIZE)?;
    if !matches!(
        JailbreakStatus::inspect(|| Ok(marker)),
        JailbreakStatus::Legacy | JailbreakStatus::Current | JailbreakStatus::Different(_)
    ) {
        return Ok(remove);
    }
    for (path, expected) in [(ADBD_PATH, OVERLAY_ADBD)]
        .into_iter()
        .chain(VOICE_OVERRIDES)
    {
        if !files.iter().any(|f| f.path == path)
            && read(path, expected.len() as u64)?.as_deref() == Some(expected)
        {
            remove.push(path);
        }
    }
    Ok(remove)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_an_override_requires_a_previous_installation_and_a_new_marker() {
        let next = Overlay::new(overlay_marker(), &Params::default());
        for (marker, files) in [
            (None, next.files.as_slice()),
            (Some(b"other".to_vec()), next.files.as_slice()),
            (Some(overlay_marker().into_bytes()), &[][..]),
        ] {
            let paths = obsolete_overrides(files, |path, _| {
                Ok::<_, ()>(if path == MARKER_PATH {
                    marker.clone()
                } else {
                    Some(VOICE_STUB.to_vec())
                })
            })
            .unwrap();
            assert!(paths.is_empty());
        }
    }

    #[test]
    fn optional_overrides_match_stock_init_paths_and_keep_secrets_out_of_logs() {
        let defaults = Overlay::new("test".into(), &Params::default()).files;
        assert_eq!(defaults.len(), 3);
        assert!(defaults.iter().any(|f| f.path.ends_with("/usr/bin/adbd")));

        let params = Params {
            adbd: false,
            disable_voice_agent: true,
            wifi: Some(WifiNetwork::new("IEEE", "password").unwrap()),
            ..Params::default()
        };
        let overlay = Overlay::new("test".into(), &params);
        let files = overlay.files;
        assert!(!files.iter().any(|f| f.path.ends_with("/usr/bin/adbd")));
        let get = |path| files.iter().find(|f| f.path == path).unwrap();
        let init = get("/overlay/upper/etc/init.d/S97voice-agent.sh");
        assert_eq!(init.mode, 0o755);
        assert_eq!(init.data, b"#!/bin/sh\nexit 0\n");
        let check = get("/overlay/upper/etc/init.d/S98selfcheck.sh");
        assert_eq!(check.mode, 0o755);
        assert_eq!(check.data, CONFIRM_SLOT);
        let wifi = overlay.wifi.unwrap().file(&[]).unwrap();
        assert_eq!(wifi.path, "/overlay/upper/etc/wpa_supplicant.conf");
        assert_eq!(wifi.mode, 0o600);
        let config = std::str::from_utf8(&wifi.data).unwrap();
        // WPA-PSK test vector for "IEEE" / "password".
        let key = "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e";
        assert!(config.contains("\tssid=49454545\n"));
        assert!(config.contains(&format!("\tpsk={key}\n")));
        assert!(!config.contains("password"));
        let debug = format!("{params:?}");
        assert!(!debug.contains("IEEE") && !debug.contains(key) && !debug.contains("password"));
    }

    #[cfg(unix)]
    #[test]
    fn self_check_clears_the_ota_marker_only_after_confirming_the_current_slot() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        // Run as sourced by rcS/rcK, with only the simulated board's tools available.
        let script = std::str::from_utf8(CONFIRM_SLOT)
            .unwrap()
            .replace("/usr/bin/", "./")
            .replace("/data/", "./");
        for (tool, args) in [
            ("rkboot_control", "now"),
            ("boot-control", "set-bootable now"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            fs::write(root.join("init.sh"), &script).unwrap();
            for name in [tool, "sync"] {
                let path = root.join(name);
                fs::write(
                    &path,
                    "#!/bin/sh\necho \"${0##*/}\" \"$@\"\nexit \"$RESULT\"\n",
                )
                .unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::os::unix::fs::symlink("/bin/rm", root.join("rm")).unwrap();
            let marker = root.join("update_successful");
            let run = |action, result| {
                let out = Command::new("/bin/sh")
                    .current_dir(root)
                    .env_clear()
                    .env("PATH", root)
                    .env("RESULT", result)
                    .args(["-c", ". ./init.sh", "rcS", action])
                    .output()
                    .unwrap();
                assert!(
                    out.stderr.is_empty(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(out.status.success(), result == "0");
                String::from_utf8(out.stdout).unwrap()
            };
            fs::write(&marker, "NEW_VERSION=44.90\n").unwrap();
            assert_eq!(run("stop", "0"), "");
            assert!(marker.exists());
            assert_eq!(run("start", "1"), format!("{tool} {args}\n"));
            assert!(marker.exists());
            assert_eq!(run("start", "0"), format!("{tool} {args}\nsync\n"));
            assert!(!marker.exists());
            assert_eq!(run("start", "0"), format!("{tool} {args}\n"));
        }
    }

    #[test]
    fn wifi_lengths_count_bytes_and_preserve_spaces_and_quotes() {
        for (ssid, password) in [
            ("", "password"),
            (&"а".repeat(17), "password"),
            ("a\nb", "password"),
            ("a", "1234567"),
            ("a", &"x".repeat(64)),
            ("a", "pass\0word"),
        ] {
            assert!(WifiNetwork::new(ssid, password).is_err());
        }
        let network = WifiNetwork::new(" \"я ", &"x".repeat(63)).unwrap();
        assert!(
            String::from_utf8(network.file(&[]).unwrap().data)
                .unwrap()
                .contains("\tssid=2022d18f20\n")
        );
    }
}
