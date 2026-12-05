//! Request execution.
//!
//! Execution is split into the stages required by the specification: parse, validate, select an
//! operation, coerce variables, enforce request limits, then resolve fields. Each stage produces
//! specification-shaped errors instead of panicking, and a request that fails validation never
//! reaches a resolver. Resolver callbacks are the one place caller code runs, so each invocation
//! is isolated: a resolver panic becomes a coded `INTERNAL_SERVER_ERROR` field error rather than
//! an unwind (see the panic-isolation helper).

pub(crate) mod coerce;
mod collect;
mod executor;
mod panic;
mod plan;
mod prepared;
mod selection;
pub(crate) mod subscription;

pub(crate) use prepared::{
    build as build_prepared, execute as execute_prepared, execute_event as execute_prepared_event,
    root_type as prepared_root_type, subscribe as subscribe_prepared, BuildPreparedError,
    PreparedDocument,
};

use std::{any::Any, fmt, sync::Arc, time::Duration};

use futures::{future::BoxFuture, stream::BoxStream, FutureExt};

use crate::{
    error::{GraphQLError, PathSegment, Response},
    schema::Schema,
    types::{ResolveInfo, TypeRef},
    Object, Value,
};

pub use coerce::{coerce_argument_values, coerce_variable_values, CoercedVariables};
pub use subscription::{SetupPhase, SubscriptionResponse, SubscriptionSetupError};

/// Limits and hooks applied to one execution.
pub struct ExecutionOptions {
    /// Arbitrary per-request data made available to resolvers.
    ///
    /// A server usually puts its authenticated user, database handles and request identifiers in
    /// here. `gql` never interprets it.
    pub context: Arc<dyn Any + Send + Sync>,
    /// The root value passed to root field resolvers.
    pub root_value: Value,
    /// Whether `__schema` and `__type` introspection fields may be used.
    ///
    /// Disabling introspection is the only complete way to hide type names from a client: a
    /// name-based authorizer policy that denies `Query.__type` still leaves the type reachable
    /// through `__schema` and type-reference fields. See the introspection section on
    /// [`Authorizer`].
    pub introspection: bool,
    /// An optional field authorization hook.
    pub authorizer: Option<Arc<dyn Authorizer>>,
    /// Reject operations deeper than this many selection-set levels.
    ///
    /// Zero disables the configurable limit. The parser always rejects documents nested more
    /// than [`crate::parser::MAX_DEPTH`] levels deep, because execution itself is recursive.
    pub max_depth: usize,
    /// Reject operations whose estimated cost exceeds this value.
    pub max_complexity: u32,
    /// Reject operations with more than this many distinct fields in any one selection set.
    ///
    /// This complements [`Self::max_depth`] by bounding wide, shallow queries. Zero disables the
    /// limit.
    pub max_breadth: usize,
    /// Multiplier applied to list fields while estimating complexity.
    pub list_complexity: u32,
    /// Maximum number of errors reported before execution stops reporting further errors.
    /// Zero disables the limit.
    pub max_errors: usize,
    /// Maximum number of sibling fields resolved concurrently. Zero means unlimited.
    ///
    /// Mutations always execute serially, as the specification requires.
    pub max_concurrency: usize,
    /// An optional wall-clock deadline for the whole operation.
    pub timeout: Option<Duration>,
}

impl fmt::Debug for ExecutionOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionOptions")
            .field("root_value", &self.root_value)
            .field("introspection", &self.introspection)
            .field("authorizer", &self.authorizer.is_some())
            .field("max_depth", &self.max_depth)
            .field("max_complexity", &self.max_complexity)
            .field("max_breadth", &self.max_breadth)
            .field("list_complexity", &self.list_complexity)
            .field("max_errors", &self.max_errors)
            .field("max_concurrency", &self.max_concurrency)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Default for ExecutionOptions {
    fn default() -> Self {
        Self {
            context: Arc::new(()),
            root_value: Value::Null,
            introspection: true,
            authorizer: None,
            max_depth: 0,
            max_complexity: 0,
            max_breadth: 0,
            list_complexity: 10,
            max_errors: 100,
            max_concurrency: 16,
            timeout: None,
        }
    }
}

