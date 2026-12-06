//! Minimal application confirmation for explicitly selected TCP inventory protocols.
use crate::scan::detection::ProbeKind;
use serde_json::{Value, json};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid inventory protocol response",
    )
}

pub(super) async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    probe: ProbeKind,
    limit: usize,
) -> io::Result<Value> {
    let limit = limit.min(8192);
    match probe {
        ProbeKind::Ldap | ProbeKind::Ldaps => ldap(stream, limit).await,
        ProbeKind::Amqp | ProbeKind::Amqps => amqp(stream, limit).await,
        ProbeKind::Mssql => tds(stream, limit).await,
        ProbeKind::Rpcbind => rpcbind(stream, limit).await,
        _ => Err(invalid()),
    }
}

pub(super) fn ber_value<'a>(input: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let [actual, length, tail @ ..] = *input else {
        return None;
    };
    if *actual != tag {
        return None;
    }
    let (length, tail) = match *length {
        0..=127 => (usize::from(*length), tail),
        0x81 => (usize::from(*tail.first()?), tail.get(1..)?),
        0x82 => (
            usize::from(u16::from_be_bytes(tail.get(..2)?.try_into().ok()?)),
            tail.get(2..)?,
        ),
        _ => return None,
    };
    let (value, tail) = tail.split_at_checked(length)?;
    *input = tail;
    Some(value)
}

async fn ldap<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    limit: usize,
) -> io::Result<Value> {
    let mut message_id = [0; 4];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut message_id)
        .map_err(|_| io::Error::other("platform random source unavailable"))?;
    message_id[0] = (message_id[0] & 0x3f) | 0x40;
    // LDAPv3 Root DSE base search, limited to one entry and no attributes (1.1).
    let mut search = vec![0x30, 45, 0x02, 4];
    search.extend_from_slice(&message_id);
    search.extend_from_slice(&[
        0x63, 37, 0x04, 0, 0x0a, 1, 0, 0x0a, 1, 0, 0x02, 1, 1, 0x02, 1, 2, 0x01, 1, 0xff, 0x87, 11,
    ]);
    search.extend_from_slice(b"objectClass");
    search.extend_from_slice(&[0x30, 5, 0x04, 3, b'1', b'.', b'1']);
    stream.write_all(&search).await?;

    for index in 0..2 {
        if stream.read_u8().await? != 0x30 {
            return Err(invalid());
        }
        let length = match stream.read_u8().await? {
            length @ 0..=127 => usize::from(length),
            0x81 => usize::from(stream.read_u8().await?),
            0x82 => usize::from(stream.read_u16().await?),
            _ => return Err(invalid()),
        };
        if !(8..=limit).contains(&length) {
            return Err(invalid());
        }
        let mut frame = vec![0; length];
        stream.read_exact(&mut frame).await?;
        let mut frame = frame.as_slice();
        if ber_value(&mut frame, 0x02) != Some(&message_id) {
            return Err(invalid());
        }
        if index == 0 && frame.first() == Some(&0x64) {
            let mut entry = ber_value(&mut frame, 0x64).ok_or_else(invalid)?;
            ber_value(&mut entry, 0x04).ok_or_else(invalid)?;
            ber_value(&mut entry, 0x30).ok_or_else(invalid)?;
            if !entry.is_empty() || !ldap_controls_valid(frame) {
                return Err(invalid());
            }
            continue;
        }
        let mut result = ber_value(&mut frame, 0x65).ok_or_else(invalid)?;
        let Some([code @ 0..=127]) = ber_value(&mut result, 0x0a) else {
            return Err(invalid());
        };
        ber_value(&mut result, 0x04).ok_or_else(invalid)?;
        ber_value(&mut result, 0x04).ok_or_else(invalid)?;
        if result.first() == Some(&0xa3) {
            ber_value(&mut result, 0xa3).ok_or_else(invalid)?;
        }
        if !result.is_empty() || !ldap_controls_valid(frame) {
            return Err(invalid());
        }
        return Ok(json!({"confirmation":"root_dse_search_done","result_code":code}));
    }
    Err(invalid())
}

fn ldap_controls_valid(mut frame: &[u8]) -> bool {
    frame.is_empty() || (ber_value(&mut frame, 0xa0).is_some() && frame.is_empty())
}

fn amqp_field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (size, tail) = input.split_at_checked(4)?;
    let size = u32::from_be_bytes(size.try_into().ok()?) as usize;
    let (value, tail) = tail.split_at_checked(size)?;
    *input = tail;
    Some(value)
}

