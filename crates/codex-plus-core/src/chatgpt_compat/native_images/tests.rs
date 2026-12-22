use super::*;
use base64::Engine;

fn example() -> Value {
    json!({"action":"next","system_hints":["picture_v2"],"messages":[{
        "id":request::id(),"author":{"role":"user"},"content":{"content_type":"text","parts":["test prompt"]},
        "metadata":{"image_generation_settings":{"user_selection":{"aspect_ratio":"16:9","style_label":"Ink"}}}
    }]})
}
fn pixel() -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(8, 8)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    buf.into_inner()
}
fn answer() -> Value {
    json!({"data":[{"b64_json":base64::engine::general_purpose::STANDARD.encode(pixel())}]})
}
fn input() -> Job {
    Job::parse(&example()).unwrap()
}

#[test]
fn disabled_images_are_reported_as_not_sent() {
    assert_eq!(
        failure_message("images disabled"),
        "生图已关闭，本次请求未发送。"
    );
}

fn db() -> Store {
    Store::open(std::path::Path::new(":memory:")).unwrap()
}

fn finish_one_output(db: &mut Store) -> String {
    let job = input();
    db.claim(&job).unwrap();
    db.mark_sent(&job.key).unwrap();
    db.finish(&job, "gpt-image-2", answer(), 1, "message", "turn")
        .unwrap();
    db.library(0, 1).unwrap().0[0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn api_json(db: &Store, method: &str, path: &str, body: &Value) -> Value {
    let body = body.to_string();
    let reply = assets::serve(db, method, path, body.as_bytes())
        .unwrap()
        .unwrap();
    parse(&reply.2)
}

#[test]
fn narrow_dispatch() {
    let body = example().to_string();
    for p in [
        "/backend-api/f/conversation/prepare",
        "/backend-api/f/conversation/resume",
        "/backend-api/files",
        "/backend-api/transcribe",
        "/gw/codex/v1/responses",
        "/backend-api/ps/plugins/list",
    ] {
        assert!(!candidate("POST", p, body.as_bytes()));
    }
    assert!(candidate("POST", CONVERSATION, body.as_bytes()));
    assert!(candidate("POST", LIBRARY, br#"{"limit":30}"#));
    assert!(candidate("GET", LIBRARY_FAVORITES, b""));
    assert!(candidate(
        "POST",
        LIBRARY_FAVORITES_STATUS,
        br#"{"target_refs":[]}"#
    ));
    assert!(candidate(
        "POST",
        LIBRARY_DIRECTORIES,
        br#"{"name":"Folder"}"#
    ));
    let move_path = format!("{LIBRARY_FILES}libfile_0123456789abcdef0123456789abcdef/move");
    assert!(candidate("PATCH", &move_path, br#"{"directory_id":null}"#));
    let favorite_path =
        "/backend-api/files/library/favorites/libfav_0123456789abcdef0123456789abcdef";
    assert!(candidate("DELETE", favorite_path, b""));
    assert!(!candidate(
        "DELETE",
        "/backend-api/files/library/favorites/not-local",
        b""
    ));
    assert!(candidate(
        "POST",
        &format!("{LIBRARY_FILES}libfile_0123456789abcdef0123456789abcdef/opened"),
        b"{}"
    ));
    assert!(!candidate(
        "OPTIONS",
        &format!("{LIBRARY_FILES}remote-file/opened"),
        b""
    ));
    assert!(!candidate(
        "POST",
        &format!("{LIBRARY_FILES}remote-file/opened"),
        b"{}"
    ));
    assert!(!allowed_headers_for(
        "OPTIONS",
        &format!("{LIBRARY_FILES}remote-file/opened"),
        "OPTIONS / HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: app://-\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: empty\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: Content-Type\r\n"
    ));
    let local_read_headers = "GET / HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: app://-\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: empty\r\n";
    assert!(allowed_headers_for(
        "GET",
        LIBRARY_FAVORITES,
        local_read_headers
    ));
    let favorite_preflight = "OPTIONS / HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: app://-\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: empty\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: content-type\r\n";
    assert!(allowed_headers_for(
        "OPTIONS",
        LIBRARY_FAVORITES_STATUS,
        favorite_preflight
    ));
    assert!(allowed_headers_for(
        "OPTIONS",
        &move_path,
        &favorite_preflight.replace("Method: POST", "Method: PATCH")
    ));
    assert!(allowed_headers_for(
        "OPTIONS",
        LIBRARY_FAVORITES_STATUS,
        &favorite_preflight.replace("content-type", "Content-Type")
    ));
    assert!(
        response_cors_headers("PATCH", &move_path).contains("Access-Control-Allow-Methods: PATCH")
    );
    assert!(candidate("OPTIONS", favorite_path, b""));
    assert!(candidate("GET", LIBRARY_NODES, b""));
    assert!(candidate("GET", LIBRARY_DIRECTORY_PATH, b""));
    assert!(candidate("GET", LIBRARY_REFERENCES, b""));
    assert!(candidate("GET", LIBRARY_CAPABILITIES, b""));
    assert!(!candidate("GET", CONVERSATION, body.as_bytes()));
    let mut chat = example();
    chat["system_hints"] = json!([]);
    chat["messages"][0]["content"]["parts"] = json!(["picture_v2"]);
    assert!(!request::explicit(&chat));
    assert!(!candidate(
        "POST",
        CONVERSATION,
        chat.to_string().as_bytes()
    ));
    chat["messages"][0]["metadata"]["message_submission_source"] = json!("images_app");
    assert!(candidate("POST", CONVERSATION, chat.to_string().as_bytes()));
    let images_app_job = Job::parse(&chat).unwrap();
    assert_eq!(images_app_job.summary["systemHints"], json!(["picture_v2"]));
    chat["system_hints"] = json!(["search"]);
    assert!(Job::parse(&chat).is_err());
    chat["system_hints"] = json!([]);
    chat["messages"][0]["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("message_submission_source");
    chat["messages"][0]["metadata"]["system_hints"] = json!(["picture_v2"]);
    assert!(request::explicit(&chat));
    chat["messages"][0]["author"]["role"] = json!("assistant");
    assert!(!request::explicit(&chat));
    assert!(!allowed_headers(
        "POST / HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: https://unrelated.invalid\r\n"
    ));
    assert!(!allowed_headers(
        "POST / HTTP/1.1\r\nHost: localhost:8000\r\n"
    ));
    assert!(allowed_headers_for(
        "GET",
        "/backend-api/native-images/content/file_ni0123456789abcdef0123456789abcdef",
        "GET / HTTP/1.1\r\nHost: localhost:8000\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: image\r\n"
    ));
    assert!(!allowed_headers_for(
        "POST",
        "/backend-api/f/conversation",
        "POST / HTTP/1.1\r\nHost: localhost:8000\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: empty\r\n"
    ));
    assert!(!allowed_headers_for(
        "GET",
        "/backend-api/my/recent/image_gen",
        "GET / HTTP/1.1\r\nHost: localhost:8000\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: image\r\n"
    ));
    assert!(!allowed_headers_for(
        "GET",
        "/backend-api/native-images/content/file_ni0123456789abcdef0123456789abcdef",
        "GET / HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: https://unrelated.invalid\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: image\r\n"
    ));
}

#[test]
fn diagnostic_flags_expose_intent_without_message_content() {
    let mut body = example();
    body["system_hints"] = json!([]);
    body["messages"][0]["content"]["parts"] = json!(["private prompt marker"]);
    body["messages"][0]["metadata"]["message_submission_source"] = json!("images_app");

    let flags = request::diagnostic_flags(&body);
    assert_eq!(flags["action_next"], true);
    assert_eq!(flags["last_message_is_user"], true);
    assert_eq!(flags["top_level_picture_v2"], false);
    assert_eq!(flags["message_picture_v2"], false);
    assert_eq!(flags["images_app"], true);
    assert_eq!(flags["content_type"], "text");
    assert!(!flags.to_string().contains("private prompt marker"));

    body["messages"][0]["metadata"]["message_submission_source"] = json!("chat");
    let flags = request::diagnostic_flags(&body);
    assert_eq!(flags["images_app"], false);
    assert!(!flags.to_string().contains("private prompt marker"));
}

#[test]
fn plan_cannot_switch_operations_or_raise_cost() {
    let j = input();
    let mut p = json!({"model":"gpt-image-2","n":1,"operation":"generations","providerId":"test-api","maxAttempts":1});
    let fields = j.fields(&p).unwrap();
    assert_eq!(fields["aspect_ratio"], "16:9");
    assert_eq!(fields["prompt"], "test prompt\nStyle: Ink");
    assert!(!j.summary.to_string().contains("test prompt"));
    p["n"] = json!(2);
    assert!(j.fields(&p).is_err());
    p["n"] = json!(1);
    p["operation"] = json!("edits");
    assert!(j.fields(&p).is_err());
    let mut mixed = example();
    mixed["system_hints"] = json!(["picture_v2", "search"]);
    assert!(Job::parse(&mixed).is_err());
}

#[test]
fn claim_survives_reopen_and_prevents_retry_after_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("jobs.db");
    let mut v = example();
    let j = Job::parse(&v).unwrap();
    assert!(matches!(
        Store::open(&path).unwrap().claim(&j).unwrap(),
        Claim::Fresh
    ));
    let second = Store::open(&path).unwrap();
    assert!(matches!(
        second.claim(&Job::parse(&v).unwrap()).unwrap(),
        Claim::Pending
    ));
    second.fail(&j.key).unwrap();
    assert!(matches!(second.claim(&j).unwrap(), Claim::Pending));
    v["messages"][0]["content"]["parts"] = json!(["different"]);
    assert!(second.claim(&Job::parse(&v).unwrap()).is_err());
}

#[test]
fn history_download_and_rollback_of_bad_output() {
    let mut db = db();
    let j = input();
    db.claim(&j).unwrap();
    assert!(db.mark_sent(&j.key).unwrap());
    assert!(!db.mark_sent(&j.key).unwrap());
    let mut broken = answer();
    broken["data"]
        .as_array_mut()
        .unwrap()
        .push(json!({"b64_json":"!"}));
    assert!(db.finish(&j, "m", broken, 2, "m", "t").is_err());
    assert!(db.history(None, 0, 2).unwrap().is_empty());
    let done = db.finish(&j, "gpt-image-2", answer(), 1, "m", "t").unwrap();
    assert!(matches!(db.claim(&j).unwrap(),Claim::Existing(r) if r==done));
    let history = assets::serve(&db, "GET", HISTORY, &[]).unwrap().unwrap();
    let items = parse(&history.2);
    let file = items["items"][0]["file_id"].as_str().unwrap();
    assert!(request::owned(file));
    assert_eq!(
        assets::serve(&db, "GET", &format!("{DOWNLOAD}{file}"), &[])
            .unwrap()
            .unwrap()
            .2,
        pixel()
    );
    let detail = assets::serve(&db, "GET", &format!("{DETAIL}{}", j.conversation), &[])
        .unwrap()
        .unwrap();
    assert_eq!(
        parse(&detail.2)["mapping"]["m"]["message"],
        stream::message(&done)
    );
    assert!(db.file("../outside").is_err());
}

#[test]
fn image_upload_and_mask_are_checked() {
    let db = db();
    let bytes = pixel();
    let mut v = example();
    let orig = db.reserve("input", bytes.len() as u64).unwrap();
    let mask = db.reserve("mask", bytes.len() as u64).unwrap();
    assert!(db.upload(&orig, &[0; 4]).is_err());
    db.upload(&orig, &bytes).unwrap();
    db.upload(&mask, &bytes).unwrap();
    assert!(db.upload(&orig, &bytes).is_err());
    v["messages"][0]["metadata"]["dalle"] = json!({"from_client":{"operation":{"type":"inpainting","original_file_id":orig,"mask_file_id":mask}}});
    let j = Job::parse(&v).unwrap();
    let files = db.inputs(&j).unwrap();
    assert_eq!(files.len(), 2);
    assert!(!files[0].mask && files[1].mask);
    v["messages"][0]["metadata"]["dalle"]["from_client"]["operation"]["mask_file_id"] =
        json!(request::file_id());
    assert!(db.inputs(&Job::parse(&v).unwrap()).is_err());
}

#[tokio::test]
async fn terminal_events_and_error_are_not_auth_responses() {
    let mut db = db();
    let j = input();
    db.claim(&j).unwrap();
    assert!(db.mark_sent(&j.key).unwrap());
    let mut output = Vec::new();
    stream::open(&mut output).await.unwrap();
    stream::event(&mut output, stream::waiting(&j, "m", "t"))
        .await
        .unwrap();
    let done = db.finish(&j, "gpt-image-2", answer(), 1, "m", "t").unwrap();
    stream::success(&mut output, &done).await.unwrap();
    let s = String::from_utf8(output).unwrap();
    assert!(s.contains("text/event-stream") && s.contains("image_asset_pointer"));
    println!("NATIVE_IMAGE_SUCCESS={}", json!(s));
    assert!(s.ends_with("data: [DONE]\n\n"));
    assert_eq!(s.matches("message_stream_complete").count(), 1);
    let mut output = Vec::new();
    stream::open(&mut output).await.unwrap();
    stream::failed(
        &mut output,
        &j.conversation,
        "mid",
        "turn",
        &j.message,
        "failed",
    )
    .await
    .unwrap();
    let s = String::from_utf8(output).unwrap();
    assert!(s.starts_with("HTTP/1.1 200") && s.contains("\"toast\"") && !s.contains("logout"));
    println!("NATIVE_IMAGE_ERROR={}", json!(s));
}

#[test]
fn cancel_before_consent_blocks_dispatch() {
    let db = db();
    let j = input();
    db.claim(&j).unwrap();
    assert!(db.stop(&j.conversation).unwrap());
    assert!(!db.mark_sent(&j.key).unwrap());
    assert!(matches!(db.claim(&j).unwrap(), Claim::Pending));
    assert_eq!(db.state(&j.conversation).unwrap().unwrap().1, "cancelled");
}

#[tokio::test]
async fn disconnect_keeps_an_already_sent_result_and_cancels_pending() {
    let db = db();
    let sending = input();
    let waiting = input();
    db.claim(&sending).unwrap();
    db.claim(&waiting).unwrap();
    assert!(db.mark_sent(&sending.key).unwrap());
    let (mut write, read) = tokio::io::duplex(16);
    drop(read);
    let value = until_complete(
        &mut write,
        async {
            tokio::time::sleep(Duration::from_millis(35)).await;
            42
        },
        Duration::from_millis(1),
        || {
            db.cancel_pending(&sending.key).unwrap();
            db.cancel_pending(&waiting.key).unwrap();
        },
    )
    .await
    .unwrap();
    assert_eq!(value, 42);
    assert_eq!(db.state(&sending.conversation).unwrap().unwrap().1, "sent");
    assert!(!db.mark_sent(&waiting.key).unwrap());
}

#[test]
fn concurrent_duplicates_claim_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.db");
    let a = Store::open(&path).unwrap();
    let b = Store::open(&path).unwrap();
    let j = input();
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let run = |db: Store| {
            gate.wait();
            matches!(db.claim(&j).unwrap(), Claim::Fresh)
        };
        let first = scope.spawn(move || run(a));
        let second = scope.spawn(move || run(b));
        assert_ne!(first.join().unwrap(), second.join().unwrap());
    });
}

#[test]
fn temporary_task_does_not_appear_in_recent_images() {
    let mut db = db();
    let mut j = input();
    j.temporary = true;
    db.claim(&j).unwrap();
    assert!(db.mark_sent(&j.key).unwrap());
    let row = db
        .finish(&j, "offline-test", answer(), 1, "m", "t")
        .unwrap();
    assert_eq!(row["prompt"], "");
    assert!(db.history(None, 0, 10).unwrap().is_empty());
    assert_eq!(db.history(Some(&j.conversation), 0, 10).unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "仅在隔离环境显式指定已审查的本地扩展包后执行"]
async fn independent_extension_fixture_roundtrip() {
    let source = std::env::var_os("NATIVE_IMAGE_TEST_PACKAGE").expect("需要指定已审查的离线生图扩展包");
    let sandbox = crate::test_sandbox::active_home().expect("test sandbox");
    let root = user_scripts::default_user_scripts_config_dir();
    assert!(
        root.starts_with(&sandbox) && crate::paths::default_app_state_dir().starts_with(&sandbox)
    );
    let folder = root.join("user_scripts/native-image-route");
    std::fs::create_dir_all(folder.join("backend")).unwrap();
    for file in ["codexpp.json", "backend/policy.mjs"] {
        std::fs::copy(std::path::Path::new(&source).join(file), folder.join(file)).unwrap();
    }
    let manager = user_scripts::default_user_script_manager();
    manager.set_script_enabled(KEY, true).unwrap();
    assert_eq!(mode(&manager).as_deref(), Some("inspect"));
    assert!(!enabled());
    let session = Session::fixture();
    manager
        .set_extension_config(KEY, json!({"mode":"fixture"}).as_object().unwrap())
        .unwrap();
    assert_eq!(mode(&manager).as_deref(), Some("fixture"));
    let body = example().to_string();
    let mut wire = vec![];
    let result = handle(&session, &mut wire, "POST", CONVERSATION, body.as_bytes(), false).await;
    crate::extension_backend::stop(&manager, KEY, None).await;
    assert!(result.unwrap());
    let wire = String::from_utf8(wire).unwrap();
    assert!(
        wire.contains("offline-test") && wire.contains("image_asset_pointer"),
        "{wire}"
    );
    let mut replay = vec![];
    assert!(
        handle(&session, &mut replay, "POST", CONVERSATION, body.as_bytes(), false)
            .await
            .unwrap()
    );
    let replay = String::from_utf8(replay).unwrap();
    assert!(!replay.contains("in_progress") && replay.contains("offline-test"));
    let db = session.db().unwrap();
    let history = assets::serve(&db, "GET", HISTORY, &[]).unwrap().unwrap();
    let items = parse(&history.2);
    let row = &items["items"][0];
    assert_eq!(row["title"], "TEST");
    let file = row["file_id"].as_str().unwrap();
    let bytes = assets::serve(&db, "GET", &format!("{DOWNLOAD}{file}"), &[])
        .unwrap()
        .unwrap()
        .2;
    assert_eq!(store::inspect(&bytes).unwrap(), ("image/png", 640, 360));
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 640);
    drop(db);
    manager.set_script_enabled(KEY, false).unwrap();
    assert!(!enabled());
    println!("NATIVE_IMAGE_FIXTURE={}", json!(wire));
}


#[test]
fn upload_preflight_and_duplicate_origins_are_checked() {
    let path = format!("{UPLOAD}{}", request::file_id());
    let headers = format!("PUT {path} HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: app://-\r\nSec-Fetch-Site: cross-site\r\n");
    assert!(upload_headers(&headers));
    assert!(!upload_headers(&format!("{headers}Origin: app://-\r\n")));
    assert!(!upload_headers(&headers.replace("app://-", "https://unrelated.invalid")));
    let check = format!("{headers}Access-Control-Request-Method: PUT\r\n");
    assert!(allowed_headers_for("OPTIONS", &path, &check));
    assert!(!allowed_headers_for("OPTIONS", &path, &format!("{check}Access-Control-Request-Headers: authorization\r\n")));
}

#[test]
fn partial_image_batches_are_not_published_and_invalid_pixels_are_rejected() {
    let mut db = db();
    let j = input();
    db.claim(&j).unwrap();
    assert!(db.mark_sent(&j.key).unwrap());
    assert!(db.finish(&j, "m", answer(), 2, "mid", "turn").is_err());
    assert!(db.history(None, 0, 10).unwrap().is_empty());
    assert!(store::inspect(&pixel()[..36]).is_err());
    let result = assets::fixture(&json!({"n": 2})).unwrap();
    assert_eq!(result["data"].as_array().unwrap().len(), 2);
}

#[test]
fn image_handler_can_be_run_by_the_async_server() {
    fn send<T: Send>(_: T) {}
    let mut bytes = Vec::new();
    let session = Session::fixture();
    send(handle(&session, &mut bytes, "POST", CONVERSATION, &[], false));
}

#[test]
fn local_library_favorites_and_sharing_state_load_without_cloud_access() {
    let mut db = db();
    let library_file = finish_one_output(&mut db);
    let target_ref = json!({"type":"library_file","library_file_id":library_file});
    let status = api_json(
        &db,
        "POST",
        LIBRARY_FAVORITES_STATUS,
        &json!({"target_refs":[target_ref.clone()]}),
    );
    assert_eq!(status["items"][0]["availability"], "available");
    assert!(status["items"][0].get("favorite").is_none());
    let status_batch = json!({
        "target_refs": (0..60).map(|_| target_ref.clone()).collect::<Vec<_>>()
    });
    let status_batch_reply = assets::serve(
        &db,
        "POST",
        LIBRARY_FAVORITES_STATUS,
        status_batch.to_string().as_bytes(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(parse(&status_batch_reply.2)["items"].as_array().unwrap().len(), 60);
    let oversized_status_batch = json!({
        "target_refs": (0..61).map(|_| target_ref.clone()).collect::<Vec<_>>()
    });
    assert!(
        assets::serve(
            &db,
            "POST",
            LIBRARY_FAVORITES_STATUS,
            oversized_status_batch.to_string().as_bytes()
        )
        .is_err()
    );

    let created = api_json(
        &db,
        "POST",
        LIBRARY_FAVORITES,
        &json!({"target_ref":target_ref}),
    );
    let favorite_id = created["favorite_id"].as_str().unwrap();
    assert!(request::owned_library_favorite(favorite_id));

    let status = api_json(
        &db,
        "POST",
        LIBRARY_FAVORITES_STATUS,
        &json!({"target_refs":[{"type":"library_file","library_file_id":library_file}]}),
    );
    assert_eq!(status["items"][0]["favorite"]["favorite_id"], favorite_id);

    let favorites = api_json(&db, "GET", LIBRARY_FAVORITES, &json!({}));
    assert_eq!(favorites["items"].as_array().unwrap().len(), 1);
    assert_eq!(favorites["items"][0]["availability"], "available");
    assert_eq!(favorites["items"][0]["favorite_id"], favorite_id);
    assert_eq!(favorites["items"][0]["item"]["id"], library_file);
    assert!(favorites["cursor"].is_null());
    let content = api_json(
        &db,
        "GET",
        &format!("{LIBRARY_FILES}{library_file}/content_url"),
        &json!({}),
    );
    assert_eq!(content["file_size_bytes"], pixel().len());

    let repeated = api_json(
        &db,
        "POST",
        LIBRARY_FAVORITES,
        &json!({"target_ref":{"type":"library_file","library_file_id":library_file}}),
    );
    assert_eq!(repeated["favorite_id"], favorite_id);

    let removed = api_json(
        &db,
        "DELETE",
        &format!("/backend-api/files/library/favorites/{favorite_id}"),
        &json!({}),
    );
    assert_eq!(removed["success"], true);
    assert_eq!(
        api_json(&db, "GET", LIBRARY_FAVORITES, &json!({}))["items"],
        json!([])
    );
    let unavailable = api_json(
        &db,
        "POST",
        LIBRARY_FAVORITES_STATUS,
        &json!({"target_refs":[{"type":"library_file","library_file_id":"libfile_0123456789abcdef0123456789abcdef"}]}),
    );
    assert_eq!(unavailable["items"][0]["availability"], "unavailable");

    let sharing_state = assets::serve(
        &db,
        "GET",
        &format!("{LIBRARY_FILES}{library_file}/sharing-state"),
        &[],
    )
    .unwrap()
    .unwrap();
    let sharing_state = parse(&sharing_state.2);
    assert_eq!(sharing_state["is_shared"], false);
    assert!(sharing_state["share_id"].is_null());
    assert!(sharing_state["share_url"].is_null());
}

#[test]
fn local_library_directories_move_files_without_changing_image_bytes() {
    let mut db = db();
    let library_file = finish_one_output(&mut db);
    let internal_file = request::to_internal_file(&library_file).unwrap();
    let original_bytes = db.file(&internal_file).unwrap().1;
    let created = api_json(
        &db,
        "POST",
        LIBRARY_DIRECTORIES,
        &json!({"name":"Pinned","parent_directory_id":null}),
    );
    let directory = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["name"], "Pinned");
    assert_eq!(created["parent_directory_id"], LIBRARY_COLLECTION);
    assert_eq!(created["kind"], "directory");
    let nested = api_json(
        &db,
        "POST",
        LIBRARY_DIRECTORIES,
        &json!({"name":"Nested","parent_directory_id":directory}),
    );
    let nested_id = nested["id"].as_str().unwrap().to_string();
    assert_eq!(
        db.library_directories()
            .unwrap()
            .into_iter()
            .find(|node| node["id"] == directory)
            .unwrap()["folder_count"],
        1
    );

    let moved = api_json(
        &db,
        "PATCH",
        &format!("{LIBRARY_FILES}{library_file}/move"),
        &json!({"directory_id":directory}),
    );
    assert_eq!(moved["success"], true);
    assert_eq!(
        db.library_file(&library_file).unwrap()["parent_directory_id"],
        directory
    );
    assert_eq!(
        db.library_in_directory(LIBRARY_COLLECTION, 0, 10)
            .unwrap()
            .1,
        0
    );
    assert_eq!(db.library_in_directory(&directory, 0, 10).unwrap().1, 1);

    let root_nodes = api_json(
        &db,
        "GET",
        &format!("{LIBRARY_NODES}?parent_directory_id=null&cursor=null&include_files=false"),
        &json!({}),
    );
    assert_eq!(root_nodes["items"][0]["id"], directory);
    assert_eq!(root_nodes["items"][0]["is_root"], false);
    assert_eq!(root_nodes["items"].as_array().unwrap().len(), 1);
    let directory_nodes = api_json(
        &db,
        "GET",
        &format!("{LIBRARY_NODES}?parent_directory_id={LIBRARY_COLLECTION}"),
        &json!({}),
    );
    assert!(
        directory_nodes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == directory && node["kind"] == "directory")
    );
    let directory_only_nodes = api_json(
        &db,
        "GET",
        &format!(
            "{LIBRARY_NODES}?parent_directory_id={directory}&include_files=false"
        ),
        &json!({}),
    );
    assert!(
        directory_only_nodes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == nested_id && node["kind"] == "directory")
    );
    assert!(
        !directory_only_nodes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["kind"] == "file")
    );
    let file_nodes = api_json(
        &db,
        "GET",
        &format!("{LIBRARY_NODES}?parent_directory_id={directory}"),
        &json!({}),
    );
    assert!(
        file_nodes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == nested_id && node["kind"] == "directory")
    );
    let file_node = file_nodes["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == library_file)
        .unwrap();
    assert_eq!(file_node["parent_directory_id"], directory);

    let path = api_json(
        &db,
        "GET",
        &format!("{LIBRARY_DIRECTORY_PATH}?directory_id={directory}"),
        &json!({}),
    );
    assert_eq!(path["items"].as_array().unwrap().len(), 2);
    assert_eq!(path["items"][0]["id"], LIBRARY_COLLECTION);
    assert_eq!(path["items"][1]["id"], directory);
    let root_path = api_json(
        &db,
        "GET",
        &format!("{LIBRARY_DIRECTORY_PATH}?directory_id=null"),
        &json!({}),
    );
    assert_eq!(root_path["items"][0]["id"], LIBRARY_COLLECTION);
    assert_eq!(root_path["items"][0]["display_path"], "本机资料库");

    api_json(
        &db,
        "PATCH",
        &format!("{LIBRARY_FILES}{library_file}/move"),
        &json!({"directory_id":null}),
    );
    assert_eq!(
        db.library_file(&library_file).unwrap()["parent_directory_id"],
        LIBRARY_COLLECTION
    );
    let move_path = format!("{LIBRARY_FILES}{library_file}/move");
    assert!(assets::serve(&db, "PATCH", &move_path, b"{").is_err());
    assert!(assets::serve(&db, "PATCH", &move_path, br#"{}"#).is_err());
    assert!(
        assets::serve(
            &db,
            "PATCH",
            &move_path,
            br#"{"directory_id":false}"#
        )
        .is_err()
    );
    assert!(
        assets::serve(
            &db,
            "POST",
            LIBRARY_DIRECTORIES,
            br#"{"name":"Bad parent","parent_directory_id":false}"#
        )
        .is_err()
    );
    assert_eq!(db.file(&internal_file).unwrap().1, original_bytes);
    assert!(
        db.move_library_file(&library_file, Some("libdir_local_missing"))
            .is_err()
    );
    assert!(
        db.move_library_file("libfile_ffffffffffffffffffffffffffffffff", Some(&directory))
            .is_err()
    );
}

#[test]
fn local_library_favorite_and_directory_metadata_survive_database_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("library.sqlite3");
    let library_file;
    let favorite_id;
    let directory_id;
    {
        let mut db = Store::open(&path).unwrap();
        library_file = finish_one_output(&mut db);
        favorite_id = db.add_library_favorite(&library_file).unwrap();
        directory_id = db.create_library_directory("Pinned", None).unwrap();
        db.move_library_file(&library_file, Some(&directory_id))
            .unwrap();
    }

    let db = Store::open(&path).unwrap();
    assert_eq!(
        db.library_favorite_status(&library_file).unwrap(),
        Some(Some(favorite_id))
    );
    assert_eq!(
        db.library_file(&library_file).unwrap()["parent_directory_id"],
        directory_id
    );
    let favorites = db.favorite_library(0, 10).unwrap();
    assert_eq!(favorites.1, 1);
    assert_eq!(favorites.0[0]["id"], library_file);
}

#[test]
fn uploads_and_temporary_images_never_reach_the_library_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("library.sqlite3");
    let bytes = pixel();
    let mut j = input();
    j.temporary = true;
    let upload;
    {
        let mut db = Store::open(&path).unwrap();
        upload = db.reserve("input", bytes.len() as u64).unwrap();
        db.upload(&upload, &bytes).unwrap();
        db.claim(&j).unwrap();
        assert!(db.mark_sent(&j.key).unwrap());
        db.finish(&j, "gpt-image-2", answer(), 1, "m", "t").unwrap();
        assert_eq!(db.history(Some(&j.conversation), 0, 10).unwrap().len(), 1);
        assert!(db.file(&upload).is_ok());
    }
    let raw = std::fs::read(&path).unwrap();
    for secret in [j.conversation.as_bytes(), j.key.as_bytes(), upload.as_bytes(), bytes.as_slice()] {
        assert!(!raw.windows(secret.len()).any(|part| part == secret));
    }
    let db = Store::open(&path).unwrap();
    assert!(db.state(&j.conversation).unwrap().is_none());
    assert!(db.file(&upload).is_err());
}

#[test]
fn full_library_is_reported_before_sending() {
    let db = db();
    db.limit_pages(20_000);
    let mut j = input();
    assert!(matches!(db.claim(&j).unwrap(), Claim::Full));
    assert!(!db.mark_sent(&j.key).unwrap(), "满了就不能再发出付费请求");
    j = input();
    j.temporary = true;
    assert!(matches!(db.claim(&j).unwrap(), Claim::Fresh), "临时对话不占资料库");
}

#[test]
fn deleted_images_go_to_trash_and_can_be_restored() {
    let mut db = db();
    let file = finish_one_output(&mut db);
    let internal = request::to_internal_file(&file).unwrap();
    let favorite = db.add_library_favorite(&file).unwrap();
    let folder = db.create_library_directory("旅行", None).unwrap();
    db.move_library_file(&file, Some(&folder)).unwrap();
    let count = |path: &str, body: Value| api_json(&db, "POST", path, &body)["items"].as_array().unwrap().len();
    let path = format!("{LIBRARY_FILES}{file}");

    assert_eq!(count(LIBRARY, json!({"trashed_only":true})), 0, "回收站不能列出没删的图片");
    let deleted = api_json(&db, "DELETE", &format!("{path}?file_id={file}&soft_delete=true"), &json!({}));
    assert_eq!(deleted["success"], true);
    assert_eq!(count(LIBRARY, json!({})), 0);
    assert_eq!(db.library_in_directory(&folder, 0, 10).unwrap().1, 0);
    assert_eq!(db.favorite_library(0, 10).unwrap().1, 0);
    assert_eq!(db.library_favorite_status(&file).unwrap(), None);
    assert_eq!(api_json(&db, "GET", HISTORY, &json!({}))["items"], json!([]));
    assert!(db.file(&internal).is_ok(), "对话里的图还看得到");
    let old = api_json(&db, "POST", LIBRARY, &json!({"trashed_only":true}));
    assert_eq!(old["items"][0]["id"], file);
    assert!(old["items"][0]["trashed_at"].is_string());
    let new = api_json(&db, "POST", LIBRARY_TRASH, &json!({"limit":1,"include_files":true}));
    assert_eq!((&new["items"][0]["node"]["id"], &new["items"][0]["node"]["kind"]), (&json!(file), &json!("file")));
    assert_eq!(count(LIBRARY_TRASH, json!({"include_files":false})), 0);

    assert_eq!(api_json(&db, "POST", &format!("{path}/restore"), &json!({}))["success"], true);
    assert_eq!(count(LIBRARY_TRASH, json!({})), 0);
    assert_eq!(db.library_in_directory(&folder, 0, 10).unwrap().1, 1, "回到原来的文件夹");
    assert_eq!(db.library_favorite_status(&file).unwrap(), Some(Some(favorite)));
    assert!(assets::serve(&db, "POST", &format!("{path}/restore"), b"").is_err());

    let missing = request::library_id(&request::file_id()).unwrap();
    let batch = api_json(&db, "POST", LIBRARY_DELETE_BATCH, &json!({"files":[{"library_file_id":file},{"library_file_id":missing}]}));
    assert_eq!(batch["files"], json!([{"library_file_id":file,"success":true},{"library_file_id":missing,"success":false}]));
    assert_eq!(count(LIBRARY_TRASH, json!({})), 1);
}

#[test]
fn permanently_deleted_images_free_disk_space_and_are_never_resent() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("library.sqlite3");
    // 旧版建的库没有开空间回收，打开时要补上。
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE before(x);").unwrap();
    let mut db = Store::open(&path).unwrap();
    let mut noise = image::RgbImage::new(400, 400);
    let mut seed = 1u32;
    for pixel in noise.pixels_mut() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        pixel.0 = [(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8];
    }
    let mut bytes = std::io::Cursor::new(Vec::new());
    noise.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    let row = json!({"b64_json":base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())});
    let before = std::fs::metadata(&path).unwrap().len();
    let mut job = input();
    job.prompt = "只属于这张图的提示词".into();
    db.claim(&job).unwrap();
    db.mark_sent(&job.key).unwrap();
    db.finish(&job, "gpt-image-2", json!({"data":[row, row]}), 2, "message", "turn").unwrap();
    let files = db.library(0, 10).unwrap().0.iter().map(|item| item["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let full = std::fs::metadata(&path).unwrap().len();
    assert!(full > before + 600_000);

    let gone = api_json(&db, "DELETE", &format!("{LIBRARY_FILES}{}?soft_delete=false", files[0]), &json!({}));
    assert_eq!(gone["success"], true);
    assert!(db.file(&request::to_internal_file(&files[0]).unwrap()).is_err());
    assert_eq!(db.latest(&job.conversation).unwrap().unwrap()["parts"].as_array().unwrap().len(), 1, "同一次的另一张还在");
    assert!(std::fs::metadata(&path).unwrap().len() < full - 300_000, "空间要还给磁盘");

    db.trash_library_file(&files[1]).unwrap();
    db.age_trash(29 * 86_400);
    db.expire().unwrap();
    assert_eq!(db.trashed_library(0, 10).unwrap().1, 1, "没满 30 天不删");
    db.age_trash(86_400);
    db.expire().unwrap();
    assert!(db.trashed_files().unwrap().is_empty());
    assert!(db.file(&request::to_internal_file(&files[1]).unwrap()).is_err());
    assert!(db.latest(&job.conversation).unwrap().is_none());
    assert!(matches!(db.claim(&job).unwrap(), Claim::Pending), "删了图也不能重发扣费");
}

#[test]
fn deleting_a_folder_moves_its_images_to_trash_and_emptying_removes_only_those() {
    let mut db = db();
    let kept = finish_one_output(&mut db);
    let inside = finish_one_output(&mut db);
    let nested = finish_one_output(&mut db);
    let folder = db.create_library_directory("外层", None).unwrap();
    let child = db.create_library_directory("里层", Some(&folder)).unwrap();
    db.move_library_file(&inside, Some(&folder)).unwrap();
    db.move_library_file(&nested, Some(&child)).unwrap();
    let path = format!("{LIBRARY_DIRECTORIES}/{folder}");
    assert_eq!(api_json(&db, "DELETE", &path, &json!({}))["success"], true);
    assert_eq!(db.library_directories().unwrap().len(), 1);
    assert_eq!(db.library(0, 10).unwrap().0.iter().map(|item| &item["id"]).collect::<Vec<_>>(), [&json!(kept)]);
    assert_eq!(db.trashed_library(0, 10).unwrap().1, 2);
    db.restore_library_file(&nested).unwrap();
    assert_eq!(db.library_in_directory(LIBRARY_COLLECTION, 0, 10).unwrap().1, 2, "文件夹没了就回到根目录");
    assert!(assets::serve(&db, "DELETE", &path, b"").is_err());
    assert!(db.delete_library_directory(LIBRARY_COLLECTION).is_err());

    assert_eq!(api_json(&db, "DELETE", LIBRARY_TRASH, &json!({})), json!({"deleted_count":1,"failed_count":0}));
    assert_eq!(db.trashed_library(0, 10).unwrap().1, 0);
    assert_eq!(db.library(0, 10).unwrap().1, 2);
}

#[test]
fn delete_routes_accept_only_local_items_from_the_app() {
    let file = request::library_id(&request::file_id()).unwrap();
    let folder = db().create_library_directory("旅行", None).unwrap();
    for (method, path) in [
        ("DELETE", format!("{LIBRARY_FILES}{file}")),
        ("DELETE", format!("{LIBRARY_DIRECTORIES}/{folder}")),
        ("PATCH", format!("{LIBRARY_FILES}{file}")),
        ("PATCH", format!("{LIBRARY_DIRECTORIES}/{folder}")),
        ("DELETE", LIBRARY_TRASH.to_string()),
        ("POST", LIBRARY_TRASH.to_string()),
        ("POST", LIBRARY_DELETE_BATCH.to_string()),
        ("POST", format!("{LIBRARY_FILES}{file}/restore")),
    ] {
        assert!(candidate(method, &path, b"{}") && candidate("OPTIONS", &path, b""), "{method} {path}");
        assert!(response_cors_headers(method, &path).contains(&format!("Methods: {method}")), "{method} {path}");
        let headers = format!("{method} {path} HTTP/1.1\r\nHost: localhost:8000\r\nOrigin: app://-\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: empty\r\nContent-Type: application/json\r\n");
        assert!(allowed_headers_for(method, &path, &headers));
        assert!(!allowed_headers_for(method, &path, &headers.replace("app://-", "https://unrelated.invalid")));
        assert!(allowed_headers_for("OPTIONS", &path, &format!("{headers}Access-Control-Request-Method: {method}\r\n")));
        assert!(!allowed_headers_for("OPTIONS", &path, &format!("{headers}Access-Control-Request-Method: PUT\r\n")));
    }
    for path in [format!("{LIBRARY_DIRECTORIES}/{LIBRARY_COLLECTION}"), format!("{LIBRARY_FILES}libfile_fde1_cloud"), format!("{LIBRARY_FILES}{file}/shares")] {
        assert!(!candidate("DELETE", &path, b"") && !candidate("PATCH", &path, b"{}"), "{path}");
    }
}

#[test]
fn requests_sent_by_the_codex_main_process_are_accepted() {
    // 26.1215 实测：主进程代发，没有 Origin。
    let headers = |site: &str, dest: &str| format!("POST {LIBRARY} HTTP/1.1\r\nHost: localhost:8000\r\ncontent-type: application/json\r\nSec-Fetch-Site: {site}\r\nSec-Fetch-Mode: no-cors\r\nSec-Fetch-Dest: {dest}\r\n");
    let own = headers("none", "empty");
    for (method, path) in [("POST", LIBRARY), ("GET", LIBRARY_NODES), ("DELETE", LIBRARY_TRASH), ("GET", HISTORY), ("POST", CONVERSATION)] {
        assert!(allowed_headers_for(method, path, &own), "{method} {path}");
        for (site, dest) in [("cross-site", "empty"), ("same-site", "empty"), ("none", "document"), ("none", "image")] {
            assert!(!allowed_headers_for(method, path, &headers(site, dest)), "{method} {path} {site} {dest}");
        }
    }
    assert!(!allowed_headers_for("POST", LIBRARY, &format!("{own}Origin: https://unrelated.invalid\r\n")));
    assert!(!allowed_headers_for("POST", LIBRARY, &own.replace("localhost:8000", "unrelated.invalid")));
    assert!(!allowed_headers_for("POST", LIBRARY, "POST / HTTP/1.1\r\nHost: localhost:8000\r\n"));
}

#[test]
fn renamed_images_keep_their_name_everywhere_and_after_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("library.sqlite3");
    let mut db = Store::open(&path).unwrap();
    let file = finish_one_output(&mut db);
    let other = finish_one_output(&mut db);
    let folder = db.create_library_directory("旅行", None).unwrap();
    db.move_library_file(&file, Some(&folder)).unwrap();
    db.add_library_favorite(&file).unwrap();
    let item = format!("{LIBRARY_FILES}{file}");

    let node = api_json(&db, "PATCH", &item, &json!({"file_name":" 海边 2026.png "}));
    assert_eq!((&node["id"], &node["file_name"], &node["kind"]), (&json!(file), &json!("海边 2026.png"), &json!("file")));
    // 界面拿 directory_id 当所在文件夹，少了它改完名图片会被当成在根目录。
    assert_eq!(node["directory_id"], folder);

    for bad in [json!({"file_name":""}), json!({"file_name":"a.jpg"}), json!({"file_name":"没有扩展名"}), json!({"file_name":"a\n.png"}),
        json!({"file_name":format!("{}.png", "长".repeat(252))}), json!({"file_name":1}), json!({"inline_content":"x"})] {
        assert!(assets::serve(&db, "PATCH", &item, bad.to_string().as_bytes()).is_err(), "{bad}");
    }
    drop(db);
    let db = Store::open(&path).unwrap();
    let name = json!("海边 2026.png");
    for page in [api_json(&db, "POST", LIBRARY, &json!({})), api_json(&db, "GET", LIBRARY_FAVORITES, &json!({})), api_json(&db, "GET", &format!("{LIBRARY_NODES}?parent_directory_id={folder}"), &json!({}))] {
        let found = page["items"].as_array().unwrap().iter().map(|entry| entry.get("item").unwrap_or(entry)).find(|entry| entry["id"] == file).unwrap().clone();
        assert_eq!((&found["name"], &found["file_name"]), (&name, &name));
    }
    assert_ne!(db.library_file(&other).unwrap()["file_name"], name, "只改这一张");

    db.trash_library_file(&file).unwrap();
    assert_eq!(db.trashed_library(0, 1).unwrap().0[0]["name"], name);
    assert!(db.rename_library_file(&file, "b.png").is_err(), "回收站里的不能改名");
    db.restore_library_file(&file).unwrap();
    assert_eq!(db.library_file(&file).unwrap()["file_name"], name);
    db.delete_library_file(&file).unwrap();
    let left: u32 = rusqlite::Connection::open(&path).unwrap().query_row("SELECT count(*) FROM library_names", [], |row| row.get(0)).unwrap();
    assert_eq!(left, 0, "彻底删除后名字也不留");
}

