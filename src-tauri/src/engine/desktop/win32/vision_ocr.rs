//! Local OCR and optional OmniParser vision-detection adapters for Win32 screenshots.
//!
//! # Wave 2: Enabling Native `Windows.Media.Ocr`
//!
//! `src-tauri/Cargo.toml` does not yet enable the WinRT OCR namespaces on `windows = "0.62"`.
//! To implement native offline OCR without shelling out to PowerShell, add these features to
//! `[target.'cfg(target_os = "windows")'.dependencies].windows` in `src-tauri/Cargo.toml`:
//!
//! ```toml
//! windows = { version = "0.62", features = [
//!     "Win32_Foundation",
//!     "Win32_System_Com",
//!     "Win32_System_Variant",
//!     "Win32_UI_Accessibility",
//!     "Media_Ocr",
//!     "Graphics_Imaging",
//!     "Storage_Streams",
//! ] }
//! ```
//!
//! (`Globalization` is also needed if selecting an explicit BCP-47 `Language` instead of
//! `OcrEngine::TryCreateFromUserProfileLanguages()`.)

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

/// Request timeout for external/local OmniParser HTTP inference.
const OMNIPARSER_TIMEOUT: Duration = Duration::from_secs(15);

/// Single recognized word and its pixel bounding box.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OcrWord {
    pub text: String,
    /// `[left, top, width, height]` in image pixels.
    pub bbox: [f32; 4],
    pub confidence: Option<f32>,
}

/// Result of running OCR over an encoded image buffer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OcrResult {
    pub text: String,
    pub words: Vec<OcrWord>,
    pub image_width: u32,
    pub image_height: u32,
    pub language: Option<String>,
    pub backend: String,
}

/// UI element detected by a vision parser (such as OmniParser).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DetectedElement {
    pub id: u32,
    pub label: String,
    /// `[left, top, width, height]` in image pixels.
    pub bbox: [f32; 4],
    /// Element category, e.g. `"icon"`, `"text"`, or `"button"`.
    pub kind: String,
    pub interactivity: bool,
}

/// Runs local offline OCR on encoded image bytes (PNG or JPEG) using `Windows.Media.Ocr`.
pub fn ocr_image_bytes(image_bytes: &[u8]) -> Result<OcrResult, String> {
    if image_bytes.is_empty() {
        return Err("OCR input image is empty".to_owned());
    }

    let img = image::load_from_memory(image_bytes)
        .map_err(|e| format!("failed to decode OCR input image: {e}"))?;
    let width = img.width();
    let height = img.height();

    #[cfg(target_os = "windows")]
    {
        ocr_windows_media(image_bytes, width, height)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(format!(
            "Windows.Media.Ocr is only available on Windows (image decoded as {width}x{height})"
        ))
    }
}

#[cfg(target_os = "windows")]
fn ocr_windows_media(image_bytes: &[u8], width: u32, height: u32) -> Result<OcrResult, String> {
    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

    let stream = InMemoryRandomAccessStream::new()
        .map_err(|e| format!("OCR failed to create in-memory stream: {e}"))?;
    let writer = DataWriter::CreateDataWriter(&stream)
        .map_err(|e| format!("OCR failed to create data writer: {e}"))?;
    writer
        .WriteBytes(image_bytes)
        .map_err(|e| format!("OCR failed to write image bytes: {e}"))?;
    writer
        .StoreAsync()
        .map_err(|e| format!("OCR failed to start stream store: {e}"))?
        .join()
        .map_err(|e| format!("OCR failed to flush image bytes: {e}"))?;
    let _ = writer.DetachStream();
    stream
        .Seek(0)
        .map_err(|e| format!("OCR failed to rewind stream: {e}"))?;

    let decoder = BitmapDecoder::CreateAsync(&stream)
        .map_err(|e| format!("OCR failed to create BitmapDecoder: {e}"))?
        .join()
        .map_err(|e| format!("OCR failed to decode image stream: {e}"))?;
    let bitmap = decoder
        .GetSoftwareBitmapAsync()
        .map_err(|e| format!("OCR failed to request SoftwareBitmap: {e}"))?
        .join()
        .map_err(|e| format!("OCR failed to obtain SoftwareBitmap: {e}"))?;

    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|e| format!("OCR engine unavailable for user profile languages: {e}"))?;
    let raw = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("OCR RecognizeAsync start failed: {e}"))?
        .join()
        .map_err(|e| format!("OCR RecognizeAsync failed: {e}"))?;

    let text = raw
        .Text()
        .map_err(|e| format!("OCR failed to read recognized text: {e}"))?
        .to_string_lossy();

    let mut words = Vec::new();
    if let Ok(lines) = raw.Lines() {
        for line in lines {
            if let Ok(line_words) = line.Words() {
                for w in line_words {
                    let wtext = w.Text().map(|s| s.to_string_lossy()).unwrap_or_default();
                    let rect = w.BoundingRect().unwrap_or_default();
                    words.push(OcrWord {
                        text: wtext,
                        bbox: [rect.X, rect.Y, rect.Width, rect.Height],
                        confidence: None,
                    });
                }
            }
        }
    }

    Ok(OcrResult {
        text,
        words,
        image_width: width,
        image_height: height,
        language: None,
        backend: "windows.media.ocr".to_owned(),
    })
}

