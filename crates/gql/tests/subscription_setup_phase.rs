//! Subscription setup failures report an explicit phase.
//!
//! The phase is produced where the failure happens, so a server can classify a setup failure
//! without re-parsing the request or inspecting error response paths.

use futures::{executor::block_on, stream, StreamExt as _};
use gql::{
    AuthorizationContext, Authorizer, ExecutionOptions, Field, GraphQLError, InputValue, Object,
    ObjectType, PreparedQuery, PreparedQueryError, Request, Schema, SetupPhase,
    SubscriptionResponse, SubscriptionSetupError, SubscriptionStream, TypeRef, Value,
};

const INTERNAL_DETAIL: &str = "backend=dummy-db.internal secret=DUMMY_SECRET";

fn event_field(name: &str) -> Field {
    Field::new(name, TypeRef::string()).subscribe(|_| {
        Box::pin(async {
            let events: SubscriptionStream = stream::empty().boxed();
            Ok(events)
        })
    })
}

fn schema() -> Schema {
    let query = ObjectType::new("Query").field(
        Field::new("hello", TypeRef::string().non_null())
            .resolve(|_| Box::pin(async { Ok(Value::from("world")) })),
    );
    let counted = Field::new("counted", TypeRef::string())
        .arg(InputValue::new("limit", TypeRef::int().non_null()))
        .subscribe(|_| {
            Box::pin(async {
                let events: SubscriptionStream = stream::empty().boxed();
                Ok(events)
            })
        });
    let broken = Field::new("broken", TypeRef::string()).subscribe(|_| {
        Box::pin(async {
            Err::<SubscriptionStream, GraphQLError>(GraphQLError::new(INTERNAL_DETAIL))
        })
    });
    let subscription = ObjectType::new("Subscription")
        .field(event_field("event"))
        .field(counted)
        .field(broken)
        .field(Field::new("noSubscribe", TypeRef::string()));

    Schema::builder()
        .object(query)
        .object(subscription)
        .query("Query")
        .subscription("Subscription")
        .build()
        .expect("valid schema")
}

fn query_only_schema() -> Schema {
    let query = ObjectType::new("Query").field(
        Field::new("hello", TypeRef::string().non_null())
            .resolve(|_| Box::pin(async { Ok(Value::from("world")) })),
    );
    Schema::builder()
        .object(query)
        .query("Query")
        .build()
        .expect("valid schema")
}

struct DenyEvent;

impl Authorizer for DenyEvent {
    fn authorize(&self, context: &AuthorizationContext<'_>) -> Result<(), GraphQLError> {
        if context.field_name == "event" {
            Err(GraphQLError::new(INTERNAL_DETAIL))
        } else {
            Ok(())
        }
    }
}

fn setup(result: Result<SubscriptionResponse, SubscriptionSetupError>) -> (SetupPhase, String) {
    let error = result.expect_err("subscription setup should fail");
    assert_eq!(error.response.data, None);
    let message = error.response.errors[0].message().to_owned();
    (error.phase, message)
}

fn plain(result: Result<SubscriptionResponse, gql::Response>) -> gql::Response {
    result.expect_err("subscription setup should fail")
}

fn prepared(schema: &Schema, source: &str) -> PreparedQuery {
    PreparedQuery::new(schema, "test", source, None).expect("query prepares")
}

fn coercion_variables() -> Object {
    Object::from_fields([("limit", Value::Null)])
}

#[test]
fn parse_error_is_a_parse_phase() {
    let schema = schema();
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        Request::new("subscription {"),
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Parse, "{message}");
    assert!(!message.is_empty());

    // A prepared query cannot carry a source that never parsed.
    assert!(matches!(
        PreparedQuery::new(&schema, "parse", "subscription {", None),
        Err(PreparedQueryError::Parse(_))
    ));
}

#[test]
fn validation_error_is_a_request_phase() {
    let schema = schema();
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        Request::new("subscription { missing }"),
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Request);
    assert!(
        message.contains("Cannot query field \"missing\""),
        "{message}"
    );

    assert!(matches!(
        PreparedQuery::new(&schema, "invalid", "subscription { missing }", None),
        Err(PreparedQueryError::Validation(_))
    ));
}

#[test]
fn unknown_operation_name_is_a_request_phase() {
    let schema = schema();
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        Request::new("subscription S { event }").operation_name("Missing"),
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Request);
    assert!(message.contains("Unknown operation named"), "{message}");

    assert!(matches!(
        PreparedQuery::new(
            &schema,
            "unknown",
            "subscription S { event }",
            Some("Missing")
        ),
        Err(PreparedQueryError::Operation(_))
    ));
}

