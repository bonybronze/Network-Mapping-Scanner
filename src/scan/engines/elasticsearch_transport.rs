//! Elasticsearch-compatible node handshake. This probe sends no cluster actions.
use crate::types::ServiceDetectionConfig;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, timeout_at},
};
use tokio_rustls::{TlsConnector, rustls::pki_types::ServerName};

const LEGACY_HEADER: u32 = 7_170_099;
const CURRENT_HEADER: u32 = 8_800_000;
const ACTION: &[u8] = b"internal:tcp/handshake";
const MAX_FRAME: usize = 512;

pub(super) async fn probe(
    target: SocketAddr,
    config: &ServiceDetectionConfig,
    deadline: Instant,
) -> io::Result<Value> {
    let prefer_tls =
        config.probe_options.server_name.is_some() || config.probe_options.tls_ca_pem.is_some();
    let attempts = [
        (prefer_tls, CURRENT_HEADER),
        (prefer_tls, LEGACY_HEADER),
        (!prefer_tls, CURRENT_HEADER),
        (!prefer_tls, LEGACY_HEADER),
    ];
    let mut tls_connector = None;
    let mut tls_error = None;
    let mut last_error = invalid();
    for (index, (use_tls, version)) in attempts.into_iter().enumerate() {
        let now = Instant::now();
        if deadline <= now {
            break;
        }
        // Reserve time for the alternate wire versions and transport.
        let attempt_deadline =
            now + deadline.saturating_duration_since(now) / (attempts.len() - index) as u32;
        let result = timeout_at(attempt_deadline, async {
            let connect_deadline = attempt_deadline
                .min(Instant::now() + Duration::from_secs(config.connect_timeout_seconds));
            let mut stream = timeout_at(connect_deadline, TcpStream::connect(target))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timeout"))??;
            if use_tls {
                if tls_connector.is_none() {
                    tls_connector = Some(TlsConnector::from(Arc::new(
                        super::encrypted_dns::tls_config(config)?,
                    )));
                }
                let name = config
                    .probe_options
                    .server_name
                    .clone()
                    .unwrap_or_else(|| target.ip().to_string());
                let name = ServerName::try_from(name).map_err(io::Error::other)?;
                let mut secured = tls_connector
                    .as_ref()
                    .unwrap()
                    .connect(name, stream)
                    .await
                    .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))?;
                let mut reply = exchange(&mut secured, version).await?;
                reply["transport"] = json!("tls");
                reply["certificate_verified"] = json!(true);
                Ok::<Value, io::Error>(reply)
            } else {
                let mut reply = exchange(&mut stream, version).await?;
                reply["transport"] = json!("tcp");
                Ok(reply)
            }
        })
        .await;
        match result {
            Ok(Ok(reply)) => return Ok(reply),
            Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                return Err(error);
            }
            Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
                tls_error = Some(error)
            }
            Ok(Err(error)) => last_error = error,
            Err(_) => {
                last_error =
                    io::Error::new(io::ErrorKind::TimedOut, "transport handshake timed out")
            }
        }
    }
    Err(tls_error.unwrap_or(last_error))
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    version: u32,
) -> io::Result<Value> {
    let mut request_id = [0u8; 8];
    SystemRandom::new()
        .fill(&mut request_id)
        .map_err(|_| io::Error::other("transport nonce generation failed"))?;
    request_id[0] &= 0x7f;
    stream.write_all(&request(version, request_id)).await?;

    let mut header = [0u8; 6];
    stream.read_exact(&mut header).await?;
    let length = u32::from_be_bytes(header[2..].try_into().unwrap()) as usize;
    if header[..2] != *b"ES" || !(20..=MAX_FRAME).contains(&length) {
        return Err(invalid());
    }
    let mut frame = [0u8; MAX_FRAME];
    stream.read_exact(&mut frame[..length]).await?;
    response(&frame[..length], version, request_id).ok_or_else(invalid)
}

fn request(version: u32, request_id: [u8; 8]) -> Vec<u8> {
    let legacy = version == LEGACY_HEADER;
    let mut metadata = vec![0, 0];
    if legacy {
        metadata.push(0);
    }
    metadata.push(ACTION.len() as u8);
    metadata.extend_from_slice(ACTION);
    // Request payload begins with the empty parent task ID.
    let payload: &[u8] = if legacy {
        &[0, 4, 0xc3, 0xf9, 0xeb, 0x03]
    } else {
        b"\0\x0a\xe8\x8f\x9b\x04\x059.0.0"
    };
    let mut frame = b"ES".to_vec();
    frame.extend_from_slice(&((17 + metadata.len() + payload.len()) as u32).to_be_bytes());
    frame.extend_from_slice(&request_id);
    frame.push(8);
    frame.extend_from_slice(&version.to_be_bytes());
    frame.extend_from_slice(&(metadata.len() as u32).to_be_bytes());
    frame.extend_from_slice(&metadata);
    frame.extend_from_slice(payload);
    frame
}

