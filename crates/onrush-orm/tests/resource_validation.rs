//! Resource-level validation and `readonly`:
//!
//! - the declarative text rules (`email`, `url`, `one_of`) are enforced by the derived
//!   changeset, and appear in the schema;
//! - the struct-level `#[rush(validate = path)]` hook runs once per write, after the
//!   per-field checks, on create, update, `Actions::run` and hand-built changesets; on an
//!   update it judges the stored value of a field the client did not send. `update_all`
//!   is refused on a hooked resource and `update_all_skipping_hook` skips the hook;
//! - `#[rush(readonly)]` is never castable, is settable through `Changeset::put`,
//!   defaults on create, is serialized and queryable, and is marked in the schema.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Actions, Changeset, Constraint, Error, FieldRef, Repo, Resource, SortDir, toasty,
};

/// Cross-field rule: when both ends are present, `ends_at` must be after `starts_at`.
/// Partial-update safe: `cs.get` reads the stored value of a field the client left out.
/// Two models share it, so it builds the handles by hand (ADR 0005, T3).
fn event_rules<M>(cs: Changeset<M>) -> Changeset<M> {
    let starts_at = FieldRef::<M, i64>::new("starts_at");
    let ends_at = FieldRef::<M, i64>::new("ends_at");
    let (Some(start), Some(end)) = (cs.get(starts_at), cs.get(ends_at)) else {
        return cs;
    };
    if end <= start {
        return cs.add_error(ends_at, "must be after the start");
    }
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = event_rules)]
struct Event {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 2, max_length = 20)]
    title: String,
    #[rush(email)]
    contact: Option<String>,
    #[rush(url)]
    site: Option<String>,
    #[rush(one_of = ["draft", "live", "archived"])]
    status: Option<String>,
    starts_at: i64,
    ends_at: i64,
    #[rush(readonly)]
    published: bool,
    #[rush(readonly)]
    revision: i64,
}

/// A hook that rejects through a field the update may not carry: the safety net must
/// drop it on update while keeping it on create.
fn always_wants_slug(cs: Changeset<Page>) -> Changeset<Page> {
    cs.validate_with(Page::SLUG, "is required by the hook", |v| v.is_some())
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = always_wants_slug)]
struct Page {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    slug: String,
}

/// An actor-owned resource with the same cross-field rule, for `ActorRepo`.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = event_rules)]
struct Trip {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    starts_at: i64,
    ends_at: i64,
    #[rush(readonly)]
    approved: bool,
}

/// A hook that fills an absent field. On an update it must see the stored slug, not a
/// falsely absent one, or it would overwrite the slug on every title edit.
fn slug_default(cs: Changeset<Article>) -> Changeset<Article> {
    if cs.get(Article::SLUG).is_some() {
        return cs;
    }
    match cs.get(Article::TITLE).map(|t| t.to_lowercase()) {
        Some(slug) => cs.put(Article::SLUG, slug),
        None => cs,
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = slug_default)]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    slug: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Booking {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, email)]
    contact: String,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Event>()
        .register::<Page>()
        .register::<Trip>()
        .register::<Booking>()
        .register::<Article>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn validation(err: Error) -> onrush_orm::ValidationErrors {
    match err {
        Error::Validation(v) => v,
        other => panic!("expected a validation error, got: {other}"),
    }
}

fn valid() -> Vec<(&'static str, &'static str)> {
    vec![("title", "Launch"), ("starts_at", "10"), ("ends_at", "20")]
}

// --- declarative text rules ---------------------------------------------------------

#[tokio::test]
async fn text_rules_reject_bad_input_and_accept_good_input() {
    let repo = setup().await;
    let mut p = valid();
    p.extend([
        ("contact", "nope"),
        ("site", "ftp://x"),
        ("status", "bogus"),
    ]);
    let errs = validation(repo.create::<Event>(&params(&p)).await.unwrap_err());
    assert_eq!(errs.get("contact").unwrap(), ["must be a valid email"]);
    assert_eq!(errs.get("site").unwrap(), ["must be a valid URL"]);
    assert_eq!(
        errs.get("status").unwrap(),
        ["must be one of: draft, live, archived"]
    );

    let mut ok = valid();
    ok.extend([
        ("contact", "a@b.co"),
        ("site", "https://example.com/x?y=1"),
        ("status", "live"),
    ]);
    let ev = repo.create::<Event>(&params(&ok)).await.unwrap();
    assert_eq!(ev.status.as_deref(), Some("live"));
}

