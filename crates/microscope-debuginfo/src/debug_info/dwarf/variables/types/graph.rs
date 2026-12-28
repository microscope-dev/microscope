//! Type-graph queries, wrapper byte-size propagation, and Kosaraju cycle detection.

use super::{
    Arc, TypeEntry, TypeId, TypeInfo, TypeKind, TypeReference, VariantDiscriminant, VecDeque,
};

pub(in crate::debug_info::dwarf::variables) trait TypeMetadataEntry {
    fn type_info(&self) -> std::result::Result<&TypeInfo, Arc<str>>;
}

impl TypeMetadataEntry for TypeEntry {
    fn type_info(&self) -> std::result::Result<&TypeInfo, Arc<str>> {
        match self {
            Self::Resolved(info) => Ok(info),
            Self::Malformed(reason) => Err(Arc::clone(reason)),
            Self::Building => Err("type graph did not finish building".into()),
        }
    }
}

pub(in crate::debug_info::dwarf::variables) trait TypeEntries {
    fn entry(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>>;
}

impl<T: TypeMetadataEntry> TypeEntries for [T] {
    fn entry(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>> {
        self.get(id.index()).map_or_else(
            || Err("type ID is outside the module arena".into()),
            TypeMetadataEntry::type_info,
        )
    }
}

impl TypeEntries for crate::image::types::TypeTable {
    fn entry(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>> {
        match self.node(id) {
            Some(microscope_core::TypeNode::Resolved(info)) => Ok(info),
            Some(microscope_core::TypeNode::Malformed { description, .. }) => {
                Err(Arc::clone(description))
            }
            None => Err("type ID is outside the module arena".into()),
        }
    }
}

pub(in crate::debug_info::dwarf::variables) fn type_info_from(
    types: &(impl TypeEntries + ?Sized),
    id: TypeId,
) -> std::result::Result<&TypeInfo, Arc<str>> {
    types.entry(id)
}

pub(in crate::debug_info::dwarf::variables) fn propagate_wrapper_sizes(types: &mut [TypeEntry]) {
    let mut dependents = vec![Vec::new(); types.len()];
    let mut ready = VecDeque::new();

    for (index, entry) in types.iter().enumerate() {
        let TypeEntry::Resolved(info) = entry else {
            continue;
        };

        if info.byte_size.is_some() {
            ready.push_back(index);
            continue;
        }

        let (TypeKind::Modified { target, .. }
        | TypeKind::Named {
            target: Some(target),
            ..
        }) = info.kind
        else {
            continue;
        };

        if let Some(target_dependents) = dependents.get_mut(target.id.index()) {
            target_dependents.push(index);
        }
    }

    while let Some(target) = ready.pop_front() {
        let Some(size) = types
            .get(target)
            .and_then(|entry| entry.type_info().ok())
            .and_then(|info| info.byte_size)
        else {
            continue;
        };

        let waiting = dependents
            .get_mut(target)
            .map(std::mem::take)
            .unwrap_or_default();

        for dependent in waiting {
            let Some(TypeEntry::Resolved(info)) = types.get_mut(dependent) else {
                continue;
            };

            if info.byte_size.is_none() {
                info.byte_size = Some(size);
                ready.push_back(dependent);
            }
        }
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "every node is below `types.len()`, since the edges keep only targets below it, \
              and `visited` and `assigned` hold that many"
)]
pub(in crate::debug_info::dwarf::variables) fn inline_storage_cycle_nodes(
    types: &[TypeEntry],
) -> Vec<usize> {
    let mut targets = Vec::new();
    let mut edges = Edges::default();

    for entry in types {
        if let TypeEntry::Resolved(info) = entry {
            targets.clear();
            inline_storage_targets(&info.kind, &mut targets);
            edges
                .targets
                .extend(targets.iter().filter(|target| **target < types.len()));
        }

        edges.ends.push(edges.targets.len());
    }

    let reverse = edges.reversed();

    let mut visited = vec![false; types.len()];
    let mut finish = Vec::with_capacity(types.len());
    let mut stack = Vec::new();
    for start in 0..types.len() {
        if visited[start] {
            continue;
        }

        visited[start] = true;
        stack.push((start, 0_usize));

        while let Some((node, edge_index)) = stack.last_mut() {
            if let Some(next) = edges.of(*node).get(*edge_index).copied() {
                *edge_index += 1;
                if !visited[next] {
                    visited[next] = true;
                    stack.push((next, 0));
                }
            } else {
                finish.push(*node);
                stack.pop();
            }
        }
    }

    let mut assigned = vec![false; types.len()];
    let mut cyclic_nodes = Vec::new();
    let mut component = Vec::new();
    let mut stack = Vec::new();

    for start in finish.into_iter().rev() {
        if assigned[start] {
            continue;
        }

        assigned[start] = true;
        component.clear();
        stack.push(start);

        while let Some(node) = stack.pop() {
            component.push(node);
            for predecessor in reverse.of(node) {
                if !assigned[*predecessor] {
                    assigned[*predecessor] = true;
                    stack.push(*predecessor);
                }
            }
        }

        let cyclic = component.len() > 1
            || component
                .first()
                .is_some_and(|node| edges.of(*node).contains(node));
        if cyclic {
            cyclic_nodes.extend_from_slice(&component);
        }
    }

    cyclic_nodes
}

#[derive(Default)]
struct Edges {
    targets: Vec<usize>,
    ends: Vec<usize>,
}

impl Edges {
    #[expect(
        clippy::indexing_slicing,
        reason = "`ends` holds where each node's targets end, in order, within `targets`"
    )]
    fn of(&self, node: usize) -> &[usize] {
        let start = node.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.targets[start..self.ends[node]]
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "every target is a node, below `ends.len()`, and the counted predecessors fill \
                  `targets`"
    )]
    fn reversed(&self) -> Self {
        let mut ends = vec![0; self.ends.len()];
        for target in &self.targets {
            ends[*target] += 1;
        }

        let mut total = 0;
        for end in &mut ends {
            total += *end;
            *end = total;
        }

        let mut next = ends.clone();
        let mut targets = vec![0; self.targets.len()];

        for source in (0..self.ends.len()).rev() {
            for target in self.of(source).iter().rev() {
                next[*target] -= 1;
                targets[next[*target]] = source;
            }
        }

        Self { targets, ends }
    }
}

