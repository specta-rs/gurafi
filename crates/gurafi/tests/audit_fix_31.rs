//! Regression coverage for audit finding #31: a finite `Float` outside `f32`'s range must be
//! rejected instead of silently saturating to ±infinity.

use gurafi::{FromValue, Input, Schema};

#[derive(Input)]
struct F32Args {
    value: f32,
}

#[test]
fn finite_float_outside_f32_range_is_rejected() {
    for number in [1e39, -1e39] {
        let error = f32::from_value(&gql::Value::Float(number))
            .expect_err("a finite f64 outside f32's range must not saturate to ±infinity");
        assert!(
            error
                .message()
                .contains("is outside the range of GraphQL `Float` for `f32`"),
            "unexpected error: {error}"
        );
    }
}

#[test]
fn f32_range_and_fractional_values_are_accepted() {
    assert_eq!(
        f32::from_value(&gql::Value::Float(f32::MAX as f64)).unwrap(),
        f32::MAX
    );
    assert_eq!(f32::from_value(&gql::Value::Float(0.1)).unwrap(), 0.1f32);
    assert_eq!(f32::from_value(&gql::Value::Int(1)).unwrap(), 1.0f32);
}

#[test]
fn f64_conversion_is_unchanged() {
    assert_eq!(f64::from_value(&gql::Value::Float(1e39)).unwrap(), 1e39);
    assert_eq!(f64::from_value(&gql::Value::Float(0.1)).unwrap(), 0.1);
}

fn build_schema() -> gql::Schema {
    let mut schema = Schema::<()>::new();
    schema.query(|q| {
        q.field("double", |args: F32Args, _: &()| args.value);
    });
    schema.build().expect("schema builds")
}

fn run(schema: &gql::Schema, request: gql::Request<'_>) -> gql::Response {
    futures::executor::block_on(gql::execute(
        schema,
        request,
        &gql::ExecutionOptions::default(),
    ))
}

#[test]
fn an_f32_argument_rejects_an_out_of_range_float_end_to_end() {
    let schema = build_schema();
    let variables = gql::Object::from_fields([("v", gql::Value::Float(1e39))]);
    let request =
        gql::Request::new("query ($v: Float!) { double(value: $v) }").variables(&variables);
    let response = run(&schema, request);
    assert!(response.has_errors(), "expected errors: {response:?}");
    assert_eq!(response.errors.len(), 1, "{response:?}");
    assert!(
        response.errors[0]
            .message()
            .contains("is outside the range of GraphQL `Float` for `f32`"),
        "{response:?}"
    );
}

#[test]
fn an_f32_argument_accepts_a_fractional_float_end_to_end() {
    let schema = build_schema();
    let variables = gql::Object::from_fields([("v", gql::Value::Float(0.1))]);
    let request =
        gql::Request::new("query ($v: Float!) { double(value: $v) }").variables(&variables);
    let response = run(&schema, request);
    assert!(!response.has_errors(), "unexpected errors: {response:?}");
    let double = response
        .data
        .as_ref()
        .and_then(|data| data.as_object())
        .and_then(|object| object.get("double"))
        .and_then(|value| value.as_f64());
    assert_eq!(double, Some(0.1f32 as f64));
}