#[test]
fn url_rule_shapes() {
    let url = |s: &str| {
        onrush_orm::RawChangeset::new()
            .put("u", s)
            .validate_url("u")
            .is_valid()
    };
    assert!(url("http://a.b"));
    assert!(url("HTTPS://a.b/c#d"));
    assert!(url("https://user@host:8080/p"));
    assert!(!url("https://"));
    assert!(!url("https:///path"));
    assert!(!url("example.com"));
    assert!(!url("javascript:alert(1)"));
    assert!(!url("https://a b"));
    assert!(!url("https://:80"));
}

#[test]
fn schema_exposes_the_new_constraints() {
    let schema = Event::resource_schema();
    let field = |n: &str| schema.fields.iter().find(|f| f.name == n).unwrap();
    assert!(field("contact").constraints.contains(&Constraint::Email));
    assert!(field("site").constraints.contains(&Constraint::Url));
    assert!(
        field("status")
            .constraints
            .contains(&Constraint::OneOf(&["draft", "live", "archived"]))
    );
    // Read-only columns are not writable fields; they are marked on the queryable list.
    assert!(schema.fields.iter().all(|f| f.name != "published"));
    let q = schema
        .queryable_fields
        .iter()
        .find(|f| f.name == "published")
        .unwrap();
    assert!(q.constraints.contains(&Constraint::ReadOnly));
}

// --- the validate hook --------------------------------------------------------------

#[tokio::test]
async fn hook_runs_on_create_and_after_the_field_checks() {
    let repo = setup().await;
    let mut p = valid();
    p[2] = ("ends_at", "5");
    let errs = validation(repo.create::<Event>(&params(&p)).await.unwrap_err());
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);

    // Field errors and hook errors arrive together.
    let errs = validation(
        repo.create::<Event>(&params(&[
            ("title", "x"),
            ("starts_at", "10"),
            ("ends_at", "5"),
        ]))
        .await
        .unwrap_err(),
    );
    assert!(errs.get("title").is_some());
    assert!(errs.get("ends_at").is_some());
}

