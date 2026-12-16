//! 大图压缩：请求体里的 base64 data URL 图片超过阈值时，缩放并转成 JPEG，
//! 避免撑爆上游的请求体上限（413）。默认关闭，按供应商开关（`imageCompress`）。
//!
//! 纯 Rust（`image` crate）解码与编码，三平台一致；解码/编码在 `spawn_blocking`
//! 里执行，单张图 30s 超时。压缩失败、超时、非图片、解码失败时一律原样放行，
//! 不阻断请求。压缩结果按原图内容哈希缓存：Codex 每轮都会重发完整历史，同一张
//! 图在后续请求里命中缓存、输出逐字节一致，不会破坏上游的提示词缓存；超时属于
//! 瞬态情况，不写负缓存。

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value;

/// 图片 data URL 长度阈值：≥ 该值才压缩（与常见 413 门槛留足余量）。
pub const IMAGE_COMPRESS_MIN_BYTES: usize = 256 * 1024;
/// 缩放后最长边（像素）。
pub const IMAGE_COMPRESS_MAX_DIMENSION: u32 = 1600;
/// JPEG 质量（1-100）。
pub const IMAGE_COMPRESS_JPEG_QUALITY: u8 = 60;
/// 压缩缓存容量（张）。每项存的是压缩后的 data URL（几百 KB 级）。
const CACHE_CAPACITY: usize = 256;
// 历史截图单独使用较小的预览图，避免与供应商的大图压缩共用同一缓存项。
const HISTORY_MAX_DIMENSION: u32 = 960;
const HISTORY_MIN_BYTES: usize = 96 * 1024;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
/// 单张图的压缩超时；超时原样放行，且属于瞬态情况、不写负缓存。
const IMAGE_COMPRESS_TIMEOUT: Duration = Duration::from_secs(30);

/// 单张图的压缩缓存：键为原图 data URL 的 sha256；值为压缩结果（None 表示不压缩，
/// 例如解码失败或压缩后更大），负结果同样缓存，避免每轮重复尝试。
static CACHE: LazyLock<Mutex<CompressCache>> =
    LazyLock::new(|| Mutex::new(CompressCache::default()));

#[derive(Default)]
struct CompressCache {
    map: HashMap<String, Option<String>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl CompressCache {
    fn get(&self, key: &str) -> Option<Option<String>> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: String, value: Option<String>) {
        if self.map.contains_key(&key) {
            return;
        }
        self.bytes += value.as_ref().map_or(0, String::len);
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
        while self.order.len() > CACHE_CAPACITY || self.bytes > CACHE_BYTES {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(Some(old)) = self.map.remove(&oldest) {
                    self.bytes -= old.len();
                }
            }
        }
    }
}

fn cache_lock() -> std::sync::MutexGuard<'static, CompressCache> {
    CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 消息树中的一段路径：数组下标或对象键。
#[derive(Clone, Debug)]
enum PathSeg {
    Index(usize),
    Key(String),
}

/// 对 Responses / Chat 请求的消息数组做压缩：收集 `input_image` / `image_url`
/// 部件里的 base64 图片 data URL，超过阈值就替换为压缩结果。
/// 返回发生替换的数量（用于诊断日志）。
pub async fn compress_image_data_urls(messages: &mut [Value]) -> usize {
    // 先同步收集目标（路径 + 原串快照），避免在 await 期间持有借用。
    let mut targets: Vec<(Vec<PathSeg>, String)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let mut path = vec![PathSeg::Index(index)];
        collect_targets(message, &mut path, &mut targets);
    }
    compress_targets(messages, targets, IMAGE_COMPRESS_MAX_DIMENSION).await.0
}

/// 只处理 Responses 工具输出。最近两批可能仍在进行视觉核对，整批保留原图。
pub(crate) async fn compress_tool_history(input: &mut [Value]) -> (usize, usize) {
    let mut bytes = 0;
    let mut batches = 0;
    let mut targets = Vec::new();
    for (index, item) in input.iter().enumerate().rev() {
        if !matches!(item.get("type").and_then(Value::as_str),
            Some("function_call_output" | "custom_tool_call_output")) {
            continue;
        }
        let Some(parts) = item.get("output").and_then(Value::as_array) else {
            continue;
        };
        let mut has_image = false;
        for (part_index, part) in parts.iter().enumerate() {
            if part.get("type").and_then(Value::as_str) != Some("input_image") {
                continue;
            }
            let Some(url) = part.get("image_url").and_then(Value::as_str) else {
                continue;
            };
            has_image = true;
            bytes += url.len();
            if batches >= 2 && url.len() >= HISTORY_MIN_BYTES && supported_image_url(url) {
                targets.push((index, part_index, url));
            }
        }
        batches += usize::from(has_image);
    }
    if bytes < 4 * 1024 * 1024 {
        return (0, 0);
    }
    let targets = targets.into_iter().map(|(index, part_index, url)| {
        let path = vec![
            PathSeg::Index(index), PathSeg::Key("output".into()),
            PathSeg::Index(part_index), PathSeg::Key("image_url".into()),
        ];
        (path, url.to_owned())
    }).collect();
    compress_targets(input, targets, HISTORY_MAX_DIMENSION).await
}

