//! Scale regressions for audit fix #22.
//!
//! These fixtures are large enough that the previous implementation took quadratic time or
//! exhausted the comparison budget on valid duplicate selections.

use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

use gql::{GraphQLError, Schema, ValidationOptions, parser::parse_query, validate};

const TIME_LIMIT: Duration = Duration::from_secs(5);

fn schema() -> Schema {
    Schema::from_sdl(
        "type Query { x: String left: String right: Int box: Box } type Box { x: String }",
    )
    .expect("valid schema")
}

fn validate_source(source: &str) -> (Vec<GraphQLError>, Duration) {
    let document = parse_query(source).expect("document parses");
    let schema = schema();
    let started = Instant::now();
    let errors = validate(
        &schema,
        &document,
        &ValidationOptions {
            introspection: true,
            max_depth: 32,
            max_errors: 100,
        },
    );
    (errors, started.elapsed())
}

fn duplicate_leaf_query(count: usize) -> String {
    let mut source = String::with_capacity(count * 5 + 3);
    source.push('{');
    for _ in 0..count {
        source.push_str(" x: x");
    }
    source.push_str(" }");
    source
}

fn disjoint_nested_query(count: usize) -> String {
    let mut source = String::with_capacity(count * 24 + 20);
    source.push_str("{ box {");
    for index in 0..count {
        write!(&mut source, " a{index}: x").expect("write to query");
    }
    source.push_str(" } box {");
    for index in 0..count {
        write!(&mut source, " b{index}: x").expect("write to query");
    }
    source.push_str(" } }");
    source
}

#[test]
fn thousands_of_duplicate_leaf_aliases_validate_quickly() {
    let (errors, elapsed) = validate_source(&duplicate_leaf_query(4_000));
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        elapsed < TIME_LIMIT,
        "validating 4,000 duplicate aliases took {elapsed:?}"
    );
}

#[test]
fn disjoint_nested_response_keys_validate_without_budget_error() {
    let (errors, elapsed) = validate_source(&disjoint_nested_query(4_000));
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        !errors
            .iter()
            .any(|error| error.message().contains("comparison budget")),
        "valid disjoint keys exhausted the comparison budget: {errors:?}"
    );
    assert!(
        elapsed < TIME_LIMIT,
        "validating 8,000 disjoint nested aliases took {elapsed:?}"
    );
}

#[test]
fn genuine_conflict_is_still_reported() {
    let (errors, _) = validate_source("{ x: left x: right }");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]
            .message()
            .contains("they have differing field names"),
        "{errors:?}"
    );
    assert_eq!(errors[0].locations().len(), 2);
}