async fn amqp<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    limit: usize,
) -> io::Result<Value> {
    // Stop at Connection.Start, before authentication or opening a channel.
    stream.write_all(b"AMQP\0\0\x09\x01").await?;
    if stream.read_u8().await? != 1 || stream.read_u16().await? != 0 {
        return Err(invalid());
    }
    let length = stream.read_u32().await? as usize;
    if !(18..=limit).contains(&length) {
        return Err(invalid());
    }
    let mut frame = vec![0; length];
    stream.read_exact(&mut frame).await?;
    if stream.read_u8().await? != 0xce {
        return Err(invalid());
    }
    let mut fields = frame
        .strip_prefix(&[0, 10, 0, 10, 0, 9])
        .ok_or_else(invalid)?;
    amqp_field(&mut fields).ok_or_else(invalid)?;
    for _ in 0..2 {
        let list = amqp_field(&mut fields).ok_or_else(invalid)?;
        if !list.iter().any(u8::is_ascii_graphic)
            || !list.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
        {
            return Err(invalid());
        }
    }
    if !fields.is_empty() {
        return Err(invalid());
    }
    Ok(json!({"confirmation":"connection_start","protocol_version":"0-9-1"}))
}

async fn tds<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, limit: usize) -> io::Result<Value> {
    // Ask for PRELOGIN negotiation only. The options contain no host or login identifiers.
    let prelogin = [
        0x12, 1, 0, 26, 0, 0, 1, 0, // TDS header
        0, 0, 11, 0, 6, // VERSION
        1, 0, 17, 0, 1, 0xff, // ENCRYPTION and option terminator
        0, 0, 0, 0, 0, 0, 0, // option values
    ];
    stream.write_all(&prelogin).await?;
    let mut payload = Vec::new();
    for _ in 0..32 {
        let mut header = [0; 8];
        stream.read_exact(&mut header).await?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if header[0] != 4 || header[1] > 1 || length <= header.len() || header[7] != 0 {
            return Err(invalid());
        }
        let end = payload.len() + length - header.len();
        if end > limit {
            return Err(invalid());
        }
        let start = payload.len();
        payload.resize(end, 0);
        stream.read_exact(&mut payload[start..]).await?;
        if header[1] == 1 {
            return tds_prelogin(&payload).ok_or_else(invalid);
        }
    }
    Err(invalid())
}

fn tds_prelogin(payload: &[u8]) -> Option<Value> {
    let mut options = Vec::new();
    let mut tail = payload;
    while tail.first().copied()? != 0xff {
        let [token, start_hi, start_lo, size_hi, size_lo, rest @ ..] = tail else {
            return None;
        };
        let start = usize::from(u16::from_be_bytes([*start_hi, *start_lo]));
        let end = start + usize::from(u16::from_be_bytes([*size_hi, *size_lo]));
        if options.len() >= 32 || options.iter().any(|(other, _)| other == token) {
            return None;
        }
        options.push((*token, start..end));
        tail = rest;
    }
    let table_end = payload.len() - tail.len() + 1;
    options.sort_unstable_by_key(|(_, range)| range.start);
    let mut previous_end = table_end;
    let mut version = false;
    let mut encryption = None;
    for (token, range) in options {
        if range.start < previous_end {
            return None;
        }
        previous_end = range.end;
        let value = payload.get(range)?;
        match (token, value) {
            (0, [_, _, _, _, _, _]) => version = true,
            (1, [mode @ 0..=3]) => encryption = Some(*mode),
            (0 | 1, _) => return None,
            _ => {}
        }
    }
    if !version {
        return None;
    }
    Some(json!({"confirmation":"tds_prelogin","encryption_mode":encryption?}))
}

