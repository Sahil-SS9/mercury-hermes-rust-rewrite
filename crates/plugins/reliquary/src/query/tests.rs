#[path = "context_test.rs"]
mod context_test;

use super::*;
use crate::{memory::save_state, storage::legacy};
use axum::{Json, Router, routing::post};
use mercury_engine::{credentials::EndpointStore, settings::ProfileSettings};
use mercury_library::{Library, memory_plugin::MemoryStore};
use reliquary_memory::{ObservationSource, ObservationStanding, OwnerKind, Phylactery, Rel};
use std::{fs, path::PathBuf};

struct NativeChat {
    id: String,
    binding: CaptureBinding,
}

impl MemorySources for NativeChat {
    fn check_session(&self, id: &str, binding: &CaptureBinding) -> Result<()> {
        ensure!(
            id == self.id && binding == &self.binding,
            "unexpected fixture chat"
        );
        Ok(())
    }

    fn copied_source_change_pending(&self, _: &str) -> Result<bool> {
        Ok(false)
    }
}

#[test]
fn provenance_rejects_incomplete_retrieval_selections() -> Result<()> {
    use reliquary_memory::{RetrievalCut, RetrievalMemoryReference};

    let temp = tempfile::tempdir()?;
    let library = Library::open(temp.path().join("profile"))?;
    let memory = crate::storage::open(&library, "default", true)?.unwrap();
    let chat = library.create_session(None, None)?;
    let binding = memory.binding_for_new_session(&chat)?.unwrap();
    let (owner, instance) = memory.route(&binding)?;
    let sources = NativeChat { id: chat.id, binding };
    let check = |preview: &RetrievalPreview| {
        check_provenance(preview, owner, &[], instance, &memory, &sources, &sources.binding.profile_id)
    };
    let mut preview = RetrievalPreview {
        cut: RetrievalCut {
            owner_id: owner.to_string(), owner_kind: "rel", rel_turn: 0,
            memory_version: 0, graph_version: 0, observation_version: None,
            community_generation: None, community_graph_version: None, profile_id: None,
        },
        phy_cut: None, ranked: vec![], query: "fixture".into(),
        temporal_filter: None, temporal_evidence: None,
        memories: vec![], observations: vec![], truncated: false,
    };
    check(&preview)?;
    preview.truncated = true;
    assert!(check(&preview).is_err());
    preview.truncated = false;
    preview.ranked.push(RetrievalRankedHit::Memory {
        reference: RetrievalMemoryReference {
            owner_id: owner.to_string(), memory_id: "01".repeat(32), revision: 1, body_id: "02".repeat(32),
        },
    });
    assert!(check(&preview).is_err(), "a ranked hit needs a matching memory");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires disposable Core mixed-recall fixture files"]
async fn native_query_returns_one_owner_qualified_ranking_and_fences_a_phy_switch() {
    let fixture = PathBuf::from(
        std::env::var_os("MERCURY_PHY_PERCEPTION_FIXTURE")
            .expect("set MERCURY_PHY_PERCEPTION_FIXTURE to the disposable fixture folder"),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let decision = |Json(request): Json<Value>| async move {
            let packet = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_str())
                .filter_map(|message| serde_json::from_str::<Value>(message).ok())
                .find(|packet| packet["state"]["operation"] == "memory_query")
                .expect("scoped native memory decision");
            let approved = packet["state"]["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["memory"].clone())
                .collect::<Vec<_>>();
            Json(
                json!({"choices":[{"index":0,"message":{"role":"assistant","content":
                json!({"version":1,"approved":approved}).to_string()},"finish_reason":"stop"}]}),
            )
        };
        let embeddings = |Json(request): Json<Value>| async move {
            let data = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    json!({"index": index, "embedding": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]})
                })
                .collect::<Vec<_>>();
            Json(json!({"model": request["model"], "data": data}))
        };
        axum::serve(
            listener,
            Router::new()
                .route("/v1/chat/completions", post(decision))
                .route("/v1/embeddings", post(embeddings)),
        )
        .await
        .unwrap();
    });
    let cases = tokio::task::spawn_blocking(move || -> Result<()> {
        let config = Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: format!("http://{address}/v1"),
            model: "fixture".into(),
            api_key: String::new(),
        };
        for (filename, current_claim) in [("current.phy", true), ("pending.phy", false)] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let store = home.join("reliquary");
            fs::create_dir(&store)?;
            let rel_path = store.join("mixed.rel");
            let private_path = store.join("private.phy");
            fs::copy(fixture.join("mixed.rel"), &rel_path)?;
            fs::copy(fixture.join(filename), &private_path)?;
            let rel = Rel::open(rel_path)?;
            let private = Phylactery::open(private_path)?;
            let switched = Phylactery::create(store.join("switched.phy"))?;
            let mut topology = json!({
                "version":2, "profile_id":"default", "principal_id":"fixture",
                "main_rel":rel.owner_id(), "active_phy":private.owner_id(), "projects":{},
                "owners":{
                    rel.owner_id().to_string():{"kind":"rel","path":rel.path()},
                    private.owner_id().to_string():{"kind":"phylactery","path":private.path()},
                    switched.owner_id().to_string():{"kind":"phylactery","path":switched.path()},
                }
            });
            let topology_path = store.join("topology-v1.json");
            save_state(&topology_path, &topology, false)?;
            save_state(
                &store.join("capture-enrollment-v1.json"),
                &json!({"version":1,"cutoff":1}),
                false,
            )?;
            let embedding = EndpointStore::open(&home.join("providers"))?.save(
                Some("embedding"),
                "Fixture embedding",
                &config,
            )?;
            let settings = json!({
                "memory_context_enabled": false,
                "memory_embedding": {"endpoint_id": embedding.id, "dimensions": 8},
            });
            ProfileSettings::update(home, settings.as_object().unwrap())?;

            let memory = Arc::new(legacy(home, "default")?.context("fixture not mounted")?);
            let library = Library::open(home.join("library"))?;
            let chat = library.create_session(None, Some("Native mixed recall"))?;
            let binding = memory
                .binding_for_new_session(&chat)?
                .context("fixture chat unbound")?;
            let (_, instance) = memory.route(&binding)?;
            let inspected =
                instance.list_observations(private.owner_id(), OwnerKind::Phylactery, None, 2)?;
            let [head] = inspected.items.as_slice() else {
                anyhow::bail!("expected the authorized private Observation head");
            };
            assert_eq!(head.claim.proposition, "Zephyr delivery was approved.");
            assert_eq!(head.standing == ObservationStanding::Current, current_claim);
            let ObservationSource::Observation(id) = head.claim.citation.source else {
                anyhow::bail!("missing exact private Observation citation");
            };
            let history = instance.observation_history(
                private.owner_id(),
                OwnerKind::Phylactery,
                id,
                None,
                2,
            )?;
            assert_eq!(history.items[0].claim.citation, head.claim.citation);
            let invoke = |admission: &str| {
                let sources = Arc::new(NativeChat {
                    id: chat.id.clone(),
                    binding: binding.clone(),
                });
                memory
                    .clone()
                    .query(
                        sources,
                        binding.clone(),
                        MemoryTurn {
                            session_id: chat.id.clone(),
                            admission_id: admission.into(),
                            admitted_ns: 1,
                            calendar_zone: "UTC".into(),
                        },
                    )
                    .invoke(
                        MemoryRequest::Query {
                            query: "needle zephyr".into(),
                        },
                        &config,
                    )
            };
            let MemorySelection::Result {
                count,
                content,
                check_disclosure,
            } = invoke("mixed")?
            else {
                anyhow::bail!("native query should return a typed selection");
            };
            assert_eq!(count, if current_claim { 3 } else { 2 });
            let memories = content["memories"].as_array().unwrap();
            assert_eq!(memories.len(), 2);
            let owners = memories
                .iter()
                .map(|row| row["reference"]["owner_id"].as_str().unwrap())
                .collect::<BTreeSet<_>>();
            let rel_id = rel.owner_id().to_string();
            let phy_id = private.owner_id().to_string();
            assert_eq!(owners, BTreeSet::from([rel_id.as_str(), phy_id.as_str()]));
            assert_eq!(
                memories[0]["reference"]["memory_id"],
                memories[1]["reference"]["memory_id"]
            );
            assert_ne!(memories[0]["id"], memories[1]["id"]);
            assert_ne!(
                memories[0]["reference"]["body_id"],
                memories[1]["reference"]["body_id"]
            );
            assert_eq!(content["ranked"].as_array().unwrap().len(), count);
            if current_claim {
                assert_eq!(
                    content["observations"][0]["content"],
                    "Zephyr delivery was approved."
                );
                assert_eq!(
                    content["observations"][0]["citation"]["owner_id"],
                    json!(private.owner_id().as_bytes())
                );
            } else {
                assert!(content.get("observations").is_none());
            }
            check_disclosure()?;

            let MemorySelection::Result {
                check_disclosure, ..
            } = invoke("switch")?
            else {
                anyhow::bail!("native query should prepare a selection before switching");
            };
            topology["active_phy"] = json!(switched.owner_id());
            save_state(&topology_path, &topology, true)?;
            assert!(check_disclosure().is_err());
            assert!(memory.needs_profile_remount()?);
            memory.pause_for_remount();
        }
        Ok(())
    })
    .await;
    server.abort();
    cases.unwrap().unwrap();
}

