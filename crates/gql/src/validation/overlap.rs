//! `OverlappingFieldsCanBeMerged`.
//!
//! Two fields may share a response key only when they are the same field selected with the same
//! arguments and compatible types. Fields coming from fragments are only compared when their
//! parent types can occur together, and comparisons are memoised so fragments shared by many
//! operations are not rechecked exponentially often. An aggregate comparison budget bounds the
//! work done by both direct and recursively merged selection sets.

use std::hash::{Hash, Hasher};

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet, FxHasher};

use smallvec::SmallVec;

use crate::{
    ast::{Argument, Document, Field, FragmentDefinition, Selection, SelectionSet, Value},
    error::{GraphQLError, Location},
    schema::Schema,
    types::{Type, TypeRef},
    validation::{ValidationOptions, visitor::field_context},
};

#[derive(Clone, Copy)]
struct Entry<'a> {
    parent: &'a Type,
    field: &'a Field<'a>,
    return_type: &'a TypeRef,
}

/// Entries found in one selection set. Selection sets are usually tiny, so the list lives
/// inline and only pathological documents spill to the heap.
type Entries<'a> = SmallVec<[Entry<'a>; 8]>;

/// One response key's entries, in document order.
type Group<'a> = (&'a str, SmallVec<[Entry<'a>; 4]>);

/// Above this many response keys a hash index beats a linear scan.
const LINEAR_INDEX_LIMIT: usize = 16;

/// Maximum number of field pairs compared during one overlap validation pass.
///
/// The budget is shared by top-level groups and recursive merged-field comparisons. Reserving a
/// whole group's pairs before entering its loops prevents a single large group from monopolising
/// the pass before the limit can be observed.
const MAX_OVERLAP_COMPARISONS: usize = 100_000;

fn unordered_pair_count(len: usize) -> usize {
    len.saturating_mul(len.saturating_sub(1)) / 2
}

/// Group entries by response key, preserving first-seen order.
fn group_entries<'a>(entries: Entries<'a>) -> SmallVec<[Group<'a>; 8]> {
    let mut groups: SmallVec<[Group<'a>; 8]> = SmallVec::new();
    let mut index: Option<HashMap<&'a str, usize>> = None;
    for entry in entries {
        let key = entry.field.response_key();
        if let Some(index) = &mut index {
            if let Some(position) = index.get(key).copied() {
                groups[position].1.push(entry);
            } else {
                index.insert(key, groups.len());
                groups.push((key, smallvec::smallvec![entry]));
            }
            continue;
        }
        if let Some(position) = groups.iter().position(|(known, _)| *known == key) {
            groups[position].1.push(entry);
            continue;
        }
        groups.push((key, smallvec::smallvec![entry]));
        if groups.len() > LINEAR_INDEX_LIMIT {
            index = Some(
                groups
                    .iter()
                    .enumerate()
                    .map(|(position, (key, _))| (*key, position))
                    .collect(),
            );
        }
    }
    groups
}

/// Hash an argument list so equivalent leaves share a deduplication bucket.
///
/// Argument order is ignored, matching [`same_arguments`]. The hash is only a bucket: callers
/// must still confirm equality with [`same_arguments`] so collisions cannot hide a conflict.
fn hash_arguments(arguments: &[Argument<'_>]) -> u64 {
    let mut combined = arguments.len() as u64;
    for argument in arguments {
        let mut hasher = FxHasher::default();
        argument.name.hash(&mut hasher);
        hash_value(&argument.value, &mut hasher);
        combined = combined.wrapping_add(hasher.finish());
    }
    combined
}

fn hash_value(value: &Value<'_>, hasher: &mut FxHasher) {
    match value {
        Value::Variable(name) => {
            0u8.hash(hasher);
            name.hash(hasher);
        }
        Value::Int(value) => {
            1u8.hash(hasher);
            value.hash(hasher);
        }
        Value::Float(value) => {
            2u8.hash(hasher);
            value.to_bits().hash(hasher);
        }
        Value::String(value) => {
            3u8.hash(hasher);
            value.hash(hasher);
        }
        Value::Boolean(value) => {
            4u8.hash(hasher);
            value.hash(hasher);
        }
        Value::Null => 5u8.hash(hasher),
        Value::Enum(value) => {
            6u8.hash(hasher);
            value.hash(hasher);
        }
        Value::List(values) => {
            7u8.hash(hasher);
            values.len().hash(hasher);
            for value in values {
                hash_value(value, hasher);
            }
        }
        Value::Object(fields) => {
            8u8.hash(hasher);
            fields.len().hash(hasher);
            // Object fields are order-insensitive, so combine their hashes commutatively.
            let mut combined = 0u64;
            for field in fields {
                let mut field_hasher = FxHasher::default();
                field.name.hash(&mut field_hasher);
                hash_value(&field.value, &mut field_hasher);
                combined = combined.wrapping_add(field_hasher.finish());
            }
            combined.hash(hasher);
        }
    }
}

/// Remove equivalent leaf entries from one response-key group, keeping the first representative.
///
/// Two leaves are equivalent when their parent type, field name, return type and arguments all
/// match. Entries with sub-selections are always kept because their children still need to be
/// compared recursively.
fn deduplicate_leaves<'a>(entries: &mut SmallVec<[Entry<'a>; 4]>) {
    if entries.len() < 2 {
        return;
    }

    let mut index: HashMap<(&'a str, &'a str, &'a TypeRef, u64), SmallVec<[usize; 2]>> =
        HashMap::default();
    let mut kept: SmallVec<[Entry<'a>; 4]> = SmallVec::with_capacity(entries.len());

    for entry in entries.drain(..) {
        if entry.field.selection_set.is_some() {
            kept.push(entry);
            continue;
        }

        let key = (
            entry.parent.name().as_ref(),
            entry.field.name,
            entry.return_type,
            hash_arguments(&entry.field.arguments),
        );
        let duplicate = index.get(&key).is_some_and(|candidates| {
            candidates.iter().any(|&position| {
                same_arguments(&kept[position].field.arguments, &entry.field.arguments)
            })
        });
        if duplicate {
            continue;
        }

        index.entry(key).or_default().push(kept.len());
        kept.push(entry);
    }

    *entries = kept;
}

type Visited<'a> = crate::validation::NameSet<'a>;

struct State<'a, 'b> {
    schema: &'a Schema,
    options: &'b ValidationOptions,
    fragments: &'b HashMap<&'a str, &'a FragmentDefinition<'a>>,
    errors: &'b mut Vec<GraphQLError>,
    /// Field pairs already compared, keyed by location, parent type and whether the pair was
    /// reached through mutually exclusive object fragments.
    compared: HashSet<(Location, Location, &'a str, &'a str, bool)>,
    /// Conflicts already reported, to avoid duplicates when the same selection set is reached
    /// through more than one fragment.
    reported: HashSet<(String, Location, Location)>,
    /// Pairwise comparisons left in the aggregate work budget.
    comparisons_remaining: usize,
    /// Whether the budget error has already been emitted and pair enumeration must stop.
    budget_exhausted: bool,
}

impl<'a> State<'a, '_> {
    fn reserve_comparisons(&mut self, count: usize) -> bool {
        if self.budget_exhausted {
            return false;
        }
        if count > self.comparisons_remaining {
            self.comparisons_remaining = 0;
            self.budget_exhausted = true;
            self.errors.push(GraphQLError::new(format!(
                "Overlapping fields validation exceeded the comparison budget of {MAX_OVERLAP_COMPARISONS}."
            )));
            return false;
        }
        self.comparisons_remaining -= count;
        true
    }

    fn collect(
        &self,
        parent: &'a Type,
        selection_set: &'a SelectionSet<'a>,
        visited: &mut Visited<'a>,
        out: &mut Entries<'a>,
    ) {
        for selection in &selection_set.items {
            match selection {
                Selection::Field(field) => {
                    let context = field_context(self.schema, self.options, Some(parent), field);
                    if let Some(return_type) = context.return_type {
                        out.push(Entry {
                            parent,
                            field,
                            return_type,
                        });
                    }
                }
                Selection::InlineFragment(fragment) => {
                    let condition = fragment
                        .type_condition
                        .and_then(|name| self.schema.get_type(name))
                        .filter(|ty| ty.is_composite())
                        .unwrap_or(parent);
                    self.collect(condition, &fragment.selection_set, visited, out);
                }
                Selection::FragmentSpread(spread) => {
                    let Some(fragment) = self.fragments.get(spread.name) else {
                        continue;
                    };
                    // A selection set only needs one expansion of a given fragment, even when
                    // it is spread more than once.
                    if !visited.insert(spread.name) {
                        continue;
                    }
                    let condition = self
                        .schema
                        .get_type(fragment.type_condition)
                        .filter(|ty| ty.is_composite())
                        .unwrap_or(parent);
                    self.collect(condition, &fragment.selection_set, visited, out);
                }
            }
        }
    }

    fn named_composite(&self, ty: &TypeRef) -> Option<&'a Type> {
        self.schema
            .get_type(ty.named_type())
            .filter(|ty| ty.is_composite())
    }

    fn types_conflict(&self, left: &TypeRef, right: &TypeRef) -> bool {
        match (left, right) {
            (TypeRef::NonNull(left), TypeRef::NonNull(right)) => self.types_conflict(left, right),
            (TypeRef::NonNull(_), _) | (_, TypeRef::NonNull(_)) => true,
            (TypeRef::List(left), TypeRef::List(right)) => self.types_conflict(left, right),
            (TypeRef::List(_), _) | (_, TypeRef::List(_)) => true,
            (TypeRef::Named(left), TypeRef::Named(right)) => {
                if left == right {
                    return false;
                }
                let left_is_leaf = self.schema.get_type(left).is_some_and(|ty| ty.is_leaf());
                let right_is_leaf = self.schema.get_type(right).is_some_and(|ty| ty.is_leaf());
                left_is_leaf || right_is_leaf
            }
        }
    }

    fn compare(
        &mut self,
        response_key: &str,
        left: &Entry<'a>,
        right: &Entry<'a>,
        parent_fields_mutually_exclusive: bool,
    ) {
        // Fields on two distinct object types can never both apply at runtime, so the spec
        // exempts them from the name/argument part of the merge check. Their *response shape*
        // must still agree: `... on Dog { x: nickname }` and `... on Cat { x: meowVolume }`
        // conflict when the two types differ, because a client would otherwise receive both a
        // string and an int under the same response key depending on the runtime type.
        let mutually_exclusive = parent_fields_mutually_exclusive
            || (left.parent.name() != right.parent.name()
                && matches!(left.parent, Type::Object(_))
                && matches!(right.parent, Type::Object(_)));

        let (first, second) = if left.field.location <= right.field.location {
            (left, right)
        } else {
            (right, left)
        };
        if !self.compared.insert((
            first.field.location,
            second.field.location,
            first.parent.name().as_ref(),
            second.parent.name().as_ref(),
            mutually_exclusive,
        )) {
            return;
        }

        let reason = if !mutually_exclusive && left.field.name != right.field.name {
            Some(format!(
                "they have differing field names (\"{}\" and \"{}\")",
                left.field.name, right.field.name
            ))
        } else if !mutually_exclusive
            && !same_arguments(&left.field.arguments, &right.field.arguments)
        {
            Some("they have differing arguments".to_owned())
        } else if self.types_conflict(left.return_type, right.return_type) {
            Some(format!(
                "they return conflicting types \"{}\" and \"{}\"",
                left.return_type, right.return_type
            ))
        } else {
            None
        };

        if let Some(reason) = reason {
            self.report(response_key, first, second, &reason);
            return;
        }

        let (Some(left_parent), Some(right_parent)) = (
            self.named_composite(left.return_type),
            self.named_composite(right.return_type),
        ) else {
            return;
        };

        let mut left_entries = Entries::new();
        if let Some(selection_set) = &left.field.selection_set {
            self.collect(
                left_parent,
                selection_set,
                &mut Visited::new(),
                &mut left_entries,
            );
        }
        let mut right_entries = Entries::new();
        if let Some(selection_set) = &right.field.selection_set {
            self.collect(
                right_parent,
                selection_set,
                &mut Visited::new(),
                &mut right_entries,
            );
        }

        // Collecting both sides is work in its own right, so charge it before the pair loops.
        // This is what keeps nested documents whose response keys never overlap bounded.
        if !self.reserve_comparisons(left_entries.len() + right_entries.len()) {
            return;
        }

        let mut left_groups = group_entries(left_entries);
        let mut right_groups = group_entries(right_entries);
        for (_, group) in &mut left_groups {
            deduplicate_leaves(group);
        }
        for (_, group) in &mut right_groups {
            deduplicate_leaves(group);
        }

        // Response keys rarely overlap, and the right side is often much larger than the left.
        // Indexing it once turns the disjoint-keys case from O(left * right) into O(left + right).
        let right_index: Option<HashMap<&str, usize>> = (right_groups.len() > LINEAR_INDEX_LIMIT)
            .then(|| {
                right_groups
                    .iter()
                    .enumerate()
                    .map(|(position, (key, _))| (*key, position))
                    .collect()
            });

        for (key, left_group) in &left_groups {
            let right_position = match &right_index {
                Some(index) => index.get(key).copied(),
                None => right_groups.iter().position(|(known, _)| known == key),
            };
            let Some(position) = right_position else {
                continue;
            };
            let (_, right_group) = &right_groups[position];
            let pair_count = left_group.len().saturating_mul(right_group.len());
            if !self.reserve_comparisons(pair_count) {
                return;
            }
            for left_entry in left_group {
                for right_entry in right_group {
                    self.compare(key, left_entry, right_entry, mutually_exclusive);
                    if self.budget_exhausted {
                        return;
                    }
                }
            }
        }
    }

    fn report(&mut self, response_key: &str, first: &Entry<'a>, second: &Entry<'a>, reason: &str) {
        if !self.reported.insert((
            response_key.to_owned(),
            first.field.location,
            second.field.location,
        )) {
            return;
        }
        self.errors.push(
            GraphQLError::new(format!(
                "Fields \"{response_key}\" conflict because {reason}. Use different aliases on the fields to fetch both if this was intentional."
            ))
            .at(first.field.location)
            .at(second.field.location),
        );
    }

    fn check_selection_set(&mut self, parent: &'a Type, selection_set: &'a SelectionSet<'a>) {
        if self.budget_exhausted {
            return;
        }
        let mut entries = Entries::new();
        self.collect(parent, selection_set, &mut Visited::new(), &mut entries);

        let mut groups = group_entries(entries);
        for (_, group) in &mut groups {
            deduplicate_leaves(group);
        }
        for (key, group) in &groups {
            if !self.reserve_comparisons(unordered_pair_count(group.len())) {
                return;
            }
            for left in 0..group.len() {
                for right in (left + 1)..group.len() {
                    self.compare(key, &group[left], &group[right], false);
                    if self.budget_exhausted {
                        return;
                    }
                }
            }
        }

        // Nested selection sets are compared in their own right. Fragment definitions are
        // checked separately, so spreads are not descended into here.
        for selection in &selection_set.items {
            match selection {
                Selection::Field(field) => {
                    if let Some(child_set) = &field.selection_set {
                        let context = field_context(self.schema, self.options, Some(parent), field);
                        if let Some(child) = context
                            .return_type
                            .as_ref()
                            .and_then(|ty| self.schema.get_type(ty.named_type()))
                            .filter(|ty| ty.is_composite())
                        {
                            self.check_selection_set(child, child_set);
                        }
                    }
                }
                Selection::InlineFragment(fragment) => {
                    let condition = fragment
                        .type_condition
                        .and_then(|name| self.schema.get_type(name))
                        .filter(|ty| ty.is_composite())
                        .unwrap_or(parent);
                    self.check_selection_set(condition, &fragment.selection_set);
                }
                Selection::FragmentSpread(_) => {}
            }
        }
    }
}

