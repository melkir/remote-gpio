//! Native HomeKit bridge: one `WindowCovering` accessory per blind.
//!
//! The accessory database below is part of the pairing contract: changing an
//! aid or iid makes paired iPhones see different accessories.

// Everything here parses bytes from the network: arithmetic and indexing must
// not be able to panic (release builds abort on panic).
#![deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]

mod pairing;
mod server;
pub mod state;

use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

use crate::blinds::{Blinds, Snapshot};
use crate::model::Blind;

pub use server::start;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Accessory {
    Bridge,
    Blind(Blind),
}

/// Characteristics. Their iids are fixed per accessory (see [`Char::iid`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Char {
    Identify,
    Manufacturer,
    Model,
    Name,
    Serial,
    Firmware,
    ProtocolVersion,
    CurrentPosition,
    TargetPosition,
    PositionState,
}

/// A characteristic's value as HAP formats it.
enum Val {
    Text(String),
    Uint8 { value: u8, max: u8 },
}

const INFO: [Char; 6] = [Char::Manufacturer, Char::Model, Char::Name, Char::Serial, Char::Firmware, Char::Identify];
const COVERING: [Char; 3] = [Char::CurrentPosition, Char::TargetPosition, Char::PositionState];

impl Accessory {
    const EVERY: [Self; 5] =
        [Self::Bridge, Self::Blind(Blind::B1), Self::Blind(Blind::B2), Self::Blind(Blind::B3), Self::Blind(Blind::B4)];

    fn aid(self) -> u64 {
        match self {
            Self::Bridge => 1,
            Self::Blind(b) => u64::from(b.number()) + 1,
        }
    }

    /// The second service (iid 8): HAP protocol info, or the window covering.
    fn service(self) -> (&'static str, &'static [Char]) {
        match self {
            Self::Bridge => ("A2", &[Char::ProtocolVersion]),
            Self::Blind(_) => ("8C", &COVERING),
        }
    }

    fn resolve(aid: u64, iid: u64) -> Option<(Self, Char)> {
        let accessory = Self::EVERY.into_iter().find(|a| a.aid() == aid)?;
        let chars = INFO.iter().chain(accessory.service().1);
        chars.copied().find(|c| c.iid() == iid).map(|c| (accessory, c))
    }
}

impl Char {
    fn iid(self) -> u64 {
        match self {
            Self::Identify => 2,
            Self::Manufacturer => 3,
            Self::Model => 4,
            Self::Name => 5,
            Self::Serial => 6,
            Self::Firmware => 7,
            Self::ProtocolVersion | Self::CurrentPosition => 9,
            Self::TargetPosition => 10,
            Self::PositionState => 11,
        }
    }

    fn hap_type(self) -> &'static str {
        match self {
            Self::Identify => "14",
            Self::Manufacturer => "20",
            Self::Model => "21",
            Self::Name => "23",
            Self::Serial => "30",
            Self::Firmware => "52",
            Self::ProtocolVersion => "37",
            Self::CurrentPosition => "6D",
            Self::TargetPosition => "7C",
            Self::PositionState => "72",
        }
    }

    fn perms(self) -> &'static [&'static str] {
        match self {
            Self::Identify => &["pw"],
            Self::TargetPosition => &["pr", "pw", "ev"],
            Self::CurrentPosition | Self::PositionState => &["pr", "ev"],
            Self::Manufacturer | Self::Model | Self::Name | Self::Serial | Self::Firmware | Self::ProtocolVersion => {
                &["pr"]
            }
        }
    }

    fn evented(self) -> bool {
        self.perms().contains(&"ev")
    }

    /// `None` for write-only characteristics.
    fn value(self, accessory: Accessory, snapshot: &Snapshot) -> Option<Val> {
        let text = |s: &str| Some(Val::Text(s.to_owned()));
        let position = |b: Blind| snapshot.blind(b);
        match (self, accessory) {
            (Self::Identify, _)
            | (Self::CurrentPosition | Self::TargetPosition | Self::PositionState, Accessory::Bridge) => None,
            (Self::Manufacturer, _) => text("Somfy"),
            (Self::Firmware, _) => text(env!("CARGO_PKG_VERSION")),
            (Self::Model, Accessory::Bridge) => text("Telis 4 Bridge"),
            (Self::Model, Accessory::Blind(_)) => text("Telis 4"),
            (Self::Name, Accessory::Bridge) => text("Somfy Bridge"),
            (Self::Name, Accessory::Blind(b)) => Some(Val::Text(format!("Blind {}", b.number()))),
            (Self::Serial, Accessory::Bridge) => text("somfy-bridge"),
            (Self::Serial, Accessory::Blind(b)) => Some(Val::Text(format!("somfy-L{}", b.number()))),
            (Self::ProtocolVersion, _) => text("1.1.0"),
            (Self::CurrentPosition, Accessory::Blind(b)) => {
                Some(Val::Uint8 { value: position(b).current.get(), max: 100 })
            }
            (Self::TargetPosition, Accessory::Blind(b)) => {
                Some(Val::Uint8 { value: position(b).target.get(), max: 100 })
            }
            (Self::PositionState, Accessory::Blind(b)) => Some(Val::Uint8 { value: position(b).state(), max: 2 }),
        }
    }

    fn describe(self, accessory: Accessory, snapshot: &Snapshot) -> Value {
        let mut out = json!({ "iid": self.iid(), "type": self.hap_type(), "perms": self.perms() });
        let extra = match self.value(accessory, snapshot) {
            None => json!({ "format": "bool" }),
            Some(Val::Text(value)) => json!({ "format": "string", "value": value }),
            Some(Val::Uint8 { value, max }) => {
                json!({ "format": "uint8", "value": value, "minValue": 0, "maxValue": max, "minStep": 1 })
            }
        };
        if let (Some(out), Value::Object(extra)) = (out.as_object_mut(), extra) {
            out.extend(extra);
        }
        out
    }
}

