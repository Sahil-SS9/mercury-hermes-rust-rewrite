use super::*;
#[tokio::test]
async fn inbound_group_tracks_its_endpoint_across_reopen() {
    mercury_engine::models::register_cliproxyapi(&crate::report_fixture::REPORT);
    for bound in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let proxy = Config {
            kind: mercury_engine::ProviderKind::CliProxyApi,
            base_url: "http://127.0.0.1:8317/v1".into(),
            model: "profile-model".into(),
            api_key: "proxy-fixture".into(),
            cliproxyapi: Some(Default::default()),
            ..Default::default()
        };
        let store = mercury_engine::credentials::EndpointStore::open(&home.path().join("providers")).unwrap();
        store.save(Some("proxy"), "CLIProxyAPI", &proxy).unwrap();
        let config = store.config("proxy").unwrap();
        let start = || Gateway::start(GatewayConfig::new(home.path(), config.clone()));
        let gateway = start().await.unwrap();
        let select = |group: &str| gateway.shared.save_profile_model(provider_catalog::Selection {
            endpoint: bound.then(|| provider_catalog::ModelEndpoint::new(Some("proxy".into()), &config).unwrap()),
            config: config.clone(),
            group: Some(group.into()),
        }).unwrap();
        select("fixture-group");
        assert_eq!(gateway.shared.profile_model().group.as_deref(), Some("fixture-group"));
        let id = Service(gateway.shared.clone()).open_chat("group-test", None).unwrap();
        let dir = gateway.shared.library.session(&id).unwrap().directory;
        let saved = Settings::read(&dir).unwrap();
        assert_eq!(saved.model_endpoint.is_some(), bound);
        assert_eq!(saved.generation_options.provider_group.as_deref(), bound.then_some("fixture-group"));
        let session = continued_session(&gateway.shared, &id).await.unwrap();
        assert_eq!(lock(&session.settings).generation_options.provider_group.as_deref(), Some("fixture-group"));
        drop(session);
        select("other-group");
        gateway.shutdown().await.unwrap();
        let reopened = start().await.unwrap();
        let session = continued_session(&reopened.shared, &id).await.unwrap();
        let expected = if bound { "fixture-group" } else { "other-group" };
        assert_eq!(lock(&session.settings).generation_options.provider_group.as_deref(), Some(expected));
        drop(session);
        reopened.shutdown().await.unwrap();
    }
}

#[test]
fn capture_images_refuses_over_cap_sets_before_writing_blobs() {
    // Regression: capture wrote every blob before `validate_set`
    // refused the set. The caps now run on the decoded sizes first.
    let dir = tempfile::tempdir().unwrap();
    let png = |width: u32, size: usize| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.resize(size.max(data.len()), 0);
        ImageDataPart {
            name: "image.png".into(),
            media_type: "image/png".into(),
            data,
        }
    };
    let oversize = vec![
        png(1, 3 * 1024 * 1024),
        png(2, 3 * 1024 * 1024),
        png(3, 3 * 1024 * 1024),
    ];
    let error = capture_images(dir.path(), &oversize).unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    let blobs = dir.path().join("attachments");
    assert!(
        !blobs.exists() || std::fs::read_dir(&blobs).unwrap().next().is_none(),
        "refused staging wrote a blob"
    );
    // An honest set still captures.
    let staged = capture_images(dir.path(), &oversize[..2]).unwrap();
    assert_eq!(staged.len(), 2);
}

fn owner(shared: &Shared) -> Caller {
    use axum::http::{HeaderMap, header};
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, shared.address.to_string().parse().unwrap());
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", shared.token).parse().unwrap(),
    );
    let access = shared
        .auth
        .authorize(&shared.token, shared.address, &headers, shared.address)
        .unwrap();
    Caller::new(access, RequestLocks::default())
}