impl ExecutionOptions {
    /// Options with a typed context object.
    #[must_use]
    pub fn with_context<T: Any + Send + Sync>(context: T) -> Self {
        Self {
            context: Arc::new(context),
            ..Self::default()
        }
    }

    /// Replace the context object.
    #[must_use]
    pub fn context<T: Any + Send + Sync>(mut self, context: T) -> Self {
        self.context = Arc::new(context);
        self
    }

    /// Set the root value.
    #[must_use]
    pub fn root_value(mut self, value: impl Into<Value>) -> Self {
        self.root_value = value.into();
        self
    }

    /// Enable or disable introspection.
    #[must_use]
    pub const fn introspection(mut self, enabled: bool) -> Self {
        self.introspection = enabled;
        self
    }

    /// Install a field authorizer.
    #[must_use]
    pub fn authorizer(mut self, authorizer: impl Authorizer + 'static) -> Self {
        self.authorizer = Some(Arc::new(authorizer));
        self
    }

    /// Limit query depth.
    #[must_use]
    pub const fn max_depth(mut self, depth: usize) -> Self {
        self.max_depth = depth;
        self
    }

    /// Limit estimated query complexity.
    #[must_use]
    pub const fn max_complexity(mut self, complexity: u32) -> Self {
        self.max_complexity = complexity;
        self
    }

    /// Limit the number of distinct fields in any one selection set.
    ///
    /// Zero disables the limit.
    #[must_use]
    pub const fn max_breadth(mut self, breadth: usize) -> Self {
        self.max_breadth = breadth;
        self
    }

    /// Limit the number of reported errors.
    #[must_use]
    pub const fn max_errors(mut self, max_errors: usize) -> Self {
        self.max_errors = max_errors;
        self
    }

    /// Limit how many sibling fields resolve concurrently. Zero means unlimited.
    #[must_use]
    pub const fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency;
        self
    }
}

/// Per-request execution state, visible to resolvers and introspection.
pub struct ExecutionContext {
    /// The schema being executed.
    pub schema: Schema,
    /// Per-request user data from [`ExecutionOptions::context`].
    pub user_data: Arc<dyn Any + Send + Sync>,
    /// The selected operation's name.
    pub operation_name: Option<Arc<str>>,
    /// Coerced variable values, including defaults.
    pub variables: Object,
    /// Whether introspection is enabled for this request.
    pub introspection: bool,
    /// The field authorizer, when one was configured.
    pub authorizer: Option<Arc<dyn Authorizer>>,
    /// The maximum number of errors to report.
    pub max_errors: usize,
    /// The maximum number of sibling fields resolved concurrently. Zero means unlimited.
    pub max_concurrency: usize,
    /// Extensions that plugins may write into the response.
    pub extensions: std::sync::Mutex<Option<Object>>,
}

impl fmt::Debug for ExecutionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionContext")
            .field("operation_name", &self.operation_name)
            .field("variables", &self.variables)
            .field("introspection", &self.introspection)
            .finish_non_exhaustive()
    }
}

impl ExecutionContext {
    /// Downcast the user data to a concrete type.
    #[must_use]
    pub fn data<T: Any>(&self) -> Option<&T> {
        self.user_data.downcast_ref()
    }

    /// Downcast the user data, returning a GraphQL error when the type is wrong.
    ///
    /// # Errors
    ///
    /// Returns an error when the server supplied a different context type. This should be
    /// unreachable in well-typed setups, but reporting it is far better than panicking inside a
    /// request.
    pub fn require_data<T: Any>(&self) -> Result<&T, GraphQLError> {
        self.data().ok_or_else(|| {
            GraphQLError::new("Execution context has an unexpected type; check the server setup.")
        })
    }

    /// Store a response extension.
    pub fn set_extension(&self, key: impl Into<Arc<str>>, value: impl Into<Value>) {
        if let Ok(mut extensions) = self.extensions.lock() {
            extensions
                .get_or_insert_with(Object::new)
                .insert(key, value);
        }
    }
}