fn project_pin(shared: &Rel) -> Result<()> {
    use reliquary_memory::{
        EgoScope, Gateway, HostCredentialBinding, OwnerGrant, TrustedHostAdmission,
    };
    let owner = shared.owner_id();
    let token = "fixture-shared-project-knowledge-0000001";
    let gateway = Gateway::new();
    gateway.mount_rel(shared, true)?;
    let (auth, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "author",
        token,
        [OwnerGrant::OperateRel(owner)],
    )])
    .install(&gateway)?;
    auth.authenticate(token)?.pin_anchor(
        EgoScope::Rel(owner),
        "Garden codeword violet".into(),
        None,
    )?;
    Ok(())
}

fn active_query(
    memory: &Arc<EmbeddedMemory>,
    chat: &mercury_library::SessionSummary,
) -> Result<GatewayMemoryQuery> {
    let binding = memory
        .binding_for_new_session(chat)?
        .context("chat must follow enrollment")?;
    let sources = Arc::new(NativeChat {
        id: chat.id.clone(),
        binding: binding.clone(),
    });
    Ok(GatewayMemoryQuery::new(
        memory.clone(),
        sources,
        binding,
        MemoryTurn {
            session_id: chat.id.clone(),
            admission_id: "fixture".into(),
            admitted_ns: 1,
            calendar_zone: "UTC".into(),
        },
    ))
}

