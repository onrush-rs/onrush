//! Book chapters that live in `docs/src` only, compiled as doctests of `onrush`.
//!
//! Each item below takes one chapter as its doc. `cargo test --doc -p onrush --all-features`
//! (CI's `doctests` job) compiles and runs every snippet in it. Rustdoc never shows these items:
//! the module exists only under `cfg(doctest)`. A chapter that needs an extension gates its item
//! on the feature, so a build without that feature skips it.
//!
//! Snippet rules are in AGENTS.md, "Documentation (for contributors)". Use
//! `Repo::builder().register::<M>()`, never `register_all()`: every doctest of this crate shares
//! one process. Give each model a name that is unique across these chapters.

#[doc = include_str!("../../../docs/src/transactions.md")]
pub struct TransactionsGuide;

#[doc = include_str!("../../../docs/src/indexes.md")]
pub struct IndexesGuide;

#[doc = include_str!("../../../docs/src/relationships.md")]
pub struct RelationshipsGuide;

#[doc = include_str!("../../../docs/src/reports.md")]
pub struct ReportsGuide;

#[doc = include_str!("../../../docs/src/tutorial/relationships.md")]
pub struct TutorialRelationshipsGuide;

#[doc = include_str!("../../../docs/src/testing.md")]
pub struct TestingGuide;

#[doc = include_str!("../../../docs/src/audit-trail.md")]
pub struct AuditTrailGuide;

#[doc = include_str!("../../../docs/src/workspaces.md")]
pub struct WorkspacesGuide;

#[doc = include_str!("../../../docs/src/authorization-actors.md")]
pub struct AuthorizationActorsGuide;

#[cfg(feature = "admin")]
#[doc = include_str!("../../../docs/src/admin.md")]
pub struct AdminGuide;

#[doc = include_str!("../../../docs/src/sessions-csrf-security.md")]
pub struct SessionsCsrfSecurityGuide;

#[cfg(all(
    feature = "auth",
    feature = "auth-oauth",
    feature = "auth-passkeys",
    feature = "mailer"
))]
#[doc = include_str!("../../../docs/src/authentication.md")]
pub struct AuthenticationGuide;

#[doc = include_str!("../../../docs/src/introduction.md")]
pub struct IntroductionGuide;

#[doc = include_str!("../../../docs/src/getting-started.md")]
pub struct GettingStartedGuide;

#[doc = include_str!("../../../docs/src/attribute-reference.md")]
pub struct AttributeReferenceGuide;

#[doc = include_str!("../../../docs/src/deployment-configuration.md")]
pub struct DeploymentConfigurationGuide;

#[cfg(feature = "auth")]
#[doc = include_str!("../../../docs/src/migrations.md")]
pub struct MigrationsGuide;

#[cfg(feature = "dev-agent")]
#[doc = include_str!("../../../docs/src/dev-agent.md")]
pub struct DevAgentGuide;

#[doc = include_str!("../../../docs/src/cli.md")]
pub struct CliGuide;

#[doc = include_str!("../../../docs/src/tutorial/first-resource.md")]
pub struct TutorialFirstResourceGuide;

#[doc = include_str!("../../../docs/src/tutorial/views.md")]
pub struct TutorialViewsGuide;

#[doc = include_str!("../../../docs/src/tutorial/project-structure.md")]
pub struct TutorialProjectStructureGuide;

#[cfg(feature = "cluster")]
#[doc = include_str!("../../../docs/src/tutorial/going-distributed.md")]
pub struct TutorialGoingDistributedGuide;

#[doc = include_str!("../../../docs/src/tutorial/controllers-routing.md")]
pub struct TutorialControllersRoutingGuide;

#[doc = include_str!("../../../docs/src/tutorial/editor-review.md")]
pub struct TutorialEditorReviewGuide;

#[doc = include_str!("../../../docs/src/tutorial/going-further.md")]
pub struct TutorialGoingFurtherGuide;

#[cfg(feature = "json")]
#[doc = include_str!("../../../docs/src/json-api.md")]
pub struct JsonApiGuide;

#[cfg(all(feature = "mcp-oauth-cimd", feature = "auth"))]
#[doc = include_str!("../../../docs/src/mcp.md")]
pub struct McpGuide;

#[cfg(feature = "mcp")]
#[doc = include_str!("../../../docs/src/ai-mcp.md")]
pub struct AiMcpGuide;

#[cfg(feature = "webmcp-mcp")]
#[doc = include_str!("../../../docs/src/webmcp.md")]
pub struct WebmcpGuide;

#[cfg(feature = "introspect")]
#[doc = include_str!("../../../docs/src/introspection-observability.md")]
pub struct IntrospectionObservabilityGuide;
#[doc = include_str!("../../../docs/src/live-views-pubsub.md")]
pub struct LiveViewsPubsubGuide;

#[doc = include_str!("../../../docs/src/presence.md")]
pub struct PresenceGuide;

#[doc = include_str!("../../../docs/src/channels.md")]
pub struct ChannelsGuide;

#[cfg(feature = "cluster")]
#[doc = include_str!("../../../docs/src/clustering.md")]
pub struct ClusteringGuide;

#[doc = include_str!("../../../docs/src/realtime-transports.md")]
pub struct RealtimeTransportsGuide;

#[doc = include_str!("../../../docs/src/caching.md")]
pub struct CachingGuide;

#[doc = include_str!("../../../docs/src/uploads.md")]
pub struct UploadsGuide;

// The chapter shows every adapter and the mail job, so it compiles only when all of them are
// on (`--all-features`, as CI runs it). With `mailer` alone, `cargo test --workspace` would
// fail on the adapter imports.
#[cfg(all(
    feature = "mailer-smtp",
    feature = "mailer-resend",
    feature = "mailer-postmark",
    feature = "mailer-sendgrid",
    feature = "mailer-ses",
    feature = "mailer-jobs"
))]
#[doc = include_str!("../../../docs/src/mailers.md")]
pub struct MailersGuide;

#[cfg(feature = "jobs")]
#[doc = include_str!("../../../docs/src/jobs.md")]
pub struct JobsGuide;

#[cfg(feature = "jobs")]
#[doc = include_str!("../../../docs/src/webhooks.md")]
pub struct WebhooksGuide;

#[cfg(feature = "i18n")]
#[doc = include_str!("../../../docs/src/i18n.md")]
pub struct I18nGuide;
