//! Subscription execution.
//!
//! A subscription is set up like a query: the document is parsed, validated, an operation is
//! selected and its variables are coerced. The single root field's `subscribe` resolver then
//! produces a source stream. Per October 2021 6.2.3.2 each source event is the operation's root
//! value: event execution re-runs the subscription selection set with the event as the parent, so
//! the root field's `resolve` resolver (or the default property resolver) runs for every event.

use std::{fmt, sync::Arc, time::Duration, time::Instant};

use futures::{
    future::BoxFuture,
    stream::{self, BoxStream},
    FutureExt, StreamExt,
};

use crate::{
    ast,
    complexity::{self, ComplexityOptions},
    error::{GraphQLError, Location, PathSegment, Response},
    parser::parse_query,
    schema::Schema,
    types::{ResolveInfo, ResolverContext, TypeRef},
    validation::{self, ValidationOptions},
    Object, Value,
};

use super::{
    coerce, collect, executor, panic, prepared::PreparedExecution, AuthorizationContext,
    ExecutionContext, ExecutionOptions, Request,
};

/// A subscription's event stream.
pub struct SubscriptionResponse {
    /// Responses, one per source event.
    pub stream: BoxStream<'static, Response>,
}

impl fmt::Debug for SubscriptionResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionResponse")
            .field("stream", &"<stream>")
            .finish()
    }
}

/// The stage of subscription setup that failed.
///
/// Setup parses and validates the document before running the root field's `subscribe` resolver.
/// A failure is classified by the stage that produced it, so callers can choose a status code
/// and formatter policy without inspecting the response's errors and paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SetupPhase {
    /// The document could not be parsed.
    Parse,
    /// The request was understood but is invalid: validation, operation selection, variable
    /// coercion, request limits, field collection, or a schema that cannot serve the operation.
    Request,
    /// Setup reached execution: authorization, the `subscribe` resolver, or an internal invariant.
    Execution,
}

/// A subscription setup failure paired with the phase that produced it.
#[derive(Debug)]
#[non_exhaustive]
pub struct SubscriptionSetupError {
    /// The stage of setup that failed.
    pub phase: SetupPhase,
    /// The error response to return to the client.
    pub response: Response,
}

impl SubscriptionSetupError {
    pub(crate) fn new(phase: SetupPhase, response: Response) -> Self {
        Self { phase, response }
    }
}

impl From<SubscriptionSetupError> for Response {
    fn from(error: SubscriptionSetupError) -> Self {
        error.response
    }
}

/// The response to one source event and whether it ends the subscription.
///
/// `close` is set only when the event was denied by the authorizer and the authorizer requested
/// that a later denial end the stream. A source-stream error that is authorized, a timeout and an
/// ordinary resolver failure all leave it `false`.
pub(crate) struct EventOutcome {
    /// The response yielded for this event.
    pub response: Response,
    /// Whether the source stream must be dropped after this response.
    pub close: bool,
}

/// Executes one source event for an already prepared subscription.
///
/// `SubscriptionResponse` is `'static`, so the closure has to own everything it needs. Normal
/// execution re-parses the query for each event; a prepared subscription supplies a closure that
/// reuses the document it already parsed and validated.
///
/// The source result is passed through unchanged, including a source-stream error, so the handler
/// can re-authorize the root field before shaping either an event or the source error.
pub(crate) type EventHandler = Arc<
    dyn Fn(Arc<ExecutionContext>, Result<Value, GraphQLError>) -> BoxFuture<'static, EventOutcome>
        + Send
        + Sync,
>;

