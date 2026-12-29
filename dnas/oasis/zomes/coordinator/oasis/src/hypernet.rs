//! HoloNET HyperNET: real-time peer-to-peer sessions (e.g. multiplayer games).
//!
//! Players join a named session; membership is a link from the session's anchor path to each player's agent key (tag =
//! player name). Messages go straight from agent to agent as Holochain *remote signals*: nothing is written to the
//! source chain or the DHT, which is what keeps them fast. Each receiving cell hands the message to its client
//! (HoloNET) with `emit_signal`. Coordinator-only, so the DNA hash (and existing data) is unchanged.

use hdk::prelude::*;
use oasis_integrity::*;

/// What every HyperNET signal looks like when it reaches a client (kind = "joined" | "left" | "message").
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HyperNETSignal {
    pub hypernet: bool,
    pub kind: String,
    pub session: String,
    pub from: AgentPubKey,
    pub player_name: String,
    pub payload: Option<serde_bytes::ByteBuf>,
    pub sent_at: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HyperNETPeer {
    pub agent: AgentPubKey,
    pub player_name: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct HyperNETJoinInput {
    pub session: String,
    pub player_name: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct HyperNETSendInput {
    pub session: String,
    pub payload: serde_bytes::ByteBuf,
    /// Only these players (None = everyone else in the session).
    #[serde(default)]
    pub to: Option<Vec<AgentPubKey>>,
}

pub(crate) fn session_base(session: &str) -> ExternResult<EntryHash> {
    Path::from(format!("hypernet.session.{}", session.replace('.', "_dot_").replace('/', "_slash_"))).path_entry_hash()
}

pub(crate) fn session_links(session: &str) -> ExternResult<Vec<Link>> {
    // Reuses an existing link type so the integrity zome (and the DNA hash) doesn't change; the base path keeps
    // these links apart from everything else.
    let mut links = get_links(LinkQuery::try_new(session_base(session)?, LinkTypes::AllAvatars)?, GetStrategy::Network)?;
    // Agents announce themselves only. A link one agent made for another is false, and that agent could not delete it.
    links.retain(|link| link.target == AnyLinkableHash::from(link.author.clone()));
    Ok(links)
}

fn now_micros() -> ExternResult<i64> {
    Ok(sys_time()?.as_micros())
}

/// A membership link counts for this long. Nobody else can delete the link of a player who crashed, so it has to run out.
#[cfg(not(feature = "test_links"))]
pub(crate) const MEMBERSHIP_MICROS: i64 = 60 * 60 * 1_000_000;
/// Short enough for a conductor test to wait for it. Never in a released build.
#[cfg(feature = "test_links")]
pub(crate) const MEMBERSHIP_MICROS: i64 = 40 * 1_000_000;
/// Listing a session renews your own link once it is this old. Clients list every few seconds (ONET: every minute).
const RENEW_AFTER_MICROS: i64 = MEMBERSHIP_MICROS / 2;

/// The difference counts both ways, so a link dated far in the future does not last for ever.
fn is_current(joined: Timestamp, now: Timestamp) -> bool {
    joined.as_micros().abs_diff(now.as_micros()) < MEMBERSHIP_MICROS as u64
}

fn needs_renewing(joined: Timestamp, now: Timestamp) -> bool {
    joined.as_micros().abs_diff(now.as_micros()) >= RENEW_AFTER_MICROS as u64
}

fn tag_text(tag: &LinkTag) -> String {
    String::from_utf8(tag.0.clone()).unwrap_or_default()
}

/// Everyone but `me` whose membership is current, each once, by their newest link.
pub(crate) fn others_in(links: &[Link], me: &AgentPubKey, now: Timestamp) -> Vec<HyperNETPeer> {
    let mut current: Vec<&Link> = links.iter().filter(|link| link.author != *me && is_current(link.timestamp, now)).collect();
    current.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    let mut seen = HashSet::new();
    current
        .into_iter()
        .filter(|link| seen.insert(link.author.clone()))
        .map(|link| HyperNETPeer { agent: link.author.clone(), player_name: tag_text(&link.tag) })
        .collect()
}

/// Make `tag` this agent's one membership link in the session. `links` is the session as just read.
pub(crate) fn announce(session: &str, me: &AgentPubKey, tag: LinkTag, links: &[Link]) -> ExternResult<()> {
    for link in links.iter().filter(|link| link.author == *me) {
        delete_link(link.create_link_hash.clone(), GetOptions::default())?;
    }
    create_link(session_base(session)?, me.clone(), LinkTypes::AllAvatars, tag)?;
    Ok(())
}

/// Everyone in the session, you included if you joined it. Renews your own link when it is due.
pub(crate) fn peers(session: &str) -> ExternResult<Vec<HyperNETPeer>> {
    let me = agent_info()?.agent_initial_pubkey;
    let now = sys_time()?;
    let links = session_links(session)?;
    let mut peers = others_in(&links, &me, now);
    if let Some(mine) = links.iter().filter(|link| link.author == me).max_by_key(|link| link.timestamp) {
        if needs_renewing(mine.timestamp, now) {
            announce(session, &me, mine.tag.clone(), &links)?;
        }
        peers.push(HyperNETPeer { player_name: tag_text(&mine.tag), agent: me });
    }
    Ok(peers)
}

pub(crate) fn signal(kind: &str, session: &str, player_name: &str, payload: Option<serde_bytes::ByteBuf>) -> ExternResult<HyperNETSignal> {
    Ok(HyperNETSignal {
        hypernet: true,
        kind: kind.into(),
        session: session.into(),
        from: agent_info()?.agent_initial_pubkey,
        player_name: player_name.into(),
        payload,
        sent_at: now_micros()?,
    })
}

fn others(session: &str) -> ExternResult<Vec<AgentPubKey>> {
    let me = agent_info()?.agent_initial_pubkey;
    Ok(agents(&others_in(&session_links(session)?, &me, sys_time()?)))
}

fn agents(peers: &[HyperNETPeer]) -> Vec<AgentPubKey> {
    peers.iter().map(|peer| peer.agent.clone()).collect()
}

/// Join (or re-join) a session; returns everyone in it, including you. The others get a "joined" signal.
#[hdk_extern]
pub fn hypernet_join(input: HyperNETJoinInput) -> ExternResult<Vec<HyperNETPeer>> {
    let me = agent_info()?.agent_initial_pubkey;
    // One read of the list serves the whole join.
    let links = session_links(&input.session)?;
    announce(&input.session, &me, LinkTag::new(input.player_name.as_bytes().to_vec()), &links)?;

    let mut peers = others_in(&links, &me, sys_time()?);
    if !peers.is_empty() {
        send_to(signal("joined", &input.session, &input.player_name, None)?, agents(&peers))?;
    }
    peers.push(HyperNETPeer { agent: me, player_name: input.player_name });
    Ok(peers)
}

/// Leave a session. The others get a "left" signal.
#[hdk_extern]
pub fn hypernet_leave(session: String) -> ExternResult<()> {
    let me = agent_info()?.agent_initial_pubkey;
    let links = session_links(&session)?;
    let mut player_name = String::new();
    for link in links.iter().filter(|link| link.author == me) {
        player_name = tag_text(&link.tag);
        delete_link(link.create_link_hash.clone(), GetOptions::default())?;
    }
    let targets = agents(&others_in(&links, &me, sys_time()?));
    if !targets.is_empty() {
        send_to(signal("left", &session, &player_name, None)?, targets)?;
    }
    Ok(())
}

/// Everyone currently in a session.
#[hdk_extern]
pub fn hypernet_peers(session: String) -> ExternResult<Vec<HyperNETPeer>> {
    peers(&session)
}

/// Send bytes to the other players (or just `to`). Fire and forget: delivered as remote signals, not stored.
/// Sending does not renew your membership, because it writes nothing. A client that stays longer than an hour has to
/// list the session (`hypernet_peers`) at least every half hour, or the others stop sending to it.
#[hdk_extern]
pub fn hypernet_send(input: HyperNETSendInput) -> ExternResult<u32> {
    let me = agent_info()?.agent_initial_pubkey;
    let targets: Vec<AgentPubKey> = match input.to {
        Some(to) => to.into_iter().filter(|a| *a != me).collect(),
        None => others(&input.session)?,
    };
    let count = targets.len() as u32;
    if count > 0 {
        send_to(signal("message", &input.session, "", Some(input.payload))?, targets)?;
    }
    Ok(count)
}

/// A remote signal arrived from a peer: hand it to this cell's client (HoloNET raises it as an app signal).
#[hdk_extern]
/// The conductor hands over the signal exactly as send_remote_signal encoded it, so take the struct itself
/// (an ExternIO parameter fails to deserialize every real remote signal).
pub fn recv_remote_signal(signal: HyperNETSignal) -> ExternResult<()> {
    emit_signal(signal)
}

/// Lets any peer deliver remote signals to this cell (Holochain requires a grant for recv_remote_signal).
/// Holochain 0.7.1 shape: { tag, constraint, capability: ZomeCall { functions } }.
pub fn grant_remote_signals() -> ExternResult<()> {
    let mut functions = HashSet::new();
    functions.insert((zome_info()?.name, FunctionName("recv_remote_signal".into())));
    create_cap_grant(CapGrantEntry {
        tag: "hypernet-remote-signals".into(),
        constraint: GrantConstraint::Unrestricted,
        capability: Capability::ZomeCall(ZomeCallGrant { functions: GrantedFunctions::Listed(functions) }),
    })?;
    Ok(())
}

/// One send_remote_signal per player: given several agents on the same conductor, Holochain delivers a multi-target
/// signal to only one of them (seen on 0.7.1 with three local agents), so never rely on a multi-target send.
pub(crate) fn send_to(signal: HyperNETSignal, targets: Vec<AgentPubKey>) -> ExternResult<()> {
    for target in targets {
        send_remote_signal(signal.clone(), vec![target])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 60 * 60 * 1_000_000;
    const NOW: i64 = 100 * HOUR;

    fn agent(n: u8) -> AgentPubKey {
        AgentPubKey::from_raw_36(vec![n; 36])
    }

    fn link(from: u8, at: i64, name: &str) -> Link {
        Link {
            author: agent(from),
            base: EntryHash::from_raw_36(vec![0; 36]).into(),
            target: agent(from).into(),
            timestamp: Timestamp::from_micros(at),
            zome_index: 0.into(),
            link_type: 0.into(),
            tag: LinkTag::new(name.as_bytes().to_vec()),
            create_link_hash: ActionHash::from_raw_36(vec![from; 36]),
        }
    }

    fn names(links: &[Link]) -> Vec<String> {
        others_in(links, &agent(1), Timestamp::from_micros(NOW)).into_iter().map(|p| p.player_name).collect()
    }

    #[test]
    fn a_player_who_stopped_renewing_drops_off_the_list() {
        assert_eq!(names(&[link(2, NOW - HOUR + 1, "here"), link(3, NOW - HOUR, "gone")]), vec!["here"]);
    }

    #[test]
    fn a_link_dated_far_ahead_does_not_last_for_ever() {
        assert_eq!(names(&[link(2, NOW + HOUR / 2, "fast clock"), link(3, NOW + HOUR, "forged")]), vec!["fast clock"]);
    }

    #[test]
    fn each_player_is_listed_once_by_their_newest_link_and_never_you() {
        assert_eq!(names(&[link(2, NOW - 20, "old"), link(2, NOW - 10, "new"), link(1, NOW, "me")]), vec!["new"]);
    }

    #[test]
    fn a_link_is_renewed_well_before_it_runs_out() {
        let now = Timestamp::from_micros(NOW);
        assert!(!needs_renewing(Timestamp::from_micros(NOW - HOUR / 2 + 1), now));
        let due = Timestamp::from_micros(NOW - HOUR / 2);
        assert!(needs_renewing(due, now) && is_current(due, now));
    }
}
