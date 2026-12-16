//! A recorder for [change notices](onrush_orm::changes): "posting this form emitted `Created`
//! for `Post`", "a failed `run_many` emitted nothing".
//!
//! The log is a [`ChangeSink`] on the repo, so it sees exactly what a subscriber would get:
//! the notices of **committed** writes, after the outermost commit. It is independent of
//! `PubSub` delivery (no subscriber needed) and of the `change_notices(false)` kill switch
//! only in the sense that a switched-off repo records nothing, here as everywhere.
//!
//! ```ignore
//! let changes = ChangeLog::attach(&state);
//! client.post_form("/posts", &[("title", "Hi"), ("body", "x")]).await.assert_status(303);
//! changes.assert_emitted::<Post>(ChangeKind::Created).assert_count(1);
//! changes.assert_none_for::<Comment>();
//! changes.clear();
//! ```

use std::sync::{Arc, Mutex};

use onrush_orm::changes::{ChangeKind, ChangeNotice, ChangeSink, table_key};
use onrush_orm::{Repo, Resource};
use onrush_web::AppState;

/// A recording [`ChangeSink`]. Cheap to clone; clones share one log.
#[derive(Clone, Default)]
pub struct ChangeLog {
    seen: Arc<Mutex<Vec<ChangeNotice>>>,
}

struct Recorder(Arc<Mutex<Vec<ChangeNotice>>>);

impl ChangeSink for Recorder {
    fn publish(&self, batch: &[ChangeNotice]) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(batch);
    }
}

impl ChangeLog {
    /// Record every notice the app's repo commits from now on.
    pub fn attach(state: &AppState) -> Self {
        Self::attach_repo(state.repo())
    }

    /// Record every notice `repo` (and its clones) commits from now on: for ORM tests without
    /// an app.
    pub fn attach_repo(repo: &Repo) -> Self {
        let log = ChangeLog::default();
        repo.add_change_sink(Arc::new(Recorder(Arc::clone(&log.seen))));
        log
    }

    /// Everything recorded so far, in publish order.
    pub fn notices(&self) -> Vec<ChangeNotice> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Forget what was recorded.
    pub fn clear(&self) {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    /// The recorded notices of `R`.
    pub fn for_resource<R: Resource>(&self) -> Vec<ChangeNotice> {
        let key = table_key::<R>();
        self.notices()
            .into_iter()
            .filter(|n| n.resource == key)
            .collect()
    }

    /// Assert at least one notice of `kind` for `R` was recorded; the returned [`Emitted`]
    /// holds exactly those notices, for `assert_count`/`assert_ids`/`assert_fields`/
    /// `assert_action`.
    #[track_caller]
    pub fn assert_emitted<R: Resource>(&self, kind: ChangeKind) -> Emitted {
        let all = self.for_resource::<R>();
        let matching: Vec<ChangeNotice> = all.iter().filter(|n| n.kind == kind).cloned().collect();
        assert!(
            !matching.is_empty(),
            "expected a `{kind:?}` change notice for `{}`, but the log has: {}",
            table_key::<R>(),
            describe(&self.notices()),
        );
        Emitted { notices: matching }
    }

    /// Assert **no** notice at all was recorded for `R`.
    #[track_caller]
    pub fn assert_none_for<R: Resource>(&self) {
        let seen = self.for_resource::<R>();
        assert!(
            seen.is_empty(),
            "expected no change notice for `{}`, but the log has: {}",
            table_key::<R>(),
            describe(&seen),
        );
    }

    /// Assert nothing was recorded at all.
    #[track_caller]
    pub fn assert_nothing(&self) {
        let seen = self.notices();
        assert!(
            seen.is_empty(),
            "expected no change notices, but the log has: {}",
            describe(&seen)
        );
    }
}

/// The notices one [`ChangeLog::assert_emitted`] matched.
pub struct Emitted {
    notices: Vec<ChangeNotice>,
}

impl Emitted {
    /// The matched notices.
    pub fn notices(&self) -> &[ChangeNotice] {
        &self.notices
    }

    /// Assert exactly `n` notices matched.
    #[track_caller]
    pub fn assert_count(self, n: usize) -> Self {
        assert_eq!(
            self.notices.len(),
            n,
            "expected {n} matching change notice(s), got: {}",
            describe(&self.notices)
        );
        self
    }

    /// Assert the (single) matched notice names exactly these ids, in `Display` form.
    #[track_caller]
    pub fn assert_ids<I: ToString>(self, ids: &[I]) -> Self {
        let want: Vec<String> = ids.iter().map(ToString::to_string).collect();
        let got: Vec<String> = self
            .notices
            .iter()
            .flat_map(|n| n.ids.iter().map(ToString::to_string))
            .collect();
        assert_eq!(got, want, "unexpected ids in {}", describe(&self.notices));
        self
    }

    /// Assert some matched notice lists column `field`.
    #[track_caller]
    pub fn assert_field(self, field: &str) -> Self {
        assert!(
            self.notices
                .iter()
                .any(|n| n.fields.iter().any(|f| f == field)),
            "expected a matched notice to list column `{field}`, got: {}",
            describe(&self.notices)
        );
        self
    }

    /// Assert some matched notice was made by typed action `name`.
    #[track_caller]
    pub fn assert_action(self, name: &str) -> Self {
        assert!(
            self.notices
                .iter()
                .any(|n| n.action.as_deref() == Some(name)),
            "expected a matched notice from action `{name}`, got: {}",
            describe(&self.notices)
        );
        self
    }
}

fn describe(notices: &[ChangeNotice]) -> String {
    if notices.is_empty() {
        return "nothing".into();
    }
    notices
        .iter()
        .map(|n| {
            format!(
                "{}:{:?}(ids={:?}, n={}, fields={:?}, parent={:?}, action={:?})",
                n.resource, n.kind, n.ids, n.count, n.fields, n.parent, n.action
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}