/// Start a subscription.
pub(crate) async fn subscribe(
    schema: &Schema,
    request: Request<'_>,
    options: &ExecutionOptions,
) -> Result<SubscriptionResponse, SubscriptionSetupError> {
    let document = parse_query(request.query)
        .map_err(|error| SubscriptionSetupError::new(SetupPhase::Parse, Response::error(error)))?;

    let validation_errors = validation::validate(
        schema,
        &document,
        &ValidationOptions {
            introspection: options.introspection,
            max_depth: options.max_depth,
            max_errors: options.max_errors,
        },
    );
    if !validation_errors.is_empty() {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response {
                data: None,
                errors: validation_errors,
                extensions: None,
            },
        ));
    }

    let operation =
        executor::select_operation(&document, request.operation_name).map_err(|error| {
            SubscriptionSetupError::new(SetupPhase::Request, Response::error(error))
        })?;

    let query: Arc<str> = Arc::from(request.query);
    let operation_name: Option<Arc<str>> = operation.name.map(Arc::from);
    subscribe_document(
        schema,
        &document,
        operation,
        request.variables,
        options,
        None,
        move |_context, timeout| {
            let query = Arc::clone(&query);
            let operation_name = operation_name.clone();
            Arc::new(
                move |context: Arc<ExecutionContext>, event: Result<Value, GraphQLError>| {
                    let query = Arc::clone(&query);
                    let operation_name = operation_name.clone();
                    let deadline = timeout.map(|timeout| Instant::now() + timeout);
                    async move {
                        executor::execute_subscription_event(
                            &context,
                            &query,
                            operation_name.as_deref(),
                            event,
                            deadline,
                        )
                        .await
                    }
                    .boxed()
                },
            )
        },
    )
    .await
}

