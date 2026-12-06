//! Single-exchange protocol confirmation for explicitly selected inventory tasks.
use super::tcp_inventory::ber_value;
use serde_json::{Value, json};
use std::io;

#[derive(Clone, Copy)]
enum Protocol {
    Snmp,
    Coap,
    Rpcbind,
    SqlBrowser,
}

pub(super) struct Request {
    protocol: Protocol,
    ids: [u8; 8],
    pub(super) bytes: Vec<u8>,
}

impl Request {
    fn new(protocol: Protocol) -> io::Result<Self> {
        let mut ids = [0; 8];
        if !matches!(protocol, Protocol::SqlBrowser) {
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut ids)
                .map_err(|_| io::Error::other("platform random source unavailable"))?;
        }
        Ok(Self::with_ids(protocol, ids))
    }

    fn with_ids(protocol: Protocol, mut ids: [u8; 8]) -> Self {
        let bytes = match protocol {
            Protocol::Snmp => {
                // Encode two positive, four-byte BER INTEGERs in the USM discovery message.
                ids[0] = (ids[0] & 0x3f) | 0x40;
                ids[4] = (ids[4] & 0x3f) | 0x40;
                let mut bytes = vec![0x30, 0x3d, 0x02, 1, 3, 0x30, 0x10, 0x02, 4];
                bytes.extend_from_slice(&ids[..4]);
                bytes.extend_from_slice(&[
                    0x02, 2, 0x20, 0, 0x04, 1, 0x04, 0x02, 1, 3, 0x04, 16, 0x30, 14, 0x04, 0, 0x02,
                    1, 0, 0x02, 1, 0, 0x04, 0, 0x04, 0, 0x04, 0, 0x30, 20, 0x04, 0, 0x04, 0, 0xa0,
                    14, 0x02, 4,
                ]);
                bytes.extend_from_slice(&ids[4..]);
                bytes.extend_from_slice(&[0x02, 1, 0, 0x02, 1, 0, 0x30, 0]);
                bytes
            }
            Protocol::Coap => {
                // Confirmable GET of the root resource. Retain only the response code.
                let mut bytes = vec![0x48, 1, ids[0], ids[1]];
                bytes.extend_from_slice(&ids);
                bytes
            }
            Protocol::Rpcbind => {
                let mut bytes = ids[..4].to_vec();
                // ONC RPC v2, RPCbind v4, NULL procedure, AUTH_NONE.
                for word in [0u32, 2, 100_000, 4, 0, 0, 0, 0, 0] {
                    bytes.extend_from_slice(&word.to_be_bytes());
                }
                bytes
            }
            Protocol::SqlBrowser => vec![0x03], // SSRP unicast discovery.
        };
        Self {
            protocol,
            ids,
            bytes,
        }
    }

    pub(super) fn for_udp(service: &str) -> io::Result<Option<Self>> {
        let protocol = match service {
            "snmp" => Protocol::Snmp,
            "coap" => Protocol::Coap,
            "rpcbind_udp" => Protocol::Rpcbind,
            "sql_browser" => Protocol::SqlBrowser,
            _ => return Ok(None),
        };
        Self::new(protocol).map(Some)
    }

    pub(super) fn rpcbind() -> io::Result<Self> {
        Self::new(Protocol::Rpcbind)
    }

    pub(super) fn identify(&self, response: &[u8]) -> Option<Value> {
        match self.protocol {
            Protocol::Snmp => snmp_report(response, &self.ids),
            Protocol::Coap => coap_response(response, &self.ids),
            Protocol::Rpcbind => {
                // An accepted SUCCESS reply to NULL has an empty verifier and body.
                let body = response.strip_prefix(&self.ids[..4])?;
                (body == [0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                    .then(|| json!({"rpcbind_version":4,"confirmation":"null_reply"}))
            }
            Protocol::SqlBrowser => sql_browser_response(response),
        }
    }
}

fn ber_uint(input: &mut &[u8], tag: u8) -> Option<u32> {
    let bytes = ber_value(input, tag)?;
    let first = *bytes.first()?;
    if bytes.len() > 5
        || first & 0x80 != 0
        || (first == 0 && bytes.get(1).is_some_and(|next| next & 0x80 == 0))
    {
        return None;
    }
    bytes.iter().try_fold(0u32, |value, byte| {
        value.checked_mul(256)?.checked_add(u32::from(*byte))
    })
}

fn snmp_report(mut response: &[u8], ids: &[u8; 8]) -> Option<Value> {
    let mut message = ber_value(&mut response, 0x30)?;
    if !response.is_empty() || ber_value(&mut message, 0x02)? != [3] {
        return None;
    }
    let mut header = ber_value(&mut message, 0x30)?;
    if ber_value(&mut header, 0x02)? != &ids[..4]
        || !(484..=i32::MAX as u32).contains(&ber_uint(&mut header, 0x02)?)
        || ber_value(&mut header, 0x04)? != [0]
        || ber_value(&mut header, 0x02)? != [3]
        || !header.is_empty()
    {
        return None;
    }
    let mut encoded_usm = ber_value(&mut message, 0x04)?;
    let mut usm = ber_value(&mut encoded_usm, 0x30)?;
    let engine = ber_value(&mut usm, 0x04)?;
    if !encoded_usm.is_empty() || !(5..=32).contains(&engine.len()) {
        return None;
    }
    for _ in 0..2 {
        if ber_uint(&mut usm, 0x02)? > i32::MAX as u32 {
            return None;
        }
    }
    for _ in 0..3 {
        if !ber_value(&mut usm, 0x04)?.is_empty() {
            return None;
        }
    }
    let mut scoped = ber_value(&mut message, 0x30)?;
    let context_engine = ber_value(&mut scoped, 0x04)?;
    if !usm.is_empty()
        || !message.is_empty()
        || (!context_engine.is_empty() && context_engine != engine)
        || !ber_value(&mut scoped, 0x04)?.is_empty()
    {
        return None;
    }
    let mut report = ber_value(&mut scoped, 0xa8)?;
    let request_id = ber_value(&mut report, 0x02)?;
    // A USM error can be reported before the receiver gets the scoped request ID.
    if !scoped.is_empty()
        || (request_id != &ids[4..] && request_id != [0])
        || ber_value(&mut report, 0x02)? != [0]
        || ber_value(&mut report, 0x02)? != [0]
    {
        return None;
    }
    let mut bindings = ber_value(&mut report, 0x30)?;
    let mut binding = ber_value(&mut bindings, 0x30)?;
    // usmStatsUnknownEngineIDs.0 is the expected report for engine discovery.
    if !report.is_empty()
        || !bindings.is_empty()
        || ber_value(&mut binding, 0x06)? != [43, 6, 1, 6, 3, 15, 1, 1, 4, 0]
    {
        return None;
    }
    ber_uint(&mut binding, 0x41)?;
    binding
        .is_empty()
        .then(|| json!({"version":3,"confirmation":"usm_engine_discovery"}))
}

fn coap_option_field(nibble: u8, tail: &mut &[u8]) -> Option<usize> {
    match nibble {
        0..=12 => Some(usize::from(nibble)),
        13 => {
            let (value, rest) = tail.split_first()?;
            *tail = rest;
            Some(13 + usize::from(*value))
        }
        14 => {
            let (value, rest) = tail.split_at_checked(2)?;
            *tail = rest;
            Some(269 + usize::from(u16::from_be_bytes(value.try_into().ok()?)))
        }
        _ => None,
    }
}

fn coap_response(response: &[u8], ids: &[u8; 8]) -> Option<Value> {
    let [0x68, code, id_high, id_low, tail @ ..] = response else {
        return None;
    };
    let (class, detail) = (code >> 5, code & 31);
    if [*id_high, *id_low] != ids[..2] || !matches!(class, 2 | 4 | 5) || *code == 64 {
        return None;
    }
    let mut tail = tail.strip_prefix(ids)?;
    let mut option = 0u16;
    while let Some((header, rest)) = tail.split_first() {
        if *header == 0xff {
            if rest.is_empty() {
                return None;
            }
            break;
        }
        tail = rest;
        let delta = coap_option_field(header >> 4, &mut tail)?;
        option = option.checked_add(u16::try_from(delta).ok()?)?;
        let length = coap_option_field(header & 15, &mut tail)?;
        tail = tail.get(length..)?;
    }
    Some(json!({"version":1,"response_code":format!("{class}.{detail:02}")}))
}

fn sql_browser_response(response: &[u8]) -> Option<Value> {
    let [0x05, lo, hi, data @ ..] = response else {
        return None;
    };
    if data.len() != usize::from(u16::from_le_bytes([*lo, *hi])) {
        return None;
    }
    let instances = std::str::from_utf8(data).ok()?.strip_suffix(";;")?;
    let mut count = 0;
    for instance in instances.split(";;") {
        let mut fields = instance.split(';');
        let (mut server, mut name, mut version) = (false, false, false);
        while let Some(key) = fields.next() {
            let value = fields.next()?;
            if key.is_empty()
                || !key.bytes().all(|byte| byte.is_ascii_alphanumeric())
                || value.is_empty()
                || value.chars().any(char::is_control)
            {
                return None;
            }
            match key {
                "ServerName" if !server => server = true,
                "InstanceName" if !name => name = true,
                "Version" if !version => {
                    let mut parts = value.split('.');
                    if !(2..=4).contains(&parts.clone().count())
                        || !parts.all(|part| part.parse::<u16>().is_ok())
                    {
                        return None;
                    }
                    version = true;
                }
                "ServerName" | "InstanceName" | "Version" => return None,
                _ => {}
            }
        }
        if !(server && name && version) || count >= 64 {
            return None;
        }
        count += 1;
    }
    Some(json!({"instance_count":count,"correlation":"peer_and_receive_window"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(tag: u8, fields: &[&[u8]]) -> Vec<u8> {
        let length: usize = fields.iter().map(|field| field.len()).sum();
        assert!(length < 128);
        let mut value = vec![tag, length as u8];
        value.extend(fields.iter().copied().flatten());
        value
    }

    fn discovery_report(ids: &[u8; 8], request_id: &[u8], counter: u8) -> Vec<u8> {
        let engine = [0x80, 0, 0, 1, 1];
        let engine = message(0x04, &[&engine]);
        let nil = [0x04, 0];
        let zero = [0x02, 1, 0];
        let usm = message(0x30, &[&engine, &zero, &zero, &nil, &nil, &nil]);
        let header = message(
            0x30,
            &[
                &message(0x02, &[&ids[..4]]),
                &[0x02, 2, 0x20, 0],
                &[0x04, 1, 0],
                &[0x02, 1, 3],
            ],
        );
        let binding = message(
            0x30,
            &[
                &[0x06, 10, 43, 6, 1, 6, 3, 15, 1, 1, counter, 0],
                &[0x41, 1, 1],
            ],
        );
        let report = message(
            0xa8,
            &[
                &message(0x02, &[request_id]),
                &zero,
                &zero,
                &message(0x30, &[&binding]),
            ],
        );
        let scoped = message(0x30, &[&engine, &nil, &report]);
        message(
            0x30,
            &[&[0x02, 1, 3], &header, &message(0x04, &[&usm]), &scoped],
        )
    }

    #[test]
    fn snmpv3_requires_correlated_usm_discovery_report() {
        let request = Request::with_ids(Protocol::Snmp, [1, 2, 3, 4, 5, 6, 7, 8]);
        let mut encoded = request.bytes.as_slice();
        assert!(ber_value(&mut encoded, 0x30).is_some());
        assert!(encoded.is_empty());
        let ids = request.ids;
        let valid = discovery_report(&ids, &ids[4..], 4);
        assert_eq!(request.identify(&valid).unwrap()["version"], 3);
        assert!(request.identify(&discovery_report(&ids, &[0], 4)).is_some());
        let mut wrong_ids = ids;
        wrong_ids[3] ^= 1;
        for invalid in [
            discovery_report(&wrong_ids, &ids[4..], 4),
            discovery_report(&ids, &[42], 4),
            discovery_report(&ids, &ids[4..], 5),
            valid[..valid.len() - 1].to_vec(),
            request.bytes.clone(),
        ] {
            assert!(request.identify(&invalid).is_none());
        }
    }

    #[test]
    fn coap_requires_piggybacked_response_with_matching_token_and_options() {
        let request = Request::with_ids(Protocol::Coap, [1, 2, 3, 4, 5, 6, 7, 8]);
        let mut reply = request.bytes.clone();
        reply[..2].copy_from_slice(&[0x68, 132]); // 4.04 is valid protocol evidence.
        assert_eq!(request.identify(&reply).unwrap()["response_code"], "4.04");
        let mut wrong_token = reply.clone();
        wrong_token[4] ^= 1;
        assert!(request.identify(&wrong_token).is_none());
        assert!(request.identify(&[0x60, 0, 1, 2]).is_none());
        assert!(request.identify(&request.bytes).is_none());
        for invalid_option in [&[0x0d][..], &[0x1f], &[0xff], &[0x03, 1]] {
            let mut invalid = reply.clone();
            invalid.extend_from_slice(invalid_option);
            assert!(request.identify(&invalid).is_none());
        }
    }

    #[test]
    fn rpcbind_accepts_only_a_matching_successful_null_reply() {
        let request = Request::with_ids(Protocol::Rpcbind, [1; 8]);
        let mut response = [0; 24];
        response[..4].copy_from_slice(&request.ids[..4]);
        response[7] = 1;
        assert_eq!(request.identify(&response).unwrap()["rpcbind_version"], 4);
        assert!(request.identify(&response[..23]).is_none());
        response[0] ^= 1;
        assert!(request.identify(&response).is_none());
        response[0] ^= 1;
        response[23] = 1;
        assert!(request.identify(&response).is_none());
    }

    #[test]
    fn sql_browser_validates_records_and_only_retains_count() {
        let record = "ServerName;internal;InstanceName;PRIVATE;IsClustered;No;Version;15.0.2000.5;tcp;1433;;";
        let records = record.repeat(2);
        let mut reply = vec![0x05];
        reply.extend_from_slice(&(records.len() as u16).to_le_bytes());
        reply.extend_from_slice(records.as_bytes());
        assert_eq!(
            sql_browser_response(&reply),
            Some(json!({"instance_count":2,"correlation":"peer_and_receive_window"}))
        );
        reply[5] = b'x'; // Loss of a required key in an otherwise well-framed response.
        assert!(sql_browser_response(&reply).is_none());
        reply[5] = b'r';
        reply[1] ^= 1;
        assert!(sql_browser_response(&reply).is_none());
    }
}
