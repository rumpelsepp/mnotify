//! `mn export --update`: what is in an archive already, and how it goes
//! together with what the server has now.
//!
//! The archive never loses a message by an update, unless it was deleted:
//! what the account can no longer read, or what the server failed to
//! deliver, stays as it was.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use matrix_sdk::ruma::{OwnedRoomId, RoomId};
use matrix_sdk_crypto::olm::{ExportedRoomKey, InboundGroupSession};
use serde_json::{Value, json};

use super::{ArchivedRoom, is_undecryptable, media_source};

/// The history of one room in the archive, without its predecessors.
#[derive(Default)]
pub(super) struct KnownHistory {
    /// Oldest first and without a gap.
    pub(super) events: Vec<Value>,
    /// Whether it goes back as far as the account could see.
    pub(super) whole: bool,
    /// The room it replaced, according to the archive.
    pub(super) predecessor: Option<OwnedRoomId>,
}

/// How many archived events an update fetches again before it takes the rest
/// for unchanged: events that reached the server late, e.g. from another one
/// that was offline, are sorted in among older ones.
const OVERLAP: usize = 200;

impl KnownHistory {
    /// Whether the server need not be asked for anything older, once it has
    /// delivered `seen` of the known events.
    pub(super) fn reached(&self, seen: usize) -> bool {
        self.whole && seen >= OVERLAP
    }

    /// Together with the `fresh` events, the latest ones of the server
    /// without a gap; `complete` if they go back far enough, else there is
    /// an `error` (`forbidden` if the server refused). Also whether the
    /// result is complete, and the error unless it does not matter.
    ///
    /// If they do not get to the known events, they are dropped: a later
    /// update would take the gap for the history, and an import would never
    /// post what is missing in it.
    pub(super) fn combine(
        self,
        fresh: Vec<Value>,
        complete: bool,
        error: Option<anyhow::Error>,
        forbidden: bool,
    ) -> (Vec<Value>, bool, Option<anyhow::Error>) {
        if self.events.is_empty() {
            return (fresh, complete, error);
        }
        let known_ids = event_ids(&self.events);
        let meet = fresh
            .iter()
            .filter_map(event_id)
            .any(|id| known_ids.contains(id));
        if error.is_some() && !meet {
            if forbidden {
                // Expected after leaving the room (which sliding sync may not
                // have told us); the archive has what there was.
                return (self.events, self.whole, None);
            }
            return (self.events, false, error);
        }
        // An error after that only cost the look for late events.
        let error = error.filter(|_| !self.whole);
        let fresh_ids = event_ids(&fresh);
        let mut events = merge(self.events, fresh);
        apply_redactions(&mut events, &fresh_ids);
        (events, complete || self.whole, error)
    }
}

/// The rooms of the archive to update. Their events are taken out as the
/// export gets to them.
#[derive(Default)]
pub(super) struct Known {
    rooms: Vec<ArchivedRoom>,
}

impl Known {
    pub(super) fn new(rooms: Vec<ArchivedRoom>) -> Self {
        Self { rooms }
    }

    /// The archived room `id` itself, not the one that took its history along.
    pub(super) fn room(&self, id: &RoomId) -> Option<&ArchivedRoom> {
        self.rooms.iter().find(|r| r.room_id == id)
    }

    /// The archived rooms that are not among `ids`.
    pub(super) fn others<'a>(
        &'a self,
        ids: &'a BTreeSet<OwnedRoomId>,
    ) -> impl Iterator<Item = &'a ArchivedRoom> {
        self.rooms.iter().filter(|r| !ids.contains(&r.room_id))
    }

    /// Take out the history of the room `id`, whether it is archived on its
    /// own or as part of a room that replaced it.
    pub(super) fn take(&mut self, id: &RoomId) -> Option<KnownHistory> {
        let room = self
            .rooms
            .iter_mut()
            .find(|r| r.room_id == id || r.predecessors.iter().any(|p| p == id))?;
        let own = room.room_id == id;
        let (events, rest): (Vec<Value>, Vec<Value>) = std::mem::take(&mut room.events)
            .into_iter()
            .partition(|e| match e["room_id"].as_str() {
                Some(room_id) => room_id == id.as_str(),
                None => own,
            });
        room.events = rest;
        // The room may be marked as incomplete for something else, e.g. a
        // predecessor; with the first event of all, its own history is not.
        let create = events.iter().find(|e| e["type"] == "m.room.create");
        let whole = room.complete || create.is_some();
        // The archive may not have the history of that one.
        let predecessor = std::iter::once(&room.room_id)
            .chain(&room.predecessors)
            .skip_while(|r| *r != id)
            .nth(1)
            .cloned()
            .or_else(|| {
                create?["content"]["predecessor"]["room_id"]
                    .as_str()?
                    .try_into()
                    .ok()
            });
        Some(KnownHistory {
            events,
            whole,
            predecessor,
        })
    }

    /// The rooms that are not `done`, to be kept as they are.
    pub(super) fn into_rest(self, done: impl Fn(&RoomId) -> bool) -> Vec<ArchivedRoom> {
        self.rooms
            .into_iter()
            .filter(|r| !done(&r.room_id))
            .collect()
    }
}