/// Start a subscription from a parsed, validated and selected document.
///
/// `make_event_handler` builds the per-event executor once. Normal requests hand back a closure
/// that re-parses the query for every event (the response stream is `'static`); prepared requests
/// hand back one that reuses the prepared document.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(
    feature = "tracing",
    tracing::instrument(
        skip_all,
        level = "info",
        name = "gql.subscription_setup",
        fields(
            operation = operation.name.unwrap_or("<anonymous>"),
            prepared = prepared.is_some(),
            variable_definitions = operation.variables.len(),
        )
    )
)]
pub(crate) async fn subscribe_document<F>(
    schema: &Schema,
    document: &ast::Document<'_>,
    operation: &ast::OperationDefinition<'_>,
    request_variables: Option<&Object>,
    options: &ExecutionOptions,
    prepared: Option<PreparedExecution<'_>>,
    make_event_handler: F,
) -> Result<SubscriptionResponse, SubscriptionSetupError>
where
    F: FnOnce(Arc<ExecutionContext>, Option<Duration>) -> EventHandler,
{
    if operation.kind != crate::ast::OperationKind::Subscription {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(GraphQLError::new(
                "The selected operation is not a subscription; use execute for queries and mutations.",
            )),
        ));
    }

    let variables = match prepared.as_ref().and_then(|prepared| prepared.variables) {
        Some(compiled) => compiled.coerce(schema, request_variables),
        None => coerce::coerce_variable_values(schema, operation, request_variables),
    }
    .map_err(|errors| {
        SubscriptionSetupError::new(
            SetupPhase::Request,
            Response {
                data: None,
                errors,
                extensions: None,
            },
        )
    })?;

    // A prepared document's bound can prove the request limits, so setup only runs the exact
    // analysis when that bound is unknown or too high.
    let needs_exact_analysis = match prepared.as_ref() {
        Some(prepared) => {
            executor::prepared_needs_exact_analysis(prepared.static_complexity, options)
        }
        None => true,
    };
    if needs_exact_analysis {
        complexity::analyze_operation(
            schema,
            document,
            operation,
            &variables.values,
            &ComplexityOptions {
                list_factor: options.list_complexity,
                field_cost: 1,
                max_complexity: options.max_complexity,
                max_depth: options.max_depth,
                max_breadth: options.max_breadth,
            },
        )
        .map_err(|error| {
            SubscriptionSetupError::new(SetupPhase::Request, Response::error(error))
        })?;
    }

    let Some(subscription_type) = schema.subscription_type() else {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(GraphQLError::new(
                "Schema is not configured for subscriptions.",
            )),
        ));
    };
    let subscription_type = subscription_type.clone();

    let operation_name = prepared
        .as_ref()
        .and_then(|prepared| prepared.operation_name.clone())
        .or_else(|| operation.name.map(Arc::from));

    let context = ExecutionContext {
        schema: schema.clone(),
        user_data: options.context.clone(),
        operation_name,
        variables: variables.values,
        introspection: options.introspection,
        authorizer: options.authorizer.clone(),
        max_errors: options.max_errors,
        max_concurrency: options.max_concurrency,
        extensions: std::sync::Mutex::new(None),
    };

    let fragments = match prepared.as_ref() {
        Some(prepared) => prepared.fragments.clone(),
        None => crate::fragments::Fragments::new(document),
    };
    let plan = prepared.as_ref().map(|prepared| prepared.plan);
    let selection_sets = [&operation.selection_set];
    let selections = collect::Selections::new(&selection_sets, plan.and_then(|plan| plan.root()));
    let collected = collect::collect_fields_multi(
        schema,
        &fragments,
        &context.variables,
        &subscription_type,
        &selections,
        plan,
    )
    .map_err(|error| SubscriptionSetupError::new(SetupPhase::Request, Response::error(error)))?;

    if collected.is_empty() {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(GraphQLError::new(
                "A subscription selected no root fields; it must select exactly one.",
            )),
        ));
    }
    if collected.len() != 1 {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(GraphQLError::new(
                "A subscription must select exactly one root field.",
            )),
        ));
    }
    let Some(group) = collected.view(0, &context.variables, &subscription_type) else {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(GraphQLError::new(
                "A subscription selected no root fields; it must select exactly one.",
            )),
        ));
    };
    let response_key = group.response_key;
    let Some(node) = group.nodes.first() else {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Execution,
            Response::error(GraphQLError::new(
                "A subscription root field has no field node.",
            )),
        ));
    };
    if node.name.starts_with("__") {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(GraphQLError::new(format!(
                "Subscription root field \"{}\" must not be an introspection field.",
                node.name
            ))),
        ));
    }

    let Some(field) = subscription_type.get_field(node.name) else {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Request,
            Response::error(
                GraphQLError::new(format!(
                    "Cannot query field \"{}\" on type \"{}\".",
                    node.name, subscription_type.name
                ))
                .at(node.location),
            ),
        ));
    };
    let Some(subscribe) = field.subscribe.clone() else {
        return Err(SubscriptionSetupError::new(
            SetupPhase::Execution,
            Response::error(locate(
                GraphQLError::new(format!(
                    "Subscription field \"{}.{}\" does not define a subscribe resolver.",
                    subscription_type.name, field.name
                )),
                response_key,
                node.location,
            )),
        ));
    };

    let args = coerce::coerce_argument_values(schema, field, node, &context.variables).map_err(
        |error| SubscriptionSetupError::new(SetupPhase::Request, Response::error(error)),
    )?;

    let path = vec![PathSegment::field(response_key)];
    let field_nodes = group.nodes.field_node_refs();
    let info = ResolveInfo {
        field_name: field.name.as_ref(),
        parent_type: subscription_type.name.as_ref(),
        return_type: &field.ty,
        path: &path,
        schema,
        field_nodes: ast::FieldNodes::borrowed(&field_nodes),
        operation: Some(operation),
        fragments: &fragments,
        root_value: &options.root_value,
        variables: &context.variables,
    };

    if let Some(authorizer) = &context.authorizer {
        let authorization = AuthorizationContext {
            context: &context,
            field_name: field.name.as_ref(),
            parent_type: subscription_type.name.as_ref(),
            return_type: &field.ty,
            path: &path,
            args: &args,
            info: &info,
        };
        if let Err(error) = authorizer.authorize_async(&authorization).await {
            return Err(SubscriptionSetupError::new(
                SetupPhase::Execution,
                Response::error(locate(error, response_key, node.location)),
            ));
        }
    }

    let source = panic::subscription(
        &subscribe,
        ResolverContext {
            parent: &options.root_value,
            args: &args,
            context: &context,
            info: &info,
        },
    )
    .await
    .map_err(|error| {
        SubscriptionSetupError::new(
            SetupPhase::Execution,
            Response::error(locate(error, response_key, node.location)),
        )
    })?;

    let field_ty = field.ty.clone();
    let location = node.location;
    let response_key: Arc<str> = Arc::from(response_key);
    // Each event gets its own deadline: a subscription is long-lived, so one absolute deadline
    // would kill the stream after the first timeout window.
    let context = Arc::new(context);
    let timeout = options.timeout;
    let handler = make_event_handler(Arc::clone(&context), timeout);

    // Unfold owns the source stream as part of its state. Ending the stream sets the next state
    // to `None`, which drops the source (and anything it holds) before the final response is
    // returned to the caller. `take_while` or `scan` would keep the exhausted source alive
    // inside the adapter after the close.
    let stream = stream::unfold(Some(source), move |source| {
        let handler = Arc::clone(&handler);
        let context = Arc::clone(&context);
        let field_ty = field_ty.clone();
        let response_key = response_key.clone();
        async move {
            let mut source = source?;
            let event = source.next().await?;
            let outcome = match event {
                // Preserve the historical no-authorizer behavior: a source error is shaped as-is
                // without re-parsing the document or calling into the executor.
                Err(error) if context.authorizer.is_none() => EventOutcome {
                    response: event_error_response(
                        error,
                        &response_key,
                        &field_ty,
                        location,
                        &context,
                    ),
                    close: false,
                },
                event => {
                    match execute_event_with_timeout(handler, Arc::clone(&context), event, timeout)
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(error) => EventOutcome {
                            response: event_error_response(
                                error,
                                &response_key,
                                &field_ty,
                                location,
                                &context,
                            ),
                            close: false,
                        },
                    }
                }
            };
            let next = if outcome.close { None } else { Some(source) };
            Some((outcome.response, next))
        }
    })
    .boxed();

    Ok(SubscriptionResponse { stream })
}

