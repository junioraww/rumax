use crate::{errors::ClientResult, MaxClient};
use crate::models::Response;
use serde_json::{json, Value};
use std::fmt::Write as _;
use tokio::{fs::File};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;
use reqwest::{Body, multipart};
use std::time::Duration;

impl MaxClient {
    pub async fn get_photo_upload(
        &self,
        count: i64,
        profile: bool,
    ) -> ClientResult<Response> {
        let payload = json!({
            "count": count,
            "profile": profile,
        });
        self.send_and_wait(80, payload, 0).await
    }

    pub async fn get_video_upload(
        &self,
        count: i64,
        _profile: bool,
    ) -> ClientResult<Response> {
        let payload = json!({
            "uploaderType": 0,
            "type": 0,
            "count": count,
        });
        self.send_and_wait(82, payload, 0).await
    }

    pub async fn get_file_upload(
        &self,
        count: i64,
        profile: bool,
    ) -> ClientResult<Response> {
        let payload = json!({
            "count": count,
            "profile": profile,
        });
        self.send_and_wait(87, payload, 0).await
    }

    pub async fn get_audio_upload(&self, count: i64) -> ClientResult<Response> {
        let payload = json!({
            "uploaderType": 1,
            "type": 2,
            "count": count,
        });
        self.send_and_wait(82, payload, 0).await
    }

    pub async fn get_video_note_upload(&self, count: i64) -> ClientResult<Response> {
        let payload = json!({
            "uploaderType": 1,
            "type": 1,
            "count": count,
        });
        self.send_and_wait(82, payload, 0).await
    }

    pub async fn get_story_photo_upload(&self, count: i64) -> ClientResult<Response> {
        let payload = json!({
            "type": 1,
            "count": count,
        });
        self.send_and_wait(80, payload, 0).await
    }

    pub async fn get_story_video_upload(&self, count: i64) -> ClientResult<Response> {
        let payload = json!({
            "uploaderType": 0,
            "type": 3,
            "count": count,
        });
        self.send_and_wait(82, payload, 0).await
    }

    pub async fn upload_photo(
        &self,
        upload_url: String,
        mut file: File,
        file_name: String,
        mime: Option<String>,
    ) -> Value {
        let mut file_bytes = Vec::new();
        if file.read_to_end(&mut file_bytes).await.is_err() {
            return json!({ "error": "Failed to read photo" });
        }
        if file_bytes.is_empty() {
            return json!({ "error": "Empty file" });
        }

        let resolved_mime = resolve_image_mime(&file_bytes, &file_name, mime.as_deref());
        let ext = image_extension_for_mime(&resolved_mime);

        let part = match multipart::Part::bytes(file_bytes)
            .file_name(format!("image.{}", ext))
            .mime_str(&resolved_mime)
        {
            Ok(p) => p,
            Err(e) => return json!({ "error": format!("Invalid MIME type: {}", e) }),
        };
        let form = multipart::Form::new().part("file", part);

        let client = self.http_client().await;
        let response = match client.post(upload_url)
            .multipart(form)
            .send()
            .await {
            Ok(r) => r,
            Err(e) => return json!({ "error": format!("Upload request failed: {}", e) }),
        };

        if !response.status().is_success() {
            return json!({ "error": format!("Upload failed with status {}", response.status()) });
        }

        let json_resp: serde_json::Value = match response.json().await {
            Ok(j) => j,
            Err(e) => return json!({ "error": format!("Failed to parse JSON: {}", e) }),
        };

        let token = match json_resp.get("photos")
        .and_then(|v| v.as_object())
        .and_then(|obj| obj.values().next())
        .and_then(|photo| photo.get("token"))
        .and_then(|t| t.as_str()) {
            Some(t) => t,
            None => return json!({ "error": "Token not found in response" }),
        };

        json!({ "photoToken": token.to_string() })
    }