async fn compress_targets(
    messages: &mut [Value],
    targets: Vec<(Vec<PathSeg>, String)>,
    max_dimension: u32,
) -> (usize, usize) {
    let mut writes: Vec<(Vec<PathSeg>, String)> = Vec::new();
    // 先取出本轮所有命中项再写入，避免历史长度超过容量时逐张驱逐下一张图。
    let mut misses = Vec::new();
    for (path, url) in targets {
        let key = format!("{max_dimension}:{}", cache_key(&url));
        match cache_lock().get(&key) {
            Some(Some(compressed)) => writes.push((path, compressed)),
            Some(None) => {}
            None => misses.push((path, key, url)),
        }
    }
    for (path, key, url) in misses {
        let cached = cache_lock().get(&key);
        let value = if let Some(hit) = cached {
            hit
        } else {
            let Ok(Ok(value)) = tokio::time::timeout(
                IMAGE_COMPRESS_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    compress_to_size(&url, max_dimension).filter(|out| out.len() < url.len())
                }),
            ).await else {
                continue;
            };
            cache_lock().insert(key, value.clone());
            value
        };
        if let Some(compressed) = value {
            writes.push((path, compressed));
        }
    }

    let mut replaced = 0;
    let mut saved = 0;
    for (path, compressed) in writes {
        if let Some(Value::String(text)) = value_at_path_mut(messages, &path) {
            saved += text.len() - compressed.len();
            *text = compressed;
            replaced += 1;
        }
    }
    (replaced, saved)
}

/// 递归收集 image_url 子树里的 base64 图片 data URL（路径 + 原串）。
fn collect_targets(value: &Value, path: &mut Vec<PathSeg>, out: &mut Vec<(Vec<PathSeg>, String)>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                // image_url 子树是图片的合法归宿；其余位置出现的 data URL 属于
                // 文本泄漏，由 guard_inline_image_data_urls 处理，这里不碰。
                if key == "image_url" {
                    collect_image_url_targets(child, path, out);
                } else {
                    path.push(PathSeg::Key(key.clone()));
                    collect_targets(child, path, out);
                    path.pop();
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(PathSeg::Index(index));
                collect_targets(item, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

fn collect_image_url_targets(
    value: &Value,
    path: &mut Vec<PathSeg>,
    out: &mut Vec<(Vec<PathSeg>, String)>,
) {
    match value {
        // Responses 形态：`"image_url": "data:..."`
        Value::String(url) => {
            if is_compressible(url) {
                let mut target = path.clone();
                target.push(PathSeg::Key("image_url".to_string()));
                out.push((target, url.clone()));
            }
        }
        // Chat 形态：`"image_url": { "url": "data:..." }`
        Value::Object(map) => {
            if let Some(Value::String(url)) = map.get("url")
                && is_compressible(url)
            {
                let mut target = path.clone();
                target.push(PathSeg::Key("image_url".to_string()));
                target.push(PathSeg::Key("url".to_string()));
                out.push((target, url.clone()));
            }
        }
        _ => {}
    }
}

/// 是否为可能可压缩的 base64 图片 data URL（超过阈值、支持的格式）。
fn is_compressible(url: &str) -> bool {
    url.len() >= IMAGE_COMPRESS_MIN_BYTES && supported_image_url(url)
}

fn supported_image_url(url: &str) -> bool {
    let Some((meta, _)) = url.split_once(";base64,") else {
        return false;
    };
    matches!(
        meta.strip_prefix("data:image/"),
        Some("png" | "jpeg" | "jpg")
    )
}

fn value_at_path_mut<'a>(messages: &'a mut [Value], path: &[PathSeg]) -> Option<&'a mut Value> {
    let mut iter = path.iter();
    let PathSeg::Index(index) = iter.next()? else {
        return None;
    };
    let mut current = messages.get_mut(*index)?;
    for seg in iter {
        match seg {
            PathSeg::Index(i) => current = current.as_array_mut()?.get_mut(*i)?,
            PathSeg::Key(k) => current = current.as_object_mut()?.get_mut(k)?,
        }
    }
    Some(current)
}

fn cache_key(url: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(url.as_bytes()))
}

