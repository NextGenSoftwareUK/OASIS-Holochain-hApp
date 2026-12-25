use std::path::PathBuf;
use holochain::sweettest::{SweetConductor, SweetDnaFile};
use hdk::prelude::*;
use oasis_integrity::{Avatar, HyperDriveMutation};

fn avatar(id: &str) -> Avatar {
    Avatar {
        id: id.into(),
        username: "edge-alice".into(),
        email: "edge@example.test".into(),
        fields: serde_json::Map::from_iter([(String::from("name"), serde_json::Value::String("Edge Alice".into()))]),
    }
}

fn dna_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../workdir/oasis.dna")
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_contract_runs_in_holochain_07_conductor() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let cell = &app.into_cells()[0];
    let zome = cell.zome("oasis");

    let created: Record = conductor.call(&zome, "create_entry_avatar", avatar("avatar-1")).await;
    let loaded: Option<Record> = conductor.call(&zome, "get_avatar_by_id", "avatar-1".to_string()).await;
    assert!(loaded.is_some());

    let replayable = HyperDriveMutation {
        operation_id: "operation-1".into(), avatar_id: "avatar-1".into(), entity_id: "holon-1".into(),
        entity_type: "holon".into(), kind: 0, version_id: "version-1".into(), payload_json: Some("{}".into()),
    };
    let first: Record = conductor.call(&zome, "apply_hyperdrive_mutation", replayable.clone()).await;
    let replay: Record = conductor.call(&zome, "apply_hyperdrive_mutation", replayable).await;
    assert_eq!(first.action_address(), replay.action_address());
    assert_ne!(created.action_address(), first.action_address());
}

#[tokio::test(flavor = "multi_thread")]
async fn conductor_rejects_auth_secrets_in_public_avatar() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let cell = &app.into_cells()[0];
    let mut unsafe_avatar = avatar("avatar-secret");
    unsafe_avatar.fields.insert("password".into(), serde_json::Value::String("never".into()));
    let result = conductor.call_fallible::<_, Record>(&cell.zome("oasis"), "create_entry_avatar", unsafe_avatar).await;
    assert!(result.is_err());
}

