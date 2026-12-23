//! Byte-cap recovery shrinks inline images before compaction, keeps the stored transcript and
//! learned window, and fails a single oversized turn without resetting the session.
use base64::{Engine, engine::general_purpose::STANDARD};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mercury_engine::{
    Attachment, CancellationToken, Config, Entry, History, Session, Status, ToolCall, Turn,
    create_conversation,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::tempdir;

const RECORDED_413: &str = "Error code: 413 - {'status': 413, 'message': \"Request in excess of 10MB. That's too big.\"}";
const FIXTURE_REQUEST_LIMIT: usize = 8;
const TURN_TIMEOUT: Duration = Duration::from_secs(20);

async fn finish_turn(turn: impl Future<Output = anyhow::Result<()>>) {
    tokio::time::timeout(TURN_TIMEOUT, turn)
        .await
        .expect("the recovery loop terminates")
        .expect("the turn succeeds");
}

type Seen = Arc<Mutex<Vec<(usize, Value)>>>;

#[derive(Clone)]
struct Fixture {
    cap: usize,
    message: String,
    seen: Seen,
    context_length: Option<u32>,
}

fn noisy_png(width: u32, height: u32, seed: u64) -> Vec<u8> {
    use image::{
        ExtendedColorType, ImageEncoder, Rgb, RgbImage,
        codecs::png::{CompressionType, FilterType, PngEncoder},
    };
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let mut rgb = RgbImage::new(width, height);
    for pixel in rgb.pixels_mut() {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let value = (state >> 24) as u8;
        *pixel = Rgb([value, value.wrapping_add(37), value.wrapping_mul(3)]);
    }
    let mut bytes = Vec::new();
    PngEncoder::new_with_quality(&mut bytes, CompressionType::Uncompressed, FilterType::NoFilter)
        .write_image(rgb.as_raw(), width, height, ExtendedColorType::Rgb8).unwrap();
    bytes
}

fn colliding_png(alpha: u8) -> Vec<u8> {
    use image::{
        ExtendedColorType, ImageEncoder, Rgba, RgbaImage,
        codecs::png::{CompressionType, FilterType, PngEncoder},
    };
    let mut state = 6364136223846793005u64;
    let mut rgba = RgbaImage::new(512, 512);
    for pixel in rgba.pixels_mut() {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let value = (state >> 24) as u8;
        *pixel = Rgba([value, value.wrapping_add(37), value.wrapping_mul(3), 255]);
    }
    for y in 0..512 {
        for x in 0..256 {
            rgba.get_pixel_mut(x, y).0[3] = alpha;
        }
    }
    let mut bytes = Vec::new();
    PngEncoder::new_with_quality(&mut bytes, CompressionType::Uncompressed, FilterType::NoFilter)
        .write_image(rgba.as_raw(), 512, 512, ExtendedColorType::Rgba8).unwrap();
    bytes
}

fn success(body: &str) -> Response {
    let chunk = json!({"choices":[{"index":0,"delta":{"content":body},"finish_reason":"stop"}]});
    ([("content-type","text/event-stream")],
        format!("data: {chunk}\n\ndata: [DONE]\n\n")).into_response()
}

async fn model(State(fixture): State<Fixture>, body: Bytes) -> Response {
    let length = body.len();
    let request: Value = serde_json::from_slice(&body).expect("json request");
    let count = {
        let mut seen = fixture.seen.lock().unwrap();
        seen.push((length, request));
        seen.len()
    };
    if count >= FIXTURE_REQUEST_LIMIT {
        // Stop a mutated retry loop so the test can assert its exact request bound.
        return success("Water reflections look great");
    }
    if length > fixture.cap {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({
            "error": {"status": 413, "message": fixture.message}
        }))).into_response();
    }
    success("Water reflections look great")
}

async fn catalog(State(fixture): State<Fixture>) -> Json<Value> {
    Json(json!({"data":[{"id":"context-fixture","context_length": fixture.context_length.unwrap_or(32768),"architecture":{"input_modalities":["text","image"]}}]}))
}

async fn serve(fixture: Fixture, catalog_lookup: bool) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route("/v1/chat/completions", post(model));
    let app = if catalog_lookup { app.route("/v1/models", get(catalog)) } else { app };
    let app = app.layer(axum::extract::DefaultBodyLimit::disable()).with_state(fixture);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    (format!("http://{address}/v1"), tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); }))
}