#[tokio::test]
async fn hook_runs_on_update_over_the_fields_received() {
    let repo = setup().await;
    let ev = repo.create::<Event>(&params(&valid())).await.unwrap();

    // Both ends sent: the rule applies.
    let errs = validation(
        repo.update::<Event>(ev.id, &params(&[("starts_at", "30"), ("ends_at", "25")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);

    // Only one end sent: the hook compares it with the stored other end.
    let moved = repo
        .update::<Event>(ev.id, &params(&[("starts_at", "15")]))
        .await
        .unwrap();
    assert_eq!(moved.starts_at, 15);
    assert_eq!(moved.ends_at, 20);
}

/// The partial-update bypass: an update that sends only one side of a cross-field rule
/// must be checked against the stored other side, on every update path.
#[tokio::test]
async fn a_partial_update_cannot_break_a_cross_field_rule() {
    let repo = setup().await;
    let ev = repo.create::<Event>(&params(&valid())).await.unwrap(); // 10..20

    let errs = validation(
        repo.update::<Event>(ev.id, &params(&[("starts_at", "30")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);
    let errs = validation(
        repo.update::<Event>(ev.id, &params(&[("ends_at", "5")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);

    // A blank `ends_at` keeps the stored value (non-nullable column), so it is the stored
    // value the rule compares — blanking the other side is not a way around it.
    let errs = validation(
        repo.update::<Event>(ev.id, &params(&[("starts_at", "30"), ("ends_at", "")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);

    // Hand-built and derived changesets through `update_with`, including a `put` after
    // `changeset()` returned: the hook sees the value that will be written.
    assert!(
        repo.update_with::<Event>(ev.id, Changeset::new().put(Event::STARTS_AT, 30_i64))
            .await
            .is_err()
    );
    let errs = validation(
        repo.update_with::<Event>(
            ev.id,
            Event::changeset(&params(&[("title", "Moved")])).put(Event::STARTS_AT, 30_i64),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(
        errs.get("ends_at").unwrap(),
        ["must be after the start"],
        "one error, not one per hook run"
    );

    // Inside a transaction.
    let err = repo
        .transaction(async |tx| {
            tx.update::<Event>(ev.id, &params(&[("starts_at", "30")]))
                .await
                .map(|_| ())
        })
        .await
        .unwrap_err();
    assert!(validation(err).get("ends_at").is_some());
    let err = repo
        .transaction(async |tx| {
            tx.update_with::<Event>(ev.id, Changeset::new().put(Event::ENDS_AT, 1_i64))
                .await
                .map(|_| ())
        })
        .await
        .unwrap_err();
    assert!(validation(err).get("ends_at").is_some());

    // Through `Actions::run` (the JSON/MCP/admin dispatch).
    let input = onrush_orm::ActionCall::new()
        .id(ev.id)
        .params(params(&[("starts_at", "30")]));
    let err = <Event as Actions>::run(&repo, "update", input)
        .await
        .err()
        .expect("hook rejects");
    assert!(validation(err).get("ends_at").is_some());

    let kept = repo.fetch::<Event>(ev.id).await.unwrap().unwrap();
    assert_eq!((kept.starts_at, kept.ends_at), (10, 20));
}

/// A `put` after the derived `changeset()` returned is seen by the hook (it runs at the
/// write path, once, over the final values).
#[tokio::test]
async fn a_put_after_changeset_is_validated_by_the_hook() {
    let repo = setup().await;
    let errs = validation(
        repo.create_with::<Event>(Event::changeset(&params(&valid())).put(Event::ENDS_AT, 1_i64))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);
}

#[tokio::test]
async fn a_hook_rule_over_an_unsent_field_reads_the_stored_value() {
    let repo = setup().await;
    // Create: the hook's "slug is required" stands.
    let errs = validation(
        repo.create::<Page>(&params(&[("title", "t")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("slug").unwrap(), ["is required by the hook"]);
    let page = repo
        .create::<Page>(&params(&[("title", "t"), ("slug", "s")]))
        .await
        .unwrap();

    // Update that never mentions `slug`: `validate_with` reads the stored slug.
    let page = repo
        .update::<Page>(page.id, &params(&[("title", "renamed")]))
        .await
        .unwrap();
    assert_eq!(page.title, "renamed");
    assert_eq!(page.slug, "s");
}

#[tokio::test]
async fn hook_runs_through_actions_run() {
    let repo = setup().await;
    let mut p = valid();
    p[2] = ("ends_at", "5");
    let input = onrush_orm::ActionCall::new().params(params(&p));
    let err = <Event as Actions>::run(&repo, "create", input)
        .await
        .err()
        .expect("hook rejects");
    let errs = validation(err);
    assert!(errs.get("ends_at").is_some());
}

#[tokio::test]
async fn hook_runs_on_hand_built_changesets_and_update_all() {
    let repo = setup().await;
    let ev = repo.create::<Event>(&params(&valid())).await.unwrap();

    // `update_with` with a hand-built changeset: the hook still guards the write.
    let errs = validation(
        repo.update_with::<Event>(
            ev.id,
            Changeset::new()
                .put(Event::STARTS_AT, 50_i64)
                .put(Event::ENDS_AT, 40_i64),
        )
        .await
        .unwrap_err(),
    );
    assert!(errs.get("ends_at").is_some());

    // `update_all` on a resource with a hook is refused with an internal (programmer)
    // error naming the hook: a bulk write has no stored row to judge a cross-field rule
    // against, and the caller is the one at fault, not the user's input.
    let err = repo
        .query::<Event>()
        .update_all(Changeset::new().put(Event::ENDS_AT, 99_i64))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "{err:?}");
    let msg = err.to_string();
    assert!(
        msg.contains("update_all") && msg.contains("update_all_skipping_hook"),
        "{msg}"
    );
    assert!(
        msg.contains("Event") && msg.contains("event_rules"),
        "{msg}"
    );
}

#[tokio::test]
async fn update_all_skipping_hook_skips_the_hook_but_keeps_field_rules() {
    let repo = setup().await;
    let ev = repo.create::<Event>(&params(&valid())).await.unwrap();

    // The hook's cross-field view is skipped: this write breaks `ends_at > starts_at`
    // and goes through, deliberately.
    let n = repo
        .query::<Event>()
        .update_all_skipping_hook(
            Changeset::new()
                .put(Event::STARTS_AT, 50_i64)
                .put(Event::ENDS_AT, 40_i64),
        )
        .await
        .unwrap();
    assert_eq!(n, 1);
    let got = repo.fetch::<Event>(ev.id).await.unwrap().unwrap();
    assert_eq!((got.starts_at, got.ends_at), (50, 40));

    // Per-field validations still run.
    let errs = validation(
        repo.query::<Event>()
            .update_all_skipping_hook(Event::changeset(&params(&[("title", "x")])))
            .await
            .unwrap_err(),
    );
    assert!(errs.get("title").is_some());
    // ... exactly once: a derived changeset already carries the error, and the bulk
    // finisher re-running the rules must not double it.
    assert_eq!(errs.get("title").unwrap().len(), 1, "{errs:?}");

    // Values set with `put` are held to the same per-field rules as form values.
    for (field, bad) in [
        ("title", "x"),
        ("contact", "not-an-email"),
        ("site", "javascript:alert(1)"),
        ("status", "bogus"),
    ] {
        let errs = validation(
            repo.query::<Event>()
                .update_all_skipping_hook(Changeset::from_raw(
                    onrush_orm::RawChangeset::new().put(field, bad),
                ))
                .await
                .unwrap_err(),
        );
        assert!(errs.get(field).is_some(), "{field}={bad:?}: {errs:?}");
    }
    let got = repo.fetch::<Event>(ev.id).await.unwrap().unwrap();
    assert_eq!(got.title, ev.title, "a rejected bulk write changes nothing");
}

// --- readonly -----------------------------------------------------------------------

#[tokio::test]
async fn readonly_is_not_mass_assignable() {
    let repo = setup().await;
    assert!(!Event::permitted().contains(&"published"));

    let mut p = valid();
    p.extend([("published", "true"), ("revision", "9")]);
    let ev = repo.create::<Event>(&params(&p)).await.unwrap();
    assert!(!ev.published, "a mass-assignment attempt is ignored");
    assert_eq!(ev.revision, 0, "readonly columns default on create");

    let ev = repo
        .update::<Event>(
            ev.id,
            &params(&[("title", "Renamed"), ("published", "true")]),
        )
        .await
        .unwrap();
    assert!(!ev.published);
}

/// A hand-built changeset that `cast`s a readonly column (an allowlist widened by
/// mistake) is still refused at the write path, exactly like a `private` one.
#[tokio::test]
async fn readonly_is_not_writable_through_a_hand_built_cast() {
    let repo = setup().await;
    // `cast(.., Event::PUBLISHED)` does not compile (ServerSet). Hand-built handles take the
    // default `Writable` class, so this tests the runtime guard that still covers them.
    let raw_published: FieldRef<Event, bool> = FieldRef::new("published");
    let raw_revision: FieldRef<Event, i64> = FieldRef::new("revision");
    let attack = params(&[("published", "true"), ("revision", "7"), ("title", "Hi")]);
    let cs = || Changeset::new().cast(&attack, (raw_published, raw_revision, Event::TITLE));
    let ev = repo
        .create_with::<Event>(cs().put(Event::STARTS_AT, 1_i64).put(Event::ENDS_AT, 2_i64))
        .await
        .unwrap();
    assert!(!ev.published);
    assert_eq!(ev.revision, 0);

    let ev = repo.update_with::<Event>(ev.id, cs()).await.unwrap();
    assert!(!ev.published);
    assert_eq!(ev.revision, 0);

    // `update_all` with nothing left after the drop: refused as an empty change.
    let only_readonly = Changeset::new().cast(&attack, raw_revision);
    assert!(
        repo.query::<Event>()
            .update_all(only_readonly)
            .await
            .is_err()
    );
    let ev = repo.fetch::<Event>(ev.id).await.unwrap().unwrap();
    assert_eq!(ev.revision, 0);
}

#[tokio::test]
async fn readonly_is_settable_through_put_and_queryable_and_serialized() {
    let repo = setup().await;
    let cs = Event::changeset(&params(&valid())).put(Event::PUBLISHED, true);
    let ev = repo.create_with::<Event>(cs).await.unwrap();
    assert!(ev.published);

    // A later update via `put` flips it; a client params update can't.
    let ev = repo
        .update_with::<Event>(ev.id, Changeset::new().put(Event::REVISION, 3_i64))
        .await
        .unwrap();
    assert_eq!(ev.revision, 3);
    assert!(ev.published);

    let live = repo
        .query::<Event>()
        .filter(Event::PUBLISHED.eq(true))
        .order_by(Event::REVISION, SortDir::Desc)
        .all()
        .await
        .unwrap();
    assert_eq!(live.len(), 1);

    let json = serde_json::to_value(&ev).unwrap();
    assert_eq!(json["published"], true);
    assert_eq!(json["revision"], 3);
}

/// `ActorRepo` (what the JSON/MCP edges use for an actor-aware resource) gets the stored
/// view and the readonly guard too.
#[tokio::test]
async fn actor_repo_updates_see_the_stored_record_and_keep_readonly() {
    let repo = setup().await;
    let me = repo.as_actor(onrush_orm::Actor::user(7));
    let trip = me
        .create::<Trip>(&params(&[("starts_at", "10"), ("ends_at", "20")]))
        .await
        .unwrap();
    let errs = validation(
        me.update::<Trip>(trip.id, &params(&[("ends_at", "5")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("ends_at").unwrap(), ["must be after the start"]);
    assert!(
        me.update_with::<Trip>(trip.id, Changeset::new().put(Trip::STARTS_AT, 99_i64))
            .await
            .is_err()
    );
    // A hand-built handle: `cast(.., Trip::APPROVED)` does not compile (ServerSet).
    let raw_approved: FieldRef<Trip, bool> = FieldRef::new("approved");
    let attack = params(&[("approved", "true"), ("starts_at", "11")]);
    let t = me
        .update_with::<Trip>(
            trip.id,
            Changeset::new().cast(&attack, (raw_approved, Trip::STARTS_AT)),
        )
        .await
        .unwrap();
    assert_eq!(t.starts_at, 11);
    assert!(
        !t.approved,
        "a readonly column cast into a changeset is dropped"
    );
}

/// An optional field left empty in a form is not a format error; a required one reports
/// only "can't be blank".
#[tokio::test]
async fn format_rules_skip_blank_input() {
    let repo = setup().await;
    let mut p = valid();
    p.extend([("contact", ""), ("site", ""), ("status", "")]);
    repo.create::<Event>(&params(&p)).await.unwrap();

    let errs = validation(
        repo.create::<Booking>(&params(&[("contact", "")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("contact").unwrap(), ["can't be blank"]);
}

/// Whitespace and control characters never pass `email`/`url` (a CRLF in an address is a
/// mail-header injection), and `one_of` is case-sensitive.
#[tokio::test]
async fn format_rules_reject_whitespace_control_characters_and_case_variants() {
    let repo = setup().await;
    for (field, bad) in [
        ("contact", "x@y.com\r\nBcc: z"),
        ("contact", "a b@c.de"),
        ("contact", "a@b.c\u{0}"),
        ("site", "http://a\u{1}b"),
        ("site", "http://a\u{7f}b"),
        ("status", "Live"),
    ] {
        let mut p = valid();
        p.push((field, bad));
        let errs = validation(repo.create::<Event>(&params(&p)).await.unwrap_err());
        assert!(
            errs.get(field).is_some(),
            "{field}={bad:?} must be rejected"
        );
    }
}

#[tokio::test]
async fn a_hook_that_fills_an_absent_field_does_not_overwrite_the_stored_value() {
    let repo = setup().await;
    let a = repo
        .create::<Article>(&params(&[("title", "Hello")]))
        .await
        .unwrap();
    assert_eq!(a.slug, "hello");
    let a = repo
        .update::<Article>(a.id, &params(&[("title", "Renamed")]))
        .await
        .unwrap();
    assert_eq!((a.title.as_str(), a.slug.as_str()), ("Renamed", "hello"));
}

/// The derived `changeset` is per-field only: the hook runs once, at the write path.
/// `validated::<R>()` is the dry preview that runs it without a stored row.
#[test]
fn the_derived_changeset_is_per_field_only_and_validated_previews_the_hook() {
    let mut p = valid();
    p[2] = ("ends_at", "5");
    let cs = Event::changeset(&params(&p));
    assert!(cs.is_valid(), "the hook must not run inside `changeset`");
    let cs = cs.validated();
    assert_eq!(
        cs.errors().get("ends_at").unwrap(),
        ["must be after the start"]
    );
    // A hand-built changeset previews the declared per-field rules too, as the write path
    // judges them; one the derived changeset already checked is not doubled.
    let cs = Changeset::new().put(Booking::CONTACT, "nope").validated();
    assert_eq!(cs.errors().get("contact").map(|m| m.len()), Some(1));
    let cs = Booking::changeset(&params(&[("contact", "nope")])).validated();
    assert_eq!(cs.errors().get("contact").map(|m| m.len()), Some(1));
}

/// The hook runs exactly once per write: a counting hook sees one call per path.
static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn counting(cs: Changeset<Counted>) -> Changeset<Counted> {
    CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    cs.add_error(Counted::NOTE, "always rejected")
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = counting)]
struct Counted {
    #[key]
    #[auto]
    id: Uuid,
    note: String,
}

#[tokio::test]
async fn the_hook_runs_once_per_write_and_never_doubles_an_error() {
    use std::sync::atomic::Ordering::SeqCst;
    let repo = Repo::builder()
        .register::<Counted>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    CALLS.store(0, SeqCst);
    let errs = validation(
        repo.create::<Counted>(&params(&[("note", "x")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(errs.get("note").unwrap().len(), 1);
    assert_eq!(CALLS.load(SeqCst), 1, "create");
    let errs = validation(
        repo.create_with::<Counted>(
            Counted::changeset(&params(&[("note", "x")])).put(Counted::NOTE, "y"),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(errs.get("note").unwrap().len(), 1);
    assert_eq!(CALLS.load(SeqCst), 2);
}

#[tokio::test]
async fn updates_inside_a_transaction_reuse_it_and_still_run_the_hook() {
    let repo = setup().await;
    let ev = repo.create::<Event>(&params(&valid())).await.unwrap();
    let errs = repo
        .transaction(async |tx| {
            // A partial update that breaks the rule against the stored row is refused,
            // on the open transaction (no nested transaction is opened).
            let first = tx
                .update::<Event>(ev.id, &params(&[("ends_at", "5")]))
                .await
                .unwrap_err();
            // The transaction is still usable afterwards.
            tx.update::<Event>(ev.id, &params(&[("ends_at", "30")]))
                .await?;
            Err::<(), _>(first)
        })
        .await
        .unwrap_err();
    assert!(validation(errs).get("ends_at").is_some());
    // The Err rolled the whole transaction back, including the valid update.
    assert_eq!(
        repo.fetch::<Event>(ev.id).await.unwrap().unwrap().ends_at,
        20
    );
}

// --- the hook never sees or prints a private column -----------------------------------

static SEEN: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
fn spying(cs: Changeset<Vault>) -> Changeset<Vault> {
    let mut seen = SEEN.lock().unwrap();
    seen.push_str(&format!("{cs:?}"));
    if cs.get(Vault::API_KEY).is_some() {
        seen.push_str("|api_key was readable");
    }
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = spying)]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[rush(private)]
    api_key: String,
}

#[tokio::test]
async fn a_hook_cannot_read_or_debug_print_a_private_column() {
    let repo = Repo::builder()
        .register::<Vault>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let v = repo
        .create_with::<Vault>(
            Changeset::new()
                .put(Vault::LABEL, "first")
                .put(Vault::API_KEY, "s3cr3t-stored"),
        )
        .await
        .unwrap();
    SEEN.lock().unwrap().clear();
    repo.update::<Vault>(v.id, &params(&[("label", "second")]))
        .await
        .unwrap();
    let seen = SEEN.lock().unwrap().clone();
    assert!(seen.contains("second"), "the hook ran: {seen}");
    assert!(!seen.contains("s3cr3t-stored"), "{seen}");
    assert!(!seen.contains("api_key was readable"), "{seen}");
    assert!(seen.contains("redacted"), "{seen}");
}

// --- a hooked update needs a serialized transaction on SQLite ---------------------------

#[tokio::test]
async fn a_hooked_update_in_a_deferred_sqlite_transaction_is_refused() {
    use onrush_orm::{TransactionMode, TxOptions};
    let repo = setup().await;
    let ev = repo.create::<Event>(&params(&valid())).await.unwrap();
    let deferred = TxOptions {
        mode: Some(TransactionMode::Deferred),
        ..TxOptions::default()
    };
    let err = repo
        .transaction_with(deferred, async |tx| {
            tx.update::<Event>(ev.id, &params(&[("title", "renamed")]))
                .await
        })
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "{err:?}");
    assert!(err.to_string().contains("Immediate"), "{err}");
    // The default (immediate) mode, and an explicit Immediate, are fine.
    let immediate = TxOptions {
        mode: Some(TransactionMode::Immediate),
        ..TxOptions::default()
    };
    repo.transaction_with(immediate, async |tx| {
        tx.update::<Event>(ev.id, &params(&[("title", "renamed")]))
            .await
    })
    .await
    .unwrap();
}

/// A declared per-field rule (`email`, `max_length`, `one_of`, …) holds on a hand-built
/// changeset too: `create_with`/`update_with` with `Changeset::new().cast(..)` (the
/// custom-action pattern) or a `put` value. Without it a client value cast by hand
/// bypasses `#[rush(email)]` while the same value through `update_all_skipping_hook`
/// is refused.
#[tokio::test]
async fn per_field_rules_hold_on_hand_built_changesets() {
    let repo = setup().await;
    // Hook-less resource, client input cast by hand.
    let err = repo
        .create_with::<Booking>(
            Changeset::new().cast(&params(&[("contact", "nope")]), Booking::CONTACT),
        )
        .await
        .unwrap_err();
    assert!(validation(err).get("contact").is_some());
    let ok = repo
        .create_with::<Booking>(Changeset::new().put(Booking::CONTACT, "a@b.co"))
        .await
        .unwrap();
    let err = repo
        .update_with::<Booking>(ok.id, Changeset::new().put(Booking::CONTACT, "still nope"))
        .await
        .unwrap_err();
    assert!(validation(err).get("contact").is_some());
    // Hooked resource: a too-long title through update_with.
    let ev = repo
        .create::<Event>(&params(&[
            ("title", "Gig"),
            ("starts_at", "1"),
            ("ends_at", "2"),
        ]))
        .await
        .unwrap();
    let err = repo
        .update_with::<Event>(ev.id, Changeset::new().put(Event::TITLE, "x".repeat(30)))
        .await
        .unwrap_err();
    let errs = validation(err);
    assert_eq!(errs.get("title").map(|m| m.len()), Some(1), "{errs:?}");
    // The derived changeset already reported a rule: the write path does not double it.
    let err = repo
        .update::<Event>(ev.id, &params(&[("status", "bogus")]))
        .await
        .unwrap_err();
    assert_eq!(validation(err).get("status").map(|m| m.len()), Some(1));
}

/// What the hook saw, for the private-column tests below.
static PUT_SEEN: std::sync::Mutex<Vec<(Option<String>, String)>> =
    std::sync::Mutex::new(Vec::new());
fn record_put_view(cs: Changeset<PutVault>) -> Changeset<PutVault> {
    let secret = cs.get(PutVault::SECRET);
    PUT_SEEN.lock().unwrap().push((secret, format!("{cs:?}")));
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = record_put_view)]
struct PutVault {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[rush(private)]
    secret: String,
}

/// A `#[rush(private)]` column is not part of the stored view a hook reads on an update
/// (`cs.value`/`text` and `Debug`), and a private value `put` on the write is redacted
/// from `Debug` too, so a hook that logs `{cs:?}` never prints a secret.
#[tokio::test]
async fn a_private_value_put_on_the_write_is_not_debug_printed() {
    let repo = Repo::builder()
        .register::<PutVault>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let v = repo
        .create_with::<PutVault>(
            Changeset::new()
                .put(PutVault::LABEL, "a")
                .put(PutVault::SECRET, "hunter2-created"),
        )
        .await
        .unwrap();
    repo.update::<PutVault>(v.id, &params(&[("label", "b")]))
        .await
        .unwrap();
    let seen = std::mem::take(&mut *PUT_SEEN.lock().unwrap());
    assert_eq!(seen.len(), 2, "{seen:?}");
    let (create_secret, create_debug) = &seen[0];
    // The hook may read the value the write itself sets…
    assert_eq!(create_secret.as_deref(), Some("hunter2-created"));
    // …but `Debug` never prints it.
    assert!(!create_debug.contains("hunter2"), "{create_debug}");
    let (update_secret, update_debug) = &seen[1];
    // The stored secret is not in the update's merged view…
    assert_eq!(update_secret, &None, "the stored private column leaked");
    // …nor in `Debug` (not even its column name).
    assert!(!update_debug.contains("hunter2"), "{update_debug}");
    assert!(!update_debug.contains("secret"), "{update_debug}");
    assert!(update_debug.contains("label"), "{update_debug}");
}

// --- tripwires for the merged view of the built-in helpers and the finisher order ------

/// `status=rejected` requires a `reason`; `status=live` requires a title of 3+ chars.
/// Both are judged with the built-in helpers over the merged (stored + sent) record.
fn ticket_rules(cs: Changeset<Ticket>) -> Changeset<Ticket> {
    let cs = match cs.get(Ticket::STATUS).as_deref() {
        Some("rejected") => cs.validate_required(Ticket::REASON),
        _ => cs,
    };
    match cs.get(Ticket::STATUS).as_deref() {
        Some("live") => cs.validate_length(Ticket::TITLE, Some(3), None),
        _ => cs,
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = ticket_rules)]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    status: String,
    reason: String,
}

#[tokio::test]
async fn hook_helpers_judge_the_merged_record_and_are_not_relaxed() {
    let repo = Repo::builder()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mk = async |title: &str, reason: &str| {
        repo.create::<Ticket>(&params(&[
            ("title", title),
            ("status", "open"),
            ("reason", reason),
        ]))
        .await
        .unwrap()
    };
    // `validate_required` reads the stored reason for a field the update did not send.
    let t = mk("Long", "dup").await;
    repo.update::<Ticket>(t.id, &params(&[("status", "rejected")]))
        .await
        .expect("a stored reason satisfies the hook's validate_required");
    // A stored blank reason fails it, and the hook's own requiredness is not relaxed away
    // as if the client had merely left an optional field out.
    let t = mk("Long", "").await;
    let err = repo
        .update::<Ticket>(t.id, &params(&[("status", "rejected")]))
        .await
        .unwrap_err();
    assert!(validation(err).get("reason").is_some());
    // `validate_length` reads the stored title too.
    let t = mk("ab", "").await;
    let err = repo
        .update::<Ticket>(t.id, &params(&[("status", "live")]))
        .await
        .unwrap_err();
    assert!(validation(err).get("title").is_some());
}

/// The derived format rules skip whitespace-only input like blank input (`required`
/// owns blankness), so an optional `#[rush(email)]` left as spaces is not a format error.
#[test]
fn format_rules_skip_whitespace_only_input() {
    let mut p = valid();
    p.push(("contact", "   "));
    let cs = Event::changeset(&params(&p));
    assert!(cs.errors().get("contact").is_none(), "{:?}", cs.errors());
}
