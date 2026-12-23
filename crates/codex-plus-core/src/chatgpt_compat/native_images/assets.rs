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
/// 重名单独报 409，界面会提示换个名字；其余都按通用错误处理。
pub(super) fn failure(error: &anyhow::Error) -> Reply {
    match error.downcast_ref::<store::NameInUse>() {
        Some(taken) => Reply(409, "application/json", json!({"detail":taken.to_string()}).to_string().into_bytes()),
        None => self::error(),
    }
}
fn url(id: &str) -> String {
    let file = request::to_internal_file(id).unwrap_or_else(|| id.to_string());
    format!("https://localhost:8000{DOWNLOAD}{file}")
}
fn query(q: &str, key: &str) -> Option<String> {
    reqwest::Url::parse(&format!("https://localhost/?{q}"))
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}
fn entries(row: &Value, trashed: &std::collections::HashSet<String>) -> Vec<Value> {
    let Some(parts) = row["parts"].as_array() else {
        return vec![];
    };
    parts.iter().filter(|p| !p["asset_pointer"].as_str().is_some_and(|asset| trashed.contains(asset.trim_start_matches("sediment://")))).map(|p|{
        let asset=&p["asset_pointer"];
        let file=asset.as_str().unwrap_or_default().trim_start_matches("sediment://");
        json!({"id":file,"asset_pointer":asset,"url":url(file),"download_url":url(file),"file_id":file,
            "conversation_id":row["cid"],"message_id":row["id"],"transformation_id":p["metadata"]["generation"]["gen_id"],
            "width":p["width"],"height":p["height"],"create_time":row["time"],"created_at":row["time"],
            "is_archived":false,"total_image_count":parts.len(),"title":if row["model"]=="offline-test" {"TEST"}else{"API 生图"}})
    }).collect()
}

fn library_page(db: &Store, body: &[u8], q: &str) -> Result<Value> {
    let trash = parse(body)["trashed_only"] == true;
    library_items(db, body, q, if trash { "trash" } else { "all" })
}

/// 新版界面的回收站用单独的接口，每项多包一层 `node`。
fn trash_page(db: &Store, body: &[u8]) -> Result<Value> {
    if parse(body)["include_files"] == false {
        return Ok(json!({"items":[],"cursor":Value::Null}));
    }
    let page = library_items(db, body, "", "trash")?;
    let items = page["items"].as_array().context("trash items")?.iter().map(|item| {
        let mut node = item.clone();
        node["kind"] = json!("file");
        json!({"node":node})
    }).collect::<Vec<_>>();
    Ok(json!({"items":items,"cursor":page["cursor"]}))
}