fn assistant_images(body: &Value) -> Vec<&str> {
    body["messages"].as_array().unwrap().iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "image_url")
        .filter_map(|part| part["image_url"]["url"].as_str())
        .collect()
}

fn config(base_url: String, model: &str) -> Config {
    Config { base_url, model: model.into(), api_key: String::new(), ..Default::default() }
}

fn store_bytes(dir: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(dir.join("attachments")) {
        for entry in entries.flatten() {
            files.insert(entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path()).unwrap());
        }
    }
    files
}

fn seeded_history(prompt: &str) -> History {
    let call = ToolCall { id: "tool-1".into(), name: "files__read".into(), arguments: "{\"path\":\"notes.txt\"}".into() };
    let mut history = History::default();
    history.turns.push(Turn {
        attachments: vec![], prompt: prompt.into(), context: String::new(),
        model: "context-fixture".into(), status: Status::Complete, message_times: vec![],
        entries: vec![
            Entry::Assistant { text: String::new(), calls: vec![call.clone()], continuation: None },
            Entry::Tool { id: call.id.clone(), name: call.name.clone(), approved: true, result: "{\"ok\":true}".into(), content: None },
            Entry::Assistant { text: "Read the notes.".into(), calls: vec![], continuation: None },
        ],
    });
    history
}

fn normalized(body: &Value) -> Vec<Value> {
    body["messages"].as_array().unwrap().iter().map(|message| {
        let mut copy = message.clone();
        if let Some(parts) = copy["content"].as_array_mut() {
            for part in parts.iter_mut() {
                if part["type"] == "image_url" {
                    part["image_url"]["url"] = json!("IMAGE");
                }
            }
        }
        copy
    }).collect()
}

#[tokio::test]
async fn a_recorded_413_shrinks_two_large_pngs_without_touching_history_or_window() {
    let seen = Seen::default();
    let fixture = Fixture {
        cap: 10 * 1024 * 1024, message: RECORDED_413.into(), seen: seen.clone(), context_length: Some(32_768),
    };
    let (base_url, server) = serve(fixture, true).await;
    let config = config(base_url, "context-fixture");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let seeded = seeded_history(&"prior context ".repeat(2_000));
    create_conversation(&dir, &seeded).unwrap();
    let first = noisy_png(1150, 1150, 1);
    let second = noisy_png(1150, 1150, 2);
    assert!(first.len() < 4 * 1024 * 1024 && first.len() + second.len() < 8 * 1024 * 1024);
    let first_attachment = Attachment::capture_bytes(&dir, "first.png".into(), &first).unwrap();
    let second_attachment = Attachment::capture_bytes(&dir, "second.png".into(), &second).unwrap();
    let stored_before = store_bytes(&dir);
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    finish_turn(session.turn_with_attachments(
        config.clone(), "look at the details on the water in these".into(),
        vec![first_attachment.clone(), second_attachment.clone()], tx, CancellationToken::new(),
    )).await;
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 2, "one rejected request, one shrunken retry");
    assert!(requests[0].0 > 10 * 1024 * 1024);
    assert!(requests[1].0 < 10 * 1024 * 1024);
    let before = &requests[0].1;
    let after = &requests[1].1;
    let before_images = assistant_images(before);
    let after_images = assistant_images(after);
    assert_eq!(before_images.len(), 2);
    assert_eq!(after_images.len(), 2);
    assert!(before_images.iter().all(|url| url.starts_with("data:image/png;base64,")));
    assert!(after_images.iter().all(|url| url.starts_with("data:image/jpeg;base64,")));
    assert!(after_images.iter().all(|url| url.len() < 5_000_000));
    assert_eq!(normalized(before), normalized(after), "message order and tool associations survive");
    let roles: Vec<&str> = after["messages"].as_array().unwrap().iter()
        .map(|message| message["role"].as_str().unwrap()).collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "tool", "assistant", "user"]);
    let call = &after["messages"][2]["tool_calls"][0];
    assert_eq!(call["id"], "tool-1");
    assert_eq!(call["function"]["name"], "files__read");
    assert_eq!(call["function"]["arguments"], "{\"path\":\"notes.txt\"}");
    assert_eq!(after["messages"][3]["tool_call_id"], "tool-1");
    let current_parts = after["messages"][5]["content"].as_array().unwrap();
    assert_eq!(current_parts.len(), 3);
    assert_eq!(current_parts[0], json!({"type":"text","text":"look at the details on the water in these"}));

    let history = session.history();
    assert_eq!(history.turns.len(), 2, "no summary replaced the earlier turn");
    assert_eq!(history.turns[0].prompt, seeded.turns[0].prompt);
    assert_eq!(history.turns[0].entries.len(), 3);
    assert_eq!(history.turns[0].status, Status::Complete);
    assert_eq!(history.turns[1].prompt, "look at the details on the water in these");
    assert_eq!(history.turns[1].attachments, vec![first_attachment, second_attachment]);
    assert_eq!(store_bytes(&dir), stored_before, "stored attachment bytes are unchanged");
    assert_eq!(mercury_engine::endpoint_window(&config), 32_768);
    server.abort();
}

