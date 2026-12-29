use hdk::prelude::*;
use oasis_integrity::*;

fn operation_path(operation_id: &str) -> Path {
    Path::from(format!("hyperdrive.operations.{}", operation_id))
}

fn entity_path(mutation: &HyperDriveMutation) -> Path {
    Path::from(format!("hyperdrive.entities.{}.{}.{}",
        mutation.avatar_id, mutation.entity_type, mutation.entity_id))
}

/// This agent's own link for an operation, if it has one. An operation id copied by another agent never stands in for it.
fn own_operation(operation_id: &str) -> ExternResult<Option<Link>> {
    let me = agent_info()?.agent_initial_pubkey;
    Ok(operation_links(operation_id)?.into_iter().find(|link| link.author == me))
}

fn operation_links(operation_id: &str) -> ExternResult<Vec<Link>> {
    let mut links = get_links(LinkQuery::try_new(operation_path(operation_id).path_entry_hash()?,
        LinkTypes::HyperDriveOperations)?, GetStrategy::default())?;
    links.sort_by_key(|link| link.timestamp);
    Ok(links)
}

/// Atomically appends a replicated mutation and its two immutable indexes to the
/// caller's source chain. Replays return the original record without appending actions.
#[hdk_extern]
pub fn apply_hyperdrive_mutation(mutation: HyperDriveMutation) -> ExternResult<Record> {
    let op_path = operation_path(&mutation.operation_id);
    if let Some(link) = own_operation(&mutation.operation_id)? {
        let action_hash = ActionHash::try_from(link.target)
            .map_err(|_| wasm_error!(WasmErrorInner::Guest(
                "HyperDrive operation index target is not an action hash".to_string())))?;
        let record = get(action_hash, GetOptions::default())?.ok_or(wasm_error!(
            WasmErrorInner::Guest("Indexed HyperDrive mutation is unavailable".to_string())))?;
        let stored: HyperDriveMutation = record.entry().to_app_option()
            .map_err(|error| wasm_error!(error))?
            .ok_or(wasm_error!(WasmErrorInner::Guest(
                "Indexed HyperDrive action has no mutation entry".to_string())))?;
        if stored != mutation {
            return Err(wasm_error!(WasmErrorInner::Guest(
                "HyperDrive operation ID is already bound to a different mutation".to_string())));
        }
        return Ok(record);
    }

    let entity_index = entity_path(&mutation);
    let action_hash = create_entry(EntryTypes::HyperDriveMutation(mutation))?;
    create_link(op_path.path_entry_hash()?, action_hash.clone(),
        LinkTypes::HyperDriveOperations, ())?;
    create_link(entity_index.path_entry_hash()?, action_hash.clone(),
        LinkTypes::HyperDriveEntityVersions, ())?;
    get(action_hash, GetOptions::default())?.ok_or(wasm_error!(
        WasmErrorInner::Guest("New HyperDrive mutation is unavailable".to_string())))
}

