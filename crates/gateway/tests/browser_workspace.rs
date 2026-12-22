//! Exercise the shipped workspace profile choice, attachments, approvals and sign-out in a browser.
mod browser;

use axum::{
    Json, Router,
    extract::{OriginalUri, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Store {
    profile_queries: Vec<String>,
    uploads: usize,
    attached: Vec<Value>,
    submissions: Vec<Value>,
    approvals: Vec<Value>,
    clarifications: Vec<Value>,
    tickets: usize,
    completed: bool,
    completed_two: bool,
}

type Fixture = Arc<Mutex<Store>>;

fn terminal(admission: &str) -> Value {
    let text = if admission == "turn-2" {
        "denied turn finished"
    } else {
        "uploaded and approved"
    };
    json!({"status":"terminal","outcome":"complete","ref":{"session_id":"chat"},
        "admission_id":admission,"result":{"text":text}})
}

fn query_profile(uri: &OriginalUri) -> String {
    uri.0.query()
        .unwrap_or_default()
        .split('&')
        .find_map(|pair| pair.strip_prefix("profile="))
        .unwrap_or("")
        .to_owned()
}

async fn profiles() -> Json<Value> {
    Json(json!({"profiles":[
        {"name":"alpha","is_default":true,"model":"model-alpha","provider":"provider-alpha","display_name":"Alpha"},
        {"name":"beta","is_default":false,"model":"model-beta","provider":"provider-beta","display_name":"Beta"}
    ]}))
}

async fn ticket(State(state): State<Fixture>) -> Json<Value> {
    let mut store = state.lock().unwrap();
    store.tickets += 1;
    Json(json!({"ticket":format!("fixture-{}", store.tickets)}))
}

async fn upload(
    State(state): State<Fixture>,
    uri: OriginalUri,
    headers: HeaderMap,
    body: String,
) -> Json<Value> {
    assert_eq!(query_profile(&uri), "alpha");
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data")
    );
    assert!(body.contains("name=\"file\""));
    assert!(body.contains("filename=\"notes.txt\""));
    assert!(body.contains("fixture attachment"));
    state.lock().unwrap().uploads += 1;
    Json(json!({"ok":true,"size":18,"path":"C:/fixture/uploads/web-1-notes.txt",
        "staged_upload":{"install_id":"fixture-install","profile_home":"C:/fixture/home",
            "path":"C:/fixture/uploads/web-1-notes.txt"}}))
}

async fn ws_upgrade(ws: axum::extract::ws::WebSocketUpgrade, State(state): State<Fixture>) -> Response {
    ws.protocols(["hermes-gateway-v1"])
        .on_upgrade(move |socket| ws_session(socket, state))
}

async fn ws_session(mut socket: axum::extract::ws::WebSocket, state: Fixture) {
    use axum::extract::ws::Message;
    let ready = json!({"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready"}});
    socket.send(Message::Text(ready.to_string().into())).await.unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else { return };
    let resume: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(resume["method"], "session.resume");
    assert_eq!(resume["params"]["session_id"], "chat");
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":resume["id"],"result":{"session_id":"chat"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else { return };
    let attach: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(attach["method"], "file.attach");
    assert_eq!(attach["params"]["session_id"], "chat");
    assert_eq!(attach["params"]["name"], "notes.txt");
    assert_eq!(
        attach["params"]["staged_upload"],
        json!({"install_id":"fixture-install","profile_home":"C:/fixture/home",
            "path":"C:/fixture/uploads/web-1-notes.txt"})
    );
    state.lock().unwrap().attached.push(attach["params"].clone());
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":attach["id"],"result":{
                "attached":true,"uploaded":true,"name":"notes.txt",
                "path":"C:/fixture/session/attachments/notes.txt",
                "ref_text":"@file:C:/fixture/session/attachments/notes.txt"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    while let Some(Ok(_)) = socket.recv().await {}
}

