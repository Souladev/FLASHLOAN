use std::collections::{HashMap, HashSet, BinaryHeap};
use std::cmp::Ordering;
use alloy::primitives::Address;

pub enum PotentialUpdate {
    Updated,
    ArbitrageCycle { edges: Vec<Edge>, log_profit: f64 },
}

#[derive(Debug, Clone)]
pub struct Edge {
    pub source: Address,
    pub target: Address,
    pub pool: Address,
    pub base_weight: f64, // -log(rate) + gas_penalty
}

pub struct TokenGraph {
    edges: HashMap<Address, Vec<Edge>>,
    potentials: HashMap<Address, f64>, 
}

#[derive(Copy, Clone, PartialEq)]
struct State {
    cost: f64,
    position: Address,
}

impl Eq for State {}
impl PartialOrd for State {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        other.cost.partial_cmp(&self.cost)
    }
}
impl Ord for State {
    fn cmp(&self, other: &Self) -> Ordering {
        self.partial_cmp(other).unwrap_or(Ordering::Equal)
    }
}

impl TokenGraph {
    pub fn new() -> Self {
        Self {
            edges: HashMap::new(),
            potentials: HashMap::new(),
        }
    }

    pub fn add_edge(&mut self, source: Address, edge: Edge) {
        self.edges.entry(source).or_default().push(edge);
    }

    pub fn clear(&mut self) {
        self.edges.clear();
        self.potentials.clear();
    }

    pub fn remove_pool(&mut self, pool: Address) {
        for edges in self.edges.values_mut() {
            edges.retain(|e| e.pool != pool);
        }
    }

    /// Runs Bellman-Ford to establish potentials h(v).
    pub fn recompute_potentials(&mut self) -> PotentialUpdate {
        let mut dists: HashMap<Address, f64> = HashMap::new();
        let mut nodes = HashSet::new();
        for (&u, edges) in &self.edges {
            nodes.insert(u);
            for e in edges { nodes.insert(e.target); }
        }
        
        for &node in &nodes {
            dists.insert(node, 0.0);
        }
        
        let mut predecessors: HashMap<Address, (Address, usize)> = HashMap::new();
        let v_count = nodes.len();
        
        for _ in 0..v_count {
            for (&u, edges) in &self.edges {
                if let Some(&dist_u) = dists.get(&u) {
                    for (i, edge) in edges.iter().enumerate() {
                        let v = edge.target;
                        let dist_v = *dists.get(&v).unwrap_or(&0.0);
                        if dist_u + edge.base_weight < dist_v {
                            dists.insert(v, dist_u + edge.base_weight);
                            predecessors.insert(v, (u, i));
                        }
                    }
                }
            }
        }
        
        // Cycle check
        for (&u, edges) in &self.edges {
            if let Some(&dist_u) = dists.get(&u) {
                for (i, edge) in edges.iter().enumerate() {
                    let v = edge.target;
                    let dist_v = *dists.get(&v).unwrap_or(&0.0);
                    if dist_u + edge.base_weight < dist_v - 1e-9 {
                        let mut cycle_edges = Vec::new();
                        let mut curr = v;
                        let mut log_profit = 0.0;
                        let mut visited = HashSet::new();
                        
                        while !visited.contains(&curr) {
                            visited.insert(curr);
                            if let Some(&(prev_u, _)) = predecessors.get(&curr) {
                                curr = prev_u;
                            } else { break; }
                        }
                        
                        let cycle_start = curr;
                        let mut trace_curr = cycle_start;
                        let mut cycle_found = false;
                        
                        loop {
                            if let Some(&(prev_u, edge_idx)) = predecessors.get(&trace_curr) {
                                let e = &self.edges[&prev_u][edge_idx];
                                cycle_edges.push(e.clone());
                                log_profit -= e.base_weight;
                                trace_curr = prev_u;
                                if trace_curr == cycle_start {
                                    cycle_found = true;
                                    break;
                                }
                            } else { break; }
                        }
                        
                        if cycle_found {
                            cycle_edges.reverse();
                            // In a real system we'd temporarily neutralize the edge here.
                            return PotentialUpdate::ArbitrageCycle { edges: cycle_edges, log_profit };
                        }
                    }
                }
            }
        }
        
        self.potentials = dists;
        PotentialUpdate::Updated
    }