#[test]
fn folders_can_be_renamed_and_moved_but_not_into_themselves() {
    let mut db = db();
    let file = finish_one_output(&mut db);
    let outer = db.create_library_directory("外层", None).unwrap();
    let inner = db.create_library_directory("里层", Some(&outer)).unwrap();
    let target = db.create_library_directory("目标", None).unwrap();
    db.move_library_file(&file, Some(&inner)).unwrap();
    let item = |id: &str| format!("{LIBRARY_DIRECTORIES}/{id}");

    let node = api_json(&db, "PATCH", &item(&outer), &json!({"name":" 新名字 "}));
    assert_eq!((&node["name"], &node["kind"], &node["parent_directory_id"]), (&json!("新名字"), &json!("directory"), &json!(LIBRARY_COLLECTION)));
    let node = api_json(&db, "PATCH", &item(&outer), &json!({"parent_directory_id":target}));
    assert_eq!((&node["name"], &node["parent_directory_id"]), (&json!("新名字"), &json!(target)));
    // 子文件夹和图片跟着走。
    let path = db.library_directory_path(&inner).unwrap().iter().map(|node| node["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(path, ["本机资料库", "目标", "新名字", "里层"]);
    assert_eq!(db.library_file(&file).unwrap()["parent_directory_id"], inner);

    for (id, bad) in [(&target, json!({"parent_directory_id":target})), (&target, json!({"parent_directory_id":inner})), (&outer, json!({"parent_directory_id":"libdir_local_missing"})),
        (&outer, json!({"parent_directory_id":false})), (&outer, json!({"name":" "})), (&outer, json!({"name":null})), (&outer, json!({}))] {
        assert!(assets::serve(&db, "PATCH", &item(id), bad.to_string().as_bytes()).is_err(), "{bad}");
    }
    assert!(db.update_library_directory(LIBRARY_COLLECTION, Some("x"), None).is_err());
    for root in [Value::Null, json!(LIBRARY_COLLECTION)] {
        db.update_library_directory(&outer, None, Some(Some(&target))).unwrap();
        assert_eq!(api_json(&db, "PATCH", &item(&outer), &json!({"parent_directory_id":root}))["parent_directory_id"], LIBRARY_COLLECTION);
    }

    // 同一层重名要报 409 和 Codex 认得的那句话；改回自己原来的名字不算重名。
    for change in [db.update_library_directory(&outer, Some("目标"), None), db.create_library_directory("目标", None).map(|_| ())] {
        let assets::Reply(code, _, body) = assets::failure(&change.unwrap_err());
        assert_eq!((code, &parse(&body)["detail"]), (409, &json!("An item with this name already exists in the destination folder")));
    }
    db.update_library_directory(&outer, Some("新名字"), None).unwrap();
    db.create_library_directory("目标", Some(&outer)).unwrap();
}