    pub async fn upload_video(
        &self,
        upload_url: String,
        video_id: u64,
        token: String,
        file: File,
        _file_name: String,
    ) -> Value {
        let metadata = match file.metadata().await {
            Ok(m) => m,
            Err(e) => return json!({ "error": format!("Failed to read video metadata: {}", e) }),
        };

        let file_size = metadata.len();
        if file_size == 0 {
            return json!({ "error": "Empty file" });
        }

        let client = self.http_client().await;

        let effective_filename = (chrono::Utc::now().timestamp_micros() & 0x7FFF_FFFF).to_string();
        let stream = ReaderStream::new(file);
        let body = Body::wrap_stream(stream);

        let response = match client.post(upload_url)
        .timeout(Duration::from_secs(600))
        .header("Content-Type", "application/octet-stream")
        .header("Content-Disposition", format!("attachment; filename=\"{}\"", effective_filename))
        .header("Content-Range", format!("bytes 0-{}/{}", file_size.saturating_sub(1), file_size))
        .header("Content-Length", file_size.to_string())
        .body(body)
        .send()
        .await
        {
            Ok(r) => r,
            Err(e) => return json!({ "error": format!("Upload failed: {}", e) }),
        };

        if !response.status().is_success() {
            return json!({ "error": format!("Upload failed with status {}", response.status()) });
        }

        let resp_bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => return json!({ "error": format!("Failed to read upload response: {}", e) }),
        };
        let resp_str = String::from_utf8_lossy(&resp_bytes);
        if resp_str.contains("error_msg") || resp_str.contains("error_code") {
            return json!({ "error": format!("Upload rejected: {}", resp_str) });
        }

        let parsed_token = if let Ok(val) = serde_json::from_slice::<Value>(&resp_bytes) {
            if let Some(arr) = val.as_array() {
                arr.iter().find_map(|item| item.get("token").and_then(|t| t.as_str()).map(|s| s.to_string()))
            } else if let Some(obj) = val.as_object() {
                obj.get("token")
                    .or_else(|| obj.get("videoToken"))
                    .or_else(|| obj.get("photoToken"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
            } else {
                None
            }
        } else {
            None
        };
        let final_token = parsed_token.unwrap_or(token);

        json!({
            "videoId": video_id,
            "token": final_token
        })
    }

    pub async fn upload_file(
        &self,
        upload_url: String,
        file_id: u64,
        file: File,
        file_name: String,
    ) -> Value {
        let file_size = match file.metadata().await {
            Ok(m) => m.len(),
            Err(e) => return json!({ "error": format!("Failed to get metadata: {}", e) }),
        };

        if file_size == 0 {
            return json!({ "error": "Empty file" });
        }

        let stream = ReaderStream::new(file);
        let body = Body::wrap_stream(stream);

        let client = self.http_client().await;

        let sanitized_name: String = file_name
            .chars()
            .filter(|c| !c.is_control())
            .map(|c| match c {
                '"' | '\\' => '_',
                _ => c,
            })
            .collect();
        let safe_filename = if sanitized_name.is_empty() {
            "file".to_string()
        } else {
            sanitized_name
        };

        let encoded_filename = encode_upload_filename(&safe_filename);
        let response = match client
            .post(upload_url)
            .timeout(Duration::from_secs(600))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Disposition", format!("attachment; filename={encoded_filename}"))
            .header("Content-Length", file_size.to_string())
            .header("Content-Range", format!("bytes 0-{}/{}", file_size.saturating_sub(1), file_size))
            .body(body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return json!({ "error": format!("Upload failed: {}", e) }),
        };

        if !response.status().is_success() {
            return json!({
                "error": format!("Upload failed with status {}", response.status())
            });
        }

        json!({
            "fileId": file_id
        })
    }
}

fn encode_upload_filename(filename: &str) -> String {
    let mut encoded = String::with_capacity(filename.len());
    for byte in filename.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

fn image_extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/heic" => "heic",
        "image/heic-sequence" => "heics",
        "image/heif" => "heif",
        "image/heif-sequence" => "heifs",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        "image/tiff" | "image/x-tiff" => "tiff",
        "image/svg+xml" => "svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "image/jxl" => "jxl",
        "image/apng" => "apng",
        _ => "jpg",
    }
}

fn normalized_image_hint(hint: Option<&str>) -> Option<String> {
    let trimmed = hint.map(str::trim).filter(|m| !m.is_empty())?;
    let lower = trimmed.to_lowercase();
    if lower.starts_with("image/") && lower != "image/*" {
        Some(lower)
    } else {
        None
    }
}

