use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

use gql::{GraphQLError, Schema, ValidationOptions, parser::parse_query, validate};

const USAGES: usize = 20_000;

fn schema() -> Schema {
    Schema::from_sdl("type Query { sum(values: [Int!]!): Int }").expect("valid schema")
}

fn options() -> ValidationOptions {
    ValidationOptions {
        introspection: true,
        max_errors: 100,
        ..Default::default()
    }
}

/// One variable declared as `String` and used in an `Int!` list position once per alias. Every
/// usage sits at a distinct location, so none of the invalid-position errors dedupe.
fn invalid_usage_query(count: usize) -> String {
    let mut source = String::with_capacity(count * 26 + 64);
    source.push_str("query Q($b: String) {");
    for index in 0..count {
        write!(&mut source, " a{index}: sum(values: [$b])").expect("write to query");
    }
    source.push('}');
    source
}

fn validate_source(source: &str, options: &ValidationOptions) -> Vec<GraphQLError> {
    let document = parse_query(source).expect("document parses");
    validate(&schema(), &document, options)
}

#[test]
fn capped_validation_of_many_invalid_positions_is_fast() {
    let source = invalid_usage_query(USAGES);
    let document = parse_query(&source).expect("document parses");
    let schema = schema();
    let options = options();

    let started = Instant::now();
    let errors = validate(&schema, &document, &options);
    let elapsed = started.elapsed();

    assert_eq!(errors.len(), 100, "max_errors must cap invalid positions");
    assert!(
        errors.iter().all(|error| error.message()
            == "Variable \"$b\" of type \"String\" used in position expecting type \"Int!\"."),
        "{errors:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "capped validation exceeded its work budget: {elapsed:?}"
    );
}

#[test]
fn original_variable_messages_and_counts_are_unchanged() {
    let errors = validate_source(
        "query Q($unused1: String, $unused2: String, $bad: String) { sum(values: [$bad]) }",
        &options(),
    );
    let messages = errors.iter().map(GraphQLError::message).collect::<Vec<_>>();
    assert_eq!(
        messages,
        vec![
            "Variable \"$unused1\" is never used in operation \"Q\".",
            "Variable \"$unused2\" is never used in operation \"Q\".",
            "Variable \"$bad\" of type \"String\" used in position expecting type \"Int!\".",
        ]
    );
}

#[test]
fn unlimited_errors_reports_every_distinct_invalid_usage() {
    let source = invalid_usage_query(USAGES);
    let document = parse_query(&source).expect("document parses");
    let schema = schema();
    let options = ValidationOptions {
        introspection: true,
        max_errors: 0,
        ..Default::default()
    };

    let started = Instant::now();
    let errors = validate(&schema, &document, &options);
    let elapsed = started.elapsed();

    assert_eq!(errors.len(), USAGES, "one error per distinct invalid usage");
    assert!(
        errors.iter().all(|error| error.message()
            == "Variable \"$b\" of type \"String\" used in position expecting type \"Int!\"."),
        "unexpected error message"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "unlimited validation exceeded its work budget: {elapsed:?}"
    );
}