fn event_id(event: &Value) -> Option<&str> {
    event["event_id"].as_str()
}

pub(super) fn event_ids(events: &[Value]) -> HashSet<String> {
    events
        .iter()
        .filter_map(event_id)
        .map(ToOwned::to_owned)
        .collect()
}

/// The `known` events of a room and the `fresh` ones from the server, both
/// oldest first, as one history. Of an event in both, the fresh version
/// counts (it may be redacted by now), unless only the known one is decrypted.
/// Those only the archive has stay behind the event they came after.
fn merge(known: Vec<Value>, fresh: Vec<Value>) -> Vec<Value> {
    let fresh_ids = event_ids(&fresh);
    let positions: HashMap<String, usize> = known
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some((event_id(e)?.to_owned(), i)))
        .collect();
    let only_known = |e: &Value| event_id(e).is_none_or(|id| !fresh_ids.contains(id));
    if !known.iter().any(|e| !only_known(e)) {
        return known.into_iter().chain(fresh).collect();
    }

    let mut merged = Vec::with_capacity(known.len() + fresh.len());
    let mut known: Vec<Option<Value>> = known.into_iter().map(Some).collect();
    // Those before the first common event.
    let first = known
        .iter()
        .position(|e| !e.as_ref().is_some_and(only_known))
        .unwrap_or(known.len());
    merged.extend(known[..first].iter_mut().filter_map(Option::take));
    for event in fresh {
        let Some(&i) = event_id(&event).and_then(|id| positions.get(id)) else {
            merged.push(event);
            continue;
        };
        match known[i].take() {
            Some(old) if is_undecryptable(&event) && !is_undecryptable(&old) => merged.push(old),
            _ => merged.push(event),
        }
        for old in &mut known[i + 1..] {
            let Some(old) = old.take_if(|e| only_known(e)) else {
                break;
            };
            merged.push(old);
        }
    }
    merged
}

/// Empty the messages in `events` that were deleted after they were archived,
/// as the server has done with those in `fresh_ids`. State events stay.
///
/// Copies of other events that the server attached (the latest reply of a
/// thread, an edit) go as well: they may be of a deleted one.
fn apply_redactions(events: &mut [Value], fresh_ids: &HashSet<String>) {
    let redactions: HashMap<String, Value> = events
        .iter()
        .filter(|e| e["type"] == "m.room.redaction")
        .filter_map(|e| {
            // In the content since room version 11; before that, anything
            // may be there.
            let id = e["redacts"]
                .as_str()
                .or_else(|| e["content"]["redacts"].as_str())?;
            Some((id.to_owned(), e.clone()))
        })
        .collect();
    for event in events {
        if let Some(unsigned) = event.get_mut("unsigned").and_then(Value::as_object_mut) {
            unsigned.remove("m.relations");
        }
        let Some(id) = event_id(event).filter(|id| !fresh_ids.contains(*id)) else {
            continue;
        };
        let Some(redaction) = redactions.get(id) else {
            continue;
        };
        if event.get("state_key").is_some() || !event["unsigned"]["redacted_because"].is_null() {
            continue;
        }
        event["content"] = json!({});
        event["unsigned"] = json!({"redacted_because": redaction});
    }
}

/// The room keys of both. Of a session in both, the key that reaches further
/// back: an import may otherwise end up with the other one.
pub(super) fn merge_keys(
    known: Vec<ExportedRoomKey>,
    fresh: Vec<ExportedRoomKey>,
) -> Vec<ExportedRoomKey> {
    let first_index = |key: &ExportedRoomKey| {
        InboundGroupSession::from_export(key).map_or(u32::MAX, |s| s.first_known_index())
    };
    let mut keys: BTreeMap<(OwnedRoomId, String), ExportedRoomKey> = BTreeMap::new();
    for key in fresh.into_iter().chain(known) {
        match keys.entry((key.room_id.clone(), key.session_id.clone())) {
            Entry::Vacant(entry) => {
                entry.insert(key);
            }
            Entry::Occupied(mut entry) => {
                if first_index(&key) < first_index(entry.get()) {
                    entry.insert(key);
                }
            }
        }
    }
    keys.into_values().collect()
}

