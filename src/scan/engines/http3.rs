//! Confirm QUIC services using the negotiated ALPN and a verified handshake.
use crate::types::ServiceDetectionConfig;
use quinn::{
    AsyncUdpSocket, ClientConfig, Endpoint, EndpointConfig, Runtime, TokioRuntime, TransportConfig,
    UdpPoller,
    crypto::rustls::{HandshakeData, QuicClientConfig},
    udp::{RecvMeta, Transmit},
};
use serde_json::{Value, json};
use std::{
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::time::{Instant, timeout_at};
use tokio_rustls::rustls;

const MAX_SENT_DATAGRAMS: usize = 32;
const H3_NO_ERROR: u32 = 0x100;
pub(super) const HTTP3_ALPN: &[&[u8]] = &[b"h3"];
pub(super) const QUIC_ALPN: &[&[u8]] = &[b"doq"];

// The OS filters the receive path of the connected socket. Also check the send
// address explicitly: on some systems sendmsg can override the connected peer.
#[derive(Debug)]
struct TargetSocket {
    socket: Arc<dyn AsyncUdpSocket>,
    target: SocketAddr,
    sent: Mutex<usize>,
}

impl AsyncUdpSocket for TargetSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.socket.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        if transmit.destination != self.target || transmit.segment_size.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "QUIC send outside probe endpoint",
            ));
        }
        let mut sent = self.sent.lock().unwrap();
        if *sent >= MAX_SENT_DATAGRAMS {
            return Err(io::Error::other("QUIC datagram budget exhausted"));
        }
        self.socket.try_send(transmit)?;
        *sent += 1;
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        buffers: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.socket.poll_recv(cx, buffers, meta)
    }

    fn max_receive_segments(&self) -> usize {
        self.socket.max_receive_segments()
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

pub(super) fn client_config(
    config: &ServiceDetectionConfig,
    alpn: &[&[u8]],
) -> io::Result<ClientConfig> {
    let mut tls = super::encrypted_dns::tls_config(config)?;
    tls.alpn_protocols = alpn.iter().map(|token| token.to_vec()).collect();
    tls.resumption = rustls::client::Resumption::disabled();
    let crypto = QuicClientConfig::try_from(tls).map_err(io::Error::other)?;
    let mut client = ClientConfig::new(Arc::new(crypto));
    let mut transport = TransportConfig::default();
    // HTTP/3 peers can create the three control/QPACK streams. We make no HTTP request.
    transport
        .max_concurrent_bidi_streams(0u32.into())
        .max_concurrent_uni_streams(3u32.into())
        .stream_receive_window(4096u32.into())
        .receive_window(12288u32.into())
        .datagram_receive_buffer_size(None);
    client.transport_config(Arc::new(transport));
    Ok(client)
}

pub(super) async fn probe(
    target: SocketAddr,
    client: &ClientConfig,
    server_name: Option<&str>,
    deadline: Instant,
) -> io::Result<Option<Value>> {
    let bind_ip = if target.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let socket = UdpSocket::bind(SocketAddr::new(bind_ip, 0))?;
    socket.connect(target)?;
    let runtime = Arc::new(TokioRuntime);
    let socket = Arc::new(TargetSocket {
        socket: runtime.wrap_udp_socket(socket)?,
        target,
        sent: Mutex::new(0),
    });
    let endpoint =
        Endpoint::new_with_abstract_socket(EndpointConfig::default(), None, socket, runtime)?;
    let ip_name = target.ip().to_string();
    let connecting = endpoint
        .connect_with(client.clone(), target, server_name.unwrap_or(&ip_name))
        .map_err(io::Error::other)?;
    let connection = match timeout_at(deadline, connecting).await {
        Ok(Ok(connection)) => connection,
        _ => return Ok(None),
    };
    let alpn = connection
        .handshake_data()
        .and_then(|data| data.downcast::<HandshakeData>().ok())
        .and_then(|data| data.protocol)
        .and_then(|token| String::from_utf8(token).ok());
    let close = if alpn.as_deref() == Some("h3") {
        H3_NO_ERROR
    } else {
        0
    };
    connection.close(close.into(), b"");
    Ok(alpn.filter(|_| connection.remote_address() == target).map(
        |alpn| json!({"confirmation":"quic_handshake","alpn":alpn,"certificate_verified":true}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scan::engines::udp, types::ServiceProbeOptions};
    use quinn::{ServerConfig, crypto::rustls::QuicServerConfig};
    use std::sync::atomic::AtomicBool;
    use tokio::time::Duration;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

    async fn fixture(
        services: &[&str],
        alpn: &[u8],
        name: &str,
        trust: bool,
    ) -> Vec<crate::scan::ServiceObservation> {
        let certs =
            CertificateDer::pem_slice_iter(include_bytes!("encrypted_dns_fixtures/server.pem"))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
        let key =
            PrivateKeyDer::from_pem_slice(include_bytes!("encrypted_dns_fixtures/server.key"))
                .unwrap();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        tls.alpn_protocols = vec![alpn.to_vec()];
        let server_config =
            ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        let server = Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = server.local_addr().unwrap();
        let peer = tokio::spawn({
            let server = server.clone();
            async move {
                while let Some(incoming) = server.accept().await {
                    if let Ok(connection) = incoming.await {
                        assert!(
                            connection.accept_bi().await.is_err(),
                            "probe opened an application request stream"
                        );
                    }
                }
            }
        });
        let config = ServiceDetectionConfig {
            required_services: services.iter().map(|&service| service.into()).collect(),
            probe_options: ServiceProbeOptions {
                server_name: Some(name.into()),
                tls_ca_pem: trust.then(|| include_str!("encrypted_dns_fixtures/ca.pem").into()),
                ..Default::default()
            },
            target_timeout_seconds: 2,
            ..Default::default()
        };
        let targets = [crate::scan::PortObservation {
            ip: address.ip().to_string(),
            port: address.port(),
            protocol: "udp".into(),
            state: "unknown".into(),
            source: "udp_target".into(),
            observed_at: 0,
        }];
        let result = udp::run(&config, &targets, &AtomicBool::new(false), None)
            .await
            .unwrap();
        server.close(0u32.into(), b"");
        tokio::time::timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
        let super::super::zgrab2::EngineOutcome::Completed(observations) = result else {
            panic!("expected completed UDP inventory");
        };
        observations
    }

    #[tokio::test]
    async fn udp_inventory_confirms_http3_on_a_custom_port_with_trusted_h3() {
        let observations = fixture(&["dns_udp", "http3"], b"h3", "probe.test", true).await;
        assert_eq!(observations.len(), 1);
        let observation = &observations[0];
        assert_eq!(observation.protocol, "udp");
        assert_eq!(observation.service.as_deref(), Some("http3"));
        assert_eq!(
            observation.data.as_ref().unwrap()["evidence"][0]["result"]["alpn"],
            "h3"
        );
    }

    #[tokio::test]
    async fn udp_inventory_requires_the_h3_alpn_and_valid_certificate() {
        let services = &["http3"];
        assert!(
            fixture(services, b"doq", "probe.test", true)
                .await
                .is_empty()
        );
        assert!(
            fixture(services, b"h3", "wrong.test", true)
                .await
                .is_empty()
        );
        assert!(
            fixture(services, b"h3", "probe.test", false)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn quic_inventory_falls_back_to_doq_on_a_custom_port() {
        let result = fixture(&["http3", "quic"], b"doq", "probe.test", true).await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].service.as_deref(), Some("quic"));
        assert_eq!(
            result[0].data.as_ref().unwrap()["evidence"][0]["result"]["alpn"],
            "doq"
        );
        assert!(
            fixture(&["quic"], b"unknown", "probe.test", true)
                .await
                .is_empty()
        );
    }
}
