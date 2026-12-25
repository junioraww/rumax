use super::{TransportFactory, TransportReader, TransportWriter};
use crate::models::{Request, Response};
use crate::errors::{ClientResult, Error};

use async_trait::async_trait;
use bytes::{BufMut, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::{client::TlsStream, TlsConnector};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::{sync::Arc};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};


use serde_json::{Map, Value as JsonValue};
use rmpv::{Value as MsgPackValue};
use rmpv::decode::read_value;

use super::proxy::ProxyConfig;

pub enum MobileStream {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
}

impl AsyncRead for MobileStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MobileStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

fn msgpack_to_json(val: MsgPackValue) -> JsonValue {
    match val {
        MsgPackValue::Nil => JsonValue::Null,
        MsgPackValue::Boolean(b) => JsonValue::Bool(b),
        MsgPackValue::Integer(i) => {
            const MAX_SAFE_INT: u64 = 9_007_199_254_740_991;
            if let Some(v) = i.as_u64() {
                if v > MAX_SAFE_INT {
                    JsonValue::String(v.to_string())
                } else {
                    JsonValue::Number(v.into())
                }
            }
            else if let Some(v) = i.as_i64() {
                 if v < -(MAX_SAFE_INT as i64) {
                     JsonValue::String(v.to_string())
                 } else {
                     JsonValue::Number(v.into())
                 }
            } 
            else {
                JsonValue::Null
            }
        }
        MsgPackValue::F32(f) => JsonValue::Number(serde_json::Number::from_f64(f as f64).unwrap_or_else(|| 0.into())),
        MsgPackValue::F64(f) => JsonValue::Number(serde_json::Number::from_f64(f).unwrap_or_else(|| 0.into())),
        MsgPackValue::String(s) => JsonValue::String(s.into_str().unwrap_or_default()),
        MsgPackValue::Binary(b) => JsonValue::String(String::from_utf8_lossy(&b).to_string()),
        MsgPackValue::Array(vec) => {
            JsonValue::Array(vec.into_iter().map(msgpack_to_json).collect())
        },
        MsgPackValue::Map(vec) => {
            let mut map = Map::new();
            for (k, v) in vec {
                let key_str = match k {
                    MsgPackValue::String(s) => s.into_str().unwrap_or_default(),
                    MsgPackValue::Integer(i) => i.to_string(),
                    MsgPackValue::Boolean(b) => b.to_string(),
                    _ => "unknown".to_string(),
                };
                map.insert(key_str, msgpack_to_json(v));
            }
            JsonValue::Object(map)
        }
        MsgPackValue::Ext(_, _) => JsonValue::Null,
    }
}

pub struct MobileTransport {
    stream: MobileStream,
}

const DEFAULT_ROOT_CA: &[u8] = crate::MINTSIFRY_ROOT_CA;

impl MobileTransport {
    pub async fn connect_tls(
        host: &str,
        port: u16,
        use_custom_ca: bool,
        custom_cert_path: Option<&str>,
    ) -> ClientResult<Self> {
        Self::connect_tls_with_proxy(host, port, use_custom_ca, custom_cert_path, None).await
    }

    pub async fn connect_tls_with_proxy(
        host: &str,
        port: u16,
        use_custom_ca: bool,
        custom_cert_path: Option<&str>,
        proxy: Option<&ProxyConfig>,
    ) -> ClientResult<Self> {
        let clean_host = host.trim();
        let net_host = if let Ok(std::net::IpAddr::V6(v6)) = clean_host.trim_start_matches('[').trim_end_matches(']').parse() {
            format!("[{}]", v6)
        } else {
            clean_host.to_string()
        };

        let tcp = super::proxy::open_proxied_stream(proxy, &net_host, port).await?;

        let cert_path = custom_cert_path.map(|s| s.to_string());
        let config = tokio::task::spawn_blocking(move || {
            create_tls_config(use_custom_ca, cert_path.as_deref())
        })
        .await
        .map_err(|e| Error::ConnectionFailed(format!("TLS config task error: {}", e)))?
        .map_err(|e| Error::ConnectionFailed(format!("TLS config error: {}", e)))?;

        let connector = TlsConnector::from(Arc::new(config));
        let tls_domain_str = if clean_host.starts_with('[') && clean_host.ends_with(']') && clean_host.len() >= 2 {
            &clean_host[1..clean_host.len() - 1]
        } else {
            clean_host
        };

        let domain = ServerName::try_from(tls_domain_str.to_string())
            .map_err(|_| Error::ConnectionFailed("Invalid DNS name".into()))?;

        let tls_stream = connector.connect(domain, tcp).await
            .map_err(|e| Error::ConnectionFailed(format!("TLS Error: {}", e)))?;

        Ok(Self { stream: MobileStream::Tls(tls_stream) })
    }

