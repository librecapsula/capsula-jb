//! The Mini's U-Boot environment holds its serial number and boot state.

use amlogic::{AmlogicSession, Transport};
use anyhow::{Context, anyhow};
use jb_core::progress::{Progress, ProgressFn};

/// Capture the raw text export of the u-boot environment. bulkcmd
/// replies go to the serial console, so the environment is exported
/// into DRAM and read back over USB (flasher.sh `capture_env`). The
/// buffer is zeroed first — otherwise the tail carries the 0x55 wall
/// of the BL2 memory test.
pub fn capture_env_raw<T: Transport>(s: &mut AmlogicSession<T>) -> anyhow::Result<Vec<u8>> {
    s.bulk_cmd(&format!(
        "echo; mw.b {:#x} 0 {:#x}",
        amlogic::ENV_ADDR,
        amlogic::ENV_SIZE
    ))
    .context("mw.b")?;
    s.bulk_cmd(&format!("echo; env export -t {:#x}", amlogic::ENV_ADDR))
        .context("env export")?;
    let buf = s
        .read_dram(amlogic::ENV_ADDR, amlogic::ENV_SIZE, &|_| {})
        .context("чтение окружения из DRAM")?;
    Ok(buf)
}

/// Decode an environment snapshot as text.
pub fn capture_env<T: Transport>(s: &mut AmlogicSession<T>) -> anyhow::Result<String> {
    let buf = capture_env_raw(s)?;
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| anyhow!("текст окружения не завершён NUL"))?;
    Ok(String::from_utf8_lossy(&buf[..end])
        .trim_matches('\u{55}')
        .trim_end()
        .to_string())
}

pub const STOCK_BOOT: &str = "run storeboot";

pub fn value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key == name).then_some(value)
    })
}

/// The USB VID/PID is shared by unrelated boards. Identify the stock Mini
/// loader by its board initialization, slot selection and boot routines,
/// independently of the installed system and the current boot command.
pub fn require_mini(raw: &[u8]) -> anyhow::Result<jb_core::firmware::BootSlot> {
    use anyhow::ensure;
    let serial = crate::capture::serial_number(raw)?;
    let text = crate::capture::environment_text(raw)?;
    let slot = crate::firmware::active_slot(text)?;
    let preboot = value(text, "preboot").unwrap_or_default();
    let boot = value(text, "storeboot").unwrap_or_default();
    ensure!(
        serial.len() == 16
            && !serial.bytes().all(|b| b == b'0')
            && !serial.bytes().all(|b| b == b'F')
            && value(text, "bootloader_version") == Some("U-Boot 2015.01")
            && value(text, "loadaddr") == Some("1080000")
            && value(text, "boot_part") == Some(slot.boot_partition())
            && value(text, "active_slot").is_some()
            && preboot.contains("i2c dev 2;i2c mw 0x15 0x61 0x60;")
            && preboot.contains("gpio set GPIOZ_4;i2c mw 0x3c 0x00 0x00;")
            && preboot.contains("run storeargs;")
            && value(text, "storeargs").is_some_and(|s| s.contains("slot_suffix=${active_slot}"))
            && boot.contains(
                "if imgread kernel ${boot_part} ${loadaddr}; then bootm ${loadaddr}; fi;"
            ),
        "окружение U-Boot не подтверждает штатный загрузчик Капсулы Мини A113X"
    );
    Ok(slot)
}

/// Validate the RAM edits before committing, and re-export the environment
/// after saveenv. Never copy another speaker's environment or raw reserved area.
pub fn save_checked<T: Transport>(
    s: &mut AmlogicSession<T>,
    original: &[u8],
    progress: ProgressFn,
    check: impl Fn(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let verify = |s: &mut AmlogicSession<T>| -> anyhow::Result<()> {
        let current = capture_env_raw(s)?;
        anyhow::ensure!(
            crate::capture::serial_number(&current)? == crate::capture::serial_number(original)?
                && require_mini(&current)? == require_mini(original)?,
            "изменился серийный номер колонки или слот U-Boot"
        );
        check(crate::capture::environment_text(&current)?)
    };
    verify(s)?;
    progress(Progress::WriteStarted {
        name: "U-Boot env".into(),
    });
    s.bulk_cmd("echo; saveenv")
        .context("не удалось сохранить окружение U-Boot")?;
    progress(Progress::VerifyStarted {
        name: "U-Boot env".into(),
    });
    verify(s)?;
    progress(Progress::Verified {
        name: "U-Boot env".into(),
    });
    Ok(())
}