/// Execute one event with a hard deadline when a Tokio runtime is available.
///
/// The deadline starts only after the source yields an event. Waiting for the next source event is
/// not event execution and must not consume the subscription's lifetime. Dropping the timed-out
/// future also drops any resolver work retained inside it.
async fn execute_event_with_timeout(
    handler: EventHandler,
    context: Arc<ExecutionContext>,
    event: Result<Value, GraphQLError>,
    timeout: Option<Duration>,
) -> Result<EventOutcome, GraphQLError> {
    let future = handler(context, event);
    #[cfg(feature = "tokio")]
    if let Some(timeout) = timeout.filter(|_| tokio::runtime::Handle::try_current().is_ok()) {
        return tokio::time::timeout(timeout, future).await.map_err(|_| {
            GraphQLError::new(format!(
                "The subscription event timed out after {timeout:?}."
            ))
        });
    }
    #[cfg(not(feature = "tokio"))]
    let _ = timeout;
    Ok(future.await)
}

/// Shape a failed source event according to the root field's nullability.
pub(crate) fn event_error_response(
    error: GraphQLError,
    response_key: &str,
    field_ty: &TypeRef,
    location: Location,
    context: &ExecutionContext,
) -> Response {
    let error = locate(error, response_key, location);

    let data = if field_ty.is_non_null() {
        Some(Value::Null)
    } else {
        let mut object = Object::new();
        object.insert(response_key, Value::Null);
        Some(Value::Object(Arc::new(object)))
    };

    Response {
        data,
        errors: vec![error],
        extensions: super::executor::take_extensions(context),
    }
}

fn locate(mut error: GraphQLError, response_key: &str, location: Location) -> GraphQLError {
    if error.path().is_none() {
        error.set_path(vec![PathSegment::field(response_key)]);
    }
    if error.locations().is_empty() {
        error = error.at(location);
    }
    error
}
