//! Pure topological batch planner and lockstep breaking dependency-group detector.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use agistack_runtime::PluginManifestV2;

use crate::market_packs::provides;

#[derive(Debug, Clone)]
pub(in super::super) struct BatchNode {
    pub id: String,
    pub order: usize,
    pub current: PluginManifestV2,
    pub candidate: Option<PluginManifestV2>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) enum PlannedUnit {
    Single(String),
    /// Lockstep breaking provider/consumer set ordered providers-first.
    AtomicGroup(Vec<String>),
}

/// Partition candidate updates into topologically ordered execution units:
/// - Providers precede consumers whenever single-step ordering is safe.
/// - Lockstep breaking provider/consumer edges (where upgrading either side
///   alone violates a required SemVer range or capability) and cycles are
///   merged into one atomic `AtomicGroup` committed in a single transaction.
pub(in super::super) fn plan_update_batch(nodes: &[BatchNode]) -> Vec<PlannedUnit> {
    let n = nodes.len();
    if n == 0 {
        return Vec::new();
    }
    let mut dsu: Vec<usize> = (0..n).collect();
    let mut raw_edges: Vec<(usize, usize)> = Vec::new();

    for (ci, consumer) in nodes.iter().enumerate() {
        let c_next = consumer.candidate.as_ref().unwrap_or(&consumer.current);
        for (pi, provider) in nodes.iter().enumerate() {
            if ci == pi {
                continue;
            }
            let p_next = provider.candidate.as_ref().unwrap_or(&provider.current);

            let old_depends = consumer
                .current
                .dependencies
                .iter()
                .any(|dep| !dep.optional && provides(&provider.current, &dep.target));
            let new_depends = c_next
                .dependencies
                .iter()
                .any(|dep| !dep.optional && provides(p_next, &dep.target));

            let provider_first_breaks = consumer.current.dependencies.iter().any(|dep| {
                !dep.optional
                    && provides(&provider.current, &dep.target)
                    && (!provides(p_next, &dep.target)
                        || dep.version_range.as_ref().is_some_and(|range| {
                            !crate::semver_matches_range(&p_next.version, range).unwrap_or(false)
                        }))
            });
            let consumer_first_breaks = c_next.dependencies.iter().any(|dep| {
                !dep.optional
                    && provides(p_next, &dep.target)
                    && (!provides(&provider.current, &dep.target)
                        || dep.version_range.as_ref().is_some_and(|range| {
                            !crate::semver_matches_range(&provider.current.version, range)
                                .unwrap_or(false)
                        }))
            });

            if provider_first_breaks && consumer_first_breaks {
                dsu_union(&mut dsu, pi, ci);
                raw_edges.push((pi, ci));
            } else if provider_first_breaks && !consumer_first_breaks {
                // New consumer no longer depends on the broken edge; consumer must update first.
                raw_edges.push((ci, pi));
            } else if new_depends || old_depends {
                // Provider updates before consumer.
                raw_edges.push((pi, ci));
            }
        }
    }

    // Merge any directed cycles between unioned components via Tarjan SCC.
    let mut comp_roots = BTreeMap::<usize, usize>::new();
    let mut root_list = Vec::new();
    for i in 0..n {
        let r = dsu_find(&mut dsu, i);
        if let std::collections::btree_map::Entry::Vacant(entry) = comp_roots.entry(r) {
            let idx = root_list.len();
            entry.insert(idx);
            root_list.push(r);
        }
    }
    let m = root_list.len();
    let mut comp_adj = vec![BTreeSet::<usize>::new(); m];
    for &(u, v) in &raw_edges {
        let cu = comp_roots[&dsu_find(&mut dsu, u)];
        let cv = comp_roots[&dsu_find(&mut dsu, v)];
        if cu != cv {
            comp_adj[cu].insert(cv);
        }
    }
    for scc in tarjan_scc(m, &comp_adj) {
        if scc.len() > 1 {
            let anchor = root_list[scc[0]];
            for &c in &scc[1..] {
                dsu_union(&mut dsu, anchor, root_list[c]);
            }
        }
    }

    // Build final DAG of components.
    let mut members_by_root = BTreeMap::<usize, Vec<usize>>::new();
    for i in 0..n {
        let r = dsu_find(&mut dsu, i);
        members_by_root.entry(r).or_default().push(i);
    }
    let final_roots: Vec<usize> = members_by_root.keys().copied().collect();
    let root_to_idx: BTreeMap<usize, usize> = final_roots
        .iter()
        .enumerate()
        .map(|(idx, &r)| (r, idx))
        .collect();
    let k = final_roots.len();
    let mut dag = vec![BTreeSet::<usize>::new(); k];
    let mut indegree = vec![0usize; k];
    for &(u, v) in &raw_edges {
        let cu = root_to_idx[&dsu_find(&mut dsu, u)];
        let cv = root_to_idx[&dsu_find(&mut dsu, v)];
        if cu != cv && dag[cu].insert(cv) {
            indegree[cv] += 1;
        }
    }

    let min_order: Vec<usize> = final_roots
        .iter()
        .map(|r| {
            members_by_root[r]
                .iter()
                .map(|&i| nodes[i].order)
                .min()
                .unwrap_or(usize::MAX)
        })
        .collect();

    let mut ready = BinaryHeap::<Reverse<(usize, usize)>>::new();
    for idx in 0..k {
        if indegree[idx] == 0 {
            ready.push(Reverse((min_order[idx], idx)));
        }
    }

    let mut units = Vec::with_capacity(k);
    while let Some(Reverse((_, comp_idx))) = ready.pop() {
        let members = &members_by_root[&final_roots[comp_idx]];
        if members.len() == 1 {
            units.push(PlannedUnit::Single(nodes[members[0]].id.clone()));
        } else {
            let ordered = order_group_members_providers_first(members, nodes);
            units.push(PlannedUnit::AtomicGroup(ordered));
        }
        for &next in &dag[comp_idx] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.push(Reverse((min_order[next], next)));
            }
        }
    }
    units
}