fn chat_ego(query: &GatewayMemoryQuery) -> Result<Arc<dyn mercury_engine::native_ego::EgoAccess>> {
    let access = query
        .memory
        .clone()
        .ego(
            query.sources.clone(),
            query.turn.session_id.clone(),
            Some(query.binding.clone()),
        )?
        .unwrap();
    Ok(access)
}

fn project_context(query: &GatewayMemoryQuery) -> Result<String> {
    Ok(chat_ego(query)?.context("", 4096)?.standing_context)
}

#[test]
fn revoking_shared_project_access_fences_outstanding_recall_before_remount() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let library = Library::open(temp.path().join("profile"))?;
    let workspace = temp.path().join("garden");
    fs::create_dir(&workspace)?;
    let project = library.add_project(&workspace)?;
    let shared = Rel::create(temp.path().join("shared.rel"))?;
    project_pin(&shared)?;
    let set_grant = |allowed| {
        let projects = if allowed {
            json!({project.id.clone(): shared.path()})
        } else {
            json!({})
        };
        ProfileSettings::update(&library, json!({
            "memory_provider":"reliquary", "memory_ego_enabled":true, "memory_persistent_agent":true,
            "memory_shared_project_rels":projects
        }).as_object().unwrap())
    };
    set_grant(true)?;
    let memory = Arc::new(crate::storage::open(&library, "default", true)?.unwrap());
    let project_chat = library.create_session(Some(&project.id), None)?;
    let personal_chat = library.create_session(None, None)?;
    let scoped = active_query(&memory, &project_chat)?;
    let personal = active_query(&memory, &personal_chat)?;
    scoped.check_session()?;
    assert!(project_context(&scoped)?.contains("Garden codeword violet"));
    assert!(!project_context(&personal)?.contains("Garden codeword violet"));
    assert_eq!(scoped.binding.rel_id, personal.binding.rel_id);

    set_grant(false)?;
    assert!(memory.needs_profile_remount()?);
    assert!(project_context(&scoped).is_err());
    assert!(
        scoped.check_session().is_err(),
        "an outstanding query kept the revoked grant"
    );
    set_grant(true)?;
    assert!(
        scoped.check_session().is_err(),
        "a new grant must not resurrect a stale query"
    );
    set_grant(false)?;
    drop((personal, scoped, memory));

    let reopened = Arc::new(crate::storage::open(&library, "default", false)?.unwrap());
    let clean = active_query(&reopened, &project_chat)?;
    clean.check_session()?;
    assert!(!project_context(&clean)?.contains("Garden codeword violet"));
    // No access check runs between the two changes.
    set_grant(true)?;
    set_grant(false)?;
    assert!(clean.check_session().is_err());
    Ok(())
}

