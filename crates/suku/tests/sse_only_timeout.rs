#![cfg(all(feature = "sse", not(feature = "axum")))]

use std::{future::pending, time::Duration};
use gql::{Field, GraphQLError, ObjectType, Schema, TypeRef};
use ::http::{Method, StatusCode, header};
use suku::{Context, HttpConfig, HttpResult, Server, http::handle};

#[tokio::test]
async fn sse_only_setup_honours_the_server_timeout() {
    let source = Field::new("stall", TypeRef::string()).subscribe(|_| {
        Box::pin(async {
            pending::<Result<gql::SubscriptionStream, GraphQLError>>().await
        })
    });
    let query = ObjectType::new("Query").field(
        Field::new("hello", TypeRef::string().non_null())
            .resolve(|_| Box::pin(async { Ok(gql::Value::from("world")) })),
    );
    let subscription = ObjectType::new("Subscription").field(source);
    let schema = Schema::builder()
        .object(query)
        .object(subscription)
        .query("Query")
        .subscription("Subscription")
        .build()
        .expect("valid schema");
    let server = Server::new(schema).timeout(Duration::from_millis(20));
    let request = ::http::Request::builder()
        .method(Method::POST)
        .uri("/graphql")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "text/event-stream")
        .body(())
        .expect("request");
    let (parts, ()) = request.into_parts();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        handle(&server, &HttpConfig::default(), &parts, br#"{"query":"subscription { stall }"}"#, |_| async { Ok(Context::empty()) }),
    )
    .await
    .expect("subscription setup must be bounded by Server::timeout");
    match result {
        HttpResult::Response(response) => {
            // A setup deadline is a transport-level timeout, reported as 504.
            assert_eq!(response.status, StatusCode::GATEWAY_TIMEOUT);
        }
        HttpResult::Stream(_) => panic!("pending setup must not open a stream"),
    }
}
