use futures::executor::block_on;
use gql::{
    AuthorizationContext, Authorizer, ExecutionOptions, Field, GraphQLError, ObjectType,
    PreparedQuery, Request, Response, Schema, TypeRef, Value,
};

/// The issue's name-only policy: it denies `__type(name: "Secret")` and nothing else.
#[derive(Clone, Default)]
struct NameOnlyPolicy;

impl Authorizer for NameOnlyPolicy {
    fn authorize(&self, context: &AuthorizationContext<'_>) -> Result<(), GraphQLError> {
        let denies_secret = context.field_name == "__type"
            && context.args.get("name").and_then(Value::as_str) == Some("Secret");
        if denies_secret {
            Err(GraphQLError::new("denied Secret type introspection"))
        } else {
            Ok(())
        }
    }
}

/// The policy documented on `Authorizer`: allow only the `Query` type descriptor and deny the
/// schema entry points and type-reference fields that can leak any other type.
#[derive(Clone, Default)]
struct ConservativePolicy {
    allowed_names: Vec<&'static str>,
}

impl ConservativePolicy {
    fn new(allowed_names: Vec<&'static str>) -> Self {
        Self { allowed_names }
    }
}

impl Authorizer for ConservativePolicy {
    fn authorize(&self, context: &AuthorizationContext<'_>) -> Result<(), GraphQLError> {
        let allowed = match (context.parent_type, context.field_name) {
            ("Query", "__schema") => false,
            ("Query", "__type") => context
                .args
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| self.allowed_names.contains(&name)),
            ("__Type", "ofType" | "possibleTypes" | "interfaces")
            | ("__Field", "type")
            | ("__InputValue", "type") => false,
            _ => true,
        };
        if allowed {
            Ok(())
        } else {
            Err(GraphQLError::new("introspection denied"))
        }
    }
}

fn schema() -> Schema {
    let secret = ObjectType::new("Secret").field(Field::new("token", TypeRef::string()));
    let query = ObjectType::new("Query")
        .field(Field::new("hello", TypeRef::string()))
        .field(Field::new("secret", TypeRef::named("Secret")));
    let mut builder = Schema::builder();
    builder.add_type(secret.into());
    builder.add_type(query.into());
    builder.query("Query").build().expect("valid schema")
}

/// Run `source` through both the dynamic and the prepared execution path.
fn run_both(schema: &Schema, policy: impl Authorizer + 'static, source: &str) -> [Response; 2] {
    let options = ExecutionOptions::default().authorizer(policy);
    let dynamic = block_on(gql::execute(schema, Request::new(source), &options));
    let prepared = PreparedQuery::new(schema, source, source, None).expect("prepared");
    let planned = block_on(prepared.execute(None, &options));
    [dynamic, planned]
}

fn serialized(response: &Response) -> String {
    serde_json::to_string(response.data.as_ref().expect("response data"))
        .expect("serialize response data")
}

fn error_contains(response: &Response, needle: &str) -> bool {
    response
        .errors
        .iter()
        .any(|error| error.message().contains(needle))
}

#[test]
fn name_only_policy_does_not_hide_type_from_schema_paths() {
    let schema = schema();

    for source in [
        "{ __schema { types { name fields { name } } } }",
        "{ __type(name: \"Query\") { fields { type { name fields { name } } } } }",
    ] {
        for (index, response) in run_both(&schema, NameOnlyPolicy, source)
            .into_iter()
            .enumerate()
        {
            let data = serialized(&response);
            assert!(
                data.contains("\"Secret\""),
                "path {index} must expose the type name: {response:?}"
            );
            assert!(
                data.contains("\"token\""),
                "path {index} must expose the field name: {response:?}"
            );
        }
    }
}

#[test]
fn recommended_policy_hides_type_on_every_path() {
    let schema = schema();

    for source in [
        "{ __schema { types { name fields { name } } } }",
        "{ __type(name: \"Query\") { fields { type { name fields { name } } } } }",
        "{ __type(name: \"Secret\") { name } }",
        "{ __schema { queryType { fields { type { ofType { name } } } } } }",
    ] {
        for (index, response) in run_both(&schema, ConservativePolicy::new(vec!["Query"]), source)
            .into_iter()
            .enumerate()
        {
            let data = serialized(&response);
            assert!(
                !data.contains("Secret"),
                "path {index} must not expose the type name: {response:?}"
            );
            assert!(
                !data.contains("token"),
                "path {index} must not expose the field name: {response:?}"
            );
            assert!(
                error_contains(&response, "introspection denied"),
                "path {index} must report the denial: {response:?}"
            );
        }
    }
}

#[test]
fn disabled_introspection_rejects_schema_and_type() {
    let schema = schema();
    let options = ExecutionOptions::default().introspection(false);

    for (source, field) in [
        ("{ __schema { types { name } } }", "__schema"),
        ("{ __type(name: \"Query\") { name } }", "__type"),
    ] {
        let dynamic = block_on(gql::execute(&schema, Request::new(source), &options));
        let prepared = PreparedQuery::new(&schema, source, source, None).expect("prepared");
        let planned = block_on(prepared.execute(None, &options));

        for (index, response) in [dynamic, planned].into_iter().enumerate() {
            // Validation rejects the field before execution, so the public paths report
            // `Cannot query field "__schema" on type "Query".` rather than the executor's
            // "is not available because introspection is disabled" message.
            assert!(
                response.data.is_none(),
                "path {index} must produce no data: {response:?}"
            );
            assert!(
                error_contains(&response, field),
                "path {index} must reject {field}: {response:?}"
            );
        }
    }
}
