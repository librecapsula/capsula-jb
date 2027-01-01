//! Read-path regressions: the USB boundary is mocked, the protocol and
//! writer (including its partial/error behavior) are real.

use amlogic::{Error, Step, req};
use std::cell::RefCell;
use std::io::{self, Write};
pub mod common;
use common::{cmd, head, session};

#[test]
fn upload_writer_preserves_split_packets_and_tail() {
    let mut steps = cmd("upload store bootloader normal 0x10201");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 4096, 16, head(65536)),
        Step::BulkIn(vec![0x11; 17]),
        Step::BulkIn(vec![0x22; 65519]),
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(513)),
        Step::BulkIn(vec![0x33; 513]),
    ]);
    let mut s = session(steps);
    let progress = RefCell::new(Vec::new());
    let mut out = Vec::new();
    let n = s
        .upload_store_to("bootloader", 66049, &mut out, &|n| {
            progress.borrow_mut().push(n);
        })
        .unwrap();
    assert_eq!(n, 66049);
    assert_eq!(&out[..17], &[0x11; 17]);
    assert!(out[17..65536].iter().all(|&b| b == 0x22));
    assert_eq!(&out[65536..], &[0x33; 513]);
    assert_eq!(*progress.borrow(), [17, 65536, 66049]);
}

#[test]
fn upload_writer_preserves_prefix_on_disconnect() {
    let mut steps = cmd("upload store bootloader normal 0x4");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(4)),
        Step::BulkIn(b"ab".to_vec()),
        Step::BulkError("link disconnected".into()),
    ]);
    let mut s = session(steps);
    let mut out = Vec::new();
    let err = s
        .upload_store_to("bootloader", 4, &mut out, &|_| {})
        .unwrap_err();
    assert!(matches!(err, Error::Usb(ref text) if text.contains("link disconnected")));
    assert_eq!(out, b"ab");
}

struct FullDisk(Vec<u8>);

impl Write for FullDisk {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.0.len() == 2 {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        let n = data.len().min(2 - self.0.len());
        self.0.extend_from_slice(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn upload_writer_failure_stops_before_next_burst() {
    let mut steps = cmd("upload store bootloader normal 0x8");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(4)),
        Step::BulkIn(b"abcd".to_vec()),
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(4)),
        Step::BulkIn(b"efgh".to_vec()),
    ]);
    let mut s = session(steps);
    let mut out = FullDisk(Vec::new());
    let err = s
        .upload_store_to("bootloader", 8, &mut out, &|_| {})
        .unwrap_err();
    assert!(matches!(err, Error::Io(ref e) if e.kind() == io::ErrorKind::StorageFull));
    assert_eq!(out.0, b"ab");
    assert_eq!(s.transport().pos, 4);
}

#[test]
fn upload_rejects_burst_larger_than_remaining_before_bulk() {
    let mut steps = cmd("upload store bootloader normal 0x201");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(1024)),
        Step::BulkIn(vec![7; 1024]),
    ]);
    let mut s = session(steps);
    let mut out = Vec::new();
    assert!(
        s.upload_store_to("bootloader", 513, &mut out, &|_| {})
            .is_err()
    );
    assert!(out.is_empty());
    assert_eq!(s.transport().pos, 3);
}

#[test]
fn upload_rejects_short_head_before_bulk() {
    let mut steps = cmd("upload store bootloader normal 0x4");
    steps.push(Step::ControlIn(req::READ_MEDIA, 4096, 1, vec![0; 15]));
    let mut s = session(steps);
    assert!(
        s.upload_store_to("bootloader", 4, &mut Vec::new(), &|_| {})
            .is_err()
    );
    assert_eq!(s.transport().pos, 3);
}

/// A zero-length header ends the store stream cleanly, including when
/// the first transfer ends before any payload arrives.
#[test]
fn upload_store_keeps_the_prefix_before_an_empty_head() {
    for size in [0, 0x8000] {
        let mut steps = cmd("upload store data normal 0x20000");
        if size > 0 {
            steps.extend([
                Step::ControlIn(req::READ_MEDIA, 4096, 16, head(size)),
                Step::BulkIn(vec![0x33; size as usize]),
            ]);
        }
        steps.push(Step::ControlIn(req::READ_MEDIA, 4096, 16, head(0)));
        let mut s = session(steps);
        assert_eq!(
            s.upload_store("data", 0x20000, &|_| {}).unwrap(),
            vec![0x33; size as usize]
        );
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }
}

#[test]
fn dram_read_rejects_a_short_stream() {
    let mut steps = cmd("upload mem 0x2000000 normal 0x4");
    steps.push(Step::ControlIn(req::READ_MEDIA, 4096, 1, head(0)));
    let mut s = session(steps);
    assert!(s.read_dram(amlogic::ENV_ADDR, 4, &|_| {}).is_err());
}

