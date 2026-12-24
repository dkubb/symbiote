//! Dependency-context joining and verified contribution lineage tracking.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use symbiote_context::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, MAX_CONTEXT_ITEMS,
    check_slices_byte_limit, common_prefix_len,
};
use symbiote_event_log::EventId;
use symbiote_petri::{GuardTag, PortKind};

use super::ExecutionState;
use super::model::{
    TokenLineage, VerifiedContribution, VerifiedContributionSet, VerifiedContributions,
};
use crate::domain::KernelToken;
use crate::proofs::{
    DEFAULT_COMPOSITE_ENTRY_OUTCOME, check_composite_entry_outcome, checked_provenance_join_len,
    dedup_contributions_in_port_order,
};
use crate::protocol::KernelError;

pub(super) fn derive_composite_entry_outcome(
    consumed_pairs: &[(PortKind, KernelToken)],
) -> GuardTag {
    check_composite_entry_outcome(
        consumed_pairs.first().map(|(_, token)| *token.tag()),
        DEFAULT_COMPOSITE_ENTRY_OUTCOME,
    )
}

pub(super) fn single_dependency_context_id(
    consumed_pairs: &[(PortKind, KernelToken)],
) -> Option<ContextId> {
    let mut dep_tokens = consumed_pairs
        .iter()
        .filter(|(kind, _)| *kind == PortKind::Dependency)
        .map(|(_, token)| (*token.origin(), *token.data()));
    let (first_origin, first_id) = dep_tokens.next()?;
    dep_tokens.all(|(origin, id)| origin == first_origin && id == first_id).then_some(first_id)
}

pub(super) fn has_distinct_dependency_contexts(consumed_pairs: &[(PortKind, KernelToken)]) -> bool {
    let mut dep_tokens = consumed_pairs
        .iter()
        .filter(|(kind, _)| *kind == PortKind::Dependency)
        .map(|(_, token)| (*token.origin(), *token.data()));
    let Some((first_origin, first_id)) = dep_tokens.next() else {
        return false;
    };
    dep_tokens.any(|(origin, id)| origin != first_origin || id != first_id)
}

pub(super) type BorrowedSliceJoin<'a, Item> = (Vec<&'a [Item]>, usize);
type VerifiedSliceJoin<'a, Item> = (Vec<&'a [Item]>, usize, VerifiedContributions);
type BorrowedJoinPlan<'a, Item> = (Vec<&'a [Item]>, usize, Option<VerifiedContributions>);

