use gurafi::{IntoValue, gql};
use gurafi_relay::{Connection, ConnectionArgs};

#[derive(Clone, Copy)]
struct ZeroSized;

impl IntoValue for ZeroSized {
    fn into_value(self) -> Result<gql::Value, gql::GraphQLError> {
        Ok(gql::Value::Int(0))
    }
}

#[test]
fn unrepresentable_total_count_is_omitted_instead_of_wrapped() {
    // A zero-sized element makes this boundary fixture constant-space: no multi-gigabyte
    // allocation or item traversal is needed to exercise the usize-to-i32 conversion.
    let len = (i32::MAX as usize) + 1;
    let items = vec![ZeroSized; len];
    let args = ConnectionArgs {
        first: Some(0),
        ..ConnectionArgs::default()
    };

    let by_index = Connection::from_slice_by_index(&items, &args).expect("valid page");
    let by_slice =
        Connection::from_slice(&items, &args, |_: &ZeroSized| "unused").expect("valid page");
    assert!(by_index.edges.is_empty());
    assert!(by_slice.edges.is_empty());

    let serialized_index = by_index.into_value().expect("serialize index page");
    let serialized_slice = by_slice.into_value().expect("serialize slice page");
    let index_count = serialized_index
        .as_object()
        .and_then(|object| object.get("totalCount"))
        .and_then(gurafi_relay::gql::Value::as_i32);
    let slice_count = serialized_slice
        .as_object()
        .and_then(|object| object.get("totalCount"))
        .and_then(gurafi_relay::gql::Value::as_i32);
    println!(
        "items={len}; from_slice_by_index totalCount={index_count:?}; from_slice totalCount={slice_count:?}"
    );

    assert_eq!(
        index_count, None,
        "an unrepresentable GraphQL Int total must be omitted, not wrapped"
    );
    assert_eq!(
        slice_count, None,
        "an unrepresentable GraphQL Int total must be omitted, not wrapped"
    );
}