#[tokio::test]
async fn a_byte_cap_that_persists_is_bounded_and_keeps_the_failed_draft() {
    let seen = Seen::default();
    let fixture = Fixture { cap: 0, message: RECORDED_413.into(), seen: seen.clone(), context_length: Some(32_768) };
    let (base_url, server) = serve(fixture, true).await;
    let config = config(base_url, "context-fixture");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let mut seeded = History::default();
    seeded.turns.push(Turn {
        attachments: vec![], prompt: "old question".into(), context: String::new(),
        model: "context-fixture".into(), status: Status::Complete, message_times: vec![],
        entries: vec![Entry::Assistant { text: "old answer".into(), calls: vec![], continuation: None }],
    });
    create_conversation(&dir, &seeded).unwrap();
    let first = Attachment::capture_bytes(&dir, "first.png".into(), &noisy_png(800, 600, 41)).unwrap();
    let second = Attachment::capture_bytes(&dir, "second.png".into(), &noisy_png(800, 600, 43)).unwrap();
    let stored_before = store_bytes(&dir);
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let prompt = "compare these two screenshots";
    finish_turn(session.turn_with_attachments(
        config.clone(), prompt.into(), vec![first.clone(), second.clone()], tx, CancellationToken::new(),
    )).await;
    let failed = session.history().turns.last().unwrap();
    let Status::Failed(reason) = &failed.status else { panic!("expected a failed turn, got {:?}", failed.status) };
    assert!(reason.contains("too large for the provider"), "{reason}");
    assert!(reason.contains("HTTP 413, limit 10 MB"), "{reason}");
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 3,
        "two bounded image shrink retries and then one no-op compaction retry, got {} (limit {FIXTURE_REQUEST_LIMIT})", requests.len());
    assert!(requests.len() <= FIXTURE_REQUEST_LIMIT, "the recovery loop stays under its request bound");
    assert!(requests[1].0 < requests[0].0, "the shrunken retry is smaller");
    let after_images = assistant_images(&requests[1].1);
    assert_eq!(after_images.len(), 2);
    assert!(after_images.iter().all(|url| url.starts_with("data:image/jpeg;base64,")));
    assert_eq!(normalized(&requests[0].1), normalized(&requests[1].1));

    let history = session.history();
    assert_eq!(history.turns.len(), 2, "the session still has its earlier turn and the failed draft");
    assert_eq!(history.turns[0].prompt, "old question");
    assert_eq!(history.turns[0].entries.len(), 1);
    assert_eq!(history.turns[0].status, Status::Complete);
    assert_eq!(history.turns[1].prompt, prompt, "the draft text is preserved");
    assert!(matches!(history.turns[1].status, Status::Failed(_)));
    assert_eq!(store_bytes(&dir), stored_before);
    server.abort();
}

#[tokio::test]
async fn a_single_huge_text_turn_over_the_declared_cap_fails_fast_without_compacting() {
    let seen = Seen::default();
    let fixture = Fixture {
        cap: 1024 * 1024, message: "Request in excess of 1MB. That's too big.".into(),
        seen: seen.clone(), context_length: None,
    };
    let (base_url, server) = serve(fixture, false).await;
    let config = config(base_url, "gemini-body-cap");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let mut seeded = History::default();
    seeded.turns.push(Turn {
        attachments: vec![], prompt: "old question".into(), context: String::new(),
        model: "gemini-body-cap".into(), status: Status::Complete, message_times: vec![],
        entries: vec![Entry::Assistant { text: "old answer".into(), calls: vec![], continuation: None }],
    });
    create_conversation(&dir, &seeded).unwrap();
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let huge = "P".repeat(1_500_000);
    finish_turn(session.turn(config.clone(), huge.clone(), tx, CancellationToken::new())).await;
    let failed = session.history().turns.last().unwrap();
    let Status::Failed(reason) = &failed.status else { panic!("expected a failed turn, got {:?}", failed.status) };
    assert!(reason.contains("message alone exceeds the provider's request size limit"), "{reason}");
    assert!(reason.contains("HTTP 413, limit 1 MB"), "{reason}");
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 1, "no compaction retry for a single oversized message");
    let history = session.history();
    assert_eq!(history.turns.len(), 2, "earlier history is not summarized or reset");
    assert_eq!(history.turns[0].prompt, "old question");
    assert_eq!(history.turns[0].status, Status::Complete);
    assert_eq!(history.turns[1].prompt, huge, "the draft survives");
    assert!(matches!(history.turns[1].status, Status::Failed(_)));
    assert_eq!(mercury_engine::endpoint_window(&config), 1_000_000);
    server.abort();
}