/// Information passed to an [`Authorizer`] for each field.
///
/// For introspection fields, [`AuthorizationContext::parent_type`] is the introspection type
/// (`__Type`, `__Field`, ...), not the type being described. See the introspection section on
/// [`Authorizer`].
pub struct AuthorizationContext<'a> {
    /// The execution context.
    pub context: &'a ExecutionContext,
    /// The field's name in the schema.
    pub field_name: &'a str,
    /// The parent type's name.
    pub parent_type: &'a str,
    /// The field's return type.
    pub return_type: &'a TypeRef,
    /// The response path to the field.
    pub path: &'a [PathSegment],
    /// The coerced arguments.
    pub args: &'a Object,
    /// Static field information, shared with resolvers.
    pub info: &'a ResolveInfo<'a>,
}

impl fmt::Debug for AuthorizationContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizationContext")
            .field("field_name", &self.field_name)
            .field("parent_type", &self.parent_type)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// A field-level authorization hook.
///
/// Authentication (who the caller is) belongs to the HTTP layer. Authorization (whether this
/// caller may see this field) is enforced here, immediately before a resolver runs, so a denied
/// field behaves like a resolver error: it is nulled in the response and reported in `errors`.
///
/// # Introspection
///
/// Introspection fields are authorized like any other field: `__schema`, `__type`, `__typename`
/// and every field of `__Schema`, `__Type`, `__Field`, `__InputValue` and `__Directive` call
/// [`Authorizer::authorize`]. For `Query.__type` the coerced name is in
/// [`AuthorizationContext::args`].
///
/// A name-based `__type` policy cannot hide a type. The authorizer does not receive the parent
/// descriptor, so it cannot tell which type `__Type.fields` describes, and the type remains
/// reachable through `__schema { types }`, the `queryType`/`mutationType`/`subscriptionType`
/// entry points, `__schema { directives { args { type } } }`, `__Type.fields`,
/// `inputFields`, `interfaces`, `possibleTypes` and `ofType`, and `__Field.type` /
/// `__InputValue.type`. A conservative policy denies those paths:
///
/// ```
/// use gql::{AuthorizationContext, Authorizer, ExecutionOptions, GraphQLError, Value};
///
/// struct ConservativeIntrospection;
///
/// impl Authorizer for ConservativeIntrospection {
///     fn authorize(&self, context: &AuthorizationContext<'_>) -> Result<(), GraphQLError> {
///         let allowed = match (context.parent_type, context.field_name) {
///             ("Query", "__schema") => false,
///             ("Query", "__type") => {
///                 matches!(context.args.get("name").and_then(Value::as_str), Some("Query"))
///             }
///             ("__Type", "ofType" | "possibleTypes" | "interfaces")
///             | ("__Field", "type")
///             | ("__InputValue", "type") => false,
///             _ => true,
///         };
///         if allowed {
///             Ok(())
///         } else {
///             Err(GraphQLError::new("introspection denied"))
///         }
///     }
/// }
///
/// let _options = ExecutionOptions::default().authorizer(ConservativeIntrospection);
/// ```
///
/// For untrusted clients, disabling introspection with [`ExecutionOptions::introspection`] is the
/// only complete way to hide type names from a client.
pub trait Authorizer: Send + Sync {
    /// Decide whether a field may be resolved, synchronously.
    ///
    /// This is the easy implementation path and the default `authorize_async` wraps it in a
    /// ready future. Override [`Authorizer::authorize_async`] when the decision needs to wait on
    /// I/O (for example, an object-level permission lookup).
    ///
    /// # Errors
    ///
    /// Return an error to deny access. The error message is exposed to the client, so avoid
    /// leaking sensitive details.
    fn authorize(&self, context: &AuthorizationContext<'_>) -> Result<(), GraphQLError> {
        let _ = context;
        Ok(())
    }

    /// Decide whether a field may be resolved, asynchronously.
    ///
    /// The executor awaits this immediately before resolving the field. The default forwards to
    /// [`Authorizer::authorize`], so synchronous authorizers only need to implement that method.
    ///
    /// # Errors
    ///
    /// Return an error to deny access. The error message is exposed to the client, so avoid
    /// leaking sensitive details.
    fn authorize_async<'a>(
        &'a self,
        context: &'a AuthorizationContext<'a>,
    ) -> BoxFuture<'a, Result<(), GraphQLError>> {
        futures::future::ready(self.authorize(context)).boxed()
    }

    /// Whether a denial of the subscription root field on a later event ends the stream.
    ///
    /// Every event, including a source-stream error, is re-authorized before delivery. A
    /// subscription root field is authorized once during setup and again immediately before each
    /// event is delivered, because a permission may have changed since the subscription started.
    ///
    /// By default a denied event returns one error response and the subscription continues. When
    /// this returns `true`, that denial response is returned and then the stream ends, dropping
    /// the source stream and any upstream resources it holds. This is useful when a revoked
    /// permission makes every later event useless, or when the source should not keep running
    /// after the subscriber has lost access.
    ///
    /// A denial during setup is unaffected: setup has no stream to close and always returns a
    /// setup error response. A source-stream error that is authorized is delivered normally even
    /// when this returns `true`; only an authorization denial closes the stream.
    ///
    /// The default is `false`, so existing authorizers keep the behavior where one denied event
    /// does not terminate the subscription.
    fn close_subscription_on_denial(&self) -> bool {
        false
    }
}