async fn rpcbind<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    limit: usize,
) -> io::Result<Value> {
    let request = super::inventory_protocols::Request::rpcbind()?;
    stream
        .write_u32(0x8000_0000 | request.bytes.len() as u32)
        .await?;
    stream.write_all(&request.bytes).await?;

    let mut reply = [0; 24];
    if reply.len() > limit {
        return Err(invalid());
    }
    let mut offset = 0;
    loop {
        let marker = stream.read_u32().await?;
        let len = (marker & 0x7fff_ffff) as usize;
        if len == 0 || len > reply.len() - offset {
            return Err(invalid());
        }
        stream.read_exact(&mut reply[offset..offset + len]).await?;
        offset += len;
        if marker & 0x8000_0000 != 0 {
            return request.identify(&reply[..offset]).ok_or_else(invalid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tds_confirms_prelogin_and_stops_before_login() {
        let payload = [0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 0xff, 15, 0, 0, 1, 0, 0, 3];
        let mut overlap = payload;
        overlap[7] = 16;
        assert!(tds_prelogin(&overlap).is_none());
        let mut duplicate = payload;
        duplicate[5] = 0;
        assert!(tds_prelogin(&duplicate).is_none());
        assert!(tds_prelogin(&payload[..17]).is_none());

        let (mut client, mut server) = tokio::io::duplex(128);
        let peer = tokio::spawn(async move {
            let mut request = [0; 26];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..4], &[0x12, 1, 0, 26]);
            server.write_all(&[4, 1, 0, 26, 0, 0, 1, 0]).await.unwrap();
            server.write_all(&payload).await.unwrap();
            assert_eq!(server.read(&mut request).await.unwrap(), 0);
        });
        let result = handshake(&mut client, ProbeKind::Mssql, 8192)
            .await
            .unwrap();
        assert_eq!(
            result,
            json!({"confirmation":"tds_prelogin","encryption_mode":3})
        );
        drop(client);
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_rpcbind_checks_record_markers_and_xid() {
        for (matching, over_limit) in [(true, false), (false, false), (true, true)] {
            let (mut client, mut server) = tokio::io::duplex(128);
            let peer = tokio::spawn(async move {
                assert_eq!(server.read_u32().await.unwrap(), 0x8000_0028);
                let mut request = [0; 40];
                server.read_exact(&mut request).await.unwrap();
                let mut response = [0; 24];
                response[..4].copy_from_slice(&request[..4]);
                response[7] = 1;
                if !matching {
                    response[0] ^= 1;
                }
                if over_limit {
                    server.write_u32(0x8000_0019).await.unwrap();
                    return;
                }
                server.write_u32(8).await.unwrap();
                server.write_all(&response[..8]).await.unwrap();
                server.write_u32(0x8000_0010).await.unwrap();
                server.write_all(&response[8..]).await.unwrap();
            });
            let result = handshake(&mut client, ProbeKind::Rpcbind, 8192).await;
            assert_eq!(result.is_ok(), matching && !over_limit);
            peer.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ldap_requires_a_framed_result_for_the_same_message() {
        for wrong_id in [false, true] {
            let (mut client, mut server) = tokio::io::duplex(128);
            let peer = tokio::spawn(async move {
                let mut request = [0; 47];
                server.read_exact(&mut request).await.unwrap();
                assert_eq!(request[8], 0x63);
                assert!(request.ends_with(b"1.1"));
                let mut response = vec![0x30, 15, 0x02, 4];
                response.extend_from_slice(&request[4..8]);
                if wrong_id {
                    response[4] ^= 1;
                }
                response.extend_from_slice(&[0x65, 7, 0x0a, 1, 50, 0x04, 0, 0x04, 0]);
                server.write_all(&response).await.unwrap();
            });
            let result = handshake(&mut client, ProbeKind::Ldap, 8192).await;
            if wrong_id {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap()["result_code"], 50);
            }
            peer.await.unwrap();
        }
    }

    #[tokio::test]
    async fn amqp_requires_connection_start_and_rejects_echo_and_bad_frames() {
        let mut start = vec![1, 0, 0, 0, 0, 0, 28, 0, 10, 0, 10, 0, 9];
        start.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 5]);
        start.extend_from_slice(b"PLAIN");
        start.extend_from_slice(&[0, 0, 0, 5]);
        start.extend_from_slice(b"en_US");
        start.push(0xce);
        let mut bad_frame = start.clone();
        *bad_frame.last_mut().unwrap() = 0;
        for (response, valid) in [
            (start, true),
            (bad_frame, false),
            (b"AMQP\0\0\x09\x01".to_vec(), false),
            (b"HTTP/1.1 200 OK\r\n".to_vec(), false),
        ] {
            let (mut client, mut server) = tokio::io::duplex(128);
            let peer = tokio::spawn(async move {
                let mut request = [0; 8];
                server.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"AMQP\0\0\x09\x01");
                server.write_all(&response).await.unwrap();
            });
            let result = handshake(&mut client, ProbeKind::Amqp, 8192).await;
            assert_eq!(result.is_ok(), valid);
            peer.await.unwrap();
        }
    }
}