#[test]
fn query_operation_is_a_request_phase() {
    let schema = schema();
    let request = Request::new("query Q { hello }");
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        request,
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Request);
    assert!(
        message.contains("The selected operation is not a subscription"),
        "{message}"
    );

    let prepared = prepared(&schema, "query Q { hello }");
    let (phase, prepared_message) = setup(block_on(
        prepared.subscribe_with_phase(None, &ExecutionOptions::default()),
    ));
    assert_eq!(phase, SetupPhase::Request);
    assert_eq!(prepared_message, message);
}

#[test]
fn variable_coercion_is_a_request_phase() {
    let schema = schema();
    let source = "subscription S($limit: Int!) { counted(limit: $limit) }";
    let variables = coercion_variables();
    let request = Request::new(source).variables(&variables);
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        request,
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Request);
    assert!(!message.is_empty());

    let prepared = prepared(&schema, source);
    let (phase, prepared_message) = setup(block_on(
        prepared.subscribe_with_phase(Some(&variables), &ExecutionOptions::default()),
    ));
    assert_eq!(phase, SetupPhase::Request);
    assert_eq!(prepared_message, message);
}

#[test]
fn missing_subscription_root_is_a_request_phase() {
    let schema = query_only_schema();
    let request = Request::new("subscription { hello }");
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        request,
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Request);
    assert_eq!(message, "Schema is not configured for subscriptions.");

    assert!(PreparedQuery::new(&schema, "root", "subscription { hello }", None).is_err());
}

#[test]
fn missing_subscribe_resolver_is_an_execution_phase() {
    let schema = schema();
    let source = "subscription { noSubscribe }";
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        Request::new(source),
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Execution);
    assert!(
        message.contains("does not define a subscribe resolver"),
        "{message}"
    );

    let prepared = prepared(&schema, source);
    let (phase, prepared_message) = setup(block_on(
        prepared.subscribe_with_phase(None, &ExecutionOptions::default()),
    ));
    assert_eq!(phase, SetupPhase::Execution);
    assert_eq!(prepared_message, message);
}

#[test]
fn denied_root_authorizer_is_an_execution_phase() {
    let schema = schema();
    let options = ExecutionOptions::default().authorizer(DenyEvent);
    let source = "subscription { event }";
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        Request::new(source),
        &options,
    )));
    assert_eq!(phase, SetupPhase::Execution);
    assert_eq!(message, INTERNAL_DETAIL);

    let prepared = prepared(&schema, source);
    let (phase, prepared_message) = setup(block_on(prepared.subscribe_with_phase(None, &options)));
    assert_eq!(phase, SetupPhase::Execution);
    assert_eq!(prepared_message, message);
}

#[test]
fn erroring_source_resolver_is_an_execution_phase() {
    let schema = schema();
    let source = "subscription { broken }";
    let (phase, message) = setup(block_on(gql::subscribe_with_phase(
        &schema,
        Request::new(source),
        &ExecutionOptions::default(),
    )));
    assert_eq!(phase, SetupPhase::Execution);
    assert_eq!(message, INTERNAL_DETAIL);

    let prepared = prepared(&schema, source);
    let (phase, prepared_message) = setup(block_on(
        prepared.subscribe_with_phase(None, &ExecutionOptions::default()),
    ));
    assert_eq!(phase, SetupPhase::Execution);
    assert_eq!(prepared_message, message);
}

#[test]
fn plain_subscribe_returns_the_same_response_as_the_phase_variant() {
    let schema = schema();
    let options = ExecutionOptions::default();
    let cases = [
        Request::new("subscription {"),
        Request::new("subscription { missing }"),
        Request::new("subscription S { event }").operation_name("Missing"),
        Request::new("query Q { hello }"),
        Request::new("subscription { noSubscribe }"),
        Request::new("subscription { broken }"),
    ];
    for request in cases {
        let phased = block_on(gql::subscribe_with_phase(&schema, request, &options))
            .expect_err("setup fails");
        let plain = plain(block_on(gql::subscribe(&schema, request, &options)));
        assert_eq!(plain, phased.response, "{request:?}");
    }
}

#[test]
fn prepared_plain_subscribe_returns_the_same_response_as_the_phase_variant() {
    let schema = schema();
    let variables = coercion_variables();
    let options = ExecutionOptions::default();
    let cases = [
        "query Q { hello }",
        "subscription S($limit: Int!) { counted(limit: $limit) }",
        "subscription { noSubscribe }",
        "subscription { broken }",
    ];
    for source in cases {
        let query = prepared(&schema, source);
        let variables = if source.contains("$limit") {
            Some(&variables)
        } else {
            None
        };
        let phased =
            block_on(query.subscribe_with_phase(variables, &options)).expect_err("setup fails");
        let plain = plain(block_on(query.subscribe(variables, &options)));
        assert_eq!(plain, phased.response, "{source}");
    }
}