fn order_group_members_providers_first(members: &[usize], nodes: &[BatchNode]) -> Vec<String> {
    let m = members.len();
    let mut adj = vec![BTreeSet::<usize>::new(); m];
    let mut indeg = vec![0usize; m];
    for ci in 0..m {
        let c = &nodes[members[ci]];
        let c_manifest = c.candidate.as_ref().unwrap_or(&c.current);
        for pi in 0..m {
            if ci == pi {
                continue;
            }
            let p = &nodes[members[pi]];
            let p_manifest = p.candidate.as_ref().unwrap_or(&p.current);
            let depends = c_manifest
                .dependencies
                .iter()
                .any(|dep| !dep.optional && provides(p_manifest, &dep.target));
            if depends && adj[pi].insert(ci) {
                indeg[ci] += 1;
            }
        }
    }
    let mut heap = BinaryHeap::<Reverse<(usize, usize)>>::new();
    for i in 0..m {
        if indeg[i] == 0 {
            heap.push(Reverse((nodes[members[i]].order, i)));
        }
    }
    let mut visited = vec![false; m];
    let mut out = Vec::with_capacity(m);
    while let Some(Reverse((_, idx))) = heap.pop() {
        visited[idx] = true;
        out.push(nodes[members[idx]].id.clone());
        for &next in &adj[idx] {
            indeg[next] -= 1;
            if indeg[next] == 0 {
                heap.push(Reverse((nodes[members[next]].order, next)));
            }
        }
    }
    let mut rest: Vec<usize> = (0..m).filter(|&i| !visited[i]).collect();
    rest.sort_by_key(|&i| nodes[members[i]].order);
    for idx in rest {
        out.push(nodes[members[idx]].id.clone());
    }
    out
}

fn dsu_find(parent: &mut [usize], x: usize) -> usize {
    if parent[x] != x {
        parent[x] = dsu_find(parent, parent[x]);
    }
    parent[x]
}

fn dsu_union(parent: &mut [usize], a: usize, b: usize) {
    let ra = dsu_find(parent, a);
    let rb = dsu_find(parent, b);
    if ra != rb {
        parent[rb] = ra;
    }
}

