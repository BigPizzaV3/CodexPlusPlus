use super::*;

// A deterministic test card. No user content is read or drawn.
pub(super) fn fixture(fields: &Value) -> Result<Value> {
    use base64::Engine;
    let (w, h) = match fields["aspect_ratio"].as_str() {
        Some("16:9") => (640, 360),
        Some("9:16") => (360, 640),
        Some("4:3") => (512, 384),
        Some("3:4") => (384, 512),
        _ => (480, 480),
    };
    let glyphs = [
        [31u8, 4, 4, 4, 4, 4, 4],
        [31, 16, 16, 30, 16, 16, 31],
        [31, 16, 16, 31, 1, 1, 31],
        [31, 4, 4, 4, 4, 4, 4],
    ];
    let colors = [
        [24u8, 93, 127],
        [34, 166, 147],
        [255, 198, 80],
        [221, 98, 86],
    ];
    let image = image::RgbImage::from_fn(w, h, |x, y| {
        let a = x.wrapping_sub((w - 230) / 2) / 10;
        let b = y.wrapping_sub((h - 70) / 2) / 10;
        let label = a < 23
            && a % 6 < 5
            && b < 7
            && (glyphs[(a / 6) as usize][b as usize] & (16 >> (a % 6))) != 0;
        image::Rgb(if label {
            [255, 255, 255]
        } else if y.abs_diff(h / 2) < 60 {
            [25, 32, 45]
        } else {
            colors[(4 * x / w) as usize]
        })
    });
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png)?;
    let n = fields["n"].as_u64().context("count")?;
    ensure!((1..=4).contains(&n), "count");
    let row = json!({"b64_json": base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())});
    Ok(json!({"data":vec![row; n as usize]}))
}

