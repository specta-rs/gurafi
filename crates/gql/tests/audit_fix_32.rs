use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
#[cfg(feature = "tokio")]
use std::time::Duration;

use futures::{StreamExt, executor::block_on, stream};
use gql::{
    AuthorizationContext, Authorizer, ExecutionOptions, Field, FieldResult, GraphQLError, Object,
    ObjectType, PathSegment, PreparedQuery, Request, Response, Schema, SubscriptionResponse,
    SubscriptionStream, TypeRef, Value,
};

struct DummyPrincipal {
    allowed: Arc<AtomicBool>,
}

struct PrincipalAuthorizer {
    principal: Arc<DummyPrincipal>,
    calls: Arc<AtomicUsize>,
    close: bool,
}

impl Authorizer for PrincipalAuthorizer {
    fn authorize(&self, context: &AuthorizationContext<'_>) -> Result<(), GraphQLError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(context.parent_type, "Subscription");
        assert_eq!(context.field_name, "protected");
        assert_eq!(context.path.len(), 1);
        assert_eq!(context.path[0], PathSegment::field("protected"));

        let observed = context
            .context
            .data::<Arc<DummyPrincipal>>()
            .expect("dummy principal in execution context");
        assert!(Arc::ptr_eq(observed, &self.principal));

        if observed.allowed.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(GraphQLError::new("dummy permission revoked"))
        }
    }

    fn close_subscription_on_denial(&self) -> bool {
        self.close
    }
}

struct Fixture {
    schema: Schema,
    principal: Arc<DummyPrincipal>,
    authorizer_calls: Arc<AtomicUsize>,
    resolver_calls: Arc<AtomicUsize>,
    close: bool,
}

struct FixtureSetup {
    fixture: Fixture,
    source_alive: Option<Weak<()>>,
}

fn fixture(
    events: Vec<FieldResult>,
    close: bool,
    source_sentinel: Option<Arc<()>>,
) -> FixtureSetup {
    let principal = Arc::new(DummyPrincipal {
        allowed: Arc::new(AtomicBool::new(true)),
    });
    let authorizer_calls = Arc::new(AtomicUsize::new(0));
    let resolver_calls = Arc::new(AtomicUsize::new(0));

    let (source_alive, sentinel_slot) = match source_sentinel {
        Some(sentinel) => {
            let weak = Arc::downgrade(&sentinel);
            (Some(weak), Arc::new(Mutex::new(Some(sentinel))))
        }
        None => (None, Arc::new(Mutex::new(None))),
    };

    let resolve_calls = Arc::clone(&resolver_calls);
    let slot = Arc::clone(&sentinel_slot);
    let protected = Field::new("protected", TypeRef::string())
        .subscribe(move |_| {
            let events = events.clone();
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                let sentinel = slot.lock().ok().and_then(|mut slot| slot.take());
                let source = stream::iter(events);
                let source: SubscriptionStream = match sentinel {
                    Some(sentinel) => source
                        .map(move |event| {
                            let _keep_alive = &sentinel;
                            event
                        })
                        .boxed(),
                    None => source.boxed(),
                };
                Ok(source)
            })
        })
        .resolve(move |context| {
            resolve_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(context.parent.clone()) })
        });

    let schema = Schema::builder()
        .object(ObjectType::new("Query").field(Field::new("ping", TypeRef::string())))
        .object(ObjectType::new("Subscription").field(protected))
        .query("Query")
        .subscription("Subscription")
        .build()
        .expect("valid schema");

    FixtureSetup {
        fixture: Fixture {
            schema,
            principal,
            authorizer_calls,
            resolver_calls,
            close,
        },
        source_alive,
    }
}

fn options(fixture: &Fixture) -> ExecutionOptions {
    ExecutionOptions::default()
        .context(Arc::clone(&fixture.principal))
        .authorizer(PrincipalAuthorizer {
            principal: Arc::clone(&fixture.principal),
            calls: Arc::clone(&fixture.authorizer_calls),
            close: fixture.close,
        })
}