async fn token_overflow(State(seen): State<Seen>, body: Bytes) -> Response {
    let length = body.len();
    let request: Value = serde_json::from_slice(&body).expect("json request");
    let first = seen.lock().unwrap().is_empty();
    seen.lock().unwrap().push((length, request));
    if first {
        let failure = json!({"error":{"code":"context_length_exceeded",
            "message":"This model's maximum context length is 8192 tokens"}});
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(failure)).into_response();
    }
    success("ok")
}

#[tokio::test]
async fn an_ordinary_token_limit_still_compacts_and_lowers_the_learned_window() {
    let seen = Seen::default();
    let app = Router::new()
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"context-fixture","context_length":32768}]})) }))
        .route("/v1/chat/completions", post(token_overflow))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = config(format!("http://{address}/v1"), "context-fixture");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    finish_turn(session.turn(config.clone(), "Continue".into(), tx, CancellationToken::new())).await;
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 2, "one compaction retry");
    let window = mercury_engine::endpoint_window(&config);
    assert!(window < 32_768, "a token overflow still lowers the learned window, got {window}");
    server.abort();
}

async fn committed_byte_cap(State(seen): State<Seen>, body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).expect("json request");
    seen.lock().unwrap().push((body.len(), request));
    let call = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"files__read","arguments":"{}"}}]},"finish_reason":null}]});
    let error = json!({"error":{"status":413,"message":"Request too large: 10 MB"}});
    (
        [("content-type", "text/event-stream")],
        format!("data: {call}\n\nevent: error\ndata: {error}\n\n"),
    ).into_response()
}

#[tokio::test]
async fn a_tool_call_delta_before_a_413_is_committed_and_is_not_replayed() {
    let seen = Seen::default();
    let app = Router::new()
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"context-fixture","context_length":32768}]})) }))
        .route("/v1/chat/completions", post(committed_byte_cap))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = config(format!("http://{address}/v1"), "context-fixture");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    finish_turn(session.turn(config, "read the notes".into(), tx, CancellationToken::new())).await;
    let failed = session.history().turns.last().unwrap();
    assert!(matches!(failed.status, Status::Failed(_)), "expected a failed turn, got {:?}", failed.status);
    assert_eq!(failed.prompt, "read the notes");
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 1, "a committed byte-cap failure is not replayed");
    server.abort();
}

#[tokio::test]
async fn a_localized_413_with_fullwidth_digits_shrinks_without_panicking() {
    let seen = Seen::default();
    let fixture = Fixture {
        cap: 2 * 1024 * 1024,
        message: "请求过大：１０ MB".into(),
        seen: seen.clone(),
        context_length: Some(32_768),
    };
    let (base_url, server) = serve(fixture, true).await;
    let config = config(base_url, "context-fixture");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let first = Attachment::capture_bytes(&dir, "first.png".into(), &noisy_png(800, 600, 81)).unwrap();
    let second = Attachment::capture_bytes(&dir, "second.png".into(), &noisy_png(800, 600, 83)).unwrap();
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    finish_turn(session.turn_with_attachments(
        config, "看看这两张图片".into(), vec![first, second], tx, CancellationToken::new(),
    )).await;
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 2, "one rejected request, one shrunken retry");
    assert!(requests[0].0 > 2 * 1024 * 1024, "the original request was over the cap: {}", requests[0].0);
    assert!(requests[1].0 < 2 * 1024 * 1024, "the shrunken request fits the cap: {}", requests[1].0);
    let images = assistant_images(&requests[1].1);
    assert_eq!(images.len(), 2);
    assert!(images.iter().all(|url| url.starts_with("data:image/jpeg;base64,")));
    server.abort();
}

