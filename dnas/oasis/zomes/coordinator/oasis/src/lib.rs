use hdk::prelude::*;
use oasis_integrity::*;
use serde_json::Value;

pub mod hyperdrive;
pub mod hypernet;
pub mod onet;

#[hdk_extern]
// Was Ok(Pass) only; now also grants recv_remote_signal so HyperNET peers can message this cell.
//pub fn init() -> ExternResult<InitCallbackResult> { Ok(InitCallbackResult::Pass) }
pub fn init() -> ExternResult<InitCallbackResult> {
    // Not fatal: e.g. this 0.7.1 build on a 0.7.0 conductor (different grant shape) still works, it just can't receive
    // HyperNET messages.
    if let Err(e) = hypernet::grant_remote_signals() {
        debug!("HyperNET: could not grant recv_remote_signal: {e:?}");
    }
    Ok(InitCallbackResult::Pass)
}

fn index_base(kind: &str, value: &str) -> ExternResult<EntryHash> {
    Path::from(format!("oasis.{kind}.{}", value.replace('.', "_dot_").replace('/', "_slash_"))).path_entry_hash()
}

/// One index entry of a record: the kind and value that make its base, and the link type. The first is always the record's id.
type Index = (&'static str, String, LinkTypes);

fn avatar_index(avatar: &Avatar) -> Vec<Index> {
    vec![
        ("avatar-id", avatar.id.clone(), LinkTypes::AvatarById),
        ("avatar-username", avatar.username.clone(), LinkTypes::AvatarByUsername),
        ("avatar-email", avatar.email.clone(), LinkTypes::AvatarByEmail),
        ("avatars", "all".into(), LinkTypes::AllAvatars),
    ]
}
fn detail_index(detail: &AvatarDetail) -> Vec<Index> {
    vec![
        ("detail-id", detail.id.clone(), LinkTypes::AvatarDetailById),
        ("detail-username", detail.username.clone(), LinkTypes::AvatarDetailByUsername),
        ("detail-email", detail.email.clone(), LinkTypes::AvatarDetailByEmail),
        ("details", "all".into(), LinkTypes::AllAvatarDetails),
    ]
}
fn holon_index(holon: &Holon) -> Vec<Index> {
    vec![
        ("holon-id", holon.id.clone(), LinkTypes::HolonById),
        ("holon-parent", value_key(&holon.parent_holon_id), LinkTypes::HolonByParentId),
        ("holon-provider", value_key(&holon.provider_unique_storage_key), LinkTypes::HolonByProviderKey),
        ("holon-custom", value_key(&holon.custom_key), LinkTypes::HolonByCustomKey),
        ("holon-metadata", value_key(&holon.meta_data), LinkTypes::HolonByMetadata),
        ("holons", "all".into(), LinkTypes::AllHolons),
    ]
}

/// The index entries of a stored avatar, avatar detail or holon; none for any other record.
fn index_of(record: &Record) -> ExternResult<Vec<Index>> {
    let (Some(EntryType::App(def)), Some(entry)) = (record.action().entry_type(), record.entry().as_option()) else {
        return Ok(Vec::new());
    };
    Ok(match <EntryTypes as EntryTypesHelper>::deserialize_from_type(def.zome_index, def.entry_index, entry)? {
        Some(EntryTypes::Avatar(avatar)) => avatar_index(&avatar),
        Some(EntryTypes::AvatarDetail(detail)) => detail_index(&detail),
        Some(EntryTypes::Holon(holon)) => holon_index(&holon),
        _ => Vec::new(),
    })
}

fn add_index(index: Vec<Index>, target: ActionHash) -> ExternResult<()> {
    for (kind, value, link_type) in index {
        // An empty value would link every such record to one shared address.
        if value.is_empty() || value == "null" || value == "\"\"" { continue; }
        create_link(index_base(kind, &value)?, target.clone(), link_type, ())?;
    }
    Ok(())
}

fn remove_index(index: Vec<Index>, target: &ActionHash) -> ExternResult<()> {
    let me = agent_info()?.agent_initial_pubkey;
    let target = AnyLinkableHash::from(target.clone());
    for (kind, value, link_type) in index {
        for link in get_links(LinkQuery::try_new(index_base(kind, &value)?, link_type)?, GetStrategy::default())? {
            // Only a link's author may delete it, and only the record's author's links count (see index_records).
            if link.target == target && link.author == me { delete_link(link.create_link_hash, GetOptions::default())?; }
        }
    }
    Ok(())
}

/// The live records under one index address, newest first. A link counts only when the record's own author made it: anyone
/// can add an `AllAvatars` link, and such a link must not stop a listing or put an old version in place of the newest.
fn index_records(kind: &str, value: &str, link_type: LinkTypes) -> ExternResult<Vec<Record>> {
    let base = index_base(kind, value)?;
    let mut links = get_links(LinkQuery::try_new(base.clone(), link_type)?, GetStrategy::default())?;
    links.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    indexed_records(links, &base, link_type)
}

/// The records these links point at that belong under this index address: one of the record's own index entries has it.
fn indexed_records(links: Vec<Link>, base: &EntryHash, link_type: LinkTypes) -> ExternResult<Vec<Record>> {
    let mut records = records_of(links)?;
    records.retain(|record| belongs_under(record, base, link_type));
    Ok(records)
}

fn belongs_under(record: &Record, base: &EntryHash, link_type: LinkTypes) -> bool {
    let wanted = std::mem::discriminant(&link_type);
    // A record that can't be read belongs nowhere, and must not stop the listing.
    index_of(record).map_or(false, |index| index.iter().any(|(kind, value, link_type)| {
        std::mem::discriminant(link_type) == wanted && index_base(kind, value).map_or(false, |own| &own == base)
    }))
}

/// The live records these links point at, in the links' order, without the ones linked by someone else.
fn records_of(links: Vec<Link>) -> ExternResult<Vec<Record>> {
    let (mut authors, mut inputs) = (Vec::new(), Vec::new());
    for link in links {
        let Ok(hash) = ActionHash::try_from(link.target) else { continue };
        authors.push(link.author);
        inputs.push(GetInput::new(hash.into(), GetOptions::default()));
    }
    if inputs.is_empty() { return Ok(Vec::new()); }
    Ok(HDK.with(|hdk| hdk.borrow().get(inputs))?.into_iter().zip(authors)
        .filter_map(|(record, author)| record.filter(|record| record.action().author() == &author))
        .collect())
}

/// The newest version each author has of each record under an index address, oldest first. Data written before updates
/// removed their old index entries still has several versions linked, so they are reduced here. Authors are kept apart, so
/// another agent's record under the same id never takes the place of yours.
fn linked_records(kind: &str, value: &str, link_type: LinkTypes) -> ExternResult<Vec<Record>> {
    let mut records = newest_versions(index_records(kind, value, link_type)?)?;
    records.sort_by_key(|record| record.action().timestamp());
    Ok(records)
}

/// Keeps the first record of each author and id, so give it the newest first.
fn newest_versions(newest_first: Vec<Record>) -> ExternResult<Vec<Record>> {
    let mut seen = std::collections::HashSet::new();
    let mut records = Vec::new();
    for record in newest_first {
        let identity = index_of(&record)?.into_iter().next().map(|(_, id, _)| (record.action().author().clone(), id));
        if identity.map_or(true, |identity| seen.insert(identity)) { records.push(record); }
    }
    Ok(records)
}

/// Where a page ended. Links made in the same microsecond are told apart by their hash.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PageCursor { pub timestamp: Timestamp, pub link: ActionHash }

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PageInput {
    /// Index entries read for one page, 1 to 1000.
    pub limit: u32,
    /// The `next` of the page before. None starts with the newest.
    #[serde(default)]
    pub after: Option<PageCursor>,
    /// Leaves out what was last saved before this time.
    #[serde(default)]
    pub since: Option<Timestamp>,
}

/// `next` is None on the last page. A page can hold fewer records than the limit and still have a `next`.
#[derive(Serialize, Deserialize, Debug)]
pub struct RecordPage { pub records: Vec<Record>, pub next: Option<PageCursor> }

const MAX_PAGE: u32 = 1000;

/// One page of the records under an index address, newest first. Only this page's records are read. Data written before
/// updates removed their old index entries can show an old version on a later page than its newest one.
fn record_page(kind: &str, value: &str, link_type: LinkTypes, input: PageInput) -> ExternResult<RecordPage> {
    if input.limit == 0 || input.limit > MAX_PAGE {
        return Err(wasm_error!(WasmErrorInner::Guest(format!("the page limit must be 1 to {MAX_PAGE}"))));
    }
    let base = index_base(kind, value)?;
    let mut links = get_links(LinkQuery::try_new(base.clone(), link_type)?, GetStrategy::default())?;
    links.retain(|link| input.since.map_or(true, |since| link.timestamp >= since)
        && input.after.as_ref().map_or(true, |after| (link.timestamp, &link.create_link_hash) < (after.timestamp, &after.link)));
    links.sort_by(|a, b| (b.timestamp, &b.create_link_hash).cmp(&(a.timestamp, &a.create_link_hash)));
    let more = links.len() > input.limit as usize;
    links.truncate(input.limit as usize);
    let next = links.last().filter(|_| more)
        .map(|link| PageCursor { timestamp: link.timestamp, link: link.create_link_hash.clone() });
    Ok(RecordPage { records: newest_versions(indexed_records(links, &base, link_type)?)?, next })
}

/// The newest record under an index address that this agent wrote: the only kind it can delete.
fn own_latest(kind: &str, value: &str, link_type: LinkTypes) -> ExternResult<Option<Record>> {
    let me = agent_info()?.agent_initial_pubkey;
    Ok(linked_records(kind, value, link_type)?.into_iter().filter(|record| record.action().author() == &me).last())
}

fn latest(kind: &str, value: &str, link_type: LinkTypes) -> ExternResult<Option<Record>> {
    Ok(index_records(kind, value, link_type)?.into_iter().next())
}

/// Updates a record and moves its index entries to the new version.
fn update_indexed(original: ActionHash, entry: &EntryTypes, index: Vec<Index>) -> ExternResult<Record> {
    let old = match get(original.clone(), GetOptions::default())? {
        Some(record) => index_of(&record)?,
        None => Vec::new(),
    };
    let hash = update_entry(original.clone(), entry)?;
    remove_index(old, &original)?;
    add_index(index, hash.clone())?;
    get(hash, GetOptions::default())?.ok_or_else(|| wasm_error!(WasmErrorInner::Guest("updated record unavailable".into())))
}

fn wallet_field_contains_credentials(field: &Value) -> ExternResult<bool> {
    let decoded;
    let field = match field {
        Value::String(text) if text.trim().is_empty() => return Ok(false),
        Value::String(text) => {
            decoded = serde_json::from_str(text)
                .map_err(|_| wasm_error!(WasmErrorInner::Guest("invalid provider wallet JSON".into())))?;
            &decoded
        }
        other => other,
    };

    let mut pending = vec![field];
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(values) => pending.extend(values),
            Value::Object(fields) => {
                for (key, value) in fields {
                    let credential = ["privateKey", "private_key", "secretRecoveryPhrase", "secret_recovery_phrase"]
                        .iter()
                        .any(|name| key.eq_ignore_ascii_case(name));
                    if credential && !value.is_null() && value.as_str() != Some("") {
                        return Ok(true);
                    }
                    pending.push(value);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

fn require_public_avatar_wallets(avatar: &Avatar) -> ExternResult<()> {
    for key in ["provider_wallets", "providerWallets", "ProviderWallets"] {
        if let Some(field) = avatar.fields.get(key) {
            if wallet_field_contains_credentials(field)? {
                return Err(wasm_error!(WasmErrorInner::Guest(
                    "HoloOASIS public avatar entries cannot store wallet signing credentials".into()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod public_avatar_wallet_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checks_structured_and_serialized_wallets() {
        let private_key = json!({ "HoloOASIS": [{ "PrivateKey": "synthetic-only" }] });
        let recovery = json!({ "HoloOASIS": [{ "secret_recovery_phrase": "synthetic-only" }] });
        for wallets in [private_key, recovery] {
            assert!(wallet_field_contains_credentials(&wallets).unwrap());
            assert!(wallet_field_contains_credentials(&Value::String(wallets.to_string())).unwrap());
        }

        let public = json!({ "HoloOASIS": [{ "WalletAddress": "public-test-address", "privateKey": null, "SecretRecoveryPhrase": "" }] });
        assert!(!wallet_field_contains_credentials(&public).unwrap());
        assert!(!wallet_field_contains_credentials(&Value::String(public.to_string())).unwrap());
        assert!(wallet_field_contains_credentials(&Value::String("{".into())).is_err());
    }
}

fn create_avatar_record(avatar: Avatar) -> ExternResult<Record> {
    require_public_avatar_wallets(&avatar)?;
    let hash = create_entry(EntryTypes::Avatar(avatar.clone()))?;
    add_index(avatar_index(&avatar), hash.clone())?;
    get(hash, GetOptions::default())?.ok_or_else(|| wasm_error!(WasmErrorInner::Guest("created avatar unavailable".into())))
}
#[hdk_extern] pub fn create_entry_avatar(avatar: Avatar) -> ExternResult<Record> { create_avatar_record(avatar) }
#[hdk_extern] pub fn create_avatar(avatar: Avatar) -> ExternResult<Record> { create_avatar_record(avatar) }
#[hdk_extern] pub fn get_entry_avatar(hash: ActionHash) -> ExternResult<Option<Record>> { get(hash, GetOptions::default()) }
#[hdk_extern] pub fn get_avatar_by_id(value: String) -> ExternResult<Option<Record>> { latest("avatar-id", &value, LinkTypes::AvatarById) }
#[hdk_extern] pub fn get_avatar_by_username(value: String) -> ExternResult<Option<Record>> { latest("avatar-username", &value, LinkTypes::AvatarByUsername) }
#[hdk_extern] pub fn get_avatar_by_email(value: String) -> ExternResult<Option<Record>> { latest("avatar-email", &value, LinkTypes::AvatarByEmail) }
// Every author's newest record, oldest first, so a caller can keep the ones written by agents it trusts.
#[hdk_extern] pub fn get_avatars_by_id(value: String) -> ExternResult<Vec<Record>> { linked_records("avatar-id", &value, LinkTypes::AvatarById) }
#[hdk_extern] pub fn get_avatars_by_username(value: String) -> ExternResult<Vec<Record>> { linked_records("avatar-username", &value, LinkTypes::AvatarByUsername) }
#[hdk_extern] pub fn get_avatars_by_email(value: String) -> ExternResult<Vec<Record>> { linked_records("avatar-email", &value, LinkTypes::AvatarByEmail) }
#[hdk_extern] pub fn get_all_avatars(_: ()) -> ExternResult<Vec<Record>> { linked_records("avatars", "all", LinkTypes::AllAvatars) }
#[hdk_extern] pub fn get_avatars_page(v: PageInput) -> ExternResult<RecordPage> { record_page("avatars", "all", LinkTypes::AllAvatars, v) }

#[derive(Serialize, Deserialize, Debug)]
pub struct UpdateAvatarInput { pub original_action_hash: ActionHash, pub updated_entry: Avatar }
#[hdk_extern]
pub fn update_entry_avatar(input: UpdateAvatarInput) -> ExternResult<Record> {
    require_public_avatar_wallets(&input.updated_entry)?;
    let index = avatar_index(&input.updated_entry);
    update_indexed(input.original_action_hash, &EntryTypes::Avatar(input.updated_entry), index)
}

/// Deletes a record and every other version of it that is still indexed, so a delete can't bring an older version back.
fn delete_record(hash: ActionHash) -> ExternResult<Record> {
    let record = get(hash.clone(), GetOptions::default())?
        .ok_or_else(|| wasm_error!(WasmErrorInner::Guest("record not found".into())))?;
    let mut versions = vec![record.clone()];
    if let Some((kind, id, link_type)) = index_of(&record)?.into_iter().next() {
        for other in index_records(kind, &id, link_type)? {
            if other.action_address() == &hash { continue; }
            // Only your own records can be deleted; another agent's record under the same id stays.
            if other.action().author() == record.action().author() { versions.push(other); }
        }
    }
    for version in versions {
        let target = version.action_address().clone();
        remove_index(index_of(&version)?, &target)?;
        delete_entry(target)?;
    }
    Ok(record)
}
fn delete_latest(kind: &str, value: &str, link_type: LinkTypes) -> ExternResult<Record> {
    let record = own_latest(kind, value, link_type)?.ok_or_else(|| wasm_error!(WasmErrorInner::Guest("record not found".into())))?;
    delete_record(record.action_address().clone())
}
#[hdk_extern] pub fn delete_entry_avatar(hash: ActionHash) -> ExternResult<Record> { delete_record(hash) }
#[hdk_extern]
pub fn delete_avatar_by_id(id: String) -> ExternResult<Record> {
    let avatar = own_latest("avatar-id", &id, LinkTypes::AvatarById)?
        .ok_or_else(|| wasm_error!(WasmErrorInner::Guest("avatar not found".into())))?;
    if let Some(detail) = own_latest("detail-id", &id, LinkTypes::AvatarDetailById)? {
        delete_record(detail.action_address().clone())?;
    }
    delete_record(avatar.action_address().clone())
}
#[hdk_extern] pub fn delete_avatar_by_username(v: String) -> ExternResult<Record> { delete_latest("avatar-username", &v, LinkTypes::AvatarByUsername) }
#[hdk_extern] pub fn delete_avatar_by_email(v: String) -> ExternResult<Record> { delete_latest("avatar-email", &v, LinkTypes::AvatarByEmail) }

fn create_avatar_detail_record(detail: AvatarDetail) -> ExternResult<Record> {
    let hash = create_entry(EntryTypes::AvatarDetail(detail.clone()))?;
    add_index(detail_index(&detail), hash.clone())?;
    get(hash, GetOptions::default())?.ok_or_else(|| wasm_error!(WasmErrorInner::Guest("created avatar detail unavailable".into())))
}
#[hdk_extern] pub fn create_entry_avatar_detail(v: AvatarDetail) -> ExternResult<Record> { create_avatar_detail_record(v) }
#[hdk_extern] pub fn get_entry_avatar_detail(hash: ActionHash) -> ExternResult<Option<Record>> { get(hash, GetOptions::default()) }
#[hdk_extern] pub fn get_avatar_detail_by_id(v: String) -> ExternResult<Option<Record>> { latest("detail-id", &v, LinkTypes::AvatarDetailById) }
#[hdk_extern] pub fn get_avatar_detail_by_username(v: String) -> ExternResult<Option<Record>> { latest("detail-username", &v, LinkTypes::AvatarDetailByUsername) }
#[hdk_extern] pub fn get_avatar_detail_by_email(v: String) -> ExternResult<Option<Record>> { latest("detail-email", &v, LinkTypes::AvatarDetailByEmail) }
#[hdk_extern] pub fn get_avatar_details_by_id(v: String) -> ExternResult<Vec<Record>> { linked_records("detail-id", &v, LinkTypes::AvatarDetailById) }
#[hdk_extern] pub fn get_avatar_details_by_username(v: String) -> ExternResult<Vec<Record>> { linked_records("detail-username", &v, LinkTypes::AvatarDetailByUsername) }
#[hdk_extern] pub fn get_avatar_details_by_email(v: String) -> ExternResult<Vec<Record>> { linked_records("detail-email", &v, LinkTypes::AvatarDetailByEmail) }
#[hdk_extern] pub fn get_all_avatar_details(_: ()) -> ExternResult<Vec<Record>> { linked_records("details", "all", LinkTypes::AllAvatarDetails) }
#[hdk_extern] pub fn get_avatar_details_page(v: PageInput) -> ExternResult<RecordPage> { record_page("details", "all", LinkTypes::AllAvatarDetails, v) }
#[derive(Serialize, Deserialize, Debug)]
pub struct UpdateAvatarDetailInput { pub original_action_hash: ActionHash, pub updated_entry: AvatarDetail }
#[hdk_extern] pub fn update_entry_avatar_detail(v: UpdateAvatarDetailInput) -> ExternResult<Record> { let index = detail_index(&v.updated_entry); update_indexed(v.original_action_hash, &EntryTypes::AvatarDetail(v.updated_entry), index) }
#[hdk_extern] pub fn delete_entry_avatar_detail(hash: ActionHash) -> ExternResult<Record> { delete_record(hash) }

/// Makes a link the way another agent's own build could, `AllHolons` under the holon list and `AllAvatars` anywhere else.
/// Only in the test build, never in the released app.
#[cfg(feature = "test_links")]
#[hdk_extern]
pub fn test_add_link(input: (String, AnyLinkableHash, String)) -> ExternResult<ActionHash> {
    let (path, target, tag) = input;
    let link_type = if path == "oasis.holons.all" { LinkTypes::AllHolons } else { LinkTypes::AllAvatars };
    create_link(Path::from(path).path_entry_hash()?, target, link_type, LinkTag::new(tag.into_bytes()))
}

fn value_key(value: &Value) -> String { value.to_string() }
fn create_holon_record(holon: Holon) -> ExternResult<Record> {
    let hash = create_entry(EntryTypes::Holon(holon.clone()))?;
    add_index(holon_index(&holon), hash.clone())?;
    get(hash, GetOptions::default())?.ok_or_else(|| wasm_error!(WasmErrorInner::Guest("created holon unavailable".into())))
}
#[hdk_extern] pub fn create_entry_holon(v: Holon) -> ExternResult<Record> { create_holon_record(v) }
#[hdk_extern] pub fn get_entry_holon(hash: ActionHash) -> ExternResult<Option<Record>> { get(hash, GetOptions::default()) }
#[hdk_extern] pub fn get_holon_by_id(v: String) -> ExternResult<Option<Record>> { latest("holon-id", &v, LinkTypes::HolonById) }
#[hdk_extern] pub fn get_holons_by_id(v: String) -> ExternResult<Vec<Record>> { linked_records("holon-id", &v, LinkTypes::HolonById) }
#[hdk_extern] pub fn get_holon_by_provider_key(v: String) -> ExternResult<Option<Record>> { latest("holon-provider", &v, LinkTypes::HolonByProviderKey) }
#[hdk_extern] pub fn get_holon_by_custom_key(v: String) -> ExternResult<Option<Record>> { latest("holon-custom", &v, LinkTypes::HolonByCustomKey) }
#[hdk_extern] pub fn get_holon_by_meta_data(v: String) -> ExternResult<Option<Record>> { latest("holon-metadata", &v, LinkTypes::HolonByMetadata) }
#[hdk_extern] pub fn get_holons_for_parent_by_id(v: String) -> ExternResult<Vec<Record>> { linked_records("holon-parent", &format!("\"{v}\""), LinkTypes::HolonByParentId) }
#[hdk_extern] pub fn get_holons_for_parent_by_provider_key(v: String) -> ExternResult<Vec<Record>> { linked_records("holon-provider", &v, LinkTypes::HolonByProviderKey) }
#[hdk_extern] pub fn get_holons_for_parent_by_custom_key(v: String) -> ExternResult<Vec<Record>> { linked_records("holon-custom", &v, LinkTypes::HolonByCustomKey) }
#[hdk_extern] pub fn get_holons_for_parent_by_meta_data(v: String) -> ExternResult<Vec<Record>> { linked_records("holon-metadata", &v, LinkTypes::HolonByMetadata) }
#[hdk_extern] pub fn get_all_holons(_: ()) -> ExternResult<Vec<Record>> { linked_records("holons", "all", LinkTypes::AllHolons) }
#[hdk_extern] pub fn get_holons_page(v: PageInput) -> ExternResult<RecordPage> { record_page("holons", "all", LinkTypes::AllHolons, v) }
#[hdk_extern] pub fn save_all_holons(values: Vec<Holon>) -> ExternResult<Vec<Record>> { values.into_iter().map(create_holon_record).collect() }
#[derive(Serialize, Deserialize, Debug)]
pub struct UpdateHolonInput { pub original_action_hash: ActionHash, pub updated_entry: Holon }
#[hdk_extern] pub fn update_entry_holon(v: UpdateHolonInput) -> ExternResult<Record> { let index = holon_index(&v.updated_entry); update_indexed(v.original_action_hash, &EntryTypes::Holon(v.updated_entry), index) }
#[hdk_extern] pub fn delete_entry_holon(hash: ActionHash) -> ExternResult<Record> { delete_record(hash) }
#[hdk_extern] pub fn delete_holon_by_id(v: String) -> ExternResult<Record> { delete_latest("holon-id", &v, LinkTypes::HolonById) }
#[hdk_extern] pub fn delete_holon_by_provider_key(v: String) -> ExternResult<Record> { delete_latest("holon-provider", &v, LinkTypes::HolonByProviderKey) }
#[hdk_extern] pub fn delete_holon_by_custom_key(v: String) -> ExternResult<Record> { delete_latest("holon-custom", &v, LinkTypes::HolonByCustomKey) }
#[hdk_extern] pub fn delete_holon_by_meta_data(v: String) -> ExternResult<Record> { delete_latest("holon-metadata", &v, LinkTypes::HolonByMetadata) }

// HoloNET ORM collections (HoloNETCollection / HoloNETObservableCollection). Coordinator-only: membership is a link from
// an anchor path to each avatar's action hash, reusing the AllAvatars link type so the integrity zome (and DNA hash) is unchanged.
fn collection_base(anchor: &str) -> ExternResult<EntryHash> {
    index_base("avatar-collection", if anchor.trim().is_empty() { "default" } else { anchor })
}
#[derive(Serialize, Deserialize, Debug)]
pub struct AvatarCollectionInput { pub collection_anchor: String, pub entry_action_hash: ActionHash }
#[derive(Serialize, Deserialize, Debug)]
pub struct AvatarCollectionBatchInput {
    pub collection_anchor: String,
    #[serde(default)] pub added: Vec<Avatar>,
    #[serde(default)] pub removed: Vec<ActionHash>,
    #[serde(default)] pub updated: Vec<UpdateAvatarInput>,
}
/// Follows updates, and updates of updates, to the newest version.
fn newest_version(mut hash: ActionHash) -> ExternResult<ActionHash> {
    while let Some(Details::Record(details)) = get_details(hash.clone(), GetOptions::default())? {
        match details.updates.iter().max_by_key(|update| update.action().timestamp()) {
            Some(update) => hash = update.as_hash().clone(),
            None => break,
        }
    }
    Ok(hash)
}
#[hdk_extern]
pub fn get_avatar_collection(collection_anchor: String) -> ExternResult<Vec<Record>> {
    let links = get_links(LinkQuery::try_new(collection_base(&collection_anchor)?, LinkTypes::AllAvatars)?, GetStrategy::default())?;
    let mut records = Vec::new();
    for link in links {
        // Anyone can add a link here, so one that does not point at a record is passed over.
        let Ok(hash) = ActionHash::try_from(link.target) else { continue };
        // Follow updates so the collection always returns each avatar's latest version.
        if let Some(record) = get(newest_version(hash)?, GetOptions::default())? { records.push(record); }
    }
    records.sort_by_key(|record| record.action().timestamp());
    Ok(records)
}
#[hdk_extern]
pub fn add_avatar_to_collection(input: AvatarCollectionInput) -> ExternResult<()> {
    create_link(collection_base(&input.collection_anchor)?, input.entry_action_hash, LinkTypes::AllAvatars, ())?;
    Ok(())
}
#[hdk_extern]
pub fn remove_avatar_from_collection(input: AvatarCollectionInput) -> ExternResult<()> {
    // The caller holds the hash of whichever version it last saw; the link holds the one that was added.
    let target = newest_version(input.entry_action_hash)?;
    let me = agent_info()?.agent_initial_pubkey;
    let (mut removed, mut others) = (false, false);
    for link in get_links(LinkQuery::try_new(collection_base(&input.collection_anchor)?, LinkTypes::AllAvatars)?, GetStrategy::default())? {
        let Ok(linked) = ActionHash::try_from(link.target) else { continue };
        if newest_version(linked)? != target { continue; }
        if link.author == me { delete_link(link.create_link_hash, GetOptions::default())?; removed = true; } else { others = true; }
    }
    // Only the agent that added it can take it out again.
    if others && !removed {
        return Err(wasm_error!(WasmErrorInner::Guest("another agent added this avatar to the collection".into())));
    }
    Ok(())
}
#[hdk_extern]
pub fn batch_update_avatar_collection(input: AvatarCollectionBatchInput) -> ExternResult<Vec<Record>> {
    let mut saved = Vec::new();
    for avatar in input.added {
        let record = create_avatar_record(avatar)?;
        add_avatar_to_collection(AvatarCollectionInput { collection_anchor: input.collection_anchor.clone(), entry_action_hash: record.action_address().clone() })?;
        saved.push(record);
    }
    for hash in input.removed {
        remove_avatar_from_collection(AvatarCollectionInput { collection_anchor: input.collection_anchor.clone(), entry_action_hash: hash })?;
    }
    for update in input.updated { saved.push(update_entry_avatar(update)?); }
    Ok(saved)
}