impl Val {
    fn json(self) -> Value {
        match self {
            Self::Text(s) => json!(s),
            Self::Uint8 { value, .. } => json!(value),
        }
    }
}

/// HAP status codes used in characteristic responses.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Status {
    CommunicationFailure = -70402,
    ReadOnly = -70404,
    WriteOnly = -70405,
    NoNotification = -70406,
    NotFound = -70409,
    InvalidValue = -70410,
}

fn accessories(snapshot: &Snapshot) -> Value {
    let list: Vec<Value> = Accessory::EVERY
        .into_iter()
        .map(|a| {
            let chars = |cs: &[Char]| cs.iter().map(|c| c.describe(a, snapshot)).collect::<Vec<_>>();
            let (service_type, service_chars) = a.service();
            json!({
                "aid": a.aid(),
                "services": [
                    { "iid": 1, "type": "3E", "characteristics": chars(&INFO) },
                    { "iid": 8, "type": service_type, "characteristics": chars(service_chars) },
                ],
            })
        })
        .collect();
    json!({ "accessories": list })
}

/// `GET /characteristics?id=1.2,2.9`.
fn read(ids: &str, snapshot: &Snapshot) -> Value {
    let parsed: Option<Vec<(u64, u64)>> = ids
        .split(',')
        .map(|pair| {
            let (aid, iid) = pair.split_once('.')?;
            Some((aid.parse().ok()?, iid.parse().ok()?))
        })
        .collect();
    let entries: Vec<Value> = match parsed {
        None => vec![json!({ "aid": 0, "iid": 0, "status": Status::InvalidValue as i32 })],
        Some(ids) => ids
            .into_iter()
            .map(|(aid, iid)| {
                let result = Accessory::resolve(aid, iid)
                    .ok_or(Status::NotFound)
                    .and_then(|(a, c)| c.value(a, snapshot).ok_or(Status::WriteOnly));
                match result {
                    Ok(value) => json!({ "aid": aid, "iid": iid, "value": value.json() }),
                    Err(status) => json!({ "aid": aid, "iid": iid, "status": status as i32 }),
                }
            })
            .collect(),
    };
    json!({ "characteristics": entries })
}

#[derive(serde::Deserialize)]
struct Write {
    aid: Option<u64>,
    iid: Option<u64>,
    value: Option<Value>,
    ev: Option<bool>,
}

/// `PUT /characteristics`: event subscriptions and target-position writes.
/// An entry may carry both `ev` and `value`; each part is applied on its own.
/// Returns `None` for 204 (all succeeded), else the 207 body.
async fn write(writes: Vec<Value>, subscriptions: &mut HashSet<(u64, u64)>, blinds: &Arc<Blinds>) -> Option<Value> {
    let mut targets = Vec::new();
    let mut statuses: Vec<(u64, u64, Option<Status>)> = writes
        .into_iter()
        .map(|entry| {
            let id = |key: &str| entry.get(key).and_then(Value::as_u64).unwrap_or(0);
            let (aid, iid) = (id("aid"), id("iid"));
            // A malformed entry fails alone, in its own slot of the 207 reply.
            let Ok(Write { aid: Some(_), iid: Some(_), value, ev }) = serde_json::from_value(entry) else {
                return (aid, iid, Some(Status::InvalidValue));
            };
            let Some((accessory, characteristic)) = Accessory::resolve(aid, iid) else {
                return (aid, iid, Some(Status::NotFound));
            };
            let subscribed = ev.map(|on| {
                if !characteristic.evented() {
                    return Err(Status::NoNotification);
                }
                if on {
                    subscriptions.insert((aid, iid));
                } else {
                    subscriptions.remove(&(aid, iid));
                }
                Ok(())
            });
            let written = value.map(|value| match (accessory, characteristic) {
                (Accessory::Blind(blind), Char::TargetPosition) => {
                    let percent = value.as_u64().and_then(|v| u8::try_from(v).ok()).and_then(|v| v.try_into().ok());
                    let percent = percent.ok_or(Status::InvalidValue)?;
                    targets.push((blind, percent));
                    Ok(())
                }
                (_, Char::Identify) => Ok(()),
                _ => Err(Status::ReadOnly),
            });
            let status = match (subscribed, written) {
                (None, None) => Some(Status::InvalidValue),
                (a, b) => a.and_then(Result::err).or_else(|| b.and_then(Result::err)),
            };
            (aid, iid, status)
        })
        .collect();
    if !targets.is_empty() {
        if let Err(e) = blinds.move_to(&targets).await {
            tracing::warn!("HomeKit target write failed: {e:#}");
            let failed: HashSet<u64> = targets.iter().map(|&(b, _)| Accessory::Blind(b).aid()).collect();
            for (aid, iid, status) in &mut statuses {
                if failed.contains(aid) && *iid == Char::TargetPosition.iid() && status.is_none() {
                    *status = Some(Status::CommunicationFailure);
                }
            }
        }
    }
    if statuses.iter().all(|(_, _, s)| s.is_none()) {
        return None;
    }
    let entries: Vec<Value> = statuses
        .into_iter()
        .map(|(aid, iid, s)| json!({ "aid": aid, "iid": iid, "status": s.map_or(0, |s| s as i32) }))
        .collect();
    Some(json!({ "characteristics": entries }))
}