async fn sessions(State(state): State<Fixture>, uri: OriginalUri) -> Json<Value> {
    let profile = query_profile(&uri);
    state.lock().unwrap().profile_queries.push(profile.clone());
    let rows = if profile == "beta" {
        json!([{"id":"beta-chat","title":"Beta chat"}])
    } else {
        json!([{"id":"chat","title":"Fixture"}])
    };
    let total = rows.as_array().map_or(0, Vec::len);
    Json(json!({"sessions":rows,"total":total}))
}

async fn history(State(state): State<Fixture>, Path(id): Path<String>) -> Json<Value> {
    let store = state.lock().unwrap();
    let messages = if id == "beta-chat" {
        json!([{"role":"assistant","content":"beta answer"}])
    } else if store.completed_two {
        json!([{"role":"assistant","content":"uploaded and approved"},
            {"role":"assistant","content":"denied turn finished"}])
    } else if store.completed {
        json!([{"role":"assistant","content":"uploaded and approved"}])
    } else {
        json!([])
    };
    Json(json!({"session_id":id,"messages":messages,"pagination":{"has_more":false}}))
}

async fn create(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    assert!(headers.contains_key("idempotency-key"));
    assert_eq!(body, json!({"title":"New conversation"}));
    Json(json!({"id":"chat","title":"Fixture"}))
}

async fn submit(State(state): State<Fixture>, Json(body): Json<Value>) -> Json<Value> {
    let admission = if body["text"] == "second turn" { "turn-2" } else { "turn-1" };
    state.lock().unwrap().submissions.push(body);
    Json(json!({"ref":{"session_id":"chat"},"admission_id":admission,"status":"started","outcome":""}))
}

async fn run_snapshot(State(state): State<Fixture>, Path(admission): Path<String>) -> Json<Value> {
    let store = state.lock().unwrap();
    let done = match admission.as_str() {
        "turn-1" => store.completed,
        "turn-2" => store.completed_two,
        _ => false,
    };
    if done {
        Json(json!({"receipt":terminal(&admission)}))
    } else {
        Json(json!({"receipt":{"status":"started","ref":{"session_id":"chat"},"admission_id":admission}}))
    }
}