    pub fn into_stream(self) -> MobileStream {
        self.stream
    }
}

pub(crate) fn create_tls_config(use_custom_ca: bool, cert_path: Option<&str>) -> Result<ClientConfig, String> {
    crate::ensure_tls_provider();
    let mut root_store = RootCertStore::empty();

    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    if use_custom_ca {
        let certs: Vec<CertificateDer> = if let Some(path) = cert_path {
            CertificateDer::pem_file_iter(path)
                .map_err(|e| format!("Не удалось открыть файл {}: {}", path, e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("Ошибка парсинга PEM файла: {}", e))?
        } else {
            rustls_pki_types::CertificateDer::pem_slice_iter(DEFAULT_ROOT_CA)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("Ошибка парсинга встроенного PEM: {}", e))?
        };

        for cert in certs {
            root_store.add(cert).map_err(|e| format!("Ошибка добавления CA: {}", e))?;
        }
    }

    let config = ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(config)
}

impl TransportFactory for MobileTransport {
    type Reader = MobileReader;
    type Writer = MobileWriter;

    fn split(self) -> (Self::Writer, Self::Reader) {
        let (reader, writer) = tokio::io::split(self.stream);
        (MobileWriter { writer }, MobileReader { reader })
    }
}

pub struct MobileWriter {
    writer: tokio::io::WriteHalf<MobileStream>,
}

fn json_to_msgpack(val: &JsonValue) -> MsgPackValue {
    json_to_msgpack_inner(val, false, false)
}

fn json_to_msgpack_inner(
    val: &JsonValue,
    in_settings: bool,
    in_settings_chats: bool,
) -> MsgPackValue {
    match val {
        JsonValue::Null => MsgPackValue::Nil,
        JsonValue::Bool(b) => MsgPackValue::Boolean(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                MsgPackValue::Integer(i.into())
            } else if let Some(u) = n.as_u64() {
                MsgPackValue::Integer(u.into())
            } else if let Some(f) = n.as_f64() {
                MsgPackValue::F64(f)
            } else {
                MsgPackValue::Nil
            }
        }
        JsonValue::String(s) => MsgPackValue::String(s.as_str().into()),
        JsonValue::Array(arr) => MsgPackValue::Array(
            arr.iter()
                .map(|item| json_to_msgpack_inner(item, false, false))
                .collect(),
        ),
        JsonValue::Object(obj) => {
            let mut map = Vec::new();
            for (k, v) in obj {
                if (k == "mode"
                    || k == "chatCacheFingerprint"
                    || k == "chatsCountGroups"
                    || k == "wave"
                    || k == "previewData")
                    && v.is_array()
                {
                    let arr = v.as_array().unwrap();
                    let bytes: Vec<u8> = arr
                        .iter()
                        .filter_map(|x| {
                            x.as_u64()
                                .map(|n| n as u8)
                                .or_else(|| x.as_i64().map(|n| n as u8))
                        })
                        .collect();

                    map.push((
                        MsgPackValue::String(k.as_str().into()),
                        MsgPackValue::Binary(bytes),
                    ));
                    continue;
                }

                if (k == "wave" || k == "previewData") && v.is_string() {
                    let s = v.as_str().unwrap();
                    let bytes = s.as_bytes().to_vec();
                    map.push((
                        MsgPackValue::String(k.as_str().into()),
                        MsgPackValue::Binary(bytes),
                    ));
                    continue;
                }

                let key_val = if in_settings_chats {
                    if let Ok(id) = k.parse::<i64>() {
                        MsgPackValue::Integer(id.into())
                    } else {
                        MsgPackValue::String(k.as_str().into())
                    }
                } else {
                    MsgPackValue::String(k.as_str().into())
                };

                let child_in_settings = k == "settings";
                let child_in_settings_chats = in_settings && k == "chats";
                map.push((
                    key_val,
                    json_to_msgpack_inner(v, child_in_settings, child_in_settings_chats),
                ));
            }
            MsgPackValue::Map(map)
        }
    }
}