fn response(frame: &[u8], version: u32, request_id: [u8; 8]) -> Option<Value> {
    if frame.get(..8)? != request_id
        || frame.get(8) != Some(&9)
        || frame.get(9..13)? != version.to_be_bytes()
        || frame.get(13..19)? != [0, 0, 0, 2, 0, 0]
    {
        return None;
    }
    let mut body = &frame[19..];
    let transport_version = read_vint(&mut body)?;
    if !(7_000_000..=20_000_000).contains(&transport_version) {
        return None;
    }
    if version == CURRENT_HEADER {
        let length = read_vint(&mut body)? as usize;
        if body.len() != length
            || !(5..=48).contains(&length)
            || !body
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
            || body.iter().filter(|&&b| b == b'.').count() < 2
        {
            return None;
        }
    } else if !body.is_empty() {
        return None;
    }
    Some(
        json!({"confirmation":"transport_handshake","wire_version":version,"transport_version":transport_version}),
    )
}

fn read_vint(body: &mut &[u8]) -> Option<u32> {
    let mut value = 0u32;
    for shift in (0..=28).step_by(7) {
        let (&byte, remaining) = body.split_first()?;
        *body = remaining;
        if shift == 28 && byte > 0x0f {
            return None;
        }
        value |= u32::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return (byte != 0 || shift == 0).then_some(value);
        }
    }
    None
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Elasticsearch transport handshake",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ServiceProbeOptions;
    use tokio::net::TcpListener;
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{
            self,
            pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        },
    };

    async fn reply<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, version: u32) {
        let mut header = [0u8; 6];
        stream.read_exact(&mut header).await.unwrap();
        let length = u32::from_be_bytes(header[2..].try_into().unwrap()) as usize;
        let mut request_body = vec![0u8; length];
        stream.read_exact(&mut request_body).await.unwrap();
        let id: [u8; 8] = request_body[..8].try_into().unwrap();
        assert_eq!(request(version, id), [&header[..], &request_body].concat());
        assert!(response(&request_body, version, id).is_none());

        let mut payload = id.to_vec();
        payload.push(9);
        payload.extend_from_slice(&version.to_be_bytes());
        payload.extend_from_slice(&[0, 0, 0, 2, 0, 0]);
        if version == LEGACY_HEADER {
            payload.extend_from_slice(&[0xc3, 0xf9, 0xeb, 0x03]);
        } else {
            payload.extend_from_slice(b"\xe8\x8f\x9b\x04\x059.0.0");
        }
        assert!(response(&payload, version, [0; 8]).is_none());
        stream.write_all(b"ES").await.unwrap();
        stream.write_u32(payload.len() as u32).await.unwrap();
        stream.write_all(&payload).await.unwrap();
    }

    #[tokio::test]
    async fn identifies_legacy_transport_on_a_nonstandard_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // A legacy node closes the unsupported modern framing. There is
            // no version inference from a closed connection.
            let (mut unsupported, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 60];
            unsupported.read_exact(&mut request).await.unwrap();
            drop(unsupported);
            let (mut legacy, _) = listener.accept().await.unwrap();
            reply(&mut legacy, LEGACY_HEADER).await;
        });
        let result = probe(
            address,
            &ServiceDetectionConfig::default(),
            Instant::now() + Duration::from_secs(4),
        )
        .await
        .unwrap();
        assert_eq!(result["wire_version"], LEGACY_HEADER);
        assert_eq!(result["transport"], "tcp");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn identifies_modern_transport_after_verified_tls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let certs =
            CertificateDer::pem_slice_iter(include_bytes!("encrypted_dns_fixtures/server.pem"))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
        let key =
            PrivateKeyDer::from_pem_slice(include_bytes!("encrypted_dns_fixtures/server.key"))
                .unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();
            reply(&mut stream, CURRENT_HEADER).await;
        });
        let config = ServiceDetectionConfig {
            probe_options: ServiceProbeOptions {
                server_name: Some("probe.test".into()),
                tls_ca_pem: Some(include_str!("encrypted_dns_fixtures/ca.pem").into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let result = probe(address, &config, Instant::now() + Duration::from_secs(4))
            .await
            .unwrap();
        assert_eq!(result["wire_version"], CURRENT_HEADER);
        assert_eq!(result["transport"], "tls");
        assert_eq!(result["certificate_verified"], true);
        server.await.unwrap();
    }
}