fn revoke(fixture: &Fixture) {
    fixture.principal.allowed.store(false, Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Normal,
    Prepared,
}

fn subscribe(mode: Mode, schema: &Schema, options: &ExecutionOptions) -> SubscriptionResponse {
    match mode {
        Mode::Normal => block_on(gql::subscribe(
            schema,
            Request::new("subscription { protected }"),
            options,
        ))
        .expect("subscription setup is authorized"),
        Mode::Prepared => {
            let prepared =
                PreparedQuery::new(schema, "protected", "subscription { protected }", None)
                    .expect("prepared subscription");
            block_on(prepared.subscribe(None, options)).expect("subscription setup is authorized")
        }
    }
}

fn start(
    mode: Mode,
    events: Vec<FieldResult>,
    close: bool,
    sentinel: Option<Arc<()>>,
) -> (Fixture, Option<Weak<()>>, SubscriptionResponse) {
    let setup = fixture(events, close, sentinel);
    let options = options(&setup.fixture);
    let subscription = subscribe(mode, &setup.fixture.schema, &options);
    assert_eq!(
        setup.fixture.authorizer_calls.load(Ordering::SeqCst),
        1,
        "{mode:?}: setup authorizes exactly once"
    );
    (setup.fixture, setup.source_alive, subscription)
}

fn start_without_authorizer(
    mode: Mode,
    events: Vec<FieldResult>,
) -> (Fixture, SubscriptionResponse) {
    let setup = fixture(events, false, None);
    let options = ExecutionOptions::default();
    let subscription = subscribe(mode, &setup.fixture.schema, &options);
    assert_eq!(
        setup.fixture.authorizer_calls.load(Ordering::SeqCst),
        0,
        "{mode:?}: no authorizer is configured"
    );
    (setup.fixture, subscription)
}

fn assert_denial(response: &Response, mode: Mode) {
    assert_eq!(
        response.data,
        Some(Value::object(Object::from_fields([(
            "protected",
            Value::Null,
        )]))),
        "{mode:?}: a denied event nulls the root field"
    );
    assert_eq!(response.errors.len(), 1, "{mode:?}: {response:?}");
    assert_eq!(
        response.errors[0].message(),
        "dummy permission revoked",
        "{mode:?}"
    );
    assert_eq!(
        response.errors[0].path(),
        Some(&[PathSegment::field("protected")][..]),
        "{mode:?}"
    );
}

fn assert_source_error(response: &Response, message: &str, mode: Mode) {
    assert_eq!(
        response.data,
        Some(Value::object(Object::from_fields([(
            "protected",
            Value::Null,
        )]))),
        "{mode:?}: a source error nulls the root field"
    );
    assert_eq!(response.errors.len(), 1, "{mode:?}: {response:?}");
    assert_eq!(response.errors[0].message(), message, "{mode:?}");
    assert_eq!(
        response.errors[0].path(),
        Some(&[PathSegment::field("protected")][..]),
        "{mode:?}"
    );
}

fn serialized(response: &Response) -> String {
    serde_json::to_string(response).expect("response serializes")
}

fn source_error(message: &'static str) -> FieldResult {
    Err(GraphQLError::new(message))
}

fn source_error_after_revocation_is_denied(mode: Mode) {
    let (fixture, _, mut subscription) = start(
        mode,
        vec![source_error("source event failed with a secret")],
        false,
        None,
    );
    revoke(&fixture);

    let response = block_on(subscription.stream.next()).expect("one event response");
    assert_denial(&response, mode);
    assert!(
        !serialized(&response).contains("source event failed with a secret"),
        "{mode:?}: the source error text must not reach the client"
    );
    assert_eq!(
        fixture.authorizer_calls.load(Ordering::SeqCst),
        2,
        "{mode:?}: setup plus the event re-authorization"
    );
    assert_eq!(fixture.resolver_calls.load(Ordering::SeqCst), 0);
    assert!(block_on(subscription.stream.next()).is_none());
}

#[test]
fn source_error_after_revocation_is_denied_normal() {
    source_error_after_revocation_is_denied(Mode::Normal);
}

#[test]
fn source_error_after_revocation_is_denied_prepared() {
    source_error_after_revocation_is_denied(Mode::Prepared);
}

fn source_error_while_allowed_is_delivered(mode: Mode) {
    let (fixture, _, mut subscription) =
        start(mode, vec![source_error("source event failed")], false, None);

    let response = block_on(subscription.stream.next()).expect("one event response");
    assert_source_error(&response, "source event failed", mode);
    assert!(
        serialized(&response).contains("source event failed"),
        "{mode:?}: an authorized source error is delivered"
    );
    assert_eq!(
        fixture.authorizer_calls.load(Ordering::SeqCst),
        2,
        "{mode:?}: setup plus the source event re-authorization"
    );
    assert_eq!(fixture.resolver_calls.load(Ordering::SeqCst), 0);
    assert!(block_on(subscription.stream.next()).is_none());
}

#[test]
fn source_error_while_allowed_is_delivered_normal() {
    source_error_while_allowed_is_delivered(Mode::Normal);
}

#[test]
fn source_error_while_allowed_is_delivered_prepared() {
    source_error_while_allowed_is_delivered(Mode::Prepared);
}

fn close_on_denial_drops_the_source(mode: Mode) {
    let sentinel = Arc::new(());
    let (fixture, source_alive, mut subscription) = start(
        mode,
        vec![Ok(Value::from("first")), Ok(Value::from("second"))],
        true,
        Some(sentinel),
    );
    let source_alive = source_alive.expect("the source sentinel is tracked");
    assert!(
        source_alive.upgrade().is_some(),
        "{mode:?}: the source stream holds its sentinel before the close"
    );

    revoke(&fixture);

    let response = block_on(subscription.stream.next()).expect("one event response");
    assert_denial(&response, mode);
    assert!(
        source_alive.upgrade().is_none(),
        "{mode:?}: a close drops the source stream before yielding the response"
    );
    assert!(block_on(subscription.stream.next()).is_none());
    assert_eq!(fixture.resolver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.authorizer_calls.load(Ordering::SeqCst),
        2,
        "{mode:?}: setup plus the denied event"
    );
}

#[test]
fn close_on_denial_drops_the_source_normal() {
    close_on_denial_drops_the_source(Mode::Normal);
}

#[test]
fn close_on_denial_drops_the_source_prepared() {
    close_on_denial_drops_the_source(Mode::Prepared);
}

fn default_keeps_the_stream_after_denial(mode: Mode) {
    let (fixture, _, mut subscription) = start(
        mode,
        vec![Ok(Value::from("first")), Ok(Value::from("second"))],
        false,
        None,
    );
    revoke(&fixture);

    let first = block_on(subscription.stream.next()).expect("first event response");
    assert_denial(&first, mode);
    let second = block_on(subscription.stream.next()).expect("second event response");
    assert_denial(&second, mode);
    assert!(block_on(subscription.stream.next()).is_none());
    assert_eq!(fixture.resolver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.authorizer_calls.load(Ordering::SeqCst),
        3,
        "{mode:?}: setup plus both denied events"
    );
}

#[test]
fn default_keeps_the_stream_after_denial_normal() {
    default_keeps_the_stream_after_denial(Mode::Normal);
}

#[test]
fn default_keeps_the_stream_after_denial_prepared() {
    default_keeps_the_stream_after_denial(Mode::Prepared);
}

fn close_only_applies_to_denials(mode: Mode) {
    let (fixture, _, mut subscription) = start(
        mode,
        vec![
            source_error("first source failure"),
            source_error("second source failure"),
        ],
        true,
        None,
    );

    let first = block_on(subscription.stream.next()).expect("first event response");
    assert_source_error(&first, "first source failure", mode);
    let second = block_on(subscription.stream.next()).expect("second event response");
    assert_source_error(&second, "second source failure", mode);
    assert!(block_on(subscription.stream.next()).is_none());
    assert_eq!(fixture.resolver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.authorizer_calls.load(Ordering::SeqCst),
        3,
        "{mode:?}: setup plus both authorized source errors"
    );
}

#[test]
fn close_only_applies_to_denials_normal() {
    close_only_applies_to_denials(Mode::Normal);
}

#[test]
fn close_only_applies_to_denials_prepared() {
    close_only_applies_to_denials(Mode::Prepared);
}

fn no_authorizer_source_error_is_unchanged(mode: Mode) {
    let (fixture, mut subscription) = start_without_authorizer(
        mode,
        vec![
            source_error("unauthenticated source failure"),
            Ok(Value::from("second event")),
        ],
    );

    let first = block_on(subscription.stream.next()).expect("first event response");
    assert_source_error(&first, "unauthenticated source failure", mode);
    let second = block_on(subscription.stream.next()).expect("second event response");
    assert_eq!(
        second.data,
        Some(Value::object(Object::from_fields([(
            "protected",
            Value::from("second event"),
        )]))),
        "{mode:?}: the stream continues after a source error without an authorizer"
    );
    assert_eq!(
        fixture.resolver_calls.load(Ordering::SeqCst),
        1,
        "{mode:?}: only the Ok event reaches the resolver"
    );
    assert!(block_on(subscription.stream.next()).is_none());
}

#[test]
fn no_authorizer_source_error_is_unchanged_normal() {
    no_authorizer_source_error_is_unchanged(Mode::Normal);
}

#[test]
fn no_authorizer_source_error_is_unchanged_prepared() {
    no_authorizer_source_error_is_unchanged(Mode::Prepared);
}

#[cfg(feature = "tokio")]
struct PendingAfterSetupAuthorizer {
    calls: Arc<AtomicUsize>,
}

#[cfg(feature = "tokio")]
impl Authorizer for PendingAfterSetupAuthorizer {
    fn authorize_async<'a>(
        &'a self,
        _context: &'a AuthorizationContext<'a>,
    ) -> futures::future::BoxFuture<'a, Result<(), GraphQLError>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Box::pin(async { Ok(()) })
        } else {
            Box::pin(std::future::pending())
        }
    }
}