fn inline_storage_targets(kind: &TypeKind, targets: &mut Vec<usize>) {
    let mut push = |reference: TypeReference| {
        targets.push(reference.id.index());
    };

    match kind {
        TypeKind::Enumeration {
            underlying: Some(target),
            ..
        }
        | TypeKind::Modified { target, .. }
        | TypeKind::Named {
            target: Some(target),
            ..
        } => push(*target),
        TypeKind::Array { element, .. } => push(*element),
        TypeKind::Record { members, bases, .. } => {
            for member in members.iter() {
                push(member.type_ref);
            }

            for base in bases.iter() {
                push(base.type_ref);
            }
        }
        TypeKind::Union { members, .. } => {
            for member in members.iter() {
                push(member.type_ref);
            }
        }
        TypeKind::Variant {
            common_members,
            bases,
            discriminant,
            variants,
            ..
        } => {
            for member in common_members.iter() {
                push(member.type_ref);
            }

            for base in bases.iter() {
                push(base.type_ref);
            }

            if let VariantDiscriminant::Stored(member) = discriminant.as_ref() {
                push(member.type_ref);
            }

            for variant in variants.iter() {
                for member in variant.members.iter() {
                    push(member.type_ref);
                }
            }
        }
        TypeKind::Signature {
            returns,
            parameters,
            ..
        } => {
            if let Some(returns) = returns {
                push(*returns);
            }

            for parameter in parameters.iter() {
                push(*parameter);
            }
        }
        TypeKind::Base(_)
        | TypeKind::Function
        | TypeKind::Enumeration {
            underlying: None, ..
        }
        | TypeKind::Pointer { .. }
        | TypeKind::Reference { .. }
        | TypeKind::Slice { .. }
        | TypeKind::RuntimeArray { .. }
        | TypeKind::Named { target: None, .. }
        | TypeKind::Unspecified
        | TypeKind::Opaque { .. } => {}
    }
}