#[test]
fn pending_query_respects_provider_opt_out_and_private_owner_changes() -> Result<()> {
    for patch in [
        json!({"memory_provider":"off"}),
        json!({"memory_provider":"external"}),
        json!({"memory_shared_phylactery":"another.phy"}),
        json!({"memory_persistent_agent":true}),
    ] {
        let temp = tempfile::tempdir()?;
        let library = Library::open(temp.path().join("profile"))?;
        let memory = Arc::new(crate::storage::open(&library, "default", true)?.unwrap());
        let chat = library.create_session(None, None)?;
        let query = active_query(&memory, &chat)?;
        query.check_session()?;
        ProfileSettings::update(&library, patch.as_object().unwrap())?;
        assert!(query.check_session().is_err(), "{patch}");
        assert!(memory.needs_profile_remount()?);
    }
    Ok(())
}

#[test]
fn switching_back_to_the_same_provider_cannot_revalidate_an_old_query() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let library = Library::open(temp.path().join("profile"))?;
    let memory = Arc::new(crate::storage::open(&library, "default", true)?.unwrap());
    let chat = library.create_session(None, None)?;
    let query = active_query(&memory, &chat)?;
    ProfileSettings::update(&library, json!({"timezone":"UTC"}).as_object().unwrap())?;
    query.check_session()?;
    assert!(!memory.needs_profile_remount()?);
    // Without a decision route the toggle alone grants no private perception.
    ProfileSettings::update(
        &library,
        json!({"memory_phy_perception_enabled":true}).as_object().unwrap(),
    )?;
    assert!(!memory.needs_profile_remount()?);
    query.check_session()?;
    for mode in ["off", "auto"] {
        ProfileSettings::update(
            &library,
            json!({"memory_provider":mode}).as_object().unwrap(),
        )?;
    }
    assert!(query.check_session().is_err());
    drop((query, memory));
    let fresh = Arc::new(crate::storage::open(&library, "default", false)?.unwrap());
    active_query(&fresh, &chat)?.check_session()?;
    // An older client editing the settings file may leave the revision intact.
    let mut settings = ProfileSettings::load(library.root())?;
    settings.memory_provider = mercury_engine::settings::MemoryProvider::Notes;
    fs::write(
        library.root().join("agent-settings.json"),
        serde_json::to_vec(&settings)?,
    )?;
    assert!(fresh.check_active_phy_scope().is_err());
    Ok(())
}