impl ExecutionState {
    pub(super) fn check_dependency_join_bounds<Item: Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &ContextStore<Item>,
    ) -> Result<(), KernelError> {
        self.collect_dependency_join_slices(tokens, store).map(|_| ())
    }

    pub(super) fn join_dependency_contexts<Item: Clone + Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &ContextStore<Item>,
    ) -> Result<Context<Item>, KernelError> {
        self.join_dependency_contexts_with_contributions(tokens, store).map(|(ctx, _)| ctx)
    }

    fn collect_dependency_join_slices<'a, Item: Eq + ContextItemBytes>(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &'a ContextStore<Item>,
    ) -> Result<BorrowedJoinPlan<'a, Item>, KernelError> {
        let mut dep_origins = Vec::new();
        let mut dep_contexts = Vec::new();
        for (kind, token) in tokens {
            if *kind == PortKind::Dependency {
                let ctx_id = *token.data();
                let Some(ctx) = store.get(ctx_id) else {
                    return Err(KernelError::MissingContext(ctx_id));
                };
                dep_origins.push(*token.origin());
                dep_contexts.push(ctx);
            }
        }
        if dep_contexts.is_empty() {
            return Ok((
                Vec::new(),
                0,
                Some(VerifiedContributionSet {
                    witness: store.provenance_witness(),
                    entries: Arc::from([]),
                }),
            ));
        }
        if dep_contexts.len() == 1 {
            let contribs = self
                .token_lineage
                .get(&dep_origins[0])
                .and_then(|lineage| lineage.verified_contributions.as_ref())
                .filter(|contribs| contribs.is_valid_for(store))
                .cloned();
            if contribs.is_none()
                && let Some(nodes) = collect_indexed_lineage(&dep_origins, &self.token_lineage)
            {
                drop(collect_lineage_contexts(&nodes, store)?);
            }
            return Ok((vec![dep_contexts[0].items()], dep_contexts[0].len(), contribs));
        }
        if let Some((slices, total_len, contribs)) =
            join_slices_with_verified_contributions(&dep_origins, &self.token_lineage, store)?
        {
            return Ok((slices, total_len, Some(contribs)));
        }
        if let Some((slices, total_len)) =
            try_provenance_join_slices(&dep_origins, &self.token_lineage, store)?
        {
            return Ok((slices, total_len, None));
        }
        let slices: Vec<&'a [Item]> = dep_contexts.iter().map(|ctx| ctx.items()).collect();
        let prefix_len = common_prefix_len(&slices);
        let mut total_len = prefix_len;
        let mut parts: Vec<&'a [Item]> = Vec::with_capacity(slices.len() + 1);
        parts.push(&slices[0][..prefix_len]);
        for slice in &slices {
            let suffix = &slice[prefix_len..];
            if suffix.len() > MAX_CONTEXT_ITEMS - total_len {
                return Err(KernelError::Context(ContextError::LimitExceeded));
            }
            total_len += suffix.len();
            parts.push(suffix);
        }
        let _ = check_slices_byte_limit(&parts).map_err(KernelError::Context)?;
        Ok((parts, total_len, None))
    }

    pub(super) fn join_dependency_contexts_with_contributions<
        Item: Clone + Eq + ContextItemBytes,
    >(
        &self,
        tokens: &[(PortKind, KernelToken)],
        store: &ContextStore<Item>,
    ) -> Result<(Context<Item>, Option<VerifiedContributions>), KernelError> {
        let (slices, _total_len, contribs) = self.collect_dependency_join_slices(tokens, store)?;
        Context::try_from_slices(&slices)
            .map(|context| (context, contribs))
            .map_err(KernelError::Context)
    }
}

pub(super) fn join_slices_with_verified_contributions<'a, Item: Eq + ContextItemBytes>(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
    store: &'a ContextStore<Item>,
) -> Result<Option<VerifiedSliceJoin<'a, Item>>, KernelError> {
    let mut flat_contribs: Vec<&VerifiedContribution> = Vec::new();
    let mut keys_and_lens: Vec<((u16, u64), usize)> = Vec::new();
    for root in roots {
        let Some(contribs) = lineage
            .get(root)
            .and_then(|node| node.verified_contributions.as_ref())
            .filter(|contribs| contribs.is_valid_for(store))
        else {
            return Ok(None);
        };
        for contrib in contribs.entries.iter() {
            flat_contribs.push(contrib);
            keys_and_lens.push((
                (*contrib.event_id.producer(), *contrib.event_id.seq()),
                contrib.delta_end - contrib.delta_start,
            ));
        }
    }

    let Some((kept_indices, total_len)) = dedup_contributions_in_port_order(&keys_and_lens) else {
        return Err(KernelError::Context(ContextError::LimitExceeded));
    };
    let merged: Vec<VerifiedContribution> =
        kept_indices.into_iter().map(|idx| flat_contribs[idx].clone()).collect();
    let slices: Vec<&'a [Item]> = merged
        .iter()
        .filter_map(|contrib| {
            store
                .get(contrib.context_id)
                .and_then(|ctx| ctx.items().get(contrib.delta_start..contrib.delta_end))
        })
        .collect();
    let _ = check_slices_byte_limit(&slices).map_err(KernelError::Context)?;
    Ok(Some((
        slices,
        total_len,
        VerifiedContributionSet { witness: store.provenance_witness(), entries: Arc::from(merged) },
    )))
}

struct IndexedLineageNode {
    context_id: ContextId,
    parent_indices: Vec<usize>,
    is_passthrough: bool,
}