/// 压缩单张 data URL（在阻塞线程池里执行）；失败返回 None（原样放行）。
pub(crate) fn compress_data_url(url: &str) -> Option<String> {
    compress_to_size(url, IMAGE_COMPRESS_MAX_DIMENSION)
}

fn compress_to_size(url: &str, max_dimension: u32) -> Option<String> {
    let (meta, payload) = url.split_once(";base64,")?;
    let format = meta.strip_prefix("data:image/")?;
    if !matches!(format, "png" | "jpeg" | "jpg") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }

    let mut image = image::load_from_memory(&bytes).ok()?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return None;
    }
    if width.max(height) > max_dimension {
        image = image.resize(
            max_dimension,
            max_dimension,
            if max_dimension == HISTORY_MAX_DIMENSION {
                image::imageops::FilterType::Triangle
            } else {
                image::imageops::FilterType::Lanczos3
            },
        );
    }
    // JPEG 不支持透明：带 alpha 的图先合成到白底，避免透明区域变黑。
    let rgb = if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        let (rw, rh) = rgba.dimensions();
        let mut flattened = image::RgbImage::new(rw, rh);
        for (x, y, pixel) in rgba.enumerate_pixels() {
            let alpha = pixel[3] as u32;
            let blend = |channel: u8| -> u8 {
                ((channel as u32 * alpha + 255 * (255 - alpha)) / 255) as u8
            };
            flattened.put_pixel(x, y, image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]));
        }
        flattened
    } else {
        image.to_rgb8()
    };

    use image::ImageEncoder as _;
    let mut out: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, IMAGE_COMPRESS_JPEG_QUALITY)
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    if out.is_empty() {
        return None;
    }
    Some(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(out)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tiny_png_data_url() -> String {
        // 1x1 红色 PNG
        let png = [
            0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, 0x49, 0x48, 0x44,
            0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 0x90, 0x77, 0x53, 0xDE, 0, 0, 0, 0x0C,
            0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0, 0, 3, 1, 1, 0, 0x18,
            0x2D, 0x4C, 0x59, 0x0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        )
    }

    #[tokio::test]
    async fn skips_small_images() {
        let mut messages = json!([
            {"content": [
                {"type": "input_text", "text": "hi"},
                {"type": "input_image", "image_url": tiny_png_data_url()}
            ]}
        ]);
        let arr = messages.as_array_mut().unwrap();
        assert_eq!(compress_image_data_urls(arr).await, 0);
        assert!(messages.to_string().contains("iVBORw0KGgo"));
    }

    #[tokio::test]
    async fn skips_non_image_and_non_base64() {
        let mut messages = json!([
            {"content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
                {"type": "text", "text": "data:image/png;base64,!!!"}
            ]}
        ]);
        let arr = messages.as_array_mut().unwrap();
        assert_eq!(compress_image_data_urls(arr).await, 0);
    }

    #[tokio::test]
    async fn skips_below_threshold_data_urls_anywhere() {
        let mut messages = json!([
            {"content": [
                {"type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(1000))}
            ]}
        ]);
        let arr = messages.as_array_mut().unwrap();
        assert_eq!(compress_image_data_urls(arr).await, 0);
    }

    #[tokio::test]
    async fn keeps_invalid_large_images_untouched() {
        // 400KB 的伪 payload：超过阈值；base64 能解码但不是合法图片，
        // 解码失败 → 保持原样（安全回退），负结果进缓存。
        let big = format!("data:image/png;base64,{}", "A".repeat(400_000));
        let mut messages = json!([
            {"content": [{"type": "input_image", "image_url": big}]}
        ]);
        let arr = messages.as_array_mut().unwrap();
        assert_eq!(compress_image_data_urls(arr).await, 0);
    }

    #[tokio::test]
    async fn tool_history_preserves_user_and_two_recent_batches() {
        let url = format!("data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(make_gradient_png(2000, 1500)));
        let part = json!({"type":"input_image", "image_url":url});
        let tool = json!({"type":"custom_tool_call_output","output":[part]});
        let mut items = vec![tool.clone(), tool.clone(), tool.clone()];
        assert_eq!(compress_tool_history(&mut items[..1]).await, (0, 0));
        items.insert(0, json!({"type":"function_call_output","output":vec![part.clone(); 16]}));
        items.push(json!({"role":"user","content":[part]}));
        let original = items.clone();
        let (count, saved) = compress_tool_history(&mut items).await;
        assert_eq!(count, 17);
        assert_eq!(items[2..], original[2..]);
        assert_eq!(items[0]["output"][0], items[1]["output"][0]);
        let dimensions = |image: &Value| {
            let encoded = image["image_url"].as_str().unwrap().split_once(',').unwrap().1;
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
            image::load_from_memory(&bytes).unwrap().width()
        };
        assert_eq!(dimensions(&items[1]["output"][0]), HISTORY_MAX_DIMENSION);
        let mut regular = vec![tool];
        assert_eq!(compress_image_data_urls(&mut regular).await, 1);
        assert_eq!(dimensions(&regular[0]["output"][0]), IMAGE_COMPRESS_MAX_DIMENSION);
        assert_eq!(original.iter().map(|v| v.to_string().len()).sum::<usize>(),
            saved + items.iter().map(|v| v.to_string().len()).sum::<usize>());
    }

    #[tokio::test]
    async fn compresses_real_large_png_everywhere() {
        // 生成一张 2000x1500 的渐变 PNG（data URL 必然超过 256KB 阈值），
        // 压缩后应是合法的 data:image/jpeg，且长度降到阈值以下。
        // image crate 是纯 Rust 实现，Linux / Windows / macOS 一致。
        let png = make_gradient_png(2000, 1500);
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        );
        assert!(url.len() >= IMAGE_COMPRESS_MIN_BYTES);
        let mut messages = json!([
            {"content": [{"type": "input_image", "image_url": url}]}
        ]);
        let arr = messages.as_array_mut().unwrap();
        assert_eq!(compress_image_data_urls(arr).await, 1);
        let out = messages[0]["content"][0]["image_url"].as_str().unwrap();
        assert!(
            out.starts_with("data:image/jpeg;base64,"),
            "got: {}",
            &out[..48]
        );
        assert!(
            out.len() < IMAGE_COMPRESS_MIN_BYTES,
            "compressed should shrink below threshold"
        );
    }

    #[tokio::test]
    async fn repeated_compression_is_byte_identical() {
        // 同一张图第二次走缓存，输出必须逐字节一致（不破坏上游提示词缓存）。
        let png = make_gradient_png(800, 600);
        // 放大伪造成超过阈值：用小图重复拼接不可行，这里直接构造一张大尺寸图。
        let png = if png.len() * 4 / 3 < IMAGE_COMPRESS_MIN_BYTES {
            make_gradient_png(2000, 1500)
        } else {
            png
        };
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        );
        let run = |url: String| async move {
            let mut messages = json!([
                {"content": [{"type": "input_image", "image_url": url}]}
            ]);
            let arr = messages.as_array_mut().unwrap();
            let replaced = compress_image_data_urls(arr).await;
            (replaced, messages[0]["content"][0]["image_url"].as_str().unwrap().to_string())
        };
        let (first_count, first) = run(url.clone()).await;
        let (second_count, second) = run(url).await;
        assert_eq!(first_count, 1);
        assert_eq!(second_count, 1);
        assert_eq!(first, second);
    }

    fn make_gradient_png(width: u32, height: u32) -> Vec<u8> {
        // 手写最小 PNG：IHDR + IDAT（zlib）+ IEND，避免测试依赖外部工具。
        use std::io::Write;
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let chunk = |kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc = 0xFFFF_FFFFu32;
            for byte in kind.iter().chain(data.iter()) {
                crc ^= *byte as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            out.extend_from_slice(&(crc ^ 0xFFFF_FFFF).to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8bit RGB
        chunk(b"IHDR", &ihdr, &mut png);
        // 每行：filter 0 + RGB 像素（渐变，zlib 可压缩）。
        let mut raw = Vec::with_capacity(height as usize * (1 + width as usize * 3));
        for y in 0..height {
            raw.push(0u8);
            for x in 0..width {
                raw.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128u8]);
            }
        }
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw).unwrap();
        let idat = encoder.finish().unwrap();
        chunk(b"IDAT", &idat, &mut png);
        chunk(b"IEND", &[], &mut png);
        png
    }
}
