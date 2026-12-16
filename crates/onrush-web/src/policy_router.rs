//! Construction-time pipeline certification for strict applications.
use crate::{
    AppState,
    middleware::{api_pipeline, browser_pipeline, mark_pipeline_covered},
};
use axum::{
    Router,
    middleware::{from_fn, from_fn_with_state},
};
use std::time::Duration;

/// App-wide defaults a group inherits unless it overrides them.
#[derive(Clone, Copy)]
pub(crate) struct GroupDefaults {
    pub max_body: usize,
    pub timeout: Option<Duration>,
}

/// Settings a group set explicitly; applied over the inherited defaults. Kept
/// as data (not closures) so the LAST call on a group wins.
#[derive(Clone, Copy, Default)]
struct Overrides {
    max_body: Option<usize>,
    timeout: Option<Option<Duration>>,
}

impl Overrides {
    fn apply(self, d: GroupDefaults) -> GroupDefaults {
        GroupDefaults {
            max_body: self.max_body.unwrap_or(d.max_body),
            timeout: self.timeout.unwrap_or(d.timeout),
        }
    }
}

/// The error format (`true` = JSON) a group answers `*/*` / no-`Accept` requests
/// in. Request extension set outside the timeout and body-limit layers; those
/// stamp it onto their rejections so the outer renderer honours the group.
#[derive(Clone, Copy)]
pub(crate) struct GroupJson(pub bool);

/// Copy the group's default error format from the request onto a rejection that
/// this group's outer layers produce (they run outside the pipeline).
pub(crate) fn stamp_group_format<B>(
    req: &axum::http::Request<B>,
    response: &mut axum::response::Response,
) {
    if let Some(json) = req.extensions().get::<GroupJson>() {
        response.extensions_mut().insert(*json);
    }
}

type Build = Box<dyn FnOnce(GroupDefaults) -> Router<AppState> + Send>;

/// An opaque router with a policy installed over every route and fallback.
/// Build raw Axum composition first, then apply a policy. No method exposes a
/// mutable inner router, so routes cannot accidentally be appended after certification.
/// `merge`/`nest` accept only other policy routers and preserve their coverage.
pub struct PolicyRouter {
    pub(crate) build: Build,
    pub(crate) certified: bool,
    pub(crate) max_body_bytes: usize,
    /// True while every group of this router is an API group (`PolicyRouter::api`). Decides who
    /// answers a path that no route matches: see [`PolicyRouter::merge`].
    api_only: bool,
    overrides: Overrides,
}

fn capped(router: Router<AppState>, d: GroupDefaults, json: bool) -> Router<AppState> {
    let router = match d.timeout {
        Some(limit) => router.layer(from_fn_with_state(limit, crate::timeout::enforce)),
        None => router,
    };
    router
        .layer(axum::extract::DefaultBodyLimit::max(d.max_body))
        .layer(from_fn_with_state(d.max_body, crate::body_limit::limit))
        .layer(axum::Extension(GroupJson(json)))
}