fn collect_indexed_lineage(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
) -> Option<Vec<IndexedLineageNode>> {
    let mut visited = BTreeSet::new();
    let mut idx_by_event: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut nodes: Vec<IndexedLineageNode> = Vec::new();
    let mut stack: Vec<(EventId, Option<&TokenLineage>)> = Vec::new();

    for &root in roots.iter().rev() {
        stack.push((root, None));
    }

    while let Some((event_id, expanded_node)) = stack.pop() {
        if let Some(node) = expanded_node {
            let parent_indices: Vec<usize> = node
                .dep_origins
                .iter()
                .filter_map(|parent| idx_by_event.get(parent).copied())
                .collect();
            let idx = nodes.len();
            let _ = idx_by_event.insert(event_id, idx);
            nodes.push(IndexedLineageNode {
                context_id: node.context_id,
                parent_indices,
                is_passthrough: node.is_passthrough,
            });
            continue;
        }
        if !visited.insert(event_id) {
            continue;
        }
        let node = lineage.get(&event_id)?;
        stack.push((event_id, Some(node)));
        for &parent in node.dep_origins.iter().rev() {
            if !visited.contains(&parent) {
                stack.push((parent, None));
            }
        }
    }
    Some(nodes)
}

fn collect_lineage_contexts<'a, Item>(
    nodes: &[IndexedLineageNode],
    store: &'a ContextStore<Item>,
) -> Result<Vec<&'a Context<Item>>, KernelError> {
    let mut contexts = Vec::with_capacity(nodes.len());
    for node in nodes {
        let Some(ctx) = store.get(node.context_id) else {
            return Err(KernelError::MissingContext(node.context_id));
        };
        contexts.push(ctx);
    }
    Ok(contexts)
}

pub(super) fn try_provenance_join_slices<'a, Item: Eq + ContextItemBytes>(
    roots: &[EventId],
    lineage: &BTreeMap<EventId, TokenLineage>,
    store: &'a ContextStore<Item>,
) -> Result<Option<BorrowedSliceJoin<'a, Item>>, KernelError> {
    let Some(nodes) = collect_indexed_lineage(roots, lineage) else {
        return Ok(None);
    };
    let node_contexts = collect_lineage_contexts(&nodes, store)?;
    let mut deltas: Vec<&'a [Item]> = Vec::with_capacity(nodes.len());
    let mut delta_lens: Vec<usize> = Vec::with_capacity(nodes.len());
    let mut node_contribs: Vec<Vec<usize>> = Vec::with_capacity(nodes.len());
    let mut seen_stamp: Vec<usize> = vec![0; nodes.len()];

    for (idx, (node, ctx)) in nodes.iter().zip(node_contexts.iter()).enumerate() {
        let items = ctx.items();
        let stamp = idx + 1;
        let mut my_contribs = Vec::new();

        let prefix_len = if node.parent_indices.is_empty() {
            0
        } else {
            let mut pos = 0usize;
            for &parent_idx in &node.parent_indices {
                for &anc_idx in &node_contribs[parent_idx] {
                    if seen_stamp[anc_idx] == stamp {
                        continue;
                    }
                    seen_stamp[anc_idx] = stamp;
                    let anc_delta = deltas[anc_idx];
                    if !items.get(pos..).is_some_and(|rest| rest.starts_with(anc_delta)) {
                        return Ok(None);
                    }
                    pos += anc_delta.len();
                    my_contribs.push(anc_idx);
                }
            }
            pos
        };

        if node.is_passthrough && items.len() != prefix_len {
            return Ok(None);
        }

        let delta = &items[prefix_len..];
        if !delta.is_empty() {
            my_contribs.push(idx);
        }
        deltas.push(delta);
        delta_lens.push(delta.len());
        node_contribs.push(my_contribs);
    }

    let Some(total_len) = checked_provenance_join_len(&delta_lens) else {
        return Err(KernelError::Context(ContextError::LimitExceeded));
    };
    let _ = check_slices_byte_limit(&deltas).map_err(KernelError::Context)?;
    Ok(Some((deltas, total_len)))
}
