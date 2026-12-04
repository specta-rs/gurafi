use std::{fmt::Write as _, time::Instant};

use gql::{GraphQLError, Schema, ValidationOptions, parser::parse_query, validate};

fn schema() -> Schema {
    Schema::from_sdl(
        "type Query { x: String left: String right: Int box: Box } \
         type Box { x: String left: String right: Int }",
    )
    .expect("valid schema")
}

fn options() -> ValidationOptions {
    ValidationOptions {
        introspection: true,
        max_depth: 64,
        max_errors: 100,
    }
}

fn validate_source(source: &str) -> Vec<GraphQLError> {
    let document = parse_query(source).expect("document parses");
    validate(&schema(), &document, &options())
}

/// One shared fragment with `fields` unique response keys, plus `fragments` fragments that each
/// spread it. Every fragment is used by its own operation, so all definitions are reachable and
/// no single operation selects the same key twice.
fn shared_fragment_document(fragments: usize, fields: usize) -> String {
    let mut source = String::with_capacity(fragments * 48 + fields * 12);
    for index in 0..fragments {
        write!(&mut source, "query Q{index} {{ ...F{index} }}").expect("write to query");
    }
    source.push_str(" fragment Shared on Query {");
    for index in 0..fields {
        write!(&mut source, " a{index}: x").expect("write to query");
    }
    source.push('}');
    for index in 0..fragments {
        write!(&mut source, " fragment F{index} on Query {{ ...Shared }}").expect("write to query");
    }
    source
}

fn fragment_chain_document(length: usize) -> String {
    let mut source = String::with_capacity(length * 40);
    for index in 0..length {
        if index + 1 == length {
            write!(&mut source, " fragment F{index} on Query {{ x }}").expect("write to query");
        } else {
            write!(
                &mut source,
                " fragment F{index} on Query {{ ...F{} }}",
                index + 1
            )
            .expect("write to query");
        }
    }
    source
}

#[test]
fn many_fragments_spreading_one_wide_fragment_validate_in_linear_time() {
    let source = shared_fragment_document(4_000, 4_000);
    let document = parse_query(&source).expect("document parses");
    let schema = schema();
    let started = Instant::now();
    let errors = validate(&schema, &document, &options());
    let elapsed = started.elapsed();
    assert!(errors.is_empty(), "document must be valid: {errors:?}");
    assert!(
        elapsed.as_secs_f64() < 5.0,
        "response-key precheck exceeded its work budget: {elapsed:?}"
    );
}

#[test]
fn fragment_chain_limit_is_enforced_at_128() {
    let accepted = format!("{{ ...F0 }}{}", fragment_chain_document(128));
    assert!(
        validate_source(&accepted).is_empty(),
        "a 128-long chain must be accepted"
    );

    let rejected = format!("{{ ...F0 }}{}", fragment_chain_document(129));
    let errors = validate_source(&rejected);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(
        errors[0].message(),
        "Fragment nesting exceeds the maximum of 128."
    );
}

#[test]
fn genuinely_repeated_response_keys_still_reach_overlap_validation() {
    // A direct duplicate.
    let errors = validate_source("{ a: left a: right }");
    assert!(
        errors
            .iter()
            .any(|error| error.message().contains("conflict because")),
        "{errors:?}"
    );

    // A duplicate introduced by a fragment spread.
    let errors = validate_source("{ a: left ...F } fragment F on Query { a: right }");
    assert!(
        errors
            .iter()
            .any(|error| error.message().contains("conflict because")),
        "{errors:?}"
    );

    // A duplicate inside a child selection set.
    let errors = validate_source("{ box { a: left a: right } }");
    assert!(
        errors
            .iter()
            .any(|error| error.message().contains("conflict because")),
        "{errors:?}"
    );
}