type RouteSeen = Arc<Mutex<Vec<(String, Value)>>>;

#[derive(Clone)]
struct FallbackRouteFixture {
    seen: RouteSeen,
}

fn has_summary(body: &Value) -> bool {
    body["messages"].as_array().is_some_and(|messages| messages.iter().any(|message| {
        message["content"].as_str().is_some_and(|text| text.contains("Summary of the earlier part of this conversation"))
    }))
}

fn too_large() -> Response {
    (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({
        "error": {"status": 413, "message": "Request in excess of 2MB. That's too big."}
    }))).into_response()
}

async fn fallback_route(State(fixture): State<FallbackRouteFixture>, body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).expect("json request");
    let model = request["model"].as_str().unwrap_or_default().to_owned();
    fixture.seen.lock().unwrap().push((model.clone(), request.clone()));
    if model == "gemini-body-cap" {
        if has_summary(&request) {
            return (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response();
        }
        return too_large();
    }
    if assistant_images(&request).iter().any(|url| url.starts_with("data:image/png;base64,")) {
        return too_large();
    }
    success("Water reflections look great")
}

#[tokio::test]
async fn a_fallback_after_a_byte_cap_keeps_compaction_restores_originals_and_resets_shrink_attempts() {
    let seen: RouteSeen = Arc::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(fallback_route))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(FallbackRouteFixture { seen: seen.clone() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let profile = tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(profile.path(), json!({
        "fallback_providers": [{"provider": "chat", "model": "GEMINI-BODY-CAP"}],
    }).as_object().unwrap()).unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let big_prompt = "H".repeat(2_196_000);
    let seeded = seeded_history(&big_prompt);
    create_conversation(&dir, &seeded).unwrap();
    let config = config(format!("http://{address}/v1"), "gemini-body-cap");
    let first_bytes = colliding_png(64);
    let second_bytes = colliding_png(192);
    assert_ne!(first_bytes, second_bytes, "the originals differ in alpha");
    let first_url = format!("data:image/png;base64,{}", STANDARD.encode(&first_bytes));
    let second_url = format!("data:image/png;base64,{}", STANDARD.encode(&second_bytes));
    let first = Attachment::capture_bytes(&dir, "first.png".into(), &first_bytes).unwrap();
    let second = Attachment::capture_bytes(&dir, "second.png".into(), &second_bytes).unwrap();
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    finish_turn(session.turn_with_attachments(
        config, "inspect these screenshots".into(), vec![first, second], tx, CancellationToken::new(),
    )).await;
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    let primary: Vec<&Value> = requests.iter()
        .filter(|(model, request)| model == "gemini-body-cap" && assistant_images(request).len() == 2)
        .map(|(_, request)| request)
        .collect();
    let secondary: Vec<&Value> = requests.iter()
        .filter(|(model, request)| model == "GEMINI-BODY-CAP" && assistant_images(request).len() == 2)
        .map(|(_, request)| request)
        .collect();
    assert!(primary.len() >= 2, "primary tried shrinking images before compaction: {}", primary.len());
    let originals = vec![first_url.as_str(), second_url.as_str()];
    assert_eq!(assistant_images(primary[0]), originals, "primary's first request starts from the originals");
    let shrunk = primary.iter()
        .map(|request| assistant_images(request))
        .find(|images| images.iter().all(|url| url.starts_with("data:image/jpeg;base64,")))
        .expect("primary shrunk the images before its cap was exhausted");
    assert_eq!(shrunk.len(), 2);
    assert_eq!(shrunk[0], shrunk[1], "distinct alpha-only originals produce the same JPEG");
    assert_eq!(secondary.len(), 2, "the fallback route gets its own shrink retry, got {}", secondary.len());
    assert!(has_summary(secondary[0]), "compaction done for primary is kept for the fallback");
    assert_eq!(assistant_images(secondary[0]), originals, "the fallback's first request carries the original images");
    let restored_bytes: Vec<Vec<u8>> = assistant_images(secondary[0]).iter()
        .map(|url| STANDARD.decode(url.split_once(',').expect("data URL").1).expect("base64 image"))
        .collect();
    assert_eq!(restored_bytes, vec![first_bytes, second_bytes],
        "each fallback position keeps its exact original bytes");
    assert!(has_summary(secondary[1]));
    assert!(assistant_images(secondary[1]).iter().all(|url| url.starts_with("data:image/jpeg;base64,")),
        "the fallback's own 413 retry shrinks its images");
    assert_eq!(session.history().turns.len(), 2);
    server.abort();
}

#[tokio::test]
async fn a_later_turn_reuses_cached_shrinks_so_the_original_pngs_stay_out_of_the_request() {
    let seen = Seen::default();
    let fixture = Fixture {
        cap: 1024 * 1024, message: "Request in excess of 1MB. That's too big.".into(),
        seen: seen.clone(), context_length: Some(32_768),
    };
    let (base_url, server) = serve(fixture, true).await;
    let config = config(base_url, "context-fixture");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let attachments: Vec<Attachment> = (0..4).map(|index| {
        Attachment::capture_bytes(&dir, format!("shot{index}.png"), &noisy_png(400, 300, 60 + index)).unwrap()
    }).collect();
    finish_turn(session.turn_with_attachments(
        config.clone(), "first look".into(), attachments.clone(), tx.clone(), CancellationToken::new(),
    )).await;
    assert_eq!(session.history().turns[0].status, Status::Complete);
    let after_first = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(after_first.len(), 2);
    let first_images: Vec<String> = assistant_images(&after_first[1].1).into_iter().map(str::to_owned).collect();
    assert_eq!(first_images.len(), 4);
    assert!(first_images.iter().all(|url| url.starts_with("data:image/jpeg;base64,")));
    finish_turn(session.turn(config.clone(), "what changed?".into(), tx, CancellationToken::new())).await;
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    let all = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(all.len(), 1, "the follow-up reused the cached shrunk images with no new 413");
    assert!(all[0].0 < 1024 * 1024, "the follow-up body stayed under the cap, got {}", all[0].0);
    let second_images: Vec<String> = assistant_images(&all[0].1).into_iter().map(str::to_owned).collect();
    assert_eq!(second_images, first_images, "the same shrunk bytes are resent");
    assert_eq!(session.history().turns.len(), 2);
    server.abort();
}

#[tokio::test]
async fn a_hybrid_turn_shrinks_images_then_compacts_history_and_succeeds() {
    let cap = 2 * 1024 * 1024;
    let seen = Seen::default();
    let fixture = Fixture {
        cap, message: "Request in excess of 2MB. That's too big.".into(),
        seen: seen.clone(), context_length: None,
    };
    let (base_url, server) = serve(fixture, false).await;
    let config = config(base_url, "gemini-body-cap");
    let profile = tempdir().unwrap();
    let dir = profile.path().join("chat");
    std::fs::create_dir_all(&dir).unwrap();
    let big_prompt = "H".repeat(2_196_000);
    let seeded = seeded_history(&big_prompt);
    create_conversation(&dir, &seeded).unwrap();
    let shot = Attachment::capture_bytes(&dir, "screen.png".into(), &noisy_png(800, 600, 71)).unwrap();
    let stored_before = store_bytes(&dir);
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    finish_turn(session.turn_with_attachments(
        config.clone(), "inspect this screenshot".into(), vec![shot.clone()], tx, CancellationToken::new(),
    )).await;
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    let dropped: Vec<usize> = requests.iter().filter(|(length, _)| *length > cap).map(|(length, _)| *length).collect();
    assert_eq!(dropped.len(), 2, "the original and the image-shrunk request were both over the cap: {dropped:?}");
    assert!(dropped[1] < dropped[0], "the image shrink reduced the first request");
    let second = &requests[1].1;
    let second_images = assistant_images(second);
    assert_eq!(second_images.len(), 1);
    assert!(second_images[0].starts_with("data:image/jpeg;base64,"));
    let last = requests.last().unwrap();
    assert!(last.0 < cap, "the compacted request fits the cap, got {}", last.0);
    let final_images = assistant_images(&last.1);
    assert_eq!(final_images.len(), 1);
    assert!(final_images[0].starts_with("data:image/jpeg;base64,"), "the cached shrunk image is reused");
    let summary_rows: Vec<&Value> = last.1["messages"].as_array().unwrap().iter()
        .filter(|message| message["content"].as_str().is_some_and(|text| text.contains("Summary of the earlier part of this conversation")))
        .collect();
    assert_eq!(summary_rows.len(), 1, "compaction replaced the oversized older turn with a summary");
    let history = session.history();
    assert_eq!(history.turns.len(), 2, "the transcript still keeps the original turn");
    assert_eq!(history.turns[0].prompt, big_prompt);
    assert_eq!(history.turns[1].attachments, vec![shot]);
    assert_eq!(store_bytes(&dir), stored_before);
    server.abort();
}
