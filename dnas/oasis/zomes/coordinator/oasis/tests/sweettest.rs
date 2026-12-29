use std::path::PathBuf;
use holochain::sweettest::{SweetConductor, SweetDnaFile};
use hdk::prelude::*;
use oasis_integrity::{Avatar, AvatarDetail, Holon, HyperDriveMutation};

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
    let replay: Record = conductor.call(&zome, "apply_hyperdrive_mutation", replayable.clone()).await;
    assert_eq!(first.action_address(), replay.action_address());
    assert_ne!(created.action_address(), first.action_address());

    let mut conflicting = replayable.clone();
    conflicting.version_id = "version-conflict".into();
    conflicting.payload_json = Some("{\"changed\":true}".into());
    let rejected = conductor.call_fallible::<_, Record>(
        &zome, "apply_hyperdrive_mutation", conflicting).await;
    let error = rejected.expect_err("a different mutation cannot reuse the operation ID");
    assert!(format!("{error:?}").contains("already bound to a different mutation"));

    let stored: Option<Record> = conductor.call(
        &zome, "get_hyperdrive_mutation", replayable.operation_id.clone()).await;
    let stored = stored.expect("original mutation must remain indexed");
    assert_eq!(stored.action_address(), first.action_address());
    let payload: HyperDriveMutation = stored.entry().to_app_option().unwrap().unwrap();
    assert!(payload == replayable, "original mutation content changed");

    let latest: Option<Record> = conductor.call(&zome, "get_latest_hyperdrive_entity",
        serde_json::json!({
            "avatar_id": &replayable.avatar_id,
            "entity_type": &replayable.entity_type,
            "entity_id": &replayable.entity_id,
        })).await;
    assert_eq!(latest.unwrap().action_address(), first.action_address());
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
async fn lists_come_in_pages_newest_first() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let zome = app.into_cells()[0].zome("oasis");
    let holon = |id: &str, name: &str| -> Holon { serde_json::from_value(serde_json::json!({"id": id, "name": name})).unwrap() };
    let page = |limit, after, since| oasis::PageInput { limit, after, since };
    let hashes = |records: &[Record]| records.iter().map(|record| record.action_address().clone()).collect::<Vec<_>>();

    let empty: oasis::RecordPage = conductor.call(&zome, "get_holons_page", page(2, None, None)).await;
    assert!(empty.records.is_empty() && empty.next.is_none());

    let mut saved = Vec::new();
    for index in 0..5 {
        let record: Record = conductor.call(&zome, "create_entry_holon", holon(&format!("page-{index}"), "first")).await;
        saved.push(record);
    }
    // An edit moves a holon to the front, and its old version is not listed.
    let edited: Record = conductor.call(&zome, "update_entry_holon", oasis::UpdateHolonInput {
        original_action_hash: saved[0].action_address().clone(),
        updated_entry: holon("page-0", "second"),
    }).await;
    let expected = hashes(&[edited.clone(), saved[4].clone(), saved[3].clone(), saved[2].clone(), saved[1].clone()]);

    let (mut listed, mut sizes, mut after) = (Vec::new(), Vec::new(), None);
    loop {
        let next: oasis::RecordPage = conductor.call(&zome, "get_holons_page", page(2, after.clone(), None)).await;
        sizes.push(next.records.len());
        listed.extend(hashes(&next.records));
        after = next.next;
        if after.is_none() { break; }
    }
    assert_eq!(sizes, vec![2, 2, 1]);
    assert_eq!(listed, expected);

    let whole: oasis::RecordPage = conductor.call(&zome, "get_holons_page", page(5, None, None)).await;
    assert_eq!(hashes(&whole.records), expected);
    assert!(whole.next.is_none(), "a full last page has no next page");

    let recent: oasis::RecordPage = conductor.call(&zome, "get_holons_page", page(10, None, Some(edited.action().timestamp()))).await;
    assert_eq!(hashes(&recent.records), hashes(&[edited]));

    for limit in [0, 1001] {
        let refused: Result<oasis::RecordPage, _> = conductor.call_fallible(&zome, "get_holons_page", page(limit, None, None)).await;
        assert!(refused.is_err(), "a page of {limit} was accepted");
    }

    let saved: Record = conductor.call(&zome, "create_entry_avatar", avatar("page-avatar")).await;
    let avatars: oasis::RecordPage = conductor.call(&zome, "get_avatars_page", page(1, None, None)).await;
    assert_eq!(hashes(&avatars.records), hashes(&[saved]));
    let details: oasis::RecordPage = conductor.call(&zome, "get_avatar_details_page", page(1, None, None)).await;
    assert!(details.records.is_empty());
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
async fn identity_deletion_removes_prior_revisions_and_avatar_detail() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let cell = &app.into_cells()[0];
    let zome = cell.zome("oasis");

    #[derive(Debug, Serialize)]
    struct Update<T> {
        original_action_hash: ActionHash,
        updated_entry: T,
    }

    let original: Record = conductor.call(&zome, "create_entry_avatar", avatar("avatar-delete")).await;
    let mut updated_avatar = avatar("avatar-delete");
    updated_avatar.username = "renamed-avatar".into();
    let updated: Record = conductor.call(&zome, "update_entry_avatar", Update {
        original_action_hash: original.action_address().clone(),
        updated_entry: updated_avatar,
    }).await;
    let detail = AvatarDetail {
        id: "avatar-delete".into(),
        username: "renamed-avatar".into(),
        email: "edge@example.test".into(),
        fields: Default::default(),
    };
    let _: Record = conductor.call(&zome, "create_entry_avatar_detail", detail).await;
    let _: Record = conductor.call(&zome, "create_entry_avatar", avatar("avatar-keep")).await;
    let deleted: Record = conductor.call(&zome, "delete_avatar_by_id", "avatar-delete").await;
    assert_eq!(deleted.action_address(), updated.action_address());
    let avatar: Option<Record> = conductor.call(&zome, "get_avatar_by_id", "avatar-delete").await;
    let detail: Option<Record> = conductor.call(&zome, "get_avatar_detail_by_id", "avatar-delete").await;
    let kept: Option<Record> = conductor.call(&zome, "get_avatar_by_id", "avatar-keep").await;
    assert!(avatar.is_none());
    assert!(detail.is_none());
    assert!(kept.is_some());

    let holon: Holon = serde_json::from_value(serde_json::json!({"id": "holon-delete"})).unwrap();
    let original: Record = conductor.call(&zome, "create_entry_holon", holon).await;
    let updated_holon: Holon = serde_json::from_value(serde_json::json!({
        "id": "holon-delete", "name": "updated"
    })).unwrap();
    let updated: Record = conductor.call(&zome, "update_entry_holon", Update {
        original_action_hash: original.action_address().clone(),
        updated_entry: updated_holon,
    }).await;
    let kept_holon: Holon = serde_json::from_value(serde_json::json!({"id": "holon-keep"})).unwrap();
    let kept: Record = conductor.call(&zome, "create_entry_holon", kept_holon).await;
    let before: Vec<Record> = conductor.call(&zome, "get_all_holons", ()).await;
    assert_eq!(
        before.iter().map(Record::action_address).collect::<Vec<_>>(),
        vec![updated.action_address(), kept.action_address()]
    );
    let deleted: Record = conductor.call(&zome, "delete_holon_by_id", "holon-delete").await;
    assert_eq!(deleted.action_address(), updated.action_address());
    let holon: Option<Record> = conductor.call(&zome, "get_holon_by_id", "holon-delete").await;
    let all: Vec<Record> = conductor.call(&zome, "get_all_holons", ()).await;
    assert!(holon.is_none());
    assert_eq!(all.iter().map(Record::action_address).collect::<Vec<_>>(), vec![kept.action_address()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn conductor_rejects_wallet_credentials_without_changing_public_avatar() {
    use serde_json::json;

    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let app = conductor.setup_app("oasis", [&dna]).await.unwrap();
    let cells = app.into_cells();
    let zome = cells[0].zome("oasis");

    let mut rejected_avatar = avatar("wallet-rejected");
    rejected_avatar.fields.insert("provider_wallets".into(), json!({
        "HoloOASIS": [{ "PrivateKey": "synthetic-only" }]
    }));
    for function in ["create_entry_avatar", "create_avatar"] {
        let rejected = conductor.call_fallible::<_, Record>(&zome, function, rejected_avatar.clone()).await;
        assert!(format!("{:?}", rejected.expect_err("private key must be rejected"))
            .contains("cannot store wallet signing credentials"));
    }
    let absent: Option<Record> = conductor.call(&zome, "get_avatar_by_id", "wallet-rejected".to_string()).await;
    assert!(absent.is_none());

    let mut public = avatar("wallet-public");
    public.fields.insert("provider_wallets".into(), json!({
        "HoloOASIS": [{ "WalletAddress": "public-test-address" }]
    }));
    let created: Record = conductor.call(&zome, "create_entry_avatar", public.clone()).await;
    let mut unsafe_update = public;
    unsafe_update.fields.insert("provider_wallets".into(), json!(json!({
        "HoloOASIS": [{ "secret_recovery_phrase": "synthetic-only" }]
    }).to_string()));
    #[derive(Debug, Serialize)]
    struct Update {
        original_action_hash: ActionHash,
        updated_entry: Avatar,
    }
    let input = Update {
        original_action_hash: created.action_address().clone(),
        updated_entry: unsafe_update,
    };
    let rejected = conductor.call_fallible::<_, Record>(&zome, "update_entry_avatar", input).await;
    assert!(format!("{:?}", rejected.expect_err("recovery phrase must be rejected"))
        .contains("cannot store wallet signing credentials"));
    let unchanged: Option<Record> = conductor.call(&zome, "get_avatar_by_id", "wallet-public".to_string()).await;
    assert_eq!(unchanged.unwrap().action_address(), created.action_address());
}

#[tokio::test(flavor = "multi_thread")]
async fn another_agent_cannot_replace_hide_or_bring_back_records() {
    let dna = SweetDnaFile::from_bundle(&dna_path()).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let apps = conductor.setup_apps("oasis", 2, [&dna]).await.unwrap();
    let ((alice,), (bob,)) = apps.into_tuples();
    let (mine, theirs) = (alice.zome("oasis"), bob.zome("oasis"));
    let holon = |name: &str| -> Holon { serde_json::from_value(serde_json::json!({"id": "shared-id", "name": name})).unwrap() };
    let authors = |records: &[Record]| records.iter().map(|r| r.action().author().clone()).collect::<Vec<_>>();

    // Alice saves twice, then Bob saves under the same id, so his is the newest.
    let _: Record = conductor.call(&mine, "create_entry_holon", holon("old")).await;
    let newest: Record = conductor.call(&mine, "create_entry_holon", holon("new")).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let _: Record = conductor.call(&theirs, "create_entry_holon", holon("bob's")).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    for (function, input) in [("get_holons_by_id", Some("shared-id")), ("get_all_holons", None)] {
        let found: Vec<Record> = match input {
            Some(id) => conductor.call(&mine, function, id.to_string()).await,
            None => conductor.call(&mine, function, ()).await,
        };
        assert_eq!(authors(&found), vec![alice.agent_pubkey().clone(), bob.agent_pubkey().clone()], "{function}");
        assert_eq!(found[0].action_address(), newest.action_address(), "{function} gave an old version");
    }

    // Bob may not remove Alice's newest record, which would bring her older one back, nor a link she made.
    let deleted: Result<Record, _> = conductor.call_fallible(&theirs, "delete_entry_holon", newest.action_address().clone()).await;
    assert!(deleted.is_err(), "another agent deleted the newest version");
    let member: Record = conductor.call(&mine, "create_entry_avatar", avatar("linked-1")).await;
    let link = || oasis::AvatarCollectionInput { collection_anchor: "linked".into(), entry_action_hash: member.action_address().clone() };
    let _: () = conductor.call(&mine, "add_avatar_to_collection", link()).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let unlinked: Result<(), _> = conductor.call_fallible(&theirs, "remove_avatar_from_collection", link()).await;
    assert!(unlinked.is_err(), "another agent removed a link");

    // Alice's delete removes every version of hers and is not stopped by Bob's.
    let _: Record = conductor.call(&mine, "delete_holon_by_id", "shared-id".to_string()).await;
    let left: Vec<Record> = conductor.call(&mine, "get_holons_by_id", "shared-id".to_string()).await;
    assert_eq!(authors(&left), vec![bob.agent_pubkey().clone()]);

    // An operation id Bob copied is not taken for Alice's delivery.
    let mutation = HyperDriveMutation {
        operation_id: "copied-op".into(), avatar_id: "a".into(), entity_id: "e".into(),
        entity_type: "holon".into(), kind: 1, version_id: "v".into(), payload_json: None,
    };
    let _: Record = conductor.call(&theirs, "apply_hyperdrive_mutation", mutation.clone()).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let applied: Record = conductor.call(&mine, "apply_hyperdrive_mutation", mutation).await;
    assert_eq!(applied.action().author(), alice.agent_pubkey());
    let stored: Option<Record> = conductor.call(&mine, "get_hyperdrive_mutation", "copied-op".to_string()).await;
    assert_eq!(stored.unwrap().action_address(), applied.action_address());
}

// A stranger can link anything under the shared addresses. None of it may stop, hide or misname what the owner does.
#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_links_do_not_get_in_the_way() {
    let test_dna = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../workdir/oasis-test.dna");
    let dna = SweetDnaFile::from_bundle(&test_dna).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let apps = conductor.setup_apps("oasis", 2, [&dna]).await.unwrap();
    let ((alice,), (bob,)) = apps.into_tuples();
    let (mine, theirs) = (alice.zome("oasis"), bob.zome("oasis"));
    let record = |hash: &ActionHash| AnyLinkableHash::from(hash.clone());
    let agent = || AnyLinkableHash::from(alice.agent_pubkey().clone());

    let first: Record = conductor.call(&mine, "create_entry_avatar", avatar("crowded")).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    for (path, target, tag) in [
        ("oasis.avatars.all", record(first.action_address()), ""),
        ("oasis.avatars.all", agent(), ""),
        ("oasis.avatar-collection.crowd", record(first.action_address()), ""),
        ("oasis.avatar-collection.crowd", agent(), ""),
        ("hypernet.session.room", agent(), "not alice"),
    ] {
        let _: ActionHash = conductor.call(&theirs, "test_add_link", (path.to_string(), target, tag.to_string())).await;
    }
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();

    let second: Record = conductor.call(&mine, "update_entry_avatar", oasis::UpdateAvatarInput {
        original_action_hash: first.action_address().clone(),
        updated_entry: avatar("crowded"),
    }).await;
    // The old version linked again after the update is not shown in place of the new one.
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let again = ("oasis.avatars.all".to_string(), record(first.action_address()), String::new());
    let _: ActionHash = conductor.call(&theirs, "test_add_link", again).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let all: Vec<Record> = conductor.call(&mine, "get_all_avatars", ()).await;
    assert_eq!(all.iter().map(|r| r.action_address()).collect::<Vec<_>>(), vec![second.action_address()]);

    // A record is only listed under an address it belongs to, whoever linked it there.
    let holon = |id: &str| -> Holon { serde_json::from_value(serde_json::json!({"id": id, "name": id})).unwrap() };
    let hers: Record = conductor.call(&mine, "create_entry_holon", holon("hers")).await;
    let his: Record = conductor.call(&theirs, "create_entry_holon", holon("his")).await;
    let no_entry: ActionHash = conductor.call(&theirs, "test_add_link", ("elsewhere".to_string(), agent(), String::new())).await;
    for (path, target) in [
        ("oasis.avatars.all", record(&no_entry)),
        ("oasis.avatars.all", record(his.action_address())),
        ("oasis.holons.all", record(&no_entry)),
    ] {
        let _: ActionHash = conductor.call(&theirs, "test_add_link", (path.to_string(), target, String::new())).await;
    }
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let addresses = |records: &[Record]| records.iter().map(|r| r.action_address().clone()).collect::<std::collections::HashSet<_>>();
    let page = || oasis::PageInput { limit: 50, after: None, since: None };
    let avatars: Vec<Record> = conductor.call(&mine, "get_all_avatars", ()).await;
    assert_eq!(avatars.len(), 1);
    assert_eq!(addresses(&avatars), std::collections::HashSet::from([second.action_address().clone()]));
    let holons: Vec<Record> = conductor.call(&mine, "get_all_holons", ()).await;
    assert_eq!(holons.len(), 2);
    assert_eq!(addresses(&holons), std::collections::HashSet::from([hers.action_address().clone(), his.action_address().clone()]));
    let avatars: oasis::RecordPage = conductor.call(&mine, "get_avatars_page", page()).await;
    assert_eq!(addresses(&avatars.records), std::collections::HashSet::from([second.action_address().clone()]));
    let holons: oasis::RecordPage = conductor.call(&mine, "get_holons_page", page()).await;
    assert_eq!(addresses(&holons.records), std::collections::HashSet::from([hers.action_address().clone(), his.action_address().clone()]));

    // Alice can take out what she added; Bob's own entry stays.
    let member = || oasis::AvatarCollectionInput { collection_anchor: "crowd".into(), entry_action_hash: second.action_address().clone() };
    let _: () = conductor.call(&mine, "add_avatar_to_collection", member()).await;
    let _: () = conductor.call(&mine, "remove_avatar_from_collection", member()).await;
    let left: Vec<Record> = conductor.call(&mine, "get_avatar_collection", "crowd".to_string()).await;
    assert_eq!(left.len(), 1);
    let refused: Result<(), _> = conductor.call_fallible(&mine, "remove_avatar_from_collection", member()).await;
    assert!(refused.is_err(), "removing another agent's entry looked like it worked");

    // Nobody can announce Alice in a session, or stop her joining and leaving it.
    let join = |name: &str| oasis::hypernet::HyperNETJoinInput { session: "room".into(), player_name: name.into() };
    let before: Vec<oasis::hypernet::HyperNETPeer> = conductor.call(&theirs, "hypernet_join", join("Bob")).await;
    assert_eq!(before.len(), 1, "a stranger announced Alice");
    let joined: Vec<oasis::hypernet::HyperNETPeer> = conductor.call(&mine, "hypernet_join", join("Alice")).await;
    assert_eq!(joined.iter().find(|p| p.agent == *alice.agent_pubkey()).unwrap().player_name, "Alice");
    let _: () = conductor.call(&mine, "hypernet_leave", "room".to_string()).await;

    let _: Record = conductor.call(&mine, "delete_avatar_by_id", "crowded".to_string()).await;
    let gone: Vec<Record> = conductor.call(&mine, "get_all_avatars", ()).await;
    assert!(gone.is_empty());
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

    let mut previous = "c".to_string();
    for version in 4..=300u32 {
        let id = format!("v{version}");
        let written: bool = conductor.call(&zome, "apply_holon_replica", replica(version, &id, &previous, false)).await;
        assert!(written, "version {version}");
        previous = id;
    }
    let head: Option<HolonReplica> = conductor.call(&zome, "get_holon_replica_head", "holon-1".to_string()).await;
    assert_eq!(head.unwrap().version, 300, "versions past one byte still sort by number");
}

// Uses the test build, where membership runs out after 40 seconds and is renewed from 20 seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_player_who_stops_listing_leaves_the_session_and_listing_brings_them_back() {
    let test_dna = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../workdir/oasis-test.dna");
    let dna = SweetDnaFile::from_bundle(&test_dna).await.unwrap();
    let mut conductor = SweetConductor::standard().await;
    let apps = conductor.setup_apps("oasis", 2, [&dna]).await.unwrap();
    let ((alice,), (bob,)) = apps.into_tuples();
    let (mine, theirs) = (alice.zome("oasis"), bob.zome("oasis"));
    let join = |name: &str| oasis::hypernet::HyperNETJoinInput { session: "zone".into(), player_name: name.into() };
    let names = |peers: Vec<oasis::hypernet::HyperNETPeer>| {
        let mut names: Vec<String> = peers.into_iter().map(|p| p.player_name).collect();
        names.sort();
        names
    };

    let _: Vec<oasis::hypernet::HyperNETPeer> = conductor.call(&mine, "hypernet_join", join("Alice")).await;
    let _: Vec<oasis::hypernet::HyperNETPeer> = conductor.call(&theirs, "hypernet_join", join("Bob")).await;
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let both = names(conductor.call(&mine, "hypernet_peers", "zone".to_string()).await);
    assert_eq!(both, vec!["Alice", "Bob"]);

    // Alice keeps listing, as clients do. Bob does nothing, as if his client had crashed.
    for _ in 0..9 {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let _: Vec<oasis::hypernet::HyperNETPeer> = conductor.call(&mine, "hypernet_peers", "zone".to_string()).await;
    }
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let left = names(conductor.call(&mine, "hypernet_peers", "zone".to_string()).await);
    assert_eq!(left, vec!["Alice"], "a player who stopped listing is still in the session");

    // Alice joined more than 40 seconds ago too, so Bob only sees her because listing renewed her. His own listing
    // puts him back.
    let seen = names(conductor.call(&theirs, "hypernet_peers", "zone".to_string()).await);
    assert_eq!(seen, vec!["Alice", "Bob"]);
    holochain::sweettest::await_consistency([&alice, &bob]).await.unwrap();
    let back = names(conductor.call(&mine, "hypernet_peers", "zone".to_string()).await);
    assert_eq!(back, vec!["Alice", "Bob"]);
}