/// Validates an OmniParser endpoint URL to prevent SSRF abuse.
///
/// Allows:
/// - `https://` URLs with any valid host
/// - `http://` URLs strictly on loopback hosts (`127.0.0.1` / `127.0.0.0/8`, `localhost`, `[::1]`)
///
/// Rejects empty strings, non-HTTP(S) schemes, embedded credentials, missing hosts, and
/// arbitrary remote plaintext `http://` endpoints.
pub fn validate_omniparser_endpoint(endpoint: &str) -> Result<Url, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("OmniParser endpoint must not be empty".to_owned());
    }

    let parsed =
        Url::parse(trimmed).map_err(|e| format!("invalid OmniParser endpoint URL: {e}"))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("OmniParser endpoint must not contain embedded credentials".to_owned());
    }

    let host = parsed
        .host()
        .ok_or_else(|| "OmniParser endpoint is missing a host".to_owned())?;

    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_host(&host) => Ok(parsed),
        "http" => Err(format!(
            "insecure http:// OmniParser endpoint is only allowed for loopback hosts (localhost, 127.0.0.1, [::1]), got: {host}"
        )),
        other => Err(format!(
            "unsupported OmniParser endpoint scheme '{other}'; expected https or loopback http"
        )),
    }
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// Parses an OmniParser JSON response into a list of [`DetectedElement`] values.
///
/// Accepts either:
/// - A top-level JSON array of element objects
/// - A top-level object containing `"parsed_content_list"` or `"elements"` as an array
///
/// Each element accepts `"label"` or `"content"` for text, `"kind"` or `"type"` for category
/// (defaulting to `"icon"`), optional `"id"` (defaulting to array index), optional
/// `"interactivity"` (defaulting to `false`), and a required 4-number finite `"bbox"`
/// `[left, top, width, height]` with non-negative width and height.
pub fn parse_omniparser_response(json_str: &str) -> Result<Vec<DetectedElement>, String> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() {
        return Err("OmniParser response body is empty".to_owned());
    }

    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("failed to parse OmniParser JSON response: {e}"))?;

    let items = match value {
        serde_json::Value::Array(arr) => arr,
        serde_json::Value::Object(mut obj) => {
            if let Some(serde_json::Value::Array(arr)) = obj.remove("elements") {
                arr
            } else if let Some(serde_json::Value::Array(arr)) = obj.remove("parsed_content_list") {
                arr
            } else {
                return Err(
                    "OmniParser JSON object must contain an 'elements' or 'parsed_content_list' array"
                        .to_owned(),
                );
            }
        }
        _ => {
            return Err(
                "OmniParser JSON response must be an array or an object containing 'elements'"
                    .to_owned(),
            );
        }
    };

    let mut elements = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("element at index {idx} must be a JSON object"))?;

        let id = match obj.get("id") {
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| format!("element at index {idx} has invalid 'id'"))?,
            None => u32::try_from(idx).map_err(|_| format!("element index {idx} overflows u32"))?,
        };

        let label = obj
            .get("label")
            .or_else(|| obj.get("content"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();

        let kind = obj
            .get("kind")
            .or_else(|| obj.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("icon")
            .to_owned();

        let interactivity = match obj.get("interactivity") {
            Some(v) => v
                .as_bool()
                .ok_or_else(|| format!("element at index {idx} has non-boolean 'interactivity'"))?,
            None => false,
        };

        let bbox_val = obj
            .get("bbox")
            .and_then(|v| v.as_array())
            .ok_or_else(|| format!("element at index {idx} is missing array 'bbox'"))?;

        if bbox_val.len() != 4 {
            return Err(format!(
                "element at index {idx} has 'bbox' of length {}, expected 4",
                bbox_val.len()
            ));
        }

        let mut bbox = [0.0f32; 4];
        for (i, coord) in bbox_val.iter().enumerate() {
            let n = coord
                .as_f64()
                .ok_or_else(|| format!("element at index {idx} bbox[{i}] is not a number"))?
                as f32;
            if !n.is_finite() {
                return Err(format!("element at index {idx} bbox[{i}] is not finite"));
            }
            bbox[i] = n;
        }

        if bbox[2] < 0.0 || bbox[3] < 0.0 {
            return Err(format!(
                "element at index {idx} bbox width/height must be non-negative"
            ));
        }

        elements.push(DetectedElement {
            id,
            label,
            bbox,
            kind,
            interactivity,
        });
    }

    Ok(elements)
}

/// Sends an encoded image to a validated OmniParser endpoint and parses detected UI elements.
///
/// Disables HTTP redirects so a loopback or HTTPS endpoint cannot redirect to an unvalidated host.
pub async fn omniparser_detect(
    endpoint: &str,
    image_bytes: &[u8],
) -> Result<Vec<DetectedElement>, String> {
    let url = validate_omniparser_endpoint(endpoint)?;
    if image_bytes.is_empty() {
        return Err("OmniParser input image is empty".to_owned());
    }

    let client = reqwest::Client::builder()
        .timeout(OMNIPARSER_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("failed to build OmniParser HTTP client: {e}"))?;

    let payload = serde_json::json!({
        "base64_image": BASE64_STANDARD.encode(image_bytes),
    });

    let response = client
        .post(url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("OmniParser request failed: {e}"))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("failed to read OmniParser response body: {e}"))?;

    if !status.is_success() {
        return Err(format!("OmniParser returned HTTP {status}: {body}"));
    }

    parse_omniparser_response(&body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use std::io::Cursor;

    fn make_1x1_png() -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(1, 1, Rgba([255, 0, 0, 255]));
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode 1x1 png");
        buf.into_inner()
    }

    #[test]
    fn endpoint_validation_allows_https_and_loopback_http() {
        assert!(validate_omniparser_endpoint("http://127.0.0.1:8000/parse").is_ok());
        assert!(validate_omniparser_endpoint("http://127.0.0.1/parse").is_ok());
        assert!(validate_omniparser_endpoint("http://localhost:8080/parse").is_ok());
        assert!(validate_omniparser_endpoint("http://LOCALHOST:8080/parse").is_ok());
        assert!(validate_omniparser_endpoint("http://[::1]:8000/parse").is_ok());
        assert!(validate_omniparser_endpoint("https://vision.example.com/parse").is_ok());
    }

    #[test]
    fn endpoint_validation_rejects_unsafe_or_empty_urls() {
        assert!(validate_omniparser_endpoint("").is_err());
        assert!(validate_omniparser_endpoint("   ").is_err());
        assert!(validate_omniparser_endpoint("http://example.com/parse").is_err());
        assert!(validate_omniparser_endpoint("http://127.0.0.1.evil.com/parse").is_err());
        assert!(validate_omniparser_endpoint("http://localhost@evil.com/parse").is_err());
        assert!(validate_omniparser_endpoint("http://user:pass@127.0.0.1:8000/parse").is_err());
        assert!(validate_omniparser_endpoint("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_omniparser_endpoint("ftp://127.0.0.1/parse").is_err());
        assert!(validate_omniparser_endpoint("javascript:alert(1)").is_err());
        assert!(validate_omniparser_endpoint("not-a-url").is_err());
    }

    #[test]
    fn parse_omniparser_direct_array() {
        let raw = r#"[
            {"id": 1, "label": "Save", "bbox": [10.0, 20.0, 80.5, 32.0], "kind": "button", "interactivity": true},
            {"id": 2, "label": "Settings", "bbox": [100, 20, 24, 24], "kind": "icon", "interactivity": true}
        ]"#;
        let parsed = parse_omniparser_response(raw).expect("valid array");
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0],
            DetectedElement {
                id: 1,
                label: "Save".to_owned(),
                bbox: [10.0, 20.0, 80.5, 32.0],
                kind: "button".to_owned(),
                interactivity: true,
            }
        );
        assert_eq!(parsed[1].kind, "icon");
    }

    #[test]
    fn parse_omniparser_wrapped_object_and_aliases() {
        let raw = r#"{
            "parsed_content_list": [
                {"content": "Submit", "type": "text", "bbox": [0, 0, 50, 20]}
            ]
        }"#;
        let parsed = parse_omniparser_response(raw).expect("valid wrapped object");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, 0);
        assert_eq!(parsed[0].label, "Submit");
        assert_eq!(parsed[0].kind, "text");
        assert!(!parsed[0].interactivity);

        let wrapped_elements = r#"{"elements": []}"#;
        assert!(
            parse_omniparser_response(wrapped_elements)
                .expect("empty")
                .is_empty()
        );
        assert!(
            parse_omniparser_response("[]")
                .expect("empty array")
                .is_empty()
        );
    }

    #[test]
    fn parse_omniparser_rejects_malformed_inputs() {
        assert!(parse_omniparser_response("").is_err());
        assert!(parse_omniparser_response("   ").is_err());
        assert!(parse_omniparser_response("{not json").is_err());
        assert!(parse_omniparser_response(r#"{"other": []}"#).is_err());
        assert!(parse_omniparser_response("42").is_err());
        assert!(parse_omniparser_response(r#"[{"label": "x", "bbox": [1, 2, 3]}]"#).is_err());
        assert!(parse_omniparser_response(r#"[{"label": "x", "bbox": [1, 2, -5, 10]}]"#).is_err());
        assert!(
            parse_omniparser_response(r#"[{"label": "x", "bbox": [1, 2, "bad", 10]}]"#).is_err()
        );
        assert!(
            parse_omniparser_response(
                r#"[{"label": "x", "interactivity": "yes", "bbox": [0, 0, 1, 1]}]"#
            )
            .is_err()
        );
    }

    #[test]
    fn ocr_result_and_detected_element_roundtrip_serde() {
        let ocr = OcrResult {
            text: "Hello World".to_owned(),
            words: vec![
                OcrWord {
                    text: "Hello".to_owned(),
                    bbox: [1.0, 2.0, 30.0, 12.0],
                    confidence: Some(0.98),
                },
                OcrWord {
                    text: "World".to_owned(),
                    bbox: [35.0, 2.0, 34.0, 12.0],
                    confidence: None,
                },
            ],
            image_width: 200,
            image_height: 100,
            language: Some("en-US".to_owned()),
            backend: "windows.media.ocr".to_owned(),
        };
        let ocr_json = serde_json::to_string(&ocr).expect("serialize OcrResult");
        let ocr_back: OcrResult = serde_json::from_str(&ocr_json).expect("deserialize OcrResult");
        assert_eq!(ocr, ocr_back);

        let elem = DetectedElement {
            id: 7,
            label: "Close".to_owned(),
            bbox: [180.0, 4.0, 16.0, 16.0],
            kind: "button".to_owned(),
            interactivity: true,
        };
        let elem_json = serde_json::to_string(&elem).expect("serialize DetectedElement");
        let elem_back: DetectedElement =
            serde_json::from_str(&elem_json).expect("deserialize DetectedElement");
        assert_eq!(elem, elem_back);
    }

    #[test]
    fn ocr_image_bytes_validates_input_and_runs_windows_ocr() {
        assert!(ocr_image_bytes(&[]).is_err());
        assert!(ocr_image_bytes(b"not an image").is_err());

        let png = make_1x1_png();
        let res = ocr_image_bytes(&png).expect("native Windows.Media.Ocr should succeed");
        assert_eq!(res.backend, "windows.media.ocr");
        assert_eq!(res.image_width, 1);
        assert_eq!(res.image_height, 1);
    }
}