impl PolicyRouter {
    /// Install browser session, CSRF and origin policy over the complete router.
    pub fn browser(router: Router<AppState>, state: AppState) -> Self {
        Self {
            build: Box::new(move |d| {
                capped(
                    router.layer(from_fn_with_state(state, browser_pipeline)),
                    d,
                    false,
                )
            }),
            certified: true,
            max_body_bytes: 0,
            api_only: false,
            overrides: Overrides::default(),
        }
    }
    /// Install API session, cookie-gated CSRF and origin policy over the complete router.
    pub fn api(router: Router<AppState>, state: AppState) -> Self {
        Self {
            build: Box::new(move |d| {
                capped(
                    router.layer(from_fn_with_state(state, api_pipeline)),
                    d,
                    true,
                )
            }),
            certified: true,
            max_body_bytes: 0,
            api_only: true,
            overrides: Overrides::default(),
        }
    }
    /// Explicitly certify that ALL handlers and fallbacks use an independent
    /// authentication protocol (or are deliberately public). The caller owns that
    /// protocol; this assertion does not itself authenticate requests.
    pub fn independently_authenticated(router: Router<AppState>) -> Self {
        Self {
            build: Box::new(move |d| {
                capped(router.layer(from_fn(mark_pipeline_covered)), d, false)
            }),
            certified: true,
            max_body_bytes: 0,
            api_only: false,
            overrides: Overrides::default(),
        }
    }
    /// Override the streaming and extractor body cap for this complete route
    /// group, before merging it with other groups. Useful for large uploads;
    /// siblings retain their own cap (or the application default). The last
    /// call on a group wins.
    pub fn body_limit(mut self, max: usize) -> Self {
        self.overrides.max_body = Some(max);
        self.max_body_bytes = max;
        self
    }
    /// Cancel requests in this route group that take longer than `limit` to
    /// produce a response, answering `503` with `Retry-After`. Overrides the
    /// application default ([`Onrush::request_timeout`](crate::Onrush::request_timeout)).
    /// A zero `limit` means no timeout, like `RUSH_REQUEST_TIMEOUT=0`.
    ///
    /// The limit includes reading the request body, so an upload group needs a
    /// larger `timeout` or [`no_timeout`](Self::no_timeout). SSE and WebSocket
    /// responses are unaffected once their headers are returned. The handler is
    /// dropped at an await point, so writes outside a transaction may be half done.
    ///
    /// The last `timeout`/`no_timeout` call on a group wins. A group nested or
    /// merged into another keeps its own setting: a call on the *result* of
    /// `merge`/`nest` is the default for the groups inside it that made no call
    /// of their own, and a group's own call never flows into groups nested in it.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.overrides.timeout = Some((!limit.is_zero()).then_some(limit));
        self
    }
    /// Exempt this route group from the application's request timeout. The last
    /// `timeout`/`no_timeout` call on a group wins.
    pub fn no_timeout(mut self) -> Self {
        self.overrides.timeout = Some(None);
        self
    }
    /// Build with `d` as the inherited defaults, applying this group's own settings.
    pub(crate) fn run(self, d: GroupDefaults) -> Router<AppState> {
        (self.build)(self.overrides.apply(d))
    }
    /// Merge two routers, retaining each one's installed policy and body limit.
    ///
    /// A path that no route matches is answered by the fallback of one group. Axum lets the
    /// last merged default fallback win, so the order of `merge` calls would decide whether
    /// a browser gets the HTML error page or the JSON envelope. onrush removes that
    /// accident: a router that holds a browser (or other non-API) group answers an unmatched
    /// path in front of one that holds only API groups, whatever the order. Among equal
    /// kinds, the last merged wins, as in axum. The `Accept` header still decides when the
    /// request names a format.
    pub fn merge(self, other: Self) -> Self {
        let api_only = self.api_only && other.api_only;
        // Axum keeps the default fallback of the second router: put an API-only one first.
        let (first, second) = if other.api_only && !self.api_only {
            (other, self)
        } else {
            (self, other)
        };
        Self {
            certified: first.certified && second.certified,
            max_body_bytes: first.max_body_bytes.max(second.max_body_bytes),
            api_only,
            build: Box::new(move |d| first.run(d).merge(second.run(d))),
            overrides: Overrides::default(),
        }
    }
    /// Nest another policy router, retaining its installed policy and body limit.
    pub fn nest(self, path: &str, other: Self) -> Self {
        let path = path.to_string();
        Self {
            certified: self.certified && other.certified,
            max_body_bytes: self.max_body_bytes.max(other.max_body_bytes),
            api_only: self.api_only,
            build: Box::new(move |d| self.run(d).nest(&path, other.run(d))),
            overrides: Overrides::default(),
        }
    }
}

/// Compatibility for non-strict applications. An opaque router cannot prove
/// coverage; strict finalization rejects it even if it happens to contain pipelines.
impl From<Router<AppState>> for PolicyRouter {
    fn from(router: Router<AppState>) -> Self {
        Self {
            build: Box::new(move |d| capped(router, d, false)),
            certified: false,
            max_body_bytes: 0,
            api_only: false,
            overrides: Overrides::default(),
        }
    }
}
