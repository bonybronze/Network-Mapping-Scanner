use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::{io, net::SocketAddr};
use tokio::{
    net::UdpSocket,
    time::{Instant, timeout_at},
};

pub(super) async fn probe(target: SocketAddr, deadline: Instant) -> io::Result<Option<Value>> {
    let socket = UdpSocket::bind(if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    let mut token = [0u8; 16];
    SystemRandom::new()
        .fill(&mut token)
        .map_err(|_| io::Error::other("TFTP nonce generation failed"))?;
    // Ask for a randomly named nonexistent file. Only an ERROR response can
    // confirm this probe. We never acknowledge or inspect a DATA block.
    let mut request = vec![0, 1];
    request.extend_from_slice(b"inventory-probe-");
    request.extend_from_slice(crate::modules::package::hex(&token).as_bytes());
    request.extend_from_slice(b"\0octet\0");
    socket.send_to(&request, target).await?;

    let mut buffer = [0u8; 517];
    for _ in 0..32 {
        let (n, peer) = match timeout_at(deadline, socket.recv_from(&mut buffer)).await {
            Ok(result) => result?,
            Err(_) => break,
        };
        if peer.ip() == target.ip()
            && peer.port() != 0
            && n <= 516
            && let Some(code) = error_code(&buffer[..n])
        {
            return Ok(Some(
                json!({"error_code": code, "correlation": "peer_ip_and_ephemeral_socket", "transfer_port_changed": peer.port() != target.port()}),
            ));
        }
    }
    Ok(None)
}

fn error_code(frame: &[u8]) -> Option<u8> {
    let [0, 5, 0, code @ (1 | 2), text @ .., 0] = frame else {
        return None;
    };
    (!text.is_empty() && text.iter().all(|byte| (b' '..=b'~').contains(byte))).then_some(*code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn accepts_bounded_error_from_new_transfer_port() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            let (n, client) = listener.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..2], &[0, 1]);
            assert!(buf[..n].ends_with(b"\0octet\0"));
            let transfer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            transfer.send_to(&buf[..n], client).await.unwrap();
            transfer
                .send_to(b"\0\x05\0\x01missing\0", client)
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(60), transfer.recv_from(&mut buf))
                    .await
                    .is_err()
            );
        });
        let result = probe(address, Instant::now() + Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result["error_code"], 1);
        assert_eq!(result["transfer_port_changed"], true);
        peer.await.unwrap();
        assert_eq!(error_code(b"\0\x03\0\x01payload"), None);
        assert_eq!(error_code(b"\0\x05\0\x01missing\0trailer\0"), None);
    }
}
