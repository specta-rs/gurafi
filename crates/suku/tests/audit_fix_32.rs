//! Regression for audit finding #32: an integral `f64` at `2^127` saturated `as i128` and
//! silently carried `i128::MAX` instead of the float.

use gql::Value;
use serde_json::json;
use suku::GraphQLRequest;

#[test]
fn integral_float_at_i128_boundary_is_not_saturated() {
    // 2^127 is exactly representable as an `f64`, but it is one past `i128::MAX`. Casting it to
    // `i128` saturates to `i128::MAX`, and `i128::MAX as f64` rounds back to `2^127`, so a
    // round-trip check alone mistakes it for an exact integer.
    let request: GraphQLRequest = serde_json::from_value(json!({
        "query": "{ echo }",
        "variables": { "huge": 1.7014118346046923e38 }
    }))
    .expect("valid request");

    let variables = request.variables_object().expect("convert").expect("some");
    assert_eq!(
        variables.get("huge"),
        Some(&Value::Float(1.7014118346046923e38)),
        "2^127 must stay a Float, not saturate to i128::MAX"
    );
}

#[test]
fn integral_float_at_i128_min_still_converts() {
    // -2^127 is `i128::MIN` and is exactly representable, so it must convert to a BigInt.
    let request: GraphQLRequest = serde_json::from_value(json!({
        "query": "{ echo }",
        "variables": { "min": -1.7014118346046923e38 }
    }))
    .expect("valid request");

    let variables = request.variables_object().expect("convert").expect("some");
    assert_eq!(
        variables.get("min"),
        Some(&Value::BigInt(Box::new(i128::MIN)))
    );
}

#[test]
fn small_integral_floats_still_convert_to_ints() {
    let request: GraphQLRequest = serde_json::from_value(json!({
        "query": "{ echo }",
        "variables": { "n": 1e2 }
    }))
    .expect("valid request");

    let variables = request.variables_object().expect("convert").expect("some");
    assert_eq!(variables.get("n"), Some(&Value::Int(100)));
}