fn onet_record(seed: char, address: &str) -> oasis::onet::ONETNodeRecord {
    oasis::onet::ONETNodeRecord {
        node_id: seed.to_string().repeat(64),
        public_key: "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE".into(),
        advertised_address: address.into(),
        signature: "c2lnbmF0dXJl".into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn onet_nodes_register_discover_and_send_frames() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let apps = conductor.setup_apps("oasis", 2, [&dna]).await.unwrap();
    let ((alice,), (bob,)) = apps.into_tuples();

    let _: Vec<oasis::onet::ONETNode> =
        conductor.call(&alice.zome("oasis"), "onet_register_node", onet_record('a', "alice.example:9000")).await;
    holochain::sweettest::await_consistency([&alice]).await.unwrap();
    let registered: Vec<oasis::onet::ONETNode> =
        conductor.call(&bob.zome("oasis"), "onet_register_node", onet_record('b', "bob.example:9000")).await;
    assert_eq!(registered.len(), 2, "registration returns every ONET node, including this one");

    // Re-registering replaces the agent's record instead of adding a second one.
    let _: Vec<oasis::onet::ONETNode> =
        conductor.call(&alice.zome("oasis"), "onet_register_node", onet_record('a', "alice.example:9001")).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let nodes: Vec<oasis::onet::ONETNode> = conductor.call(&bob.zome("oasis"), "onet_nodes", ()).await;
    assert_eq!(nodes.len(), 2);
    let alice_node = nodes.iter().find(|n| n.agent == *alice.agent_pubkey()).unwrap();
    assert_eq!(alice_node.record.advertised_address, "alice.example:9001");

    let sent: Result<(), _> = conductor.call_fallible(&alice.zome("oasis"), "onet_send", oasis::onet::ONETSendInput {
        to: bob.agent_pubkey().clone(),
        frame: serde_bytes::ByteBuf::from(vec![1u8, 2, 3]),
    }).await;
    assert!(sent.is_ok(), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn onet_rejects_malformed_records_and_self_frames() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let cell = &app.into_cells()[0];

    let mut bridge = onet_record('a', "x:1");
    bridge.node_id = "MongoDBOASIS_node".into();
    let rejected = conductor.call_fallible::<_, Vec<oasis::onet::ONETNode>>(&cell.zome("oasis"), "onet_register_node", bridge).await;
    assert!(rejected.is_err());

    let to_self = conductor.call_fallible::<_, ()>(&cell.zome("oasis"), "onet_send", oasis::onet::ONETSendInput {
        to: cell.agent_pubkey().clone(),
        frame: serde_bytes::ByteBuf::from(vec![1u8]),
    }).await;
    assert!(to_self.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn another_agent_cannot_change_or_delete_a_record() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let apps = conductor.setup_apps("oasis", 2, [&dna]).await.unwrap();
    let ((alice,), (bob,)) = apps.into_tuples();

    let created: Record = conductor.call(&alice.zome("oasis"), "create_entry_avatar", avatar("owned-1")).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();

    let update: Result<Record, _> = conductor.call_fallible(&bob.zome("oasis"), "update_entry_avatar", oasis::UpdateAvatarInput {
        original_action_hash: created.action_address().clone(),
        updated_entry: avatar("owned-1"),
    }).await;
    assert!(update.is_err(), "another agent updated the record");

    let delete: Result<Record, _> = conductor
        .call_fallible(&bob.zome("oasis"), "delete_entry_avatar", created.action_address().clone())
        .await;
    assert!(delete.is_err(), "another agent deleted the record");

    let _: Record = conductor.call(&alice.zome("oasis"), "update_entry_avatar", oasis::UpdateAvatarInput {
        original_action_hash: created.action_address().clone(),
        updated_entry: avatar("owned-1"),
    }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_leave_one_version_and_delete_removes_all() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let zome = app.into_cells()[0].zome("oasis");

    let mut current: Record = conductor.call(&zome, "create_entry_avatar", avatar("versions-1")).await;
    for name in ["edge-bob", "edge-carol"] {
        let mut updated = avatar("versions-1");
        updated.username = name.into();
        current = conductor.call(&zome, "update_entry_avatar", oasis::UpdateAvatarInput {
            original_action_hash: current.action_address().clone(),
            updated_entry: updated,
        }).await;
    }

    let all: Vec<Record> = conductor.call(&zome, "get_all_avatars", ()).await;
    assert_eq!(all.len(), 1, "every save was listed");
    let renamed: Option<Record> = conductor.call(&zome, "get_avatar_by_username", "edge-alice".to_string()).await;
    assert!(renamed.is_none(), "still found by the old username");

    let _: Record = conductor.call(&zome, "delete_avatar_by_id", "versions-1".to_string()).await;
    let gone: Option<Record> = conductor.call(&zome, "get_avatar_by_id", "versions-1".to_string()).await;
    assert!(gone.is_none(), "delete brought an older version back");
    let all: Vec<Record> = conductor.call(&zome, "get_all_avatars", ()).await;
    assert!(all.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_collection_entry_stays_current_and_can_be_removed() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let zome = app.into_cells()[0].zome("oasis");

    let created: Record = conductor.call(&zome, "create_entry_avatar", avatar("member-1")).await;
    let _: () = conductor.call(&zome, "add_avatar_to_collection", oasis::AvatarCollectionInput {
        collection_anchor: "friends".into(),
        entry_action_hash: created.action_address().clone(),
    }).await;
    let mut current = created;
    for _ in 0..2 {
        current = conductor.call(&zome, "update_entry_avatar", oasis::UpdateAvatarInput {
            original_action_hash: current.action_address().clone(),
            updated_entry: avatar("member-1"),
        }).await;
    }

    let members: Vec<Record> = conductor.call(&zome, "get_avatar_collection", "friends".to_string()).await;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].action_address(), current.action_address(), "the collection shows an old version");

    let _: () = conductor.call(&zome, "remove_avatar_from_collection", oasis::AvatarCollectionInput {
        collection_anchor: "friends".into(),
        entry_action_hash: current.action_address().clone(),
    }).await;
    let members: Vec<Record> = conductor.call(&zome, "get_avatar_collection", "friends".to_string()).await;
    assert!(members.is_empty(), "the edited entry could not be removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn holon_replicas_follow_their_lineage_and_deletes_are_remembered() {
    use oasis::hyperdrive::HolonReplica;
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let cell = &app.into_cells()[0];
    let zome = cell.zome("oasis");
    let replica = |version: u32, id: &str, previous: &str, deleted: bool| HolonReplica {
        operation_id: format!("operation-{id}"), avatar_id: "avatar-1".into(), entity_id: "holon-1".into(),
        version_id: id.into(), previous_version_id: previous.into(), version, deleted, payload_json: format!("{{\"v\":\"{id}\"}}"),
    };

    let early: Result<bool, _> = conductor.call_fallible(&zome, "apply_holon_replica", replica(2, "b", "a", false)).await;
    assert!(early.is_err(), "nothing is held, so only version 1 starts a lineage");
    let first: bool = conductor.call(&zome, "apply_holon_replica", replica(1, "a", "", false)).await;
    let again: bool = conductor.call(&zome, "apply_holon_replica", replica(1, "a", "", false)).await;
    assert!(first && !again);
    let sibling: Result<bool, _> = conductor.call_fallible(&zome, "apply_holon_replica", replica(1, "x", "", false)).await;
    assert!(sibling.is_err());
    let deleted: bool = conductor.call(&zome, "apply_holon_replica", replica(2, "gone", "a", true)).await;
    assert!(deleted);
    let late: Result<bool, _> = conductor.call_fallible(&zome, "apply_holon_replica", replica(2, "late", "a", false)).await;
    assert!(late.is_err(), "a save based on the version before the delete cannot revive it");
    let head: Option<HolonReplica> = conductor.call(&zome, "get_holon_replica_head", "holon-1".to_string()).await;
    assert!(head.unwrap().deleted);
    let restored: bool = conductor.call(&zome, "apply_holon_replica", replica(3, "c", "gone", false)).await;
    assert!(restored);
}