#[hdk_extern]
pub fn get_hyperdrive_mutation(operation_id: String) -> ExternResult<Option<Record>> {
    let link = match own_operation(&operation_id)? {
        Some(link) => Some(link),
        None => operation_links(&operation_id)?.into_iter().next(),
    };
    match link {
        Some(link) => {
            let action_hash = ActionHash::try_from(link.target)
                .map_err(|_| wasm_error!(WasmErrorInner::Guest(
                    "HyperDrive operation index target is not an action hash".to_string())))?;
            get(action_hash, GetOptions::default())
        },
        None => Ok(None),
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct HyperDriveEntityInput {
    pub avatar_id: String,
    pub entity_type: String,
    pub entity_id: String,
}

#[hdk_extern]
pub fn get_latest_hyperdrive_entity(input: HyperDriveEntityInput) -> ExternResult<Option<Record>> {
    let mutation = HyperDriveMutation {
        operation_id: String::new(), avatar_id: input.avatar_id,
        entity_id: input.entity_id, entity_type: input.entity_type,
        kind: 0, version_id: String::new(), payload_json: None,
    };
    let latest = get_links(LinkQuery::try_new(entity_path(&mutation).path_entry_hash()?,
        LinkTypes::HyperDriveEntityVersions)?, GetStrategy::default())?.into_iter()
        .max_by(|a, b| a.timestamp.cmp(&b.timestamp));
    match latest {
        Some(link) => {
            let action_hash = ActionHash::try_from(link.target)
                .map_err(|_| wasm_error!(WasmErrorInner::Guest(
                    "HyperDrive entity index target is not an action hash".to_string())))?;
            get(action_hash, GetOptions::default())
        },
        None => Ok(None),
    }
}

// Committed holon replicas. The order of versions comes only from the lineage they carry, never from timestamps: a late
// older save cannot replace a newer version or bring back a deleted record. A delete keeps its version as the head for good;
// only a save that names it as its predecessor restores the record.

const REPLICA: &str = "holon-replica";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HolonReplica {
    pub operation_id: String,
    pub avatar_id: String,
    pub entity_id: String,
    pub version_id: String,
    /// Empty for a holon's first version.
    pub previous_version_id: String,
    pub version: u32,
    pub deleted: bool,
    /// The holon, or for a delete whatever the source sends with it.
    pub payload_json: String,
}

fn replica_path(entity_id: &str) -> Path {
    Path::from(format!("hyperdrive.replicas.{}", entity_id))
}

/// The newest version this host holds. Each host has its own data set, so only its own writes count.
#[hdk_extern]
pub fn get_holon_replica_head(entity_id: String) -> ExternResult<Option<HolonReplica>> {
    let me = agent_info()?.agent_initial_pubkey;
    let links = get_links(LinkQuery::try_new(replica_path(&entity_id).path_entry_hash()?,
        LinkTypes::HyperDriveEntityVersions)?, GetStrategy::Local)?;
    // The tag holds the version, so only the newest record is read however many versions there are.
    let Some(link) = links.into_iter().filter(|link| link.author == me).max_by(|a, b| a.tag.0.cmp(&b.tag.0)) else {
        return Ok(None);
    };
    let action_hash = ActionHash::try_from(link.target)
        .map_err(|_| wasm_error!(WasmErrorInner::Guest("Replica index target is not an action hash".to_string())))?;
    let record = get(action_hash, GetOptions::local())?.ok_or(wasm_error!(
        WasmErrorInner::Guest("Indexed holon replica is unavailable".to_string())))?;
    let entry: HyperDriveMutation = record.entry().to_app_option()
        .map_err(|error| wasm_error!(error))?
        .ok_or(wasm_error!(WasmErrorInner::Guest("Holon replica has no entry".to_string())))?;
    serde_json::from_str(entry.payload_json.as_deref().unwrap_or_default()).map(Some)
        .map_err(|error| wasm_error!(WasmErrorInner::Guest(error.to_string())))
}

/// Writes the replica only if it is the next version of what this host holds. Returns true when written and false when exactly
/// this version is already held. Two calls at once cannot both write: the second finds the source chain moved and fails.
#[hdk_extern]
pub fn apply_holon_replica(replica: HolonReplica) -> ExternResult<bool> {
    let next = match get_holon_replica_head(replica.entity_id.clone())? {
        Some(held) if held.version_id == replica.version_id && held.version == replica.version
            && held.deleted == replica.deleted && held.payload_json == replica.payload_json => return Ok(false),
        Some(held) => replica.previous_version_id == held.version_id && Some(replica.version) == held.version.checked_add(1),
        None => replica.version == 1 && replica.previous_version_id.is_empty(),
    };
    if !next {
        return Err(wasm_error!(WasmErrorInner::Guest("COSMIC_REPLICA_LINEAGE_CONFLICT".to_string())));
    }
    let payload = serde_json::to_string(&replica)
        .map_err(|error| wasm_error!(WasmErrorInner::Guest(error.to_string())))?;
    let path = replica_path(&replica.entity_id);
    let tag = LinkTag::new(replica.version.to_be_bytes().to_vec());
    let action_hash = create_entry(EntryTypes::HyperDriveMutation(HyperDriveMutation {
        operation_id: replica.operation_id,
        avatar_id: replica.avatar_id,
        entity_id: replica.entity_id,
        entity_type: REPLICA.to_string(),
        kind: u8::from(replica.deleted),
        version_id: replica.version_id,
        payload_json: Some(payload),
    }))?;
    create_link(path.path_entry_hash()?, action_hash, LinkTypes::HyperDriveEntityVersions, tag)?;
    Ok(true)
}
