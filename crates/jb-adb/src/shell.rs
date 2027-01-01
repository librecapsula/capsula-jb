use anyhow::{Context, Result, ensure};
use rsadb::session::{Banner, Negotiated};
use rsadb::transport::{Transport, WireConfig};
use rsadb::wire::{Command, Message, VERSION_MIN};
use rsadb::{Channel, Connection, Session};
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::time::{sleep, timeout};

// The bundled android-tools 4.2.2 daemon speaks the original checksummed
// protocol, with no AUTH. Use rsadb's no-key session entry point: never
// read/write ~/.android/adbkey or prompt a different device for access.
pub(super) async fn connect(mut transport: impl Transport) -> Result<Session> {
    const MAX_DATA: u32 = 4096;
    transport.configure(WireConfig::negotiated(VERSION_MIN, MAX_DATA));
    transport
        .send(Message::new(
            Command::Connect,
            VERSION_MIN,
            MAX_DATA,
            "host::\0",
        ))
        .await?;
    let reply = transport.recv().await?;
    ensure!(
        reply.command == Command::Connect && reply.arg0 == VERSION_MIN && reply.arg1 > 0,
        "Неподдерживаемый ответ adbd."
    );
    let banner = Banner::parse(&String::from_utf8_lossy(&reply.payload));
    ensure!(banner.kind == "device", "Неожиданный тип устройства ADB.");
    let negotiated = Negotiated {
        banner,
        version: VERSION_MIN,
        max_payload: MAX_DATA.min(reply.arg1),
    };
    transport.configure(WireConfig::negotiated(
        negotiated.version,
        negotiated.max_payload,
    ));
    Ok(Session::start(transport, negotiated))
}

// Only fixed, read-only commands. No profile contents, SSID or user input
// are included. Both stock systems ship /sbin/ifconfig and use wlan0.
const SERVICE: &str = "shell:/bin/cat /etc/jailbreak && /sbin/ifconfig wlan0";

pub(super) async fn check(conn: &impl Connection, marker: &str) -> Result<Option<Ipv4Addr>> {
    // DHCP can still be in progress even after adbd has started.
    for attempt in 0..=4 {
        if attempt != 0 {
            sleep(Duration::from_secs(2)).await;
        }
        let output = timeout(Duration::from_secs(3), read_status(conn))
            .await
            .context("Нет ответа от ADB.")?
            .context("Не удалось прочитать состояние колонки через ADB.")?;
        if let Some(ip) = parse(&output, marker)? {
            return Ok(Some(ip));
        }
    }
    Ok(None)
}

async fn read_status(conn: &impl Connection) -> Result<Vec<u8>> {
    let mut channel = conn.open(SERVICE).await?;
    let mut output = Vec::new();
    while let Some(bytes) = channel.recv().await? {
        ensure!(
            output.len() + bytes.len() <= 8192,
            "Слишком длинный ответ ADB."
        );
        output.extend_from_slice(&bytes);
    }
    channel.close().await?;
    Ok(output)
}

fn parse(output: &[u8], marker: &str) -> Result<Option<Ipv4Addr>> {
    // Legacy shell has no exit status and its PTY can turn LF into CRLF.
    let text = String::from_utf8_lossy(output);
    let mut lines = text.lines();
    ensure!(
        lines.next().map(str::trim_end) == Some(marker.trim_end()),
        "Не удалось подтвердить запуск записанного оверлея."
    );
    for line in lines {
        let mut words = line.split_whitespace();
        if words.next() != Some("inet") {
            continue;
        }
        // BusyBox "inet addr:192.0.2.5" or net-tools "inet 192.0.2.5".
        if let Some(value) = words.next()
            && let Ok(ip) = value.trim_start_matches("addr:").parse::<Ipv4Addr>()
            && !ip.is_unspecified()
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_multicast()
            && !ip.is_broadcast()
        {
            return Ok(Some(ip));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_current_marker_and_a_usable_interface_address_count() {
        let marker = "capsula-jb userspace now\n";
        assert!(parse(b"capsula-jb userspace then\r\ninet 192.0.2.1", marker).is_err());
        assert!(parse(b"", marker).is_err());
        let ip = Some(Ipv4Addr::new(192, 0, 2, 1));
        for (line, expected) in [
            ("  inet addr:192.0.2.1  Bcast:192.0.2.255", ip),
            ("  inet 192.0.2.1 netmask 255.255.255.0", ip),
            ("  inet6 addr: fe80::42/64", None),
            ("  inet addr:0.0.0.0", None),
            ("  inet 169.254.1.1", None),
            ("  inet invalid Bcast:192.0.2.255", None),
            ("wlan0: error fetching interface information", None),
        ] {
            let reply = format!("capsula-jb userspace now\r\nwlan0\r\n{line}\r\n");
            assert_eq!(parse(reply.as_bytes(), marker).unwrap(), expected, "{line}");
        }
    }
}