/// A GraphQL request.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// The GraphQL document.
    pub query: &'a str,
    /// The operation to execute when the document contains more than one.
    pub operation_name: Option<&'a str>,
    /// Variable values, as a JSON-like object.
    pub variables: Option<&'a Object>,
}

impl<'a> Request<'a> {
    /// A request for a document with no variables.
    #[must_use]
    pub const fn new(query: &'a str) -> Self {
        Self {
            query,
            operation_name: None,
            variables: None,
        }
    }

    /// Select an operation by name.
    #[must_use]
    pub const fn operation_name(mut self, name: &'a str) -> Self {
        self.operation_name = Some(name);
        self
    }

    /// Attach variable values.
    #[must_use]
    pub const fn variables(mut self, variables: &'a Object) -> Self {
        self.variables = Some(variables);
        self
    }
}

/// Execute a GraphQL request.
///
/// The returned response always has the shape a GraphQL client expects: `data` is omitted when
/// execution could not start, `errors` is omitted when there were none, and partial data is
/// preserved exactly as the specification requires.
#[cfg_attr(
    feature = "tracing",
    tracing::instrument(
        skip_all,
        level = "info",
        name = "gql.execute",
        fields(
            operation = request.operation_name.unwrap_or("<anonymous>"),
            document_bytes = request.query.len(),
            variable_count = request.variables.map_or(0, Object::len),
            kind = tracing::field::Empty,
            errors = tracing::field::Empty,
        )
    )
)]
pub async fn execute(
    schema: &Schema,
    request: Request<'_>,
    options: &ExecutionOptions,
) -> Response {
    executor::execute(schema, request, options).await
}

/// Execute a GraphQL subscription.
///
/// Parsing, validation and subscription-field selection happen immediately. The returned stream
/// then yields one response per source event. Errors during setup are returned as a response
/// instead of a stream.
///
/// Use [`subscribe_with_phase`] to learn which setup stage failed.
///
/// # Errors
///
/// Returns a fully formed error response when the request is invalid or the subscription could
/// not be started.
pub async fn subscribe(
    schema: &Schema,
    request: Request<'_>,
    options: &ExecutionOptions,
) -> Result<SubscriptionResponse, Response> {
    subscribe_with_phase(schema, request, options)
        .await
        .map_err(Response::from)
}

/// Execute a GraphQL subscription, reporting the stage that failed during setup.
///
/// Parsing, validation and subscription-field selection happen immediately. The returned stream
/// then yields one response per source event. Setup failures carry the [`SetupPhase`] that
/// produced them, so a server can choose a status code and formatter policy without inspecting
/// response paths.
///
/// # Errors
///
/// Returns [`SubscriptionSetupError`] when the request is invalid or the subscription could not
/// be started.
#[cfg_attr(
    feature = "tracing",
    tracing::instrument(
        skip_all,
        level = "info",
        name = "gql.subscribe",
        fields(
            operation = request.operation_name.unwrap_or("<anonymous>"),
            document_bytes = request.query.len(),
            variable_count = request.variables.map_or(0, Object::len),
            kind = "subscription",
            errors = tracing::field::Empty,
        )
    )
)]
pub async fn subscribe_with_phase(
    schema: &Schema,
    request: Request<'_>,
    options: &ExecutionOptions,
) -> Result<SubscriptionResponse, SubscriptionSetupError> {
    subscription::subscribe(schema, request, options).await
}

/// A boxed stream of subscription responses, useful for transport layers.
pub type ResponseStream = BoxStream<'static, Response>;