/// Characteristic events a subscriber should hear about between two snapshots.
fn events(subscriptions: &HashSet<(u64, u64)>, before: &Snapshot, after: &Snapshot) -> Option<Value> {
    let changed: Vec<Value> = Blind::EVERY
        .map(Accessory::Blind)
        .into_iter()
        .flat_map(|a| COVERING.map(|c| (a, c)))
        .filter(|(a, c)| subscriptions.contains(&(a.aid(), c.iid())))
        .filter_map(|(a, c)| {
            let (old, new) = (c.value(a, before)?.json(), c.value(a, after)?.json());
            (old != new).then(|| json!({ "aid": a.aid(), "iid": c.iid(), "value": new }))
        })
        .collect();
    (!changed.is_empty()).then(|| json!({ "characteristics": changed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blinds::Position;
    use crate::model::Channel;

    fn snapshot(current: u8, target: u8) -> Snapshot {
        let (current, target) = (current.try_into().unwrap(), target.try_into().unwrap());
        Snapshot {
            selected: Channel::L1,
            health: crate::blinds::Health::default(),
            blinds: [Position { current, target }; 4],
        }
    }

    #[test]
    fn accessory_database_keeps_its_ids() {
        let db = accessories(&snapshot(100, 100));
        let blind = &db["accessories"][2];
        assert_eq!(blind["aid"], 3);
        assert_eq!(blind["services"][1]["type"], "8C");
        let target = &blind["services"][1]["characteristics"][1];
        assert_eq!((target["iid"].as_u64(), target["type"].as_str()), (Some(10), Some("7C")));
        assert_eq!(db["accessories"][0]["services"][1]["characteristics"][0]["iid"], 9);
        assert_eq!(db["accessories"][0]["services"][0]["characteristics"][5]["format"], "bool");
    }

    #[test]
    fn reads_report_values_and_errors() {
        let body = read("2.9,2.11,1.2,9.9", &snapshot(40, 70));
        let statuses: Vec<&Value> = body["characteristics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| if c["value"].is_null() { &c["status"] } else { &c["value"] })
            .collect();
        assert_eq!(statuses, [&json!(40), &json!(1), &json!(-70405), &json!(-70409)]);
        assert_eq!(read("x", &snapshot(0, 0))["characteristics"][0]["status"], -70410);
    }

    #[test]
    fn events_follow_subscriptions_and_changes() {
        let subs = HashSet::from([(2, 9), (3, 11)]);
        let body = events(&subs, &snapshot(100, 100), &snapshot(100, 50)).unwrap();
        assert_eq!(body["characteristics"], json!([{ "aid": 3, "iid": 11, "value": 0 }]));
        assert!(events(&subs, &snapshot(50, 50), &snapshot(50, 50)).is_none());
    }

    #[tokio::test]
    async fn malformed_writes_fail_alone() {
        let dir = tempfile::tempdir().unwrap();
        let radio = crate::rts::Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [crate::config::Timing::default(); 4], dir.path().join("p.json"));
        let writes =
            vec![json!({ "aid": 2, "iid": 9, "ev": "yes" }), json!({ "aid": 3, "iid": 9, "ev": true }), json!(7)];
        let mut subs = HashSet::new();
        let body = write(writes, &mut subs, &blinds).await.unwrap();
        let statuses: Vec<_> =
            body["characteristics"].as_array().unwrap().iter().map(|c| c["status"].clone()).collect();
        assert_eq!(statuses, [json!(-70410), json!(0), json!(-70410)]);
        assert_eq!(subs, HashSet::from([(3, 9)]));
    }

    #[tokio::test]
    async fn a_write_with_both_ev_and_value_applies_both() {
        let dir = tempfile::tempdir().unwrap();
        let radio = crate::rts::Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [crate::config::Timing::default(); 4], dir.path().join("p.json"));
        let mut subs = HashSet::new();
        let writes = vec![json!({ "aid": 3, "iid": 10, "value": 40, "ev": true })];
        assert_eq!(write(writes, &mut subs, &blinds).await, None);
        assert_eq!(subs, HashSet::from([(3, 10)]));
        assert_eq!(blinds.snapshot().blinds[1].target.get(), 40);
    }
}
