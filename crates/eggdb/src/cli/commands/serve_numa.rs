use eggdb_platform::{CpuSet, Cpus, NumaNodeId, OsCpus};
use std::cell::Cell;

/// How `serve --numa` spreads a data directory's databases over the machine's NUMA nodes
/// (#141): each database has a home node, chosen from its name so it stays the same across
/// restarts; its page cache lives in that node's memory, and the connection thread serving it
/// runs on that node's CPUs, so every node's memory and processors do work and a query reads
/// its pages from local memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NumaPlacement {
    nodes: Vec<(NumaNodeId, CpuSet)>,
}

thread_local! {
    static PINNED_TO: Cell<Option<NumaNodeId>> = const { Cell::new(None) };
}

fn fnv1a(text: &str) -> u64 {
    text.bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

impl NumaPlacement {
    /// The nodes of this machine whose CPUs the process may run on; `None` when there are fewer
    /// than two, where placement would change nothing.
    pub(super) fn of_this_machine() -> Option<Self> {
        let cpus = OsCpus::new();
        Self::from_nodes(&cpus.topology(), &cpus.available())
    }

    fn from_nodes(topology: &eggdb_platform::CpuTopology, available: &CpuSet) -> Option<Self> {
        let nodes: Vec<(NumaNodeId, CpuSet)> = topology
            .numa_nodes()
            .into_iter()
            .map(|node| (node, topology.numa_node_cpus(node).iter().filter(|cpu| available.contains(*cpu)).collect::<CpuSet>()))
            .filter(|(_, cpus)| !cpus.is_empty())
            .collect();
        (nodes.len() >= 2).then_some(Self { nodes })
    }

    fn home(&self, database: &str) -> &(NumaNodeId, CpuSet) {
        let index = (fnv1a(database) % self.nodes.len() as u64) as usize;
        &self.nodes[index]
    }

    /// The node `database` lives on.
    pub(super) fn node_of(&self, database: &str) -> NumaNodeId {
        self.home(database).0
    }

    /// `options` with the page cache of `database` placed on its home node, where the system can
    /// place memory (Linux and Android); elsewhere only the work moves to the node.
    pub(super) fn options_for(&self, database: &str, options: eggdb::Options) -> eggdb::Options {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            options.cache_numa_node(Some(self.node_of(database).index()))
        } else {
            options
        }
    }

    /// Moves the calling thread onto the CPUs of `database`'s home node, once per change of
    /// node; a refused move leaves the thread where it was, since placement only speeds work up.
    pub(super) fn run_here_for(&self, database: &str) {
        let (node, cpus) = self.home(database);
        if PINNED_TO.with(Cell::get) == Some(*node) {
            return;
        }
        if OsCpus::new().pin_current_thread(cpus).is_ok() {
            PINNED_TO.with(|pinned| pinned.set(Some(*node)));
        }
    }

    /// One line per node for the server's log: the node, its CPUs and the databases living there.
    pub(super) fn describe<'n>(&self, databases: impl IntoIterator<Item = &'n str>) -> Vec<String> {
        let mut homes: Vec<(NumaNodeId, usize, Vec<&str>)> =
            self.nodes.iter().map(|(node, cpus)| (*node, cpus.len(), Vec::new())).collect();
        for database in databases {
            let node = self.node_of(database);
            if let Some(home) = homes.iter_mut().find(|(candidate, _, _)| *candidate == node) {
                home.2.push(database);
            }
        }
        homes
            .into_iter()
            .map(|(node, cpus, names)| format!("NUMA node {} ({cpus} CPUs): {}", node.index(), names.join(", ")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eggdb_platform::{CpuId, CpuLocation, CpuTopology};

    fn two_nodes() -> (CpuTopology, CpuSet) {
        let locations = (0..8)
            .map(|cpu| CpuLocation::new(CpuId::new(cpu)).with_numa_node(NumaNodeId::new(cpu / 4)))
            .collect();
        let topology = CpuTopology::from_locations(locations, None).unwrap();
        let available: CpuSet = (0..8).map(CpuId::new).collect();
        (topology, available)
    }

    #[test]
    fn databases_get_a_stable_home_node_and_both_nodes_are_used() {
        let (topology, available) = two_nodes();
        let placement = NumaPlacement::from_nodes(&topology, &available).unwrap();
        let names: Vec<String> = (0..64).map(|index| format!("tenant{index}")).collect();
        let homes: Vec<NumaNodeId> = names.iter().map(|name| placement.node_of(name)).collect();
        assert!(homes.contains(&NumaNodeId::new(0)) && homes.contains(&NumaNodeId::new(1)));
        assert_eq!(placement.node_of("orders"), placement.node_of("orders"));
        let lines = placement.describe(names.iter().map(String::as_str));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("NUMA node 0 (4 CPUs): "), "{}", lines[0]);
    }

    #[test]
    fn one_node_or_no_usable_cpus_turn_placement_off() {
        let (topology, _) = two_nodes();
        let only_first: CpuSet = (0..4).map(CpuId::new).collect();
        assert_eq!(NumaPlacement::from_nodes(&topology, &only_first), None);
        assert_eq!(NumaPlacement::from_nodes(&CpuTopology::unknown(), &only_first), None);
    }
}
