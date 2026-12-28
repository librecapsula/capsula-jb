//! Synthetic Mini data shared by capture, preflight and NAND round-trip tests.

use amlogic::bbt::{BBT_RSV_LEN, BLOCK_COUNT};

pub(crate) fn env_bytes(text: &str) -> Vec<u8> {
    let mut data = vec![0u8; amlogic::ENV_SIZE];
    data[..text.len()].copy_from_slice(text.as_bytes());
    data
}

pub(crate) fn test_env(serial: &str) -> Vec<u8> {
    env_bytes(&format!("bootcmd=run storeboot\ndeviceid={serial}\n"))
}

pub(crate) fn mini_env(serial: &str, bootcmd: Option<&str>) -> Vec<u8> {
    let command = bootcmd
        .map(|v| format!("bootcmd={v}\n"))
        .unwrap_or_default();
    env_bytes(&format!(
        "deviceid={serial}\n{command}active_slot=_b\nboot_part=boot_b\n\
        bootloader_version=U-Boot 2015.01\nloadaddr=1080000\n\
        preboot=i2c dev 2;i2c mw 0x15 0x61 0x60;gpio set GPIOZ_4;i2c mw 0x3c 0x00 0x00;run storeargs;\n\
        storeargs=setenv bootargs slot_suffix=${{active_slot}}\n\
        storeboot=if imgread kernel ${{boot_part}} ${{loadaddr}}; then bootm ${{loadaddr}}; fi;\n"
    ))
}

pub(crate) fn bbt_raw_with(entries: &[(u32, u8)]) -> Vec<u8> {
    let mut raw = vec![0xff; BBT_RSV_LEN as usize];
    raw[..BLOCK_COUNT].fill(0);
    for &(peb, status) in entries {
        raw[peb as usize] = status;
    }
    raw
}

#[derive(Default)]
struct MiniBuilder {
    strings: Vec<u8>,
    st: Vec<u8>,
}
impl MiniBuilder {
    fn u32(&mut self, v: u32) {
        self.st.extend_from_slice(&v.to_be_bytes());
    }
    fn stroff(&mut self, s: &str) -> u32 {
        let off = self.strings.len() as u32;
        self.strings.extend_from_slice(s.as_bytes());
        self.strings.push(0);
        off
    }
    fn prop(&mut self, name: &str, value: &[u8]) {
        let off = self.stroff(name);
        self.u32(3);
        self.u32(value.len() as u32);
        self.u32(off);
        self.st.extend_from_slice(value);
        while !self.st.len().is_multiple_of(4) {
            self.st.push(0);
        }
    }
    fn begin(&mut self, name: &str) {
        self.u32(1);
        self.st.extend_from_slice(name.as_bytes());
        self.st.push(0);
        while !self.st.len().is_multiple_of(4) {
            self.st.push(0);
        }
    }
    fn end(&mut self) {
        self.u32(2);
    }
    fn build(mut self) -> Vec<u8> {
        self.u32(9);
        let header = 40usize;
        let struct_off = header + 16;
        let total = struct_off + self.st.len() + self.strings.len();
        let mut b = vec![0u8; total];
        let put = |b: &mut Vec<u8>, n: usize, v: u32| b[n..n + 4].copy_from_slice(&v.to_be_bytes());
        put(&mut b, 0, 0xd00d_feed);
        put(&mut b, 4, total as u32);
        put(&mut b, 8, struct_off as u32);
        put(&mut b, 12, (struct_off + self.st.len()) as u32);
        put(&mut b, 16, header as u32);
        put(&mut b, 20, 17);
        put(&mut b, 24, 16);
        put(&mut b, 32, self.strings.len() as u32);
        put(&mut b, 36, self.st.len() as u32);
        b[struct_off..struct_off + self.st.len()].copy_from_slice(&self.st);
        b[struct_off + self.st.len()..].copy_from_slice(&self.strings);
        b
    }
}

pub(crate) fn mini_dtb() -> Vec<u8> {
    dtb_with_fip_size(0x20_0000)
}

// Device replies independent of the production DTB parser and BBT resolver.
pub(crate) const PARTITIONS: [(&str, u32); 7] = [
    ("tpl", 0),
    ("misc", 0x20_0000),
    ("boot_a", 0x100_0000),
    ("boot_b", 0x100_0000),
    ("system_a", 0x400_0000),
    ("system_b", 0x400_0000),
    ("data", 0),
];

pub(crate) fn store_size(name: &str, data_size: usize) -> usize {
    match name {
        "tpl" => 0x80_0000,
        "data" => data_size,
        _ => PARTITIONS.iter().find(|(n, _)| *n == name).unwrap().1 as usize,
    }
}

pub(crate) fn dtb_with_fip_size(fip_size: u32) -> Vec<u8> {
    let mut b = MiniBuilder::default();
    b.begin("");
    b.prop("compatible", b"amlogic,meson-axg");
    b.begin("nand-controller@7800");
    b.prop("compatible", b"amlogic,aml_mtd_nand");
    b.prop("fip_size", &fip_size.to_be_bytes());
    b.begin("nand_partition");
    for (name, size) in PARTITIONS {
        b.begin(name);
        b.prop("size", &size.to_be_bytes());
        b.end();
    }
    b.end();
    b.end();
    b.end();
    b.build()
}