fn favorite_page(db: &Store, q: &str) -> Result<Value> {
    let page = library_items(db, &[], q, "favorites")?;
    let items = page["items"]
        .as_array()
        .context("favorite items")?
        .iter()
        .map(|item| {
            json!({
                "availability":"available",
                "favorite_id":item["favorite_id"],
                "target_ref":item["target_ref"],
                "item":item
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "items":items,
        "cursor":page["cursor"],
        "total":page["total"],
        "limit":page["limit"],
        "offset":page["offset"]
    }))
}

fn library_items(db: &Store, body: &[u8], q: &str, filter: &str) -> Result<Value> {
    let request = parse(body);
    let cursor = request["cursor"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| query(q, "cursor"));
    let offset = request["offset"]
        .as_u64()
        .or_else(|| query(q, "offset").and_then(|value| value.parse().ok()))
        .or_else(|| cursor.as_deref().and_then(|value| value.parse().ok()))
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let limit = request["limit"]
        .as_u64()
        .or_else(|| query(q, "limit").and_then(|value| value.parse().ok()))
        .unwrap_or(30)
        .clamp(1, 60) as u32;
    let (mut items, total) = match filter {
        "favorites" => db.favorite_library(offset, limit)?,
        "trash" => db.trashed_library(offset, limit)?,
        _ => db.library(offset, limit)?,
    };
    for item in &mut items {
        let file = item["id"].as_str().context("library file")?.to_string();
        let asset_url = url(&file);
        item["url"] = json!(asset_url);
        item["download_url"] = json!(asset_url);
        item["thumbnail_url"] = json!(asset_url);
        item["total_image_count"] = json!(total);
        if filter == "favorites" {
            item["target_ref"] = json!({
                "type":"library_file",
                "library_file_id":file
            });
        }
    }
    let next =
        (offset.saturating_add(limit) < total).then(|| offset.saturating_add(limit).to_string());
    Ok(json!({
        "items":items,
        "cursor":next,
        "total":total,
        "limit":limit,
        "offset":offset
    }))
}

fn library_node_page(db: &Store, q: &str) -> Result<Value> {
    let parent = query(q, "parent_directory_id");
    let root_listing = parent.as_deref().is_none_or(|parent| parent == "null");
    let parent = parent
        .filter(|parent| parent != "null")
        .unwrap_or_else(|| super::LIBRARY_COLLECTION.to_string());
    let cursor = query(q, "cursor")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let limit = query(q, "limit")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30)
        .clamp(1, 60);
    let directories = db.library_directories()?;
    if !directories.iter().any(|node| node["id"] == parent) {
        return Ok(json!({"items":[],"cursor":Value::Null}));
    }
    // 根目录直接列出下面的文件夹：Codex 会过滤掉标着 is_root 的节点，多套一层就没法把图片移进文件夹。
    let child_directories = directories
        .into_iter()
        .filter(|node| node["parent_directory_id"].as_str() == Some(parent.as_str()))
        .collect::<Vec<_>>();
    let directory_count = child_directories.len().min(u32::MAX as usize) as u32;
    let include_files = query(q, "include_files")
        .map(|value| value == "true")
        .unwrap_or(!root_listing);
    let total_files = if include_files {
        db.library_in_directory(&parent, 0, 0)?.1
    } else {
        0
    };
    let total = directory_count.saturating_add(total_files);
    let end = cursor.saturating_add(limit).min(total);
    let mut items = child_directories
        .into_iter()
        .skip(cursor.min(directory_count) as usize)
        .take(
            end.min(directory_count)
                .saturating_sub(cursor.min(directory_count)) as usize,
        )
        .collect::<Vec<_>>();
    if include_files && end > directory_count {
        let file_offset = cursor.saturating_sub(directory_count);
        let file_limit = end.saturating_sub(cursor.max(directory_count));
        let (files, _) = db.library_in_directory(&parent, file_offset, file_limit)?;
        items.extend(files.into_iter().map(|mut file| {
            let id = file["id"].as_str().unwrap_or_default().to_string();
            let mime = file["mime_type"]
                .as_str()
                .unwrap_or("image/png")
                .to_string();
            let name = file["file_name"]
                .as_str()
                .unwrap_or("image.png")
                .to_string();
            let asset_url = url(&id);
            file["kind"] = json!("file");
            file["name"] = json!(name);
            file["file_name"] = json!(name);
            file["file_extension"] = json!(if mime == "image/jpeg" { "jpg" } else { "png" });
            file["file_size_bytes"] = file["file_size"].clone();
            file["parent_directory_id"] = json!(parent);
            file["is_shared"] = json!(false);
            file["content_url"] = json!(asset_url);
            file["download_url"] = json!(asset_url);
            file["thumbnail_url"] = json!(asset_url);
            file
        }));
    }
    let next = (end < total).then(|| end.to_string());
    Ok(json!({"items":items,"cursor":next}))
}

fn file_node(db: &Store, file: &str) -> Result<Value> {
    let mut node = db.library_file(file)?;
    node["kind"] = json!("file");
    for key in ["content_url", "download_url", "thumbnail_url"] {
        node[key] = json!(url(file));
    }
    Ok(node)
}