/// The `mxc://` URIs of the files `rooms` refer to.
pub(super) fn media_uris(rooms: &[ArchivedRoom]) -> HashSet<String> {
    rooms
        .iter()
        .flat_map(|room| {
            let avatar = room.avatar.as_ref().and_then(|a| a["url"].as_str());
            room.events
                .iter()
                .filter_map(|e| media_source(e).map(|(uri, _)| uri))
                .chain(avatar.map(ToOwned::to_owned))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::{owned_room_id, room_id};

    use super::*;

    fn text(id: &str, body: &str) -> Value {
        json!({"event_id": id, "type": "m.room.message", "content": {"body": body}})
    }

    fn encrypted(id: &str) -> Value {
        json!({"event_id": id, "type": "m.room.encrypted", "content": {"ciphertext": "x"}})
    }

    fn events(ids: &[&str]) -> Vec<Value> {
        ids.iter().map(|id| text(id, "")).collect()
    }

    fn merged_ids(known: &[&str], fresh: &[&str]) -> Vec<String> {
        merge(events(known), events(fresh))
            .iter()
            .map(|e| event_id(e).unwrap().to_owned())
            .collect()
    }

    #[test]
    fn merge_keeps_the_order_and_every_event() {
        // The usual update: the last page overlaps.
        assert_eq!(
            merged_ids(&["1", "2", "3"], &["2", "3", "4"]),
            ["1", "2", "3", "4"]
        );
        // The archive was cut short.
        assert_eq!(
            merged_ids(&["3", "4"], &["1", "2", "3", "4", "5"]),
            ["1", "2", "3", "4", "5"]
        );
        // The server lost some events, and got a late one.
        assert_eq!(
            merged_ids(&["1", "2", "3", "4"], &["1", "late", "3", "5"]),
            ["1", "2", "late", "3", "4", "5"]
        );
        // It does not deliver some at all, e.g. those of an ignored user.
        assert_eq!(
            merged_ids(&["1", "2", "3"], &["1", "4"]),
            ["1", "2", "3", "4"]
        );
        assert_eq!(
            merged_ids(&["1", "2", "3"], &["2", "4"]),
            ["1", "2", "3", "4"]
        );
        // In another order.
        assert_eq!(
            merged_ids(&["1", "2", "3"], &["2", "1", "3"]),
            ["2", "1", "3"]
        );
        // Nothing in common.
        assert_eq!(merged_ids(&["1"], &["2"]), ["1", "2"]);
        assert_eq!(merged_ids(&["1"], &[]), ["1"]);
        assert_eq!(merged_ids(&[], &["1"]), ["1"]);
    }

    #[test]
    fn merge_takes_the_fresh_version_unless_it_is_undecryptable() {
        let merged = merge(
            vec![text("1", "old"), text("2", "old"), encrypted("3")],
            vec![text("1", "new"), encrypted("2"), text("3", "new")],
        );
        let bodies: Vec<_> = merged.iter().map(|e| &e["content"]["body"]).collect();
        assert_eq!(bodies, ["new", "old", "new"]);
    }

    #[test]
    fn redactions_empty_archived_messages() {
        let mut events = vec![
            text("1", "a"),
            text("2", "b"),
            text("3", "c"),
            json!({"event_id": "4", "type": "m.room.name", "state_key": "", "content": {"name": "n"}}),
            json!({"event_id": "5", "type": "m.room.redaction", "redacts": "1", "content": {}}),
            json!({"event_id": "6", "type": "m.room.redaction", "content": {"redacts": "2"}}),
            json!({"event_id": "7", "type": "m.room.redaction", "content": {"redacts": "4"}}),
        ];
        // The latest reply of a thread, attached to its root.
        events[2]["unsigned"] =
            json!({"m.relations": {"m.thread": {"latest_event": text("1", "a")}}, "age": 1});
        // Not for another event that the server has delivered as it is.
        events.push(text("8", "d"));
        events.push(
            json!({"event_id": "9", "type": "m.room.redaction", "content": {"redacts": "8"}}),
        );
        apply_redactions(&mut events, &HashSet::from(["8".to_owned()]));
        assert_eq!(events[7]["content"]["body"], "d");
        assert_eq!(events[2]["unsigned"], json!({"age": 1}));
        assert_eq!(events[0]["content"], json!({}));
        assert_eq!(events[0]["unsigned"]["redacted_because"]["event_id"], "5");
        assert_eq!(events[1]["content"], json!({}));
        assert_eq!(events[2]["content"]["body"], "c");
        assert_eq!(events[3]["content"]["name"], "n");
    }

    #[test]
    fn take_splits_a_room_from_those_it_replaced() {
        let event = |id: &str, room: &str, kind: &str| json!({"event_id": id, "room_id": room, "type": kind});
        let mut known = Known::new(vec![ArchivedRoom {
            room_id: owned_room_id!("!new:x"),
            name: None,
            display_name: String::new(),
            topic: None,
            is_direct: false,
            is_encrypted: false,
            members: BTreeMap::new(),
            avatar: None,
            predecessors: vec![owned_room_id!("!old:x"), owned_room_id!("!older:x")],
            complete: false,
            errors: Vec::new(),
            events: vec![
                event("1", "!old:x", "m.room.message"),
                event("2", "!new:x", "m.room.create"),
                json!({
                    "event_id": "0",
                    "room_id": "!older:x",
                    "type": "m.room.create",
                    "content": {"predecessor": {"room_id": "!oldest:x"}},
                }),
                json!({"event_id": "3", "type": "m.room.message"}),
            ],
        }]);
        let new = known.take(room_id!("!new:x")).unwrap();
        assert_eq!(new.events.len(), 2);
        assert!(new.whole);
        assert_eq!(new.predecessor.unwrap(), "!old:x");
        let old = known.take(room_id!("!old:x")).unwrap();
        assert_eq!(old.events.len(), 1);
        assert!(!old.whole);
        assert_eq!(old.predecessor.unwrap(), "!older:x");
        // Its predecessor is missing in the archive, but not forgotten.
        let older = known.take(room_id!("!older:x")).unwrap();
        assert_eq!(older.predecessor.unwrap(), "!oldest:x");
        assert!(known.take(room_id!("!oldest:x")).is_none());
    }

    fn history(ids: &[&str], whole: bool) -> KnownHistory {
        KnownHistory {
            events: events(ids),
            whole,
            predecessor: None,
        }
    }

    #[test]
    fn a_failure_leaves_no_gap() {
        let failure = || Some(anyhow::anyhow!("timeout"));

        // Before the known events: the new ones have to wait.
        let (got, complete, error) =
            history(&["1", "2"], true).combine(events(&["4"]), false, failure(), false);
        assert_eq!(got, events(&["1", "2"]));
        assert!(!complete && error.is_some());

        // After them, nothing is missing...
        let (got, complete, error) =
            history(&["1", "2"], true).combine(events(&["2", "3"]), false, failure(), false);
        assert_eq!(got, events(&["1", "2", "3"]));
        assert!(complete && error.is_none());

        // ...unless the archive was not complete itself.
        let (got, complete, error) = history(&["2", "3"], false).combine(
            events(&["1", "2", "3", "4"]),
            false,
            failure(),
            false,
        );
        assert_eq!(got, events(&["1", "2", "3", "4"]));
        assert!(!complete && error.is_some());

        // Not in the room any more.
        let (got, complete, error) =
            history(&["1"], true).combine(Vec::new(), false, failure(), true);
        assert_eq!(got, events(&["1"]));
        assert!(complete && error.is_none());
    }

    #[test]
    fn an_update_stops_at_known_events_if_nothing_is_missing_before() {
        assert!(history(&["1"], true).reached(OVERLAP));
        assert!(!history(&["1"], true).reached(1));
        assert!(!history(&["1"], false).reached(OVERLAP));
    }

    #[test]
    fn the_room_key_that_reaches_further_back_wins() {
        use matrix_sdk_crypto::vodozemac::megolm::{
            GroupSession, InboundGroupSession as Session, SessionConfig,
        };

        let mut session = Session::new(
            &GroupSession::new(SessionConfig::version_1()).session_key(),
            SessionConfig::version_1(),
        );
        let mut key = |index| -> ExportedRoomKey {
            serde_json::from_value(json!({
                "algorithm": "m.megolm.v1.aes-sha2",
                "room_id": "!a:x",
                "sender_key": "FOvlmz18LLI3k/llCpqRoKT90+gFF8YhuL+v1YBXHlw",
                "session_id": session.session_id(),
                "session_key": session.export_at(index).unwrap().to_base64(),
                "sender_claimed_keys": {},
                "forwarding_curve25519_key_chain": [],
            }))
            .unwrap()
        };
        let early = key(0).session_key.to_base64();
        for (known, fresh) in [(0, 50), (50, 0)] {
            let keys = merge_keys(vec![key(known)], vec![key(fresh)]);
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].session_key.to_base64(), early);
        }
    }
}