#[test]
fn a_private_fact_survives_reopen_for_its_profile_only_until_forgotten() -> Result<()> {
    use mercury_engine::native_ego::{PinRequest, PinScope};
    const FACT: &str = "The observatory ladder is crimson.";
    let temp = tempfile::tempdir()?;
    let create = |path: &str| -> Result<_> {
        let library = Library::open(temp.path().join(path))?;
        ProfileSettings::update(
            &library,
            json!({
                "memory_provider":"reliquary", "memory_ego_enabled":true,
            })
            .as_object()
            .unwrap(),
        )?;
        let memory = Arc::new(crate::storage::open(&library, "default", true)?.unwrap());
        Ok((library, memory))
    };
    let (home, memory) = create("first")?;
    let writer = home.create_session(None, None)?;
    let reader = home.create_session(None, None)?;
    let inserted = {
        let first = active_query(&memory, &writer)?;
        let result = chat_ego(&first)?.pin(PinRequest::PinAnchor {
            scope: PinScope::Phy,
            text: FACT.into(),
            priority: None,
        })?;
        assert!(project_context(&first)?.contains(FACT));
        result["pin"].clone()
    };
    let second = active_query(&memory, &reader)?;
    assert!(project_context(&second)?.contains(FACT));
    let (other, foreign) = create("second")?;
    let peer = active_query(&foreign, &other.create_session(None, None)?)?;
    assert!(!project_context(&peer)?.contains(FACT));
    assert!(foreign.route(&second.binding).is_err());
    let remove = || PinRequest::DeleteAnchor {
        scope: PinScope::Phy,
        id: inserted["id"].as_str().unwrap().to_owned(),
        revision: inserted["revision"].as_u64().unwrap(),
    };
    assert!(chat_ego(&peer)?.pin(remove()).is_err());
    drop((memory, second));

    let open = || -> Result<_> {
        Ok(Arc::new(
            crate::storage::open(&home, "default", false)?.unwrap(),
        ))
    };
    {
        let reopened = open()?;
        let second = active_query(&reopened, &reader)?;
        assert!(project_context(&second)?.contains(FACT));
        chat_ego(&second)?.pin(remove())?;
        assert!(!project_context(&active_query(&reopened, &writer)?)?.contains(FACT));
    }
    assert!(!project_context(&active_query(&open()?, &reader)?)?.contains(FACT));
    Ok(())
}

#[test]
fn changed_grants_from_older_clients_also_invalidate_a_pending_read() -> Result<()> {
    for patch in [
        json!({"memory_shared_phylactery":"changed.phy"}),
        json!({"memory_shared_project_rels":{"site":"changed.rel"}}),
    ] {
        let temp = tempfile::tempdir()?;
        let library = Library::open(temp.path().join("profile"))?;
        let memory = Arc::new(crate::storage::open(&library, "default", true)?.unwrap());
        let query = active_query(&memory, &library.create_session(None, None)?)?;
        query.check_session()?;
        let current = ProfileSettings::load(library.root())?;
        let mut raw = serde_json::to_value(&current)?;
        raw.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        fs::write(
            library.root().join("agent-settings.json"),
            serde_json::to_vec(&raw)?,
        )?;
        assert_eq!(
            ProfileSettings::load(library.root())?.memory_provider_revision,
            current.memory_provider_revision
        );
        assert!(query.check_session().is_err(), "{patch}");
    }
    Ok(())
}