pub(super) struct Reply(pub u16, pub &'static str, pub Vec<u8>);
fn json_reply(value: Value) -> Reply {
    Reply(
        200,
        "application/json; charset=utf-8",
        value.to_string().into_bytes(),
    )
}
pub(super) fn error() -> Reply {
    Reply(422,"application/json",json!({"detail":{"code":"native_image_error","message":"本地图片不可用","retryable":false},"retryable":false}).to_string().into_bytes())
}
fn url(id: &str) -> String {
    format!("https://localhost:8000{DOWNLOAD}{id}")
}
fn query(q: &str, key: &str) -> Option<String> {
    reqwest::Url::parse(&format!("https://localhost/?{q}"))
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}
fn entries(row: &Value) -> Vec<Value> {
    let Some(parts) = row["parts"].as_array() else {
        return vec![];
    };
    parts.iter().map(|p|{
        let asset=&p["asset_pointer"];
        let file=asset.as_str().unwrap_or_default().trim_start_matches("sediment://");
        json!({"id":file,"asset_pointer":asset,"url":url(file),"download_url":url(file),"file_id":file,
            "conversation_id":row["cid"],"message_id":row["id"],"transformation_id":p["metadata"]["generation"]["gen_id"],
            "width":p["width"],"height":p["height"],"create_time":row["time"],"created_at":row["time"],
            "is_archived":false,"total_image_count":parts.len(),"title":if row["model"]=="offline-test" {"TEST"}else{"API 生图"}})
    }).collect()
}

fn detail(mut rows: Vec<Value>) -> Result<Reply> {
    let latest = rows.first().context("history")?;
    let mut result = json!({"conversation_id":latest["cid"],"id":latest["cid"],"title":if latest["model"]=="offline-test" {"TEST"}else{"API 生图"},
        "create_time":rows.last().context("date")?["time"],"update_time":latest["time"],"current_node":latest["id"],
        "is_archived":false,"is_starred":false,"moderation_results":[],"mapping":{}});
    rows.reverse();
    let mapping = &mut result["mapping"];
    let mut parent = "client-created-root".to_string();
    mapping[&parent] = json!({"id":parent,"parent":null,"children":[],"message":null});
    for row in rows {
        let user = row["user"].as_str().context("user")?;
        let mid = row["id"].as_str().context("id")?;
        mapping[&parent]["children"] = json!([user]);
        mapping[user] = json!({"id":user,"parent":parent,"children":[mid],
            "message":{"id":user,"author":{"role":"user","metadata":{}},"status":"finished_successfully","recipient":"all",
            "create_time":row["time"],"content":{"content_type":"text","parts":[row["prompt"]]},"metadata":{"system_hints":["picture_v2"]},"weight":1}});
        mapping[mid] =
            json!({"id":mid,"parent":user,"children":[],"message":stream::message(&row)});
        parent = mid.to_string();
    }
    Ok(json_reply(result))
}

pub(super) fn serve(db: &Store, method: &str, path: &str, body: &[u8]) -> Result<Option<Reply>> {
    let (p, q) = path.split_once('?').unwrap_or((path, ""));
    let reply = match (method, p) {
        ("POST", super::STOP) => {
            let v = parse(body);
            let cid = v["conversation_id"].as_str().context("cid")?;
            if db.state(cid)?.is_none() {
                return Ok(None);
            }
            let cancelled = db.stop(cid)?;
            json_reply(json!({"success":true,"cancelled_before_dispatch":cancelled}))
        }
        ("POST", "/backend-api/files") => {
            let v = parse(body);
            ensure!(is_upload(&v), "kind");
            let kind = if v["entry_surface"] == "image_edit_mask" {
                "mask"
            } else {
                "input"
            };
            let file = db.reserve(kind, v["file_size"].as_u64().context("size")?)?;
            json_reply(
                json!({"status":"success","file_id":file,"upload_headers":{},
                "upload_url":format!("https://localhost:8000{UPLOAD}{file}")}),
            )
        }
        ("PUT", p) if p.starts_with(UPLOAD) => {
            db.upload(&p[UPLOAD.len()..], body)?;
            Reply(201, "application/octet-stream", vec![])
        }
        ("POST", "/backend-api/files/process_upload_stream") => {
            let v = parse(body);
            let file = v["file_id"].as_str().context("file")?;
            let (_, bytes) = db.file(file)?;
            let (mime, _, _) = store::inspect(&bytes)?;
            let lines=["file.processing.file_ready","file.processing.completed"].map(|event|
                json!({"event":event,"file_id":file,"progress":1,"extra":{"mime_type":mime,"library_persistence_result":"temporary"}}).to_string());
            Reply(
                200,
                "application/x-ndjson",
                format!("{}\n{}\n", lines[0], lines[1]).into_bytes(),
            )
        }
        ("GET", p) if p.starts_with(DOWNLOAD_META) => {
            let file = &p[DOWNLOAD_META.len()..];
            let (_, bytes) = db.file(file)?;
            let (mime, _, _) = store::inspect(&bytes)?;
            json_reply(
                json!({"status":"success","file_name":if mime=="image/jpeg"{"image.jpg"}else{"image.png"},
                "file_id":file,"download_url":url(file),"mime_type":mime,"file_size":bytes.len()}),
            )
        }
        ("GET", p) if p.starts_with(DOWNLOAD) => {
            let (_, bytes) = db.file(&p[DOWNLOAD.len()..])?;
            Reply(200, store::inspect(&bytes)?.0, bytes)
        }
        ("GET", p) if p.starts_with(DETAIL) => {
            let rows = db.history(Some(&p[DETAIL.len()..]), 0, 100)?;
            if rows.is_empty() {
                return Ok(None);
            }
            detail(rows)?
        }
        ("GET", HISTORY | "/backend-api/my/recent/image_gen/conversation") => {
            let cid = query(q, "conversation_id");
            if p != HISTORY && (cid.is_none() || db.latest(cid.as_deref().unwrap_or(""))?.is_none())
            {
                return Ok(None);
            }
            let offset = query(q, "after")
                .or_else(|| query(q, "cursor"))
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            let limit = query(q, "limit")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(30)
                .clamp(1, 60);
            let mut rows = db.history(cid.as_deref(), offset, limit + 1)?;
            let cursor =
                (rows.len() > limit as usize).then(|| offset.saturating_add(limit).to_string());
            rows.truncate(limit as usize);
            let items = rows.iter().flat_map(entries).collect::<Vec<_>>();
            if p == HISTORY {
                json_reply(json!({"items":items,"cursor":cursor}))
            } else {
                json_reply(json!({"displayed_images":items,"image_outputs":items,"cursor":cursor}))
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(reply))
}
