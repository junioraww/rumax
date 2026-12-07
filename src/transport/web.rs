use super::mobile::{create_tls_config, decode_binary_frame, encode_binary_frame};
use super::proxy::{open_proxied_stream, ProxyConfig};
use super::{TransportFactory, TransportReader, TransportWriter};
use crate::models::{Request, Response};
use crate::errors::{ClientResult, Error};

use async_trait::async_trait;
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use http::HeaderValue;
use log::{trace, warn};
use rustls::pki_types::ServerName;
use std::sync::Arc;
use tokio_rustls::TlsConnector;
use url::Url;
use yawc::{CompressionLevel, FrameView, HttpRequestBuilder, OpCode, Options, WebSocket};

pub async fn connect_proxied_websocket(
    url: &str,
    proxy: Option<&ProxyConfig>,
    user_agent: Option<&str>,
    origin: Option<&str>,
    use_custom_ca: bool,
    custom_ca_path: Option<&str>,
) -> ClientResult<WebSocket> {
    let ws_url = Url::parse(url).map_err(|e| Error::ConnectionFailed(e.to_string()))?;
    let host = ws_url
        .host_str()
        .ok_or_else(|| Error::ConnectionFailed("No host in WebSocket URI".into()))?
        .to_string();
    let port = ws_url.port_or_known_default().unwrap_or(443);
    let is_ws = match ws_url.scheme() {
        "ws" => true,
        "wss" => false,
        other => {
            return Err(Error::ConnectionFailed(format!(
                "Unsupported WebSocket scheme: {}",
                other
            )));
        }
    };

    let mut req_builder = HttpRequestBuilder::new();
    if let Some(orig) = origin.filter(|s| !s.is_empty()) {
        if let Ok(hv) = HeaderValue::from_str(orig) {
            req_builder = req_builder.header("Origin", hv);
        }
    }
    if let Some(ua) = user_agent.filter(|s| !s.is_empty()) {
        if let Ok(hv) = HeaderValue::from_str(ua) {
            req_builder = req_builder.header("User-Agent", hv);
        }
    }

    let ws_options = Options::default().with_compression_level(CompressionLevel::fast());
    let tcp = open_proxied_stream(proxy, &host, port).await?;

    if is_ws {
        WebSocket::handshake_with_request(ws_url, tcp, ws_options, req_builder)
            .await
            .map_err(|e| Error::ConnectionFailed(e.to_string()))
    } else {
        let ca_path = custom_ca_path.map(|s| s.to_string());
        let tls_config = tokio::task::spawn_blocking(move || {
            create_tls_config(use_custom_ca, ca_path.as_deref())
        })
        .await
        .map_err(|e| Error::ConnectionFailed(format!("TLS config task error: {}", e)))?
        .map_err(|e| Error::ConnectionFailed(format!("TLS config error: {}", e)))?;

        let connector = TlsConnector::from(Arc::new(tls_config));
        let clean_host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(&host)
            .to_string();
        let domain = ServerName::try_from(clean_host)
            .map_err(|_| Error::ConnectionFailed("Invalid DNS name".into()))?;

        let tls_stream = connector
            .connect(domain, tcp)
            .await
            .map_err(|e| Error::ConnectionFailed(format!("WebSocket TLS Error: {}", e)))?;

        WebSocket::handshake_with_request(ws_url, tls_stream, ws_options, req_builder)
            .await
            .map_err(|e| Error::ConnectionFailed(e.to_string()))
    }
}

pub struct TextWebSocketWriter {
    writer: SplitSink<WebSocket, FrameView>,
}

impl TextWebSocketWriter {
    pub async fn send_text(&mut self, text: String) -> ClientResult<()> {
        self.writer
            .send(FrameView::text(text))
            .await
            .map_err(|e| Error::SendFailed(e.to_string()))
    }

    pub async fn close(&mut self) {
        let _ = self.writer.close().await;
    }
}

pub struct TextWebSocketReader {
    reader: SplitStream<WebSocket>,
}

impl TextWebSocketReader {
    pub async fn next_text(&mut self) -> Option<String> {
        loop {
            match self.reader.next().await {
                Some(frame) => match frame.opcode {
                    OpCode::Close => return None,
                    OpCode::Text => {
                        return Some(String::from_utf8_lossy(&frame.payload).into_owned());
                    }
                    OpCode::Binary => {
                        return Some(String::from_utf8_lossy(&frame.payload).into_owned());
                    }
                    _ => continue,
                },
                None => return None,
            }
        }
    }
}

pub struct TextWebSocket {
    writer: TextWebSocketWriter,
    reader: TextWebSocketReader,
}

impl TextWebSocket {
    pub fn from_ws(ws: WebSocket) -> Self {
        let (writer, reader) = ws.split();
        Self {
            writer: TextWebSocketWriter { writer },
            reader: TextWebSocketReader { reader },
        }
    }

    pub fn split(self) -> (TextWebSocketWriter, TextWebSocketReader) {
        (self.writer, self.reader)
    }

    pub async fn send_text(&mut self, text: String) -> ClientResult<()> {
        self.writer.send_text(text).await
    }

    pub async fn next_text(&mut self) -> Option<String> {
        self.reader.next_text().await
    }

    pub async fn close(&mut self) {
        self.writer.close().await
    }
}

pub struct WebTransport {
    ws: WebSocket,
}

impl WebTransport {
    pub fn new(ws: WebSocket) -> Self {
        Self { ws }
    }
}

impl TransportFactory for WebTransport {
    type Reader = WebReader;
    type Writer = WebWriter;

    fn split(self) -> (Self::Writer, Self::Reader) {
        let (writer, reader) = self.ws.split();
        (WebWriter { writer }, WebReader { reader })
    }
}

pub struct WebWriter {
    writer: SplitSink<WebSocket, FrameView>,
}

#[async_trait]
impl TransportWriter for WebWriter {
    async fn send(&mut self, request: Request) -> ClientResult<()> {
        let buffer = encode_binary_frame(&request)?;

        trace!("WEB Send binary (seq: {}, bytes: {})", request.seq, buffer.len());

        self.writer
            .send(FrameView::binary(buffer.freeze()))
            .await
            .map_err(|e| Error::SendFailed(e.to_string()))?;

        Ok(())
    }
}

pub struct WebReader {
    reader: SplitStream<WebSocket>,
}

#[async_trait]
impl TransportReader for WebReader {
    async fn next_message(&mut self) -> ClientResult<Option<Response>> {
        loop {
            match self.reader.next().await {
                Some(frame) => match frame.opcode {
                    OpCode::Close => return Ok(None),
                    OpCode::Binary => {
                        return decode_binary_frame(&frame.payload).map(Some);
                    }
                    OpCode::Text => {
                        let body_bytes = &frame.payload;
                        match serde_json::from_slice::<Response>(body_bytes) {
                            Ok(resp) => return Ok(Some(resp)),
                            Err(e) => {
                                let body_str = String::from_utf8_lossy(body_bytes);
                                warn!("JSON Error: {} | Body: {}", e, body_str);
                                return Err(Error::ApiResponse(serde_json::json!({"error": e.to_string()})));
                            }
                        }
                    }
                    _ => continue,
                },
                None => return Ok(None),
            }
        }
    }
}
