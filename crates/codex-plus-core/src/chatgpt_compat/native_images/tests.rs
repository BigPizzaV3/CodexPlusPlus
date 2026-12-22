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