fn running_receipt() -> Receipt {
    let mut receipt: Receipt = serde_json::from_value(json!({
        "id":"turn-a", "input_id":"inbound-response:idem:key", "text":"prompt", "attachments":[],
        "model":"fixture", "options":{}, "sequence":1, "generation":1, "status":"started",
        "turn_index":0, "unattended":true, "admitted_ns":3_123_456_789_i64
    }))
    .unwrap();
    receipt.actor = Some(EffectActor::operator(None));
    receipt
}

#[test]
fn only_operator_submissions_bypass_automation_silence() {
    let mut receipt = running_receipt();
    for (mode, prefix) in [
        (Mode::Chat, "inbound"),
        (Mode::Response, "inbound-response"),
        (Mode::Background, "inbound-background"),
    ] {
        let id = mode.submission_id("idem:key");
        assert_eq!(id, format!("{prefix}:idem:key"));
        receipt.input_id = Some(id);
        assert!(!automation(Some(&receipt)));
    }
    receipt.input_id = Some("cron:run".into());
    receipt.unattended = false;
    assert!(automation(Some(&receipt)));
    receipt.input_id = Some("inbound-seed:run".into());
    assert!(!automation(Some(&receipt)));
    receipt.unattended = true;
    assert!(automation(Some(&receipt)));
    receipt.input_id = Some("inbound:key".into());
    receipt.actor = Some(EffectActor::Producer {
        class: "internal".into(),
    });
    assert!(automation(Some(&receipt)));
}

