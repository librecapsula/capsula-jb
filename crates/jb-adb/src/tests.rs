use super::*;
use rsadb::transport::{MessageSink, MessageSource, StreamTransport, Transport, WireConfig};
use rsadb::wire::{Command, Message};
use tokio::io::duplex;

#[test]
fn match_only_the_rebooted_speaker() {
    let mini = Target::Serial("ABC123");
    assert!(mini.matches(Some("abc123"), "1", &[1]));
    for serial in [None, Some(""), Some("ABC124")] {
        assert!(!mini.matches(serial, "1", &[1]));
    }
    let rockchip = Target::Port {
        bus: "2",
        path: &[3, 1],
    };
    assert!(rockchip.matches(None, "2", &[3, 1]));
    assert!(!rockchip.matches(None, "1", &[3, 1]));
    assert!(!rockchip.matches(None, "2", &[3, 2]));
}

#[test]
fn local_server_must_have_one_online_match() {
    let entry = |serial: &str, state: &str| DeviceEntry {
        serial: serial.to_owned(),
        state: state.to_owned(),
        attributes: vec![],
    };
    let mut list = vec![entry("phone", "device"), entry("abc", "offline")];
    assert_eq!(server_serial(&list, "ABC"), None);
    list[1].state = "device".into();
    assert_eq!(server_serial(&list, "ABC"), Some("abc"));
    list.push(entry("ABC", "device"));
    assert_eq!(server_serial(&list, "ABC"), None);
}

#[tokio::test(start_paused = true)]
async fn missing_or_replaced_usb_instance_restarts_the_window_and_timeout_is_finite() {
    let mut ids = [Some(1), Some(1), None, Some(1), Some(2), Some(2), Some(2)]
        .into_iter()
        .enumerate();
    let poll = async || {
        let (index, id) = ids.next().unwrap();
        Some((id?, index))
    };
    assert_eq!(wait_stable(POLL * 2, None, poll).await.unwrap(), 6);
    let absent = wait_stable(POLL, None, async || None::<(u8, ())>);
    assert!(
        timeout(Duration::from_secs(61), absent)
            .await
            .unwrap()
            .is_err()
    );
    let short = wait_stable(POLL * 2, Some(POLL), async || Some((1, ())));
    assert!(short.await.is_err());
}

const MARKER: &str = "capsula-jb userspace 2026-01-03T00:00:00Z\n";

#[tokio::test(start_paused = true)]
async fn legacy_adbd_responds_in_chunks_before_dhcp_is_ready() -> Result<()> {
    // Exercise the real rsadb reader, writer and legacy shell, without USB.
    let (a, b) = duplex(1024);
    let mut peer = StreamTransport::new(b);
    peer.configure(WireConfig::negotiated(0x01000000, 4096));
    let speaker = async {
        let hello = peer.recv().await?;
        assert_eq!(hello.command, Command::Connect);
        assert_eq!((hello.arg0, hello.arg1), (0x01000000, 4096));
        peer.send(Message::new(
            Command::Connect,
            0x01000000,
            4096,
            "device::\0",
        ))
        .await?;
        for address in [
            "wlan0 Link encap:Ethernet\r\n",
            "  inet addr:192.0.2.42  Bcast:192.0.2.255\r\n",
        ] {
            let open = peer.recv().await?;
            assert_eq!(open.command, Command::Open);
            assert_eq!(
                &open.payload[..],
                b"shell:/bin/cat /etc/jailbreak && /sbin/ifconfig wlan0\0"
            );
            let id = open.arg0;
            peer.send(Message::empty(Command::Okay, 7, id)).await?;
            for chunk in [MARKER, address] {
                peer.send(Message::new(Command::Write, 7, id, chunk))
                    .await?;
                assert_eq!(peer.recv().await?.command, Command::Okay);
            }
            peer.send(Message::empty(Command::Close, 7, id)).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let client = async {
        let session = shell::connect(StreamTransport::new(a)).await?;
        shell::check(&session, MARKER).await
    };
    let (_, address) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(speaker, client)
    })
    .await??;
    assert_eq!(address, Some(Ipv4Addr::new(192, 0, 2, 42)));
    Ok(())
}

#[tokio::test]
async fn unexpected_auth_is_not_accepted_as_our_overlay() -> Result<()> {
    let (a, b) = duplex(1024);
    let mut peer = StreamTransport::new(b);
    peer.send(Message::new(Command::Auth, 1, 0, "token"))
        .await?;
    assert!(shell::connect(StreamTransport::new(a)).await.is_err());
    Ok(())
}