async fn events(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let query = uri.query().unwrap_or_default().to_owned();
    let body = if query.contains("cursor=clarify-1") {
        for _ in 0..750 {
            if !state.lock().unwrap().clarifications.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let mut store = state.lock().unwrap();
            assert_eq!(store.clarifications.len(), 1);
            store.completed = true;
        }
        format!(
            "id: settle-ask\nevent: clarify.settled\ndata: {}\n\n\
             id: reply\nevent: message.delta\ndata: {}\n\n\
             id: done\nevent: run.completed\ndata: {}\n\n",
            json!({"type":"clarify.settled","payload":{"request_id":"ask-1","prompt_id":"ask-1","status":"resolved"}}),
            json!({"type":"message.delta","delta":"uploaded and approved"}),
            json!({"type":"run.completed","status":"completed","receipt":terminal("turn-1")})
        )
    } else if query.contains("cursor=approval-1") {
        for _ in 0..750 {
            if !state.lock().unwrap().approvals.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let store = state.lock().unwrap();
            assert_eq!(store.approvals[0], json!({"choice":"once","execution_generation":7}));
        }
        format!(
            "id: settle-approval\nevent: approval.settled\ndata: {}\n\n\
             id: clarify-1\nevent: clarify.request\ndata: {}\n\n",
            json!({"type":"approval.settled","payload":{"request_id":"prompt-1","prompt_id":"prompt-1","status":"resolved"}}),
            json!({"type":"clarify.request","request_id":"ask-1","payload":{"kind":"clarification",
                "request_id":"ask-1","execution_generation":7,"question":"Which colour?","choices":[]}})
        )
    } else {
        format!(
            "id: approval-1\nevent: approval.request\ndata: {}\n\n",
            json!({"type":"approval.request","request_id":"prompt-1","payload":{"kind":"approval",
                "prompt_id":"prompt-1","request_id":"prompt-1","execution_generation":7,
                "tool_name":"terminal","command":"echo fixture",
                "description":"Approve this Rust tool call once?","choices":["once","deny"]}})
        )
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

async fn events_two(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let query = uri.query().unwrap_or_default().to_owned();
    if query.contains("cursor=snapshot-1") {
        for _ in 0..750 {
            if state.lock().unwrap().approvals.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let mut store = state.lock().unwrap();
            assert_eq!(store.approvals[1], json!({"choice":"deny","execution_generation":8}));
            store.completed_two = true;
        }
        let body = format!(
            "id: done-two\nevent: run.completed\ndata: {}\n\n",
            json!({"type":"run.completed","status":"completed","receipt":terminal("turn-2")})
        );
        return ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response();
    }
    let snapshot = json!({"type":"run.snapshot","messages":[{"role":"user","text":"second turn"}],
        "pending_controls":[{"kind":"approval","prompt_id":"prompt-2","request_id":"prompt-2",
            "execution_generation":8,"tool_name":"terminal","command":"echo snapshot",
            "description":"Approve this Rust tool call once?","choices":["once","deny"]}]});
    let body = format!("id: snapshot-1\nevent: run.snapshot\ndata: {snapshot}\n\n");
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn approval(State(state): State<Fixture>, Json(body): Json<Value>) -> Json<Value> {
    state.lock().unwrap().approvals.push(body);
    Json(json!({"status":"resolved"}))
}

async fn clarification(State(state): State<Fixture>, Json(body): Json<Value>) -> Json<Value> {
    state.lock().unwrap().clarifications.push(body);
    Json(json!({"status":"resolved"}))
}

fn routes(state: Fixture) -> Router {
    Router::new()
        .route("/api/profiles", get(profiles))
        .route("/api/auth/me", get(|| async { Json(json!({"user_id":"owner"})) }))
        .route("/api/auth/ws-ticket", post(ticket))
        .route("/api/chat/file-upload", post(upload))
        .route("/api/ws", get(ws_upgrade))
        .route("/api/sessions", get(sessions).post(create))
        .route("/api/sessions/{id}/messages", get(history))
        .route("/api/sessions/chat/runs", post(submit))
        .route("/api/sessions/chat/runs/{admission}", get(run_snapshot))
        .route("/api/sessions/chat/runs/turn-1/events", get(events))
        .route("/api/sessions/chat/runs/turn-2/events", get(events_two))
        .route(
            "/api/sessions/chat/runs/turn-1/approvals/prompt-1",
            post(approval),
        )
        .route(
            "/api/sessions/chat/runs/turn-2/approvals/prompt-2",
            post(approval),
        )
        .route(
            "/api/sessions/chat/runs/turn-1/clarifications/ask-1",
            post(clarification),
        )
        .with_state(state)
}

const CHECKS: &str = r#"
  const names = () => [...el('profile').options].map(option => option.value).join(',');
  const buttons = () => [...el('controls').querySelectorAll('button')];
  await wait('profiles', () => !el('profile-settings').hidden && names() === 'alpha,beta');
  if (el('profile').value !== 'alpha' || !el('profile-summary').textContent.includes('model-alpha')) throw Error('default profile');
  await wait('alpha chats', () => known.has('chat') && !el('new').hidden);
  el('profile').value = 'beta';
  el('profile').dispatchEvent(new Event('change'));
  await wait('beta chats', () => known.has('beta-chat') && !known.has('chat'));
  el('profile').value = 'alpha';
  el('profile').dispatchEvent(new Event('change'));
  await wait('alpha again', () => known.has('chat'));
  el('new').click();
  await wait('created', () => selected?.id === 'chat');
  const transfer = new DataTransfer();
  transfer.items.add(new File(['fixture attachment'], 'notes.txt', {type:'text/plain'}));
  el('file').files = transfer.files;
  el('file').dispatchEvent(new Event('change'));
  if (!el('pending').textContent.includes('notes.txt')) throw Error('attachment not listed');
  el('prompt').value = 'upload it';
  el('prompt').dispatchEvent(new Event('input'));
  el('send').click();
  await wait('approval', () => el('controls').textContent.includes('terminal') && el('controls').textContent.includes('echo fixture'));
  buttons().find(button => button.textContent === 'Approve once').click();
  await wait('clarification', () => el('controls').textContent.includes('Which colour?'));
  const answer = el('controls').querySelector('textarea');
  answer.value = 'blue';
  answer.dispatchEvent(new Event('input'));
  buttons().find(button => button.textContent === 'Answer').click();
  await wait('terminal', () => el('receipt').textContent.includes('turn-1') && el('messages').textContent.includes('uploaded and approved'));
  if (el('controls').textContent) throw Error('controls left after settlement');
  if (el('messages').textContent.includes('beta')) throw Error('beta chat leaked');
  el('prompt').value = 'second turn';
  el('prompt').dispatchEvent(new Event('input'));
  el('send').click();
  await wait('snapshot approval', () => el('controls').textContent.includes('echo snapshot'));
  buttons().find(button => button.textContent === 'Deny').click();
  await wait('second terminal', () => el('receipt').textContent.includes('turn-2') && el('messages').textContent.includes('denied turn finished'));
  if (el('controls').textContent) throw Error('snapshot approval left after denial');
  el('logout').addEventListener('submit', event => event.preventDefault());
  el('logout').dispatchEvent(new Event('submit', {bubbles:true, cancelable:true}));
  if (el('messages').textContent || el('live').textContent || el('profile-summary').textContent || known.size) throw Error('private content after sign out');
"#;

async fn exercise(prefix: &str) {
    let state = Fixture::default();
    browser::run(prefix, routes(state.clone()), CHECKS).await;
    let store = state.lock().unwrap();
    assert_eq!(store.tickets, 1);
    assert_eq!(store.uploads, 1);
    assert_eq!(store.attached.len(), 1);
    assert_eq!(store.submissions.len(), 2);
    assert_eq!(
        store.submissions[0]["attachments"],
        json!([{"path":"C:/fixture/session/attachments/notes.txt"}])
    );
    assert_eq!(store.submissions[0]["text"], "upload it");
    assert!(
        store
            .submissions[0]["submission_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(store.submissions[1]["text"], "second turn");
    assert!(store.submissions[1].get("attachments").is_none());
    assert_eq!(
        store.approvals,
        vec![
            json!({"choice":"once","execution_generation":7}),
            json!({"choice":"deny","execution_generation":8})
        ]
    );
    assert_eq!(
        store.clarifications,
        vec![json!({"answer":"blue","execution_generation":7})]
    );
    assert!(store.profile_queries.iter().any(|profile| profile == "beta"));
    assert!(store.profile_queries.iter().any(|profile| profile == "alpha"));
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_chooses_a_profile_uploads_attaches_approves_and_signs_out() {
    exercise("").await;
    exercise("/mercury").await;
}

async fn member_routes() -> Router {
    Router::new()
        .route(
            "/api/profiles",
            get(|| async { StatusCode::FORBIDDEN }),
        )
        .route(
            "/api/auth/me",
            get(|| async { Json(json!({"user_id":"reader","member_id":"member"})) }),
        )
        .route(
            "/api/sessions",
            get(|| async {
                Json(json!({"sessions":[{"id":"allowed","title":"Allowed"}],"total":1}))
            }),
        )
        .route(
            "/api/sessions/allowed/messages",
            get(|| async {
                Json(json!({"session_id":"allowed",
                    "messages":[{"role":"assistant","content":"allowed message"}],
                    "pagination":{"has_more":false}}))
            }),
        )
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_member_sees_only_granted_chats_and_no_composers_or_approvals() {
    browser::run(
        "",
        member_routes().await,
        r#"
      await wait('member chats', () => known.has('allowed'));
      if (!el('compose').hidden || !el('new').hidden || !el('profile-settings').hidden) throw Error('member controls');
      if (el('controls').textContent || el('pending').textContent) throw Error('member controls content');
      known.get('allowed').click();
      await wait('loaded', () => !selected.loading);
      if (!el('messages').textContent.includes('allowed message')) throw Error('allowed history');
      if (el('messages').textContent.includes('beta')) throw Error('private history');
    "#,
    )
    .await;
}