/// Whether two argument lists are equivalent, ignoring order.
fn same_arguments(left: &[Argument<'_>], right: &[Argument<'_>]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().all(|argument| {
        right
            .iter()
            .find(|other| other.name == argument.name)
            .is_some_and(|other| same_value(&argument.value, &other.value))
    })
}

fn same_value(left: &Value<'_>, right: &Value<'_>) -> bool {
    match (left, right) {
        (Value::Variable(left), Value::Variable(right)) => left == right,
        (Value::Int(left), Value::Int(right)) => left == right,
        (Value::Float(left), Value::Float(right)) => left == right,
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Boolean(left), Value::Boolean(right)) => left == right,
        (Value::Null, Value::Null) => true,
        (Value::Enum(left), Value::Enum(right)) => left == right,
        (Value::List(left), Value::List(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_value(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|field| {
                    right
                        .iter()
                        .find(|other| other.name == field.name)
                        .is_some_and(|other| same_value(&field.value, &other.value))
                })
        }
        _ => false,
    }
}

/// Validate `OverlappingFieldsCanBeMerged` for every operation and fragment definition.
pub(crate) fn check<'a>(
    schema: &'a Schema,
    options: &ValidationOptions,
    fragments: &HashMap<&'a str, &'a FragmentDefinition<'a>>,
    document: &'a Document<'a>,
    errors: &mut Vec<GraphQLError>,
) {
    let mut state = State {
        schema,
        options,
        fragments,
        errors,
        compared: HashSet::default(),
        reported: HashSet::default(),
        comparisons_remaining: MAX_OVERLAP_COMPARISONS,
        budget_exhausted: false,
    };

    for operation in document.operations() {
        let Some(root) = crate::validation::root_type(schema, operation.kind) else {
            continue;
        };
        state.check_selection_set(root, &operation.selection_set);
        if state.budget_exhausted {
            return;
        }
    }

    for fragment in document.fragments() {
        if let Some(condition) = schema
            .get_type(fragment.type_condition)
            .filter(|ty| ty.is_composite())
        {
            state.check_selection_set(condition, &fragment.selection_set);
            if state.budget_exhausted {
                return;
            }
        }
    }
}