    /// Point-to-point routing using Dijkstra on reweighted edges
    pub fn find_best_route(&self, token_in: Address, token_out: Address) -> Vec<Edge> {
        let mut dists = HashMap::new();
        let mut heap = BinaryHeap::new();
        let mut prev: HashMap<Address, (Address, Edge)> = HashMap::new();
        
        dists.insert(token_in, 0.0);
        heap.push(State { cost: 0.0, position: token_in });
        
        while let Some(State { cost, position }) = heap.pop() {
            if position == token_out { break; }
            
            let current_cost = *dists.get(&position).unwrap_or(&f64::INFINITY);
            if cost > current_cost { continue; }
            
            if let Some(edges) = self.edges.get(&position) {
                let h_u = *self.potentials.get(&position).unwrap_or(&0.0);
                for edge in edges {
                    let v = edge.target;
                    let h_v = *self.potentials.get(&v).unwrap_or(&0.0);
                    
                    let reweighted = edge.base_weight + h_u - h_v;
                    if reweighted < -1e-6 {
                        // Edge is negative after reweighting -> staleness
                        // tracing::warn!("Negative reweighted edge detected: {:?}", edge.pool);
                    }
                    
                    let next_cost = cost + reweighted.max(0.0);
                    if next_cost < *dists.get(&v).unwrap_or(&f64::INFINITY) {
                        dists.insert(v, next_cost);
                        heap.push(State { cost: next_cost, position: v });
                        prev.insert(v, (position, edge.clone()));
                    }
                }
            }
        }
        
        let mut path = Vec::new();
        let mut curr = token_out;
        while let Some((u, edge)) = prev.remove(&curr) {
            path.push(edge);
            curr = u;
            if curr == token_in { break; }
        }
        path.reverse();
        path
    }
    
    pub fn parallel_edges(&self, source: Address, target: Address) -> Vec<&Edge> {
        if let Some(edges) = self.edges.get(&source) {
            edges.iter().filter(|e| e.target == target).collect()
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::Address;

    fn make_address(b: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = b;
        Address::from(bytes)
    }

    #[test]
    fn test_token_graph_no_cycles() {
        let mut graph = TokenGraph::new();
        let a = make_address(1);
        let b = make_address(2);
        let c = make_address(3);

        graph.add_edge(a, Edge { source: a, target: b, pool: make_address(10), base_weight: 1.0 });
        graph.add_edge(b, Edge { source: b, target: c, pool: make_address(11), base_weight: 1.0 });
        graph.add_edge(a, Edge { source: a, target: c, pool: make_address(12), base_weight: 3.0 });

        let update = graph.recompute_potentials();
        assert!(matches!(update, PotentialUpdate::Updated));

        let path = graph.find_best_route(a, c);
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].target, b);
        assert_eq!(path[1].target, c);
    }

    #[test]
    fn test_token_graph_negative_cycle() {
        let mut graph = TokenGraph::new();
        let a = make_address(1);
        let b = make_address(2);

        // a -> b with weight 1.0
        // b -> a with weight -2.0
        // Net cycle weight: -1.0 (arbitrage!)
        graph.add_edge(a, Edge { source: a, target: b, pool: make_address(10), base_weight: 1.0 });
        graph.add_edge(b, Edge { source: b, target: a, pool: make_address(11), base_weight: -2.0 });

        let update = graph.recompute_potentials();
        match update {
            PotentialUpdate::ArbitrageCycle { edges, log_profit } => {
                assert_eq!(edges.len(), 2);
                assert!(log_profit > 0.0);
            }
            _ => panic!("Expected ArbitrageCycle"),
        }
    }
}