#[tokio::test]
async fn observer_follows_only_its_live_turn_then_projects_the_stored_result() {
    let home = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let shared = &gateway.shared;
    let service = Service(shared.clone());
    let caller = owner(shared);
    let id = service.open_chat("inbound-chat:idem:key", None).unwrap();
    let session = continued_session(shared, &id).await.unwrap();
    {
        let mut view = lock(&session.view);
        view.authority.receipts.push_back(running_receipt());
        view.current_admission = Some("turn-a".into());
        view.running = true;
    }
    let mut ticket = Ticket::new(
        shared.clone(),
        caller.clone(),
        session.clone(),
        id.clone(),
        "turn-a".into(),
        Mode::Response,
    );
    let response = format!("resp_{}", ticket.id());
    let run = parse(&shared.profile_id, &response).unwrap();
    assert_eq!(run.session, id);
    assert_eq!(run.admission, "turn-a");
    assert!(parse("different-profile", &response).is_err());
    assert!(parse(&shared.profile_id, &ticket.id()).is_err());
    assert_eq!(
        ticket.cancel().await.unwrap_err().status,
        StatusCode::BAD_REQUEST
    );
    let first = ticket.next_snapshot().await.unwrap();
    assert_eq!(first["status"], "in_progress");
    assert_eq!(first["created"], 3);
    assert_eq!(first["settled"], false);
    assert_eq!(first["background"], false);
    assert_eq!(first["model"], "fixture");
    shared.emit(&session, "message.delta", json!({"text":"界"}));
    shared.emit(&session, "message.interim", json!({"text":"private"}));
    shared.emit(&session, "message.delta", json!({"text":"🎈"}));
    shared.emit(&session, "message.correction", json!({"text":"correction"}));
    shared.emit(&session, "message.delta", json!({"text":"ans"}));
    let update = tokio::time::timeout(Duration::from_secs(2), ticket.next_snapshot())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(update["delta"], "界🎈ans");
    assert_eq!(update["segment_ends"], json!([3, 7]));
    assert_eq!(update["gap"], false);
    shared.emit(&session, "message.delta", json!({"text":"wer"}));
    assert_eq!(ticket.next_snapshot().await.unwrap()["delta"], "wer");
    {
        let mut view = lock(&session.view);
        view.current_admission = Some("turn-b".into());
    }
    shared.emit(
        &session,
        "message.delta",
        json!({"text":"private other turn"}),
    );
    assert_eq!(ticket.next_snapshot().await.unwrap()["delta"], "");
    {
        let mut view = lock(&session.view);
        let first = &mut view.authority.receipts[0];
        first.status = "terminal".into();
        first.outcome = Some("complete".into());
        first.result = Some(json!({"text":"answer"}));
        view.current_admission = None;
        view.running = false;
    }
    let usage = [0, 1, 0]
        .map(|turn| {
            json!({
                "turn":turn,"at_ms":1,"model":"fixture","route":"local","input":3,"cache_read":1,
                "cache_write":2,"output":4
            })
            .to_string()
        })
        .join("\n");
    std::fs::write(session.dir.join("usage.jsonl"), format!("{usage}\n")).unwrap();
    shared.emit(&session, "message.complete", json!({}));
    let settled = ticket.wait().await.unwrap();
    assert_eq!(settled["status"], "completed");
    assert_eq!(settled["text"], "answer");
    assert_eq!(settled["delta"], "");
    assert_eq!(
        settled["usage"],
        json!({"prompt_tokens":12,"completion_tokens":8,"total_tokens":20})
    );
    let mut restored = service.retrieve(caller.clone(), &response).await.unwrap();
    assert_eq!(restored.id(), ticket.id());
    assert_eq!(restored.session_id(), id);
    assert_eq!(restored.admission_id(), "turn-a");
    assert_eq!(restored.next_snapshot().await.unwrap(), settled);
    lock(&session.view).authority.receipts[0].actor =
        Some(EffectActor::operator(Some("other-account".into())));
    assert!(service.retrieve(caller, &response).await.is_err());
    drop((session, ticket, restored, service));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn retried_modes_check_identity_before_admission_and_observe_a_single_receipt() {
    let home = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let shared = &gateway.shared;
    let service = Service(shared.clone());
    let caller = owner(shared);
    let id = service.open_chat("inbound-chat:idem:key", None).unwrap();
    let session = continued_session(shared, &id).await.unwrap();
    let ticket = Ticket::new(
        shared.clone(),
        caller.clone(),
        session.clone(),
        id.clone(),
        "turn-a".into(),
        Mode::Chat,
    );
    let response = format!("resp_{}", ticket.id());
    lock(&session.view)
        .authority
        .receipts
        .push_back(running_receipt());
    for mode in [Mode::Chat, Mode::Response, Mode::Background] {
        lock(&session.view).authority.receipts[0].input_id = Some(mode.submission_id("idem:key"));
        mode.check_retry(&session, "idem:key").unwrap();
        for other in [Mode::Chat, Mode::Response, Mode::Background]
            .into_iter()
            .filter(|other| *other != mode)
        {
            other.check_retry(&session, "idem:other").unwrap();
            let retry = Submission {
                key: Some("key".into()),
                prompt: "prompt".into(),
                requested_model: Some("fixture".into()),
                // Staging this invalid data would return a different error.
                images: vec![ImageDataPart {
                    name: "ignored.png".into(),
                    media_type: "image/png".into(),
                    data: vec![0],
                }],
                history: vec![],
                session: Some(id.clone()),
            };
            let failure = service
                .begin(caller.clone(), other, retry)
                .await
                .err()
                .unwrap();
            assert_eq!(failure.status, StatusCode::CONFLICT);
            assert_eq!(failure.code, "admission_conflict");
        }
        let retrieved = service.retrieve(caller.clone(), &response).await;
        match mode {
            Mode::Chat => assert_eq!(retrieved.err().unwrap().status, StatusCode::NOT_FOUND),
            Mode::Response => assert_eq!(
                retrieved.unwrap().cancel().await.unwrap_err().status,
                StatusCode::BAD_REQUEST
            ),
            Mode::Background => assert_eq!(
                retrieved.unwrap().next_snapshot().await.unwrap()["background"],
                true
            ),
        }
    }
    assert_eq!(lock(&session.view).authority.receipts.len(), 1);
    lock(&session.view).authority.receipts.clear();
    drop((session, ticket, service));
    gateway.shutdown().await.unwrap();
}
