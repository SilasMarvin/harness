use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

/// Unique agent identity, stable across restarts. Serializes as the hyphenated UUID string.
///
/// A fresh id from [`new`](Self::new) is a UUIDv7, so fresh ids never collide and sort by
/// creation time. An id built with `From<Uuid>` may be any UUID, such as a v5 UUID derived from a
/// document's path, and then does not sort by creation time.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(Uuid);

impl AgentId {
    /// A fresh id.
    // A fresh random id is not a default value, so `AgentId` has no `Default`.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        AgentId(Uuid::now_v7())
    }
}

impl From<Uuid> for AgentId {
    fn from(uuid: Uuid) -> Self {
        AgentId(uuid)
    }
}

impl From<AgentId> for Uuid {
    fn from(id: AgentId) -> Self {
        id.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for AgentId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(AgentId)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_as_uuid_string_and_round_trips() {
        let id = AgentId::new();
        let json = serde_json::to_value(id).unwrap();
        assert_eq!(json, serde_json::Value::String(id.to_string()));
        let back: AgentId = serde_json::from_value(json).unwrap();
        assert_eq!(back, id);
        assert_eq!(id.to_string().parse::<AgentId>().unwrap(), id);
    }

    #[test]
    fn converts_to_the_uuid_it_was_made_from() {
        let uuid = Uuid::new_v4();
        assert_eq!(Uuid::from(AgentId::from(uuid)), uuid);
    }

    #[test]
    fn fresh_ids_are_distinct() {
        assert_ne!(AgentId::new(), AgentId::new());
    }
}