pub(crate) fn encode_binary_frame(request: &Request) -> ClientResult<BytesMut> {
    let payload_bytes = if request.payload.is_null() {
        Vec::new()
    } else {
        let mp_payload = json_to_msgpack(&request.payload);
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &mp_payload)
            .map_err(|e| Error::SendFailed(format!("MsgPack encode error: {}", e)))?;
        bytes
    };

    let uncompressed_len = payload_bytes.len();
    if uncompressed_len > 0xFFFFFF {
        return Err(Error::SendFailed("Payload too large".into()));
    }

    let (comp_flag, wire_bytes): (u32, std::borrow::Cow<'_, [u8]>) = if uncompressed_len >= 32 {
        let compressed = lz4_flex::block::compress(&payload_bytes);
        if !compressed.is_empty() && compressed.len() < uncompressed_len {
            let cof = (uncompressed_len / compressed.len()) + 1;
            if cof <= 254 {
                (cof as u32, std::borrow::Cow::Owned(compressed))
            } else {
                (0, std::borrow::Cow::Borrowed(&payload_bytes))
            }
        } else {
            (0, std::borrow::Cow::Borrowed(&payload_bytes))
        }
    } else {
        (0, std::borrow::Cow::Borrowed(&payload_bytes))
    };

    let wire_len = wire_bytes.len();
    if wire_len > 0xFFFFFF {
        return Err(Error::SendFailed("Payload too large".into()));
    }

    let mut buffer = BytesMut::with_capacity(10 + wire_len);
    buffer.put_u8(request.ver as u8);
    buffer.put_u8(request.cmd as u8);
    buffer.put_u16(request.seq as u16);
    buffer.put_u16(request.opcode);

    let packed_len = (comp_flag << 24) | ((wire_len as u32) & 0xFFFFFF);
    buffer.put_u32(packed_len);
    buffer.put_slice(&wire_bytes);

    Ok(buffer)
}

