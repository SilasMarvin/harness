use serde::Deserialize;
use serde::Serialize;

use crate::id::AgentId;

/// Where an agent sits in the agent tree: the ids of its ancestors, nearest first. A root agent has
/// none. Serializable, so a parent in one runtime can hand it to a child spawned in another with
/// [`SpawnBuilder::child_of`](crate::SpawnBuilder::child_of).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Lineage {
    ancestors: Vec<AgentId>,
}

impl Lineage {
    /// The lineage of a root agent.
    pub fn root() -> Self {
        Self::default()
    }

    /// A lineage with `ancestors`, nearest first.
    pub fn new(ancestors: Vec<AgentId>) -> Self {
        Self { ancestors }
    }

    /// The ancestors, nearest first.
    pub fn ancestors(&self) -> &[AgentId] {
        &self.ancestors
    }

    /// The nearest ancestor; `None` for a root agent.
    pub fn parent(&self) -> Option<AgentId> {
        self.ancestors.first().copied()
    }

    /// 1 for a root agent, parent depth + 1 for any other.
    pub fn depth(&self) -> usize {
        self.ancestors.len() + 1
    }

    /// The lineage of a child of `agent`, where `self` is `agent`'s lineage.
    pub fn child(&self, agent: AgentId) -> Self {
        let mut ancestors = Vec::with_capacity(self.ancestors.len() + 1);
        ancestors.push(agent);
        ancestors.extend_from_slice(&self.ancestors);
        Self { ancestors }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_puts_the_parent_first() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let child = Lineage::root().child(a).child(b);
        assert_eq!(child.ancestors(), &[b, a]);
        assert_eq!(child.parent(), Some(b));
        assert_eq!(child.depth(), 3);
        assert_eq!(Lineage::root().depth(), 1);
        assert_eq!(Lineage::root().parent(), None);
    }
}