fn detect_isobmff_image_mime(bytes: &[u8], hint: Option<&str>) -> Option<String> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if box_size < 12 {
        return None;
    }
    let box_end = box_size.min(bytes.len());
    let major = &bytes[8..12];
    let compat_bytes = if box_end >= 16 { &bytes[16..box_end] } else { &[] };
    let mut brands = std::iter::once(major).chain(compat_bytes.chunks_exact(4));

    let mut has_avif = false;
    let mut has_heic = false;
    let mut has_heic_seq = false;
    let mut has_heif_seq = false;
    let mut has_mif1 = false;

    for b in &mut brands {
        match b {
            b"avif" | b"avis" => has_avif = true,
            b"heic" | b"heix" | b"heim" | b"heis" => has_heic = true,
            b"hevc" | b"hevx" | b"hevm" | b"hevs" => has_heic_seq = true,
            b"msf1" => has_heif_seq = true,
            b"mif1" => has_mif1 = true,
            _ => {}
        }
    }

    if has_avif {
        return Some("image/avif".to_string());
    }
    if has_heic {
        return Some("image/heic".to_string());
    }
    if has_heic_seq {
        return Some("image/heic-sequence".to_string());
    }
    if has_heif_seq {
        return Some("image/heif-sequence".to_string());
    }
    if has_mif1 {
        return Some(normalized_image_hint(hint).unwrap_or_else(|| "image/heif".to_string()));
    }
    None
}

fn resolve_image_mime(bytes: &[u8], file_name: &str, hint: Option<&str>) -> String {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png".to_string();
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg".to_string();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif".to_string();
    }
    if let Some(mime) = detect_isobmff_image_mime(bytes, hint) {
        return mime;
    }
    if bytes.starts_with(b"BM") {
        return "image/bmp".to_string();
    }

    if let Some(lower) = normalized_image_hint(hint) {
        return lower;
    }

    if let Some(ext) = file_name.rsplit('.').next().map(|e| e.to_lowercase()) {
        match ext.as_str() {
            "jpg" | "jpeg" => return "image/jpeg".to_string(),
            "png" => return "image/png".to_string(),
            "webp" => return "image/webp".to_string(),
            "gif" => return "image/gif".to_string(),
            "heic" => return "image/heic".to_string(),
            "heif" => return "image/heif".to_string(),
            "avif" => return "image/avif".to_string(),
            "bmp" => return "image/bmp".to_string(),
            "tif" | "tiff" => return "image/tiff".to_string(),
            _ => {}
        }
    }

    "image/jpeg".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let size = (16 + compat.len() * 4) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(major);
        out.extend_from_slice(&0u32.to_be_bytes());
        for b in compat {
            out.extend_from_slice(*b);
        }
        out
    }

    #[test]
    fn tiff_hint_keeps_tiff_extension() {
        let resolved = resolve_image_mime(b"II*\x00", "scan.tiff", Some("image/tiff"));
        assert_eq!(resolved, "image/tiff");
        assert_eq!(image_extension_for_mime(&resolved), "tiff");
    }

    #[test]
    fn isobmff_distinguishes_structural_and_codec_brands() {
        let mif1_only = make_ftyp(b"mif1", &[b"mif1"]);
        assert_eq!(
            resolve_image_mime(&mif1_only, "img.heif", Some("image/heif")),
            "image/heif"
        );
        assert_eq!(resolve_image_mime(&mif1_only, "img.heif", None), "image/heif");

        let mif1_heic = make_ftyp(b"mif1", &[b"mif1", b"heic"]);
        assert_eq!(
            resolve_image_mime(&mif1_heic, "img.heic", Some("image/heif")),
            "image/heic"
        );

        let mif1_avif = make_ftyp(b"mif1", &[b"mif1", b"avif"]);
        assert_eq!(resolve_image_mime(&mif1_avif, "img.avif", None), "image/avif");

        let hevc_seq = make_ftyp(b"hevc", &[b"msf1", b"hevc"]);
        assert_eq!(
            resolve_image_mime(&hevc_seq, "burst.heics", None),
            "image/heic-sequence"
        );

        let msf1_seq = make_ftyp(b"msf1", &[b"msf1"]);
        assert_eq!(
            resolve_image_mime(&msf1_seq, "burst.heifs", None),
            "image/heif-sequence"
        );
    }
}