fn directory_node(db: &Store, directory: &str) -> Result<Value> {
    db.library_directories()?.into_iter().find(|node| node["id"] == directory).context("directory")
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
        ("GET", super::LIBRARY_DIRECTORY_PATH) => {
            let directory = query(q, "directory_id");
            if let Some(directory) = directory.filter(|directory| directory != "null") {
                let path = db.library_directory_path(&directory)?;
                json_reply(json!({"items":path.into_iter().map(|mut node| {
                    node["display_path"] = node["name"].clone();
                    node
                }).collect::<Vec<_>>()}))
            } else {
                let mut node = db.local_library_node();
                node["display_path"] = node["name"].clone();
                json_reply(json!({"items":[node]}))
            }
        }
        ("GET", super::LIBRARY_NODES) => json_reply(library_node_page(db, q)?),
        ("GET", super::LIBRARY_FAVORITES) => json_reply(favorite_page(db, q)?),
        ("POST", super::LIBRARY) => json_reply(library_page(db, body, q)?),
        ("POST", super::LIBRARY_FAVORITES_STATUS) => {
            let request = parse(body);
            let targets = request["target_refs"].as_array().context("target refs")?;
            ensure!(targets.len() <= 60, "target count");
            let mut items = Vec::with_capacity(targets.len());
            for target in targets {
                let target_ref = target.clone();
                let file = target_ref["library_file_id"].as_str();
                let mut item = json!({
                    "target_ref":target_ref,
                    "availability":"unavailable"
                });
                if target_ref["type"] == "library_file"
                    && let Some(file) = file.filter(|file| request::owned_library(file))
                    && let Some(favorite) = db.library_favorite_status(file)?
                {
                    item["availability"] = json!("available");
                    if let Some(favorite_id) = favorite {
                        item["favorite"] = json!({"favorite_id":favorite_id});
                    }
                }
                items.push(item);
            }
            json_reply(json!({"items":items}))
        }
        ("POST", super::LIBRARY_FAVORITES) => {
            let request = parse(body);
            let target = &request["target_ref"];
            ensure!(target["type"] == "library_file", "favorite target type");
            let file = target["library_file_id"]
                .as_str()
                .context("favorite file")?;
            let favorite_id = db.add_library_favorite(file)?;
            json_reply(json!({
                "favorite_id":favorite_id,
                "target_ref":target
            }))
        }
        ("DELETE", p) if p.starts_with("/backend-api/files/library/favorites/") => {
            let favorite_id = p
                .strip_prefix("/backend-api/files/library/favorites/")
                .context("favorite id")?;
            ensure!(request::owned_library_favorite(favorite_id), "favorite id");
            ensure!(
                db.remove_library_favorite(favorite_id)?,
                "favorite not found"
            );
            json_reply(json!({"success":true}))
        }
        ("POST", super::LIBRARY_TRASH) => json_reply(trash_page(db, body)?),
        ("DELETE", super::LIBRARY_TRASH) => {
            json_reply(json!({"deleted_count":db.empty_library_trash()?,"failed_count":0}))
        }
        ("POST", super::LIBRARY_DELETE_BATCH) => {
            let request = parse(body);
            let files = request["files"].as_array().context("files")?;
            ensure!(files.len() <= 60, "file count");
            // 逐张报告结果，界面只移走删成功的。
            let results = files.iter().map(|file| {
                let id = &file["library_file_id"];
                let success = id.as_str().is_some_and(|id| db.trash_library_file(id).is_ok());
                json!({"library_file_id":id,"success":success})
            }).collect::<Vec<_>>();
            json_reply(json!({"files":results}))
        }
        ("POST", p) if super::library_restore_file(p).is_some() => {
            db.restore_library_file(super::library_restore_file(p).context("library file")?)?;
            json_reply(json!({"success":true}))
        }
        ("DELETE", p) if super::library_item_file(p).is_some() => {
            let file = super::library_item_file(p).context("library file")?;
            // 只有明确说「彻底删除」才不进回收站。
            if query(q, "soft_delete").as_deref() == Some("false") {
                db.delete_library_file(file)?;
            } else {
                db.trash_library_file(file)?;
            }
            json_reply(json!({"success":true}))
        }
        ("DELETE", p) if super::library_item_directory(p).is_some() => {
            db.delete_library_directory(super::library_item_directory(p).context("directory")?)?;
            json_reply(json!({"success":true}))
        }
        ("POST", super::LIBRARY_DIRECTORIES) => {
            let request: Value = serde_json::from_slice(body).context("directory JSON")?;
            let name = request["name"].as_str().context("directory name")?;
            let parent = match request.get("parent_directory_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(parent)) => Some(parent.as_str()),
                _ => anyhow::bail!("directory parent id"),
            };
            let id = db.create_library_directory(name, parent)?;
            json_reply(directory_node(db, &id)?)
        }
        ("PATCH", p) if super::library_item_directory(p).is_some() => {
            let directory = super::library_item_directory(p).context("directory")?;
            let request: Value = serde_json::from_slice(body).context("directory JSON")?;
            let name = request.get("name").map(|name| name.as_str().context("directory name")).transpose()?;
            let parent = match request.get("parent_directory_id") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(Value::String(parent)) => Some(Some(parent.as_str())),
                _ => anyhow::bail!("directory parent id"),
            };
            db.update_library_directory(directory, name, parent)?;
            json_reply(directory_node(db, directory)?)
        }
        ("PATCH", p) if super::library_item_file(p).is_some() => {
            let file = super::library_item_file(p).context("library file")?;
            let request: Value = serde_json::from_slice(body).context("file JSON")?;
            db.rename_library_file(file, request["file_name"].as_str().context("file name")?)?;
            json_reply(file_node(db, file)?)
        }
        ("PATCH", p) if p.starts_with(super::LIBRARY_FILES) => {
            let file = p
                .strip_prefix(super::LIBRARY_FILES)
                .and_then(|tail| tail.strip_suffix("/move"))
                .context("library move file")?;
            let request: Value = serde_json::from_slice(body).context("move JSON")?;
            let directory = match request.get("directory_id") {
                Some(Value::Null) => None,
                Some(Value::String(directory)) => Some(directory.as_str()),
                None => anyhow::bail!("missing directory id"),
                _ => anyhow::bail!("directory id"),
            };
            db.move_library_file(file, directory)?;
            json_reply(json!({"success":true}))
        }
        ("GET", super::LIBRARY_REFERENCES) => {
            let mut page = library_page(db, &[], q)?;
            if let Some(items) = page["items"].as_array_mut() {
                for item in items {
                    item["entity_type"] = json!("self");
                    item["entity_name"] = json!("本机");
                    let library_file = item["library_file_id"]
                        .as_str()
                        .context("library reference id")?;
                    let internal = request::to_internal_file(library_file)
                        .context("library reference mapping")?;
                    item["id"] = json!(internal);
                    item["reference_image_id"] = json!(internal);
                    item["file_id"] = json!(internal);
                    item["thumbnail_url"] = item["url"].clone();
                    item["content_url"] = item["url"].clone();
                    item["asset_pointer"] = json!(format!("sediment://{internal}"));
                    item["thumbnail_asset_pointer"] = json!(format!("sediment://{internal}"));
                }
            }
            json_reply(json!({
                "items":page["items"],
                "reference_images":page["items"],
                "images":page["items"],
                "cursor":page["cursor"],
                "next_cursor":page["cursor"]
            }))
        }
        ("POST", p) if p.starts_with(super::LIBRARY_FILES) => {
            let tail = &p[super::LIBRARY_FILES.len()..];
            let (id, action) = tail.split_once('/').unwrap_or((tail, ""));
            ensure!(action == "opened", "library action");
            let _ = db.library_file(id)?;
            json_reply(json!({"success":true}))
        }
        ("GET", p) if p.starts_with(super::LIBRARY_FILES) => {
            let tail = &p[super::LIBRARY_FILES.len()..];
            let (id, action) = tail.split_once('/').unwrap_or((tail, ""));
            let library = db.library_file(id)?;
            match action {
                "content_url" | "download_url" | "thumbnail_url" => json_reply(json!({
                    "content_url":url(id),
                    "download_url":url(id),
                    "thumbnail_url":url(id),
                    "mime_type":library["mime_type"],
                    "file_name":library["file_name"],
                    "file_size_bytes":library["file_size_bytes"]
                })),
                "node" | "" => json_reply(file_node(db, id)?),
                "sharing-state" => json_reply(json!({
                    "is_shared":false,
                    "share_id":Value::Null,
                    "share_url":Value::Null
                })),
                _ => return Ok(None),
            }
        }
        ("GET", p) if p.starts_with(super::LIBRARY_REFERENCES) => {
            let tail = p
                .strip_prefix(super::LIBRARY_REFERENCES)
                .unwrap_or_default();
            let id = tail
                .strip_prefix('/')
                .and_then(|tail| tail.strip_suffix("/thumbnail_url"))
                .context("reference image path")?;
            let file = request::to_internal_file(id).unwrap_or_else(|| id.to_string());
            let (_, bytes) = db.file(&file)?;
            let (mime, width, height) = store::inspect(&bytes)?;
            json_reply(json!({
                "thumbnail_url":url(id),
                "content_url":url(id),
                "mime_type":mime,
                "width":width,
                "height":height
            }))
        }
        ("GET", super::LIBRARY_CAPABILITIES) => {
            json_reply(json!({"supported":false,"capabilities":[],"mounts":[]}))
        }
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
            let trashed = db.trashed_files()?;
            let items = rows.iter().flat_map(|row| entries(row, &trashed)).collect::<Vec<_>>();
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