fn tarjan_scc(n: usize, adj: &[BTreeSet<usize>]) -> Vec<Vec<usize>> {
    struct State<'a> {
        adj: &'a [BTreeSet<usize>],
        index: usize,
        indices: Vec<Option<usize>>,
        lowlink: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        sccs: Vec<Vec<usize>>,
    }
    fn dfs(v: usize, st: &mut State<'_>) {
        st.indices[v] = Some(st.index);
        st.lowlink[v] = st.index;
        st.index += 1;
        st.stack.push(v);
        st.on_stack[v] = true;
        for &w in &st.adj[v] {
            if st.indices[w].is_none() {
                dfs(w, st);
                st.lowlink[v] = st.lowlink[v].min(st.lowlink[w]);
            } else if st.on_stack[w] {
                st.lowlink[v] = st.lowlink[v].min(st.indices[w].unwrap_or(usize::MAX));
            }
        }
        if Some(st.lowlink[v]) == st.indices[v] {
            let mut comp = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on_stack[w] = false;
                comp.push(w);
                if w == v {
                    break;
                }
            }
            st.sccs.push(comp);
        }
    }
    let mut st = State {
        adj,
        index: 0,
        indices: vec![None; n],
        lowlink: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        sccs: Vec::new(),
    };
    for v in 0..n {
        if st.indices[v].is_none() {
            dfs(v, &mut st);
        }
    }
    st.sccs
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_runtime::{PluginDependencySpec, PluginRuntimeKind};

    fn manifest(
        id: &str,
        ver: &str,
        provides: &[&str],
        deps: &[(&str, Option<&str>)],
    ) -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(id, id, ver, PluginRuntimeKind::Declarative);
        m.schema_version = "2.1".into();
        m.runtime.parallel = true;
        m.provides = provides.iter().map(|s| (*s).to_owned()).collect();
        m.dependencies = deps
            .iter()
            .map(|(t, range)| PluginDependencySpec {
                target: (*t).to_owned(),
                version_range: range.map(str::to_owned),
                optional: false,
            })
            .collect();
        m
    }

    #[test]
    fn plan_update_batch_sorts_providers_before_consumers() {
        let consumer = BatchNode {
            id: "demo.consumer".into(),
            order: 0,
            current: manifest(
                "demo.consumer",
                "1.0.0",
                &[],
                &[("capability:alpha", Some("^1.0"))],
            ),
            candidate: Some(manifest(
                "demo.consumer",
                "1.1.0",
                &[],
                &[("capability:alpha", Some("^1.1"))],
            )),
        };
        let provider = BatchNode {
            id: "demo.provider".into(),
            order: 1,
            current: manifest("demo.provider", "1.0.0", &["capability:alpha"], &[]),
            candidate: Some(manifest(
                "demo.provider",
                "1.2.0",
                &["capability:alpha"],
                &[],
            )),
        };
        let plan = plan_update_batch(&[consumer, provider]);
        assert_eq!(
            plan,
            vec![
                PlannedUnit::Single("demo.provider".into()),
                PlannedUnit::Single("demo.consumer".into()),
            ]
        );
    }

    #[test]
    fn plan_update_batch_merges_lockstep_breaking_pair_into_atomic_group() {
        let consumer = BatchNode {
            id: "demo.consumer".into(),
            order: 0,
            current: manifest(
                "demo.consumer",
                "1.0.0",
                &[],
                &[("capability:alpha", Some("^1.0"))],
            ),
            candidate: Some(manifest(
                "demo.consumer",
                "2.0.0",
                &[],
                &[("capability:alpha", Some("^2.0"))],
            )),
        };
        let provider = BatchNode {
            id: "demo.provider".into(),
            order: 1,
            current: manifest("demo.provider", "1.0.0", &["capability:alpha"], &[]),
            candidate: Some(manifest(
                "demo.provider",
                "2.0.0",
                &["capability:alpha"],
                &[],
            )),
        };
        let plan = plan_update_batch(&[consumer, provider]);
        assert_eq!(
            plan,
            vec![PlannedUnit::AtomicGroup(vec![
                "demo.provider".into(),
                "demo.consumer".into(),
            ])]
        );
    }
}