#[test]
fn upload_rejects_unknown_partition_and_oversized_range_before_usb() {
    for (name, size) in [("bootloader;echo", 4), ("bootloader", 0x200001)] {
        let mut s = session(vec![]);
        assert!(matches!(
            s.upload_store_to(name, size, &mut Vec::new(), &|_| {}),
            Err(Error::InvalidArgument(_))
        ));
        assert!(s.transport().last_timeout.is_none());
    }
}

#[test]
fn upload_preserves_bytes_from_an_errored_completion_and_stops() {
    for prefix in [b"ab".as_slice(), b"abcd".as_slice()] {
        let mut steps = cmd("upload store bootloader normal 0x4");
        steps.extend([
            Step::ControlIn(req::READ_MEDIA, 4096, 1, head(4)),
            Step::BulkPartialError(prefix.to_vec(), "device disconnected".into()),
            Step::BulkIn(b"cd".to_vec()),
        ]);
        let mut s = session(steps);
        let mut out = Vec::new();
        let err = s
            .upload_store_to("bootloader", 4, &mut out, &|_| {})
            .unwrap_err();
        assert!(matches!(
            err,
            Error::PartialRead {
                reason: ref text, ..
            } if text.contains("disconnected")
        ));
        assert_eq!(out, prefix);
        assert_eq!(s.transport().pos, 4);
    }
}

#[test]
fn upload_empty_payload_error_identifies_stream_offset_and_announced_burst() {
    let mut steps = cmd("upload store bootloader normal 0x8");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(4)),
        Step::BulkIn(b"abcd".to_vec()),
        Step::ControlIn(req::READ_MEDIA, 4096, 1, head(4)),
        Step::BulkIn(b"ef".to_vec()),
        Step::BulkIn(vec![]),
    ]);
    let mut s = session(steps);
    let mut out = Vec::new();
    let error = s
        .upload_store_to("bootloader", 8, &mut out, &|_| {})
        .unwrap_err();
    assert!(error.to_string().contains("stream offset 0x4"));
    assert!(error.to_string().contains("announced 0x4"));
    assert!(error.to_string().contains("head="));
    assert_eq!(out, b"abcdef");
    assert_eq!(s.transport().pos, s.transport().steps.len());
}

#[test]
fn boundary_zlp_ends_a_store_stream_but_truncates_a_dram_read() {
    let after_one_burst = |text| {
        let mut steps = cmd(text);
        steps.extend([
            Step::ControlIn(req::READ_MEDIA, 4096, 16, head(65536)),
            Step::BulkIn(vec![0x42; 65536]),
            Step::ControlIn(req::READ_MEDIA, 4096, 16, head(65536)),
            Step::BulkIn(vec![]),
        ]);
        session(steps)
    };
    let mut store = after_one_burst("upload store data normal 0x20000");
    let mut out = Vec::new();
    assert_eq!(
        store
            .upload_store_to("data", 131072, &mut out, &|_| {})
            .unwrap(),
        65536
    );
    assert_eq!(out, vec![0x42; 65536]);
    assert_eq!(store.transport().pos, store.transport().steps.len());

    let mut ram = after_one_burst("upload mem 0x2000000 normal 0x20000");
    assert!(matches!(
        ram.read_dram(amlogic::ENV_ADDR, 131072, &|_| {}),
        Err(Error::InvalidResponse(_))
    ));
    assert_eq!(ram.transport().pos, ram.transport().steps.len());
}

#[test]
fn upload_store_empty_first_burst_is_error() {
    let mut steps = cmd("upload store data normal 0x10000");
    steps.extend([
        Step::ControlIn(req::READ_MEDIA, 4096, 16, head(65536)),
        Step::BulkIn(vec![]),
    ]);
    let mut s = session(steps);
    assert!(
        s.upload_store_to("data", 65536, &mut Vec::new(), &|_| {})
            .is_err()
    );
}

#[test]
fn store_size_requires_page_aligned_capacity_within_the_partition() {
    assert!(matches!(
        session(vec![]).partition_readable_size("bad;cmd"),
        Err(Error::InvalidArgument(_))
    ));
    for size in [
        0x4dc0000u64,
        0,
        2049,
        0x4e00800,
        u64::MAX,
        0xa5a5a5a5a5a5a5a5,
    ] {
        let mut steps = cmd("echo; mw.b 0x1080000 0xa5 0x8");
        steps.extend(cmd("echo; store size data 0x1080000"));
        steps.extend(common::uploaded_bytes(&size.to_le_bytes()));
        let mut s = session(steps);
        let result = s.partition_readable_size("data");
        if size == 0x4dc0000 {
            assert_eq!(result.unwrap(), 0x4dc0000);
        } else {
            assert!(
                matches!(result, Err(Error::InvalidResponse(_))),
                "size={size:#x}"
            );
        }
        assert_eq!(s.transport().pos, s.transport().steps.len());
    }
}