pub(crate) fn decode_binary_payload(
    ver: u8,
    cmd: u8,
    seq: u64,
    opcode: u16,
    comp_flag: u32,
    payload_buf: &[u8],
) -> ClientResult<Response> {
    if payload_buf.is_empty() {
        return Ok(Response {
            ver,
            cmd,
            seq,
            opcode,
            payload: JsonValue::Null,
        });
    }

    const MAX_DECOMPRESSED_SIZE: usize = 5 * 1024 * 1024;
    let decompressed;
    let final_payload_bytes: &[u8] = if comp_flag == 0xFF {
        use std::io::Read;
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(payload_buf)
            .map_err(|e| Error::ApiResponse(serde_json::json!({"error": "Zstd error", "details": e.to_string()})))?;
        let mut buf = Vec::new();
        decoder
            .by_ref()
            .take((MAX_DECOMPRESSED_SIZE + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| Error::ApiResponse(serde_json::json!({"error": "Zstd error", "details": e.to_string()})))?;
        if buf.len() > MAX_DECOMPRESSED_SIZE {
            return Err(Error::ApiResponse(serde_json::json!({"error": "Zstd error", "details": "Decompressed payload exceeds 5 MiB limit"})));
        }
        if let Some(expected) = decoder.decoder.get_checksum_from_data() {
            if decoder.decoder.get_calculated_checksum() != Some(expected) {
                return Err(Error::ApiResponse(serde_json::json!({
                    "error": "Zstd error",
                    "details": "Zstd content checksum mismatch"
                })));
            }
        }
        decompressed = buf;
        &decompressed
    } else if comp_flag != 0 {
        decompressed = lz4_flex::block::decompress(payload_buf, MAX_DECOMPRESSED_SIZE)
            .map_err(|e| Error::ApiResponse(serde_json::json!({"error": "LZ4 error", "details": e.to_string()})))?;
        &decompressed
    } else {
        payload_buf
    };

    if final_payload_bytes.is_empty() {
        return Ok(Response {
            ver,
            cmd,
            seq,
            opcode,
            payload: JsonValue::Null,
        });
    }

    let mut buf = final_payload_bytes;
    let mp_value = read_value(&mut buf).map_err(|e| {
        Error::ApiResponse(serde_json::json!({
            "error": "MsgPack decode error (rmpv)",
            "details": e.to_string()
        }))
    })?;

    Ok(Response {
        ver,
        cmd,
        seq,
        opcode,
        payload: msgpack_to_json(mp_value),
    })
}

pub(crate) fn decode_binary_frame(data: &[u8]) -> ClientResult<Response> {
    if data.len() < 10 {
        return Err(Error::ConnectionFailed(format!(
            "Binary frame too short: {} bytes",
            data.len()
        )));
    }
    let ver = data[0];
    let cmd = data[1];
    let seq = u16::from_be_bytes([data[2], data[3]]) as u64;
    let opcode = u16::from_be_bytes([data[4], data[5]]);
    let packed_len_raw = u32::from_be_bytes([data[6], data[7], data[8], data[9]]);
    let comp_flag = packed_len_raw >> 24;
    let payload_len = (packed_len_raw & 0xFFFFFF) as usize;

    if data.len() < 10 + payload_len {
        return Err(Error::ConnectionFailed(format!(
            "Truncated binary frame: expected {} payload bytes, got {}",
            payload_len,
            data.len() - 10
        )));
    }

    decode_binary_payload(ver, cmd, seq, opcode, comp_flag, &data[10..10 + payload_len])
}

#[async_trait]
impl TransportWriter for MobileWriter {
    async fn send(&mut self, request: Request) -> ClientResult<()> {
        let buffer = encode_binary_frame(&request)?;

        self.writer.write_all(&buffer).await
            .map_err(|e| Error::SendFailed(e.to_string()))?;
        self.writer.flush().await
            .map_err(|e| Error::SendFailed(e.to_string()))?;
        Ok(())
    }
}

pub struct MobileReader {
    reader: tokio::io::ReadHalf<MobileStream>,
}

#[async_trait]
impl TransportReader for MobileReader {
    async fn next_message(&mut self) -> ClientResult<Option<Response>> {
        let mut header = [0u8; 10];
        match self.reader.read_exact(&mut header).await {
            Ok(_) => {},
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(Error::ConnectionFailed(e.to_string())),
        };

        let ver = header[0];
        let cmd = header[1];
        let seq = u16::from_be_bytes([header[2], header[3]]) as u64;
        let opcode = u16::from_be_bytes([header[4], header[5]]);
        let packed_len_raw = u32::from_be_bytes([header[6], header[7], header[8], header[9]]);

        let comp_flag = packed_len_raw >> 24;
        let payload_len = (packed_len_raw & 0xFFFFFF) as usize;

        if payload_len == 0 {
            return Ok(Some(Response {
                ver,
                cmd,
                seq,
                opcode,
                payload: JsonValue::Null,
            }));
        }
        
        let mut payload_buf = vec![0u8; payload_len];
        self.reader.read_exact(&mut payload_buf).await
            .map_err(|e| Error::ConnectionFailed(format!("Payload read err: {}", e)))?;

        decode_binary_payload(ver, cmd, seq, opcode, comp_flag, &payload_buf).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Identity;

    #[test]
    fn encode_null_payload_produces_zero_length_frame() {
        let req = Request {
            ver: 10,
            cmd: 1,
            seq: 42,
            opcode: 1,
            payload: JsonValue::Null,
        };
        let frame = encode_binary_frame(&req).expect("encode");
        assert_eq!(frame.len(), 10);
        assert_eq!(&frame[6..10], &[0, 0, 0, 0]);
    }

    #[test]
    fn encode_and_decode_lz4_compressed_frame() {
        let large_text = "hello_max_protocol_".repeat(20);
        let req = Request {
            ver: 10,
            cmd: 0,
            seq: 7,
            opcode: 64,
            payload: serde_json::json!({ "text": large_text }),
        };
        let frame = encode_binary_frame(&req).expect("encode");
        let packed_len = u32::from_be_bytes([frame[6], frame[7], frame[8], frame[9]]);
        let comp_flag = packed_len >> 24;
        assert!(comp_flag > 0 && comp_flag < 0xFF);
        let resp = decode_binary_payload(10, 1, 7, 64, comp_flag, &frame[10..]).expect("decode");
        assert_eq!(resp.payload["text"], large_text);
    }

    #[test]
    fn decode_zstd_compressed_frame() {
        let mp = json_to_msgpack(&serde_json::json!({ "ok": true, "msg": "zstd_test" }));
        let mut raw = Vec::new();
        rmpv::encode::write_value(&mut raw, &mp).expect("msgpack");
        let compressed = zstd::stream::encode_all(&raw[..], 3).expect("zstd");
        let resp = decode_binary_payload(10, 1, 9, 49, 0xFF, &compressed).expect("decode zstd");
        assert_eq!(resp.payload["ok"], true);
        assert_eq!(resp.payload["msg"], "zstd_test");
    }

    #[test]
    fn decode_zstd_rejects_checksum_mismatch() {
        let mp = json_to_msgpack(&serde_json::json!({ "ok": true }));
        let mut raw = Vec::new();
        rmpv::encode::write_value(&mut raw, &mp).expect("msgpack");

        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).expect("encoder");
        encoder.include_checksum(true).expect("include checksum");
        std::io::Write::write_all(&mut encoder, &raw).expect("write");
        let mut compressed = encoder.finish().expect("finish");

        // Corrupt the 4-byte trailing content checksum.
        let last = compressed.len() - 1;
        compressed[last] ^= 0x01;

        let err = decode_binary_payload(10, 1, 9, 49, 0xFF, &compressed)
            .expect_err("checksum mismatch must fail");
        assert!(matches!(err, Error::ApiResponse(_)));
    }

    #[test]
    fn mobile_identity_matches_android_format() {
        let id = Identity::generate_mobile();
        assert_eq!(id.device_id.len(), 16);
        assert!(id.device_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(id.a_id.as_deref().map(str::len), Some(36));
        assert_eq!(id.user_agent.push_device_type.as_deref(), Some("GCM"));
        assert_eq!(id.mt_instance.len(), 36);
    }

    #[test]
    fn settings_chats_keys_encode_as_msgpack_integers() {
        let payload = serde_json::json!({
            "settings": {
                "chats": {
                    "-100123456": {
                        "dontDisturbUntil": -1,
                        "sound": true,
                        "vibr": true,
                        "led": true
                    }
                }
            }
        });
        let mp = json_to_msgpack(&payload);
        let root_map = mp.as_map().expect("root map");
        let settings_val = root_map
            .iter()
            .find(|(k, _)| k.as_str() == Some("settings"))
            .map(|(_, v)| v)
            .expect("settings");
        let chats_val = settings_val
            .as_map()
            .unwrap()
            .iter()
            .find(|(k, _)| k.as_str() == Some("chats"))
            .map(|(_, v)| v)
            .expect("chats");
        let chats_map = chats_val.as_map().expect("chats map");
        assert_eq!(chats_map[0].0.as_i64(), Some(-100123456));
    }
}
