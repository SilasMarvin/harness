use serde::Deserialize;
use serde::Serialize;

use crate::id::AgentId;

/// Where an agent sits in the agent tree: the ids of its ancestors, nearest first. A root agent has
/// none. Recorded in [`AgentSpawned`](crate::AgentSpawned), so a resumed agent keeps its place.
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

    /// 1 for a root agent, parent depth + 1 for any other, saturating at `u32::MAX`.
    pub fn depth(&self) -> u32 {
        depth(self.ancestors.len())
    }

    /// The lineage of a child of `agent`, where `self` is `agent`'s lineage.
    pub fn child(&self, agent: AgentId) -> Self {
        let mut ancestors = Vec::with_capacity(self.ancestors.len() + 1);
        ancestors.push(agent);
        ancestors.extend_from_slice(&self.ancestors);
        Self { ancestors }
    }
}

fn depth(ancestors: usize) -> u32 {
    u32::try_from(ancestors).map_or(u32::MAX, |n| n.saturating_add(1))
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

    #[test]
    fn depth_saturates_at_u32_max() {
        assert_eq!(depth(u32::MAX as usize - 1), u32::MAX);
        assert_eq!(depth(u32::MAX as usize), u32::MAX);
        assert_eq!(depth(usize::MAX), u32::MAX);
    }
}
