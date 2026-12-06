use crate::types::ServiceDetectionConfig;
use openssl::{
    ssl::{
        ErrorCode, HandshakeError, SslConnector, SslMethod, SslSessionCacheMode, SslStream,
        SslVersion,
    },
    x509::X509,
};
use serde_json::{Value, json};
use std::{io, net::SocketAddr};
use tokio::{
    io::Interest,
    net::UdpSocket,
    time::{Instant, timeout_at},
};

struct DatagramIo {
    socket: UdpSocket,
    sent: usize,
    received: usize,
}

impl io::Read for DatagramIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.received == 32 {
            return Err(io::Error::other("DTLS receive budget exceeded"));
        }
        let mut datagram = [0u8; 4097];
        let n = self.socket.try_recv(&mut datagram)?;
        self.received += 1;
        if n > 4096 || n > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized DTLS datagram",
            ));
        }
        buf[..n].copy_from_slice(&datagram[..n]);
        Ok(n)
    }
}

impl io::Write for DatagramIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.sent == 32 || buf.len() > 1232 {
            return Err(io::Error::other("DTLS send budget exceeded"));
        }
        let n = self.socket.try_send(buf)?;
        self.sent += 1;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn client_config(config: &ServiceDetectionConfig) -> io::Result<SslConnector> {
    let mut builder = SslConnector::builder(SslMethod::dtls_client()).map_err(io::Error::other)?;
    builder
        .set_min_proto_version(Some(SslVersion::DTLS1_2))
        .map_err(io::Error::other)?;
    builder
        .set_max_proto_version(Some(SslVersion::DTLS1_2))
        .map_err(io::Error::other)?;
    builder.set_read_ahead(true);
    builder.set_session_cache_mode(SslSessionCacheMode::OFF);
    if let Some(pem) = &config.probe_options.tls_ca_pem {
        let certificates = X509::stack_from_pem(pem.as_bytes()).map_err(io::Error::other)?;
        if certificates.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty DTLS CA bundle",
            ));
        }
        for cert in certificates {
            builder
                .cert_store_mut()
                .add_cert(cert)
                .map_err(io::Error::other)?;
        }
    }
    Ok(builder.build())
}

pub(super) async fn probe(
    target: SocketAddr,
    client: &SslConnector,
    server_name: Option<&str>,
    deadline: Instant,
) -> io::Result<Option<Value>> {
    let socket = UdpSocket::bind(if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    socket.connect(target).await?;
    let peer_name = target.ip().to_string();
    let mut ssl = client
        .configure()
        .and_then(|config| config.into_ssl(server_name.unwrap_or(&peer_name)))
        .map_err(io::Error::other)?;
    ssl.set_mtu(1200).map_err(io::Error::other)?;
    let attempt = ssl.connect(DatagramIo {
        socket,
        sent: 0,
        received: 0,
    });
    Ok(complete_handshake(attempt, deadline).await?.filter(|tls| {
        tls.ssl().peer_certificate().is_some() && tls.ssl().verify_result() == openssl::x509::X509VerifyResult::OK
    }).map(|_| json!({"version":"1.2","confirmation":"dtls_handshake","certificate_verified":true})))
}

async fn complete_handshake(
    mut attempt: Result<SslStream<DatagramIo>, HandshakeError<DatagramIo>>,
    deadline: Instant,
) -> io::Result<Option<SslStream<DatagramIo>>> {
    loop {
        match attempt {
            Ok(tls) => return Ok(Some(tls)),
            Err(HandshakeError::WouldBlock(mid)) => {
                let interest = if mid.error().code() == ErrorCode::WANT_WRITE {
                    Interest::WRITABLE
                } else {
                    Interest::READABLE
                };
                match timeout_at(deadline, mid.get_ref().socket.ready(interest)).await {
                    Ok(result) => {
                        result?;
                    }
                    Err(_) => return Ok(None),
                }
                attempt = mid.handshake();
            }
            Err(_) => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ServiceProbeOptions;
    use openssl::{
        pkey::PKey,
        ssl::{Ssl, SslContextBuilder},
    };
    use std::time::Duration;

    async fn fixture(name: &str) -> Option<Value> {
        let certificate =
            X509::from_pem(include_bytes!("encrypted_dns_fixtures/server.pem")).unwrap();
        let key = PKey::private_key_from_pem(include_bytes!("encrypted_dns_fixtures/server.key"))
            .unwrap();
        let mut context = SslContextBuilder::new(SslMethod::dtls_server()).unwrap();
        context.set_certificate(&certificate).unwrap();
        context.set_private_key(&key).unwrap();
        context.set_read_ahead(true);
        let context = context.build();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let peer = tokio::spawn(async move {
            let (_, client) = timeout_at(deadline, listener.peek_from(&mut [0u8; 2048]))
                .await
                .unwrap()
                .unwrap();
            listener.connect(client).await.unwrap();
            let mut ssl = Ssl::new(&context).unwrap();
            ssl.set_mtu(1200).unwrap();
            let handshake = ssl.accept(DatagramIo {
                socket: listener,
                sent: 0,
                received: 0,
            });
            complete_handshake(handshake, deadline)
                .await
                .unwrap()
                .is_some()
        });
        let config = ServiceDetectionConfig {
            probe_options: ServiceProbeOptions {
                tls_ca_pem: Some(include_str!("encrypted_dns_fixtures/ca.pem").into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let client = client_config(&config).unwrap();
        let result = probe(address, &client, Some(name), deadline).await.unwrap();
        assert_eq!(peer.await.unwrap(), result.is_some());
        result
    }

    #[tokio::test]
    async fn verifies_dtls_12_server_on_custom_port() {
        let result = fixture("probe.test").await.unwrap();
        assert_eq!(result["version"], "1.2");
        assert_eq!(result["certificate_verified"], true);
        assert!(fixture("wrong.test").await.is_none());
    }
}