#[cfg(feature = "tokio")]
async fn timeout_during_event_authorization(mode: Mode) {
    let setup = fixture(
        vec![Ok(Value::from("first")), Ok(Value::from("second"))],
        false,
        None,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let mut options = ExecutionOptions::default()
        .context(Arc::clone(&setup.fixture.principal))
        .authorizer(PendingAfterSetupAuthorizer {
            calls: Arc::clone(&calls),
        });
    options.timeout = Some(Duration::from_millis(50));

    let mut subscription = match mode {
        Mode::Normal => gql::subscribe(
            &setup.fixture.schema,
            Request::new("subscription { protected }"),
            &options,
        )
        .await
        .expect("subscription setup is authorized"),
        Mode::Prepared => {
            let prepared = PreparedQuery::new(
                &setup.fixture.schema,
                "protected",
                "subscription { protected }",
                None,
            )
            .expect("prepared subscription");
            prepared
                .subscribe(None, &options)
                .await
                .expect("subscription setup is authorized")
        }
    };
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for _ in 0..2 {
        let response = subscription
            .stream
            .next()
            .await
            .expect("a timed-out event still yields a response");
        assert_eq!(response.errors.len(), 1, "{mode:?}: {response:?}");
        assert!(
            response.errors[0].message().contains("timed out"),
            "{mode:?}: {}",
            response.errors[0].message()
        );
        assert_eq!(
            response.data,
            Some(Value::object(Object::from_fields([(
                "protected",
                Value::Null,
            )]))),
            "{mode:?}: a timed-out event nulls the root field"
        );
    }
    assert!(
        subscription.stream.next().await.is_none(),
        "{mode:?}: a timeout does not close the source stream"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(setup.fixture.resolver_calls.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn timeout_during_event_authorization_normal() {
    timeout_during_event_authorization(Mode::Normal).await;
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn timeout_during_event_authorization_prepared() {
    timeout_during_event_authorization(Mode::Prepared).await;
}
