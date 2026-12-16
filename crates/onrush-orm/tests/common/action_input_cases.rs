//! Struct-form action arguments (`#[derive(ActionInput)]`, ADR 0004) at the data layer. Shared by
//! the SQLite test (`action_input.rs`, one `#[tokio::test]` per case) and the PostgreSQL lane
//! (`postgres.rs`, every case on one database).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::schema::InputSource;
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, ActionInput, Changeset, Constraint, Decimal, Edges, Error, FieldType, InputEnum,
    PrepareContext, Repo, Resource, Result, Secret, actions, toasty,
};

// --- the input structs ---------------------------------------------------------------------

/// Snooze a task.
#[derive(ActionInput)]
pub struct Snooze {
    /// How many days to snooze.
    #[rush(min = 1, max = 90)]
    days: i64,
    /// How urgent the task is afterwards.
    #[rush(one_of = ["low", "high"])]
    level: String,
    /// Shown in the audit log.
    #[rush(max_length = 20)]
    reason: Option<String>,
    /// Wake the task on this date.
    #[rush(datetime)]
    until: Option<i64>,
    notify: bool,
}

/// A closed choice, as a type.
#[derive(InputEnum, Debug, PartialEq)]
pub enum Level {
    Low,
    #[rush(rename = "very-high")]
    VeryHigh,
    HighPriority,
}

/// Triage a task.
#[derive(ActionInput)]
pub struct Triage {
    /// How urgent the task is.
    level: Level,
    /// A second choice, optional.
    fallback: Option<Level>,
    #[rush(decimal)]
    cost: Option<i64>,
    #[rush(max_length = 10)]
    memo: Option<String>,
    flag: bool,
    ratio: f64,
    #[rush(datetime)]
    due: Option<i64>,
}

#[derive(ActionInput)]
pub struct Reason {
    #[rush(min_length = 3, max_length = 20)]
    reason: String,
}

/// What the struct hook printed with `{:?}`: a hook that logs its changeset must not print a
/// secret.
static HOOK_DEBUG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn passwords_match(cs: Changeset<NewPassword>) -> Changeset<NewPassword> {
    HOOK_DEBUG.lock().unwrap().push(format!("{cs:?}"));
    cs.validate_confirmation(NewPassword::PASSWORD, NewPassword::PASSWORD_CONFIRMATION)
}

#[derive(ActionInput)]
#[rush(validate = passwords_match)]
pub struct NewPassword {
    #[rush(min_length = 8, max_length = 20)]
    password: Secret,
    #[rush(min_length = 8)]
    password_confirmation: Secret,
}

fn put_raw(cs: Changeset<Rewrite>, value: impl Into<onrush_orm::Value>) -> Changeset<Rewrite> {
    Changeset::from_raw(cs.into_raw().put("level", value))
}

/// A hook that writes a value for an enum field. `how` picks the value.
fn rewrite_level(cs: Changeset<Rewrite>) -> Changeset<Rewrite> {
    match cs.get(Rewrite::HOW).as_deref() {
        // Deliberately wrong values (a name the enum lacks, an integer): the typed `put` refuses
        // them at compile time, so the raw changeset writes them.
        Some("bad_name") => put_raw(cs, "urgent"),
        Some("bad_type") => put_raw(cs, 7_i64),
        Some("good") => put_raw(cs, "very-high"),
        _ => cs,
    }
}

#[derive(ActionInput)]
#[rush(validate = rewrite_level)]
pub struct Rewrite {
    level: Level,
    how: String,
}

/// The same rules as the column arguments of `InCol`, as an input.
#[derive(ActionInput)]
pub struct Parity {
    #[rush(max_length = 5)]
    code: String,
    #[rush(min = 1, max = 9)]
    qty: i64,
    #[rush(email)]
    contact: String,
    #[rush(one_of = ["a", "b"])]
    tier: String,
    #[rush(url)]
    site: String,
    #[rush(min = 0, max = 100)]
    ratio: f64,
}

/// Every supported field type once, for the round trip of `run_with`.
#[derive(ActionInput)]
pub struct Echo {
    text: String,
    maybe_text: Option<String>,
    int: i64,
    float: f64,
    maybe_float: Option<f64>,
    flag: bool,
    maybe_flag: Option<bool>,
    key: Uuid,
    maybe_key: Option<Uuid>,
    token: Secret,
    #[rush(datetime)]
    at: i64,
    #[rush(decimal)]
    amount: i64,
    #[rush(decimal)]
    maybe_amount: Option<i64>,
    level: Level,
    maybe_level: Option<Level>,
    exact: Decimal,
    maybe_exact: Option<Decimal>,
}

impl Echo {
    /// One line that names every value exactly. `{:?}` of an `f64` keeps the sign of zero and
    /// prints `NaN` and `inf`; the bits make the check exact. A `Decimal` prints its scale and
    /// its sign (`-0.00` is not `0`), so the check also holds the scale and a negative zero.
    fn render(&self) -> String {
        let exact = |d: &Decimal| format!("{d}/{}/{}", d.scale(), d.is_sign_negative());
        format!(
            "{:?}|{:?}|{}|{:x}|{:?}|{}|{:?}|{}|{:?}|{:?}|{}|{}|{:?}|{:?}|{:?}|{}|{:?}",
            self.text,
            self.maybe_text,
            self.int,
            self.float.to_bits(),
            self.maybe_float.map(f64::to_bits),
            self.flag,
            self.maybe_flag,
            self.key,
            self.maybe_key,
            self.token.expose(),
            self.at,
            self.amount,
            self.maybe_amount,
            self.level,
            self.maybe_level,
            exact(&self.exact),
            self.maybe_exact.as_ref().map(exact),
        )
    }
}

// --- the resources -------------------------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
pub struct InTask {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 30)]
    pub title: String,
    #[rush(readonly)]
    pub snoozed_days: i64,
    #[rush(readonly)]
    pub note: String,
    #[rush(private)]
    pub pw_hash: Option<String>,
}

async fn hash_it(ctx: &PrepareContext<'_>) -> Result<String> {
    let input = ctx.input::<NewPassword>()?;
    let by_name = ctx.secret("password").expect("a secret by name");
    assert_eq!(input.password.expose(), by_name.expose());
    Ok(format!("hash:{}", by_name.expose()))
}

#[actions]
impl InTask {
    /// Snooze the task.
    #[action(many)]
    fn snooze(&self, input: &Snooze) -> Result<Changeset<Self>> {
        let note = format!(
            "{}|{}|{:?}|{:?}|{}",
            input.level, input.days, input.reason, input.until, input.notify
        );
        Ok(Changeset::new()
            .put(InTask::SNOOZED_DAYS, input.days)
            .put(InTask::NOTE, note))
    }

    /// The same value through the context.
    #[action]
    async fn snooze_ctx(&self, input: &Snooze, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let again = ctx.input::<Snooze>()?;
        assert!(std::ptr::eq(input, again), "one cast value");
        Ok(Changeset::new().put(InTask::SNOOZED_DAYS, again.days))
    }

    /// An enum input.
    #[action(many)]
    fn triage(&self, input: &Triage) -> Result<Changeset<Self>> {
        let note = format!(
            "{:?}|{:?}|{:?}|{:?}|{}|{}|{:?}",
            input.level, input.fallback, input.cost, input.memo, input.flag, input.ratio, input.due
        );
        Ok(Changeset::new().put(InTask::NOTE, note))
    }

    /// An enum input that a hook rewrites.
    #[action]
    fn rewrite(&self, input: &Rewrite) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(InTask::NOTE, format!("{:?}", input.level)))
    }

    /// An enum input on a collection action.
    #[action]
    fn triaged(input: &Triage) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(InTask::TITLE, format!("{:?}", input.level)))
    }

    /// A column argument and an input together.
    #[action(args(InTask::TITLE))]
    fn retitle_because(&self, input: &Reason) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(InTask::NOTE, input.reason.clone()))
    }

    /// A collection action with an input.
    #[action]
    fn start(input: &Reason) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(InTask::TITLE, input.reason.clone()))
    }

    /// A collection action with an input and the context.
    #[action]
    async fn start_ctx(input: &Reason, ctx: &ActionContext) -> Result<Changeset<Self>> {
        assert_eq!(ctx.input::<Reason>()?.reason, input.reason);
        Ok(Changeset::new().put(InTask::TITLE, input.reason.clone()))
    }

    /// A secret input, hashed before the transaction.
    #[action(edges(html, json), prepare = hash_it)]
    async fn set_password(
        &self,
        input: &NewPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        let hashed = ctx.prepared::<String>()?;
        Ok(Changeset::new().put(InTask::PW_HASH, hashed.clone()))
    }

    /// Stores the input as text, so a test can compare it with the value that went in.
    #[action(edges(none))]
    fn echo(&self, input: &Echo) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(InTask::NOTE, input.render()))
    }

    /// Reads an input that it does not declare.
    #[action]
    async fn reads_undeclared(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.input::<Reason>()?;
        Ok(Changeset::new())
    }

    /// Reads another type than it declares.
    #[action]
    async fn reads_wrong_type(
        &self,
        input: &Snooze,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        ctx.input::<Reason>()?;
        Ok(Changeset::new())
    }
}

/// The column arguments with the same rules as `Parity`.
#[derive(Clone, toasty::Model, Resource)]
pub struct InCol {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(max_length = 5)]
    pub code: String,
    #[rush(min = 1, max = 9)]
    pub qty: i64,
    #[rush(email)]
    pub contact: String,
    #[rush(one_of = ["a", "b"])]
    pub tier: String,
    #[rush(url)]
    pub site: String,
    #[rush(min = 0, max = 100)]
    pub ratio: f64,
}

#[actions]
impl InCol {
    /// The column arguments.
    #[action(args(
        InCol::CODE,
        InCol::QTY,
        InCol::CONTACT,
        InCol::TIER,
        InCol::SITE,
        InCol::RATIO
    ))]
    fn check(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

/// The same rules as an input.
#[derive(Clone, toasty::Model, Resource)]
pub struct InParity {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
}

#[actions]
impl InParity {
    /// The input.
    #[action]
    fn check(&self, input: &Parity) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(InParity::LABEL, input.code.clone()))
    }
}

pub const TABLES: [&str; 3] = ["in_tasks", "in_cols", "in_parities"];

pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register::<InTask>()
        .register::<InCol>()
        .register::<InParity>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn task(repo: &Repo, title: &str) -> InTask {
    repo.create::<InTask>(&params(&[("title", title)]))
        .await
        .unwrap()
}

/// The messages of a validation error, as `field: message` pairs; a key shows as `<key>`.
fn keyed(err: &Error) -> Vec<String> {
    let Error::Validation(errors) = err else {
        panic!("expected a validation error, got {err:?}");
    };
    let shown = errors.localized(|key, _| Some(format!("<{key}>")));
    shown
        .iter()
        .flat_map(|(f, ms)| ms.iter().map(move |m| format!("{f}: {m}")))
        .collect()
}

fn valid_snooze() -> BTreeMap<String, String> {
    params(&[
        ("days", "7"),
        ("level", "high"),
        ("notify", "true"),
        ("title", "ignored: not a field of the input"),
    ])
}

// --- the cases -----------------------------------------------------------------------------

pub async fn case_casts_and_reads_every_field(repo: &Repo) {
    let t = task(repo, "write").await;
    let mut p = valid_snooze();
    p.insert("reason".into(), "tired".into());
    p.insert("until".into(), "2026-07-04T12:00".into());
    let done = repo
        .run_with_args(InTask::ACTION_SNOOZE, t.id, &p)
        .await
        .unwrap();
    assert_eq!(done.snoozed_days, 7);
    assert_eq!(done.note, "high|7|Some(\"tired\")|Some(1783166400)|true");
    // The input was read, never written: `title` is a column, so the stray `title` param
    // (not a declared argument of this action) changed nothing.
    assert_eq!(done.title, "write");
}

pub async fn case_optional_fields_are_none_when_absent_or_blank(repo: &Repo) {
    let t = task(repo, "write").await;
    let mut p = valid_snooze();
    let done = repo
        .run_with_args(InTask::ACTION_SNOOZE, t.id, &p)
        .await
        .unwrap();
    assert_eq!(done.note, "high|7|None|None|true");
    p.insert("reason".into(), "  ".into());
    p.insert("until".into(), "".into());
    let done = repo
        .run_with_args(InTask::ACTION_SNOOZE, t.id, &p)
        .await
        .unwrap();
    assert_eq!(done.note, "high|7|None|None|true");
}

pub async fn case_absent_or_blank_required_is_missing(repo: &Repo) {
    let t = task(repo, "write").await;
    for p in [
        params(&[("level", "high"), ("notify", "true")]),
        params(&[("days", ""), ("level", "high"), ("notify", "true")]),
        params(&[("days", "  "), ("level", "high"), ("notify", "true")]),
    ] {
        let err = repo
            .run_with_args(InTask::ACTION_SNOOZE, t.id, &p)
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 422);
        assert_eq!(keyed(&err), ["days: <missing_argument>"]);
    }
    // A blank bool counts as missing too, as for a column argument.
    let err = repo
        .run_with_args(
            InTask::ACTION_SNOOZE,
            t.id,
            &params(&[("days", "7"), ("level", "high"), ("notify", "")]),
        )
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["notify: <missing_argument>"]);
}

pub async fn case_every_error_comes_at_once_with_field_keys(repo: &Repo) {
    let t = task(repo, "write").await;
    let err = repo
        .run_with_args(
            InTask::ACTION_SNOOZE,
            t.id,
            &params(&[
                ("days", "100"),
                ("level", "urgent"),
                ("reason", "far too long for the twenty limit"),
                ("until", "tomorrow"),
                ("notify", "maybe"),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    let mut got = keyed(&err);
    got.sort();
    assert_eq!(
        got,
        [
            "days: <number_too_large>",
            "level: <inclusion>",
            "notify: <not_a_boolean>",
            "reason: <too_long>",
            "until: <not_a_datetime>",
        ]
    );
    // The message never echoes the value.
    let Error::Validation(errors) = &err else {
        unreachable!()
    };
    let all: String = errors
        .iter()
        .flat_map(|(_, ms)| ms.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !all.contains("urgent") && !all.contains("tomorrow"),
        "{all}"
    );
}

pub async fn case_a_failed_call_changes_nothing(repo: &Repo) {
    let t = task(repo, "write").await;
    let _ = repo
        .run_with_args(InTask::ACTION_SNOOZE, t.id, &params(&[("days", "0")]))
        .await
        .unwrap_err();
    let again = repo.fetch_or_404::<InTask>(t.id).await.unwrap();
    assert_eq!(again.snoozed_days, 0);
    assert_eq!(again.note, "");
}

pub async fn case_column_and_input_errors_are_one_422(repo: &Repo) {
    let t = task(repo, "write").await;
    let err = repo
        .run_with_args(
            InTask::ACTION_RETITLE_BECAUSE,
            t.id,
            &params(&[("title", &"x".repeat(31)), ("reason", "ab")]),
        )
        .await
        .unwrap_err();
    let mut got = keyed(&err);
    got.sort();
    assert_eq!(got, ["reason: <too_short>", "title: <too_long>"]);
    // Valid: the column is written (a column argument), the input is only read.
    let done = repo
        .run_with_args(
            InTask::ACTION_RETITLE_BECAUSE,
            t.id,
            &params(&[("title", "renamed"), ("reason", "because")]),
        )
        .await
        .unwrap();
    assert_eq!(
        (done.title.as_str(), done.note.as_str()),
        ("renamed", "because")
    );
}

pub async fn case_the_context_gives_the_same_value(repo: &Repo) {
    let t = task(repo, "write").await;
    let done = repo
        .run_with_args(InTask::ACTION_SNOOZE_CTX, t.id, &valid_snooze())
        .await
        .unwrap();
    assert_eq!(done.snoozed_days, 7);
}

pub async fn case_a_wrong_context_read_is_a_500_naming_both_types(repo: &Repo) {
    let t = task(repo, "write").await;
    let err = repo
        .run_with_args(InTask::ACTION_READS_UNDECLARED, t.id, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let text = format!("{err:?}");
    assert!(
        text.contains("reads_undeclared") && text.contains("Reason"),
        "{text}"
    );
    let err = repo
        .run_with_args(InTask::ACTION_READS_WRONG_TYPE, t.id, &valid_snooze())
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let text = format!("{err:?}");
    assert!(text.contains("Reason") && text.contains("Snooze"), "{text}");
}

pub async fn case_run_many_casts_once_and_runs_each_id(repo: &Repo) {
    let (a, b, c) = (
        task(repo, "a").await,
        task(repo, "b").await,
        task(repo, "c").await,
    );
    let done = repo
        .run_many_with_args(InTask::ACTION_SNOOZE, &[a.id, b.id, c.id], &valid_snooze())
        .await
        .unwrap();
    assert_eq!(done.len(), 3);
    assert!(done.iter().all(|t| t.snoozed_days == 7));
    // An invalid input refuses the whole call before any row is touched.
    let err = repo
        .run_many_with_args(
            InTask::ACTION_SNOOZE,
            &[a.id, b.id],
            &params(&[("days", "0"), ("level", "low"), ("notify", "true")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
}

pub async fn case_a_collection_action_takes_an_input(repo: &Repo) {
    let created = repo
        .run_collection_with_args(InTask::ACTION_START, &params(&[("reason", "fresh")]))
        .await
        .unwrap();
    assert_eq!(created.title, "fresh");
    let created = repo
        .run_collection_with_args(InTask::ACTION_START_CTX, &params(&[("reason", "again")]))
        .await
        .unwrap();
    assert_eq!(created.title, "again");
    // An input error always refuses before the body.
    let err = repo
        .run_collection_with_args(InTask::ACTION_START, &params(&[("reason", "x")]))
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["reason: <too_short>"]);
    let err = repo
        .run_collection_with_args(InTask::ACTION_START, &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["reason: <missing_argument>"]);
}

pub async fn case_prepare_reads_the_input_and_the_secret(repo: &Repo) {
    let t = task(repo, "write").await;
    let done = repo
        .run_with_args(
            InTask::ACTION_SET_PASSWORD,
            t.id,
            &params(&[
                ("password", "correct horse"),
                ("password_confirmation", "correct horse"),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(done.pw_hash.as_deref(), Some("hash:correct horse"));
}

pub async fn case_the_struct_hook_runs_after_the_field_rules(repo: &Repo) {
    let t = task(repo, "write").await;
    let err = repo
        .run_with_args(
            InTask::ACTION_SET_PASSWORD,
            t.id,
            &params(&[
                ("password", "correct horse"),
                ("password_confirmation", "another horse"),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        keyed(&err),
        ["password_confirmation: <confirmation_mismatch>"]
    );
    // The hook saw the secret fields as `[redacted]`.
    let printed = HOOK_DEBUG.lock().unwrap().join("\n");
    assert!(printed.contains("[redacted]"), "{printed}");
    assert!(
        !printed.contains("correct horse") && !printed.contains("another horse"),
        "{printed}"
    );
    // A field error and the hook error come together.
    let err = repo
        .run_with_args(
            InTask::ACTION_SET_PASSWORD,
            t.id,
            &params(&[("password", "short"), ("password_confirmation", "other")]),
        )
        .await
        .unwrap_err();
    let mut got = keyed(&err);
    got.sort();
    assert_eq!(
        got,
        [
            "password: <too_short>",
            "password_confirmation: <confirmation_mismatch>",
            "password_confirmation: <too_short>",
        ]
    );
    // No error text holds the secret.
    let text = format!("{err:?}");
    assert!(!text.contains("short") || text.contains("too_short") || text.contains("too short"));
    assert!(!text.contains("other"), "{text}");
}

/// The error status, keys and messages of a rule are the ones of the column with that rule.
pub async fn case_input_rules_match_column_rules(repo: &Repo) {
    let col = repo
        .create::<InCol>(&params(&[
            ("code", "abc"),
            ("qty", "1"),
            ("contact", "a@b.co"),
            ("tier", "a"),
            ("site", "https://x.test"),
            ("ratio", "1"),
        ]))
        .await
        .unwrap();
    let par = repo
        .create::<InParity>(&params(&[("label", "p")]))
        .await
        .unwrap();
    let valid = [
        ("code", "abc"),
        ("qty", "5"),
        ("contact", "a@b.co"),
        ("tier", "a"),
        ("site", "https://x.test"),
        ("ratio", "5.5"),
    ];
    // One bad value at a time, then absent and blank.
    let mut cases: Vec<(&str, Option<&str>)> = vec![
        ("code", Some("abcdefgh")),
        ("qty", Some("0")),
        ("qty", Some("10")),
        ("qty", Some("abc")),
        ("contact", Some("not-an-email")),
        ("tier", Some("z")),
        ("site", Some("ftp://x")),
        ("ratio", Some("500")),
        ("ratio", Some("x")),
    ];
    for field in ["code", "qty", "contact", "tier", "site", "ratio"] {
        cases.push((field, None));
        cases.push((field, Some("")));
    }
    // One difference, on purpose: a blank text is no value for an input (a required reason must
    // say something), where a text column argument keeps the empty string.
    let blank_text = ["code", "contact", "tier", "site"];
    for (field, bad) in cases {
        let mut p = params(&valid);
        match bad {
            Some(v) => p.insert(field.into(), v.into()),
            None => p.remove(field),
        };
        let a = repo.run_with_args(InCol::ACTION_CHECK, col.id, &p).await;
        let b = repo.run_with_args(InParity::ACTION_CHECK, par.id, &p).await;
        if bad == Some("") && blank_text.contains(&field) {
            // `contact`, `tier` and `site` also fail their format rule as a column.
            assert_eq!(
                keyed(&b.unwrap_err()),
                [format!("{field}: <missing_argument>")]
            );
            continue;
        }
        match (a, b) {
            (Ok(_), Ok(_)) => {}
            (Err(a), Err(b)) => {
                assert_eq!(a.status_code(), b.status_code(), "{field}={bad:?}");
                let (Error::Validation(ea), Error::Validation(eb)) = (&a, &b) else {
                    panic!("{field}={bad:?}: {a:?} / {b:?}");
                };
                assert_eq!(ea.get(field), eb.get(field), "{field}={bad:?}");
                assert_eq!(keyed(&a), keyed(&b), "{field}={bad:?}");
            }
            (a, b) => panic!(
                "{field}={bad:?}: a column argument says {:?}, an input says {:?}",
                a.map(|_| ()),
                b.map(|_| ())
            ),
        }
    }
    // The good call passes on both.
    repo.run_with_args(InCol::ACTION_CHECK, col.id, &params(&valid))
        .await
        .unwrap();
    repo.run_with_args(InParity::ACTION_CHECK, par.id, &params(&valid))
        .await
        .unwrap();
}

pub async fn case_the_schema_lists_the_input_fields(_repo: &Repo) {
    let schema = InTask::resource_schema();
    let snooze = schema.actions.iter().find(|a| a.name == "snooze").unwrap();
    let inputs: Vec<_> = schema.action_inputs(snooze).collect();
    let names: Vec<_> = inputs.iter().map(|i| i.field.name).collect();
    assert_eq!(names, ["days", "level", "reason", "until", "notify"]);
    assert!(
        inputs
            .iter()
            .all(|i| i.source == InputSource::Input && !i.secret)
    );
    let by = |n: &str| inputs.iter().find(|i| i.field.name == n).unwrap();
    assert_eq!(by("days").field.field_type, FieldType::Integer);
    assert!(!by("days").nullable && by("reason").nullable && by("until").nullable);
    assert_eq!(by("until").field.field_type, FieldType::DateTime);
    assert_eq!(
        by("days").field.description,
        Some("How many days to snooze.")
    );
    assert!(by("days").field.constraints.contains(&Constraint::Required));
    assert!(
        by("level")
            .field
            .constraints
            .contains(&Constraint::OneOf(&["low", "high"]))
    );
    // Column arguments come first, then the input.
    let both = schema
        .actions
        .iter()
        .find(|a| a.name == "retitle_because")
        .unwrap();
    let sources: Vec<_> = schema.action_inputs(both).map(|i| i.source).collect();
    assert_eq!(sources, [InputSource::Column, InputSource::Input]);
    // A secret is flagged.
    let pw = schema
        .actions
        .iter()
        .find(|a| a.name == "set_password")
        .unwrap();
    assert!(pw.input.unwrap().has_secret);
    assert!(schema.action_inputs(pw).all(|i| i.secret));
    assert!(!pw.edges.contains(Edges::MCP));
    // The const schema serializes (the JSON `/schema` of an action), with the flag and no value.
    let json = serde_json::to_string(pw).unwrap();
    assert!(json.contains("\"secret\":true"), "{json}");
}

// --- unit enums and the typed `run_with` ---------------------------------------------------

fn triage(level: Level) -> Triage {
    Triage {
        level,
        fallback: None,
        cost: None,
        memo: None,
        flag: false,
        ratio: 0.0,
        due: None,
    }
}

pub async fn case_an_enum_field_takes_its_wire_name(repo: &Repo) {
    let t = task(repo, "write").await;
    let done = repo
        .run_with_args(
            InTask::ACTION_TRIAGE,
            t.id,
            &params(&[
                ("level", "very-high"),
                ("fallback", "high_priority"),
                ("flag", "true"),
                ("ratio", "1.5"),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(
        done.note,
        "VeryHigh|Some(HighPriority)|None|None|true|1.5|None"
    );
    // The default wire name is snake_case.
    assert_eq!(Level::VARIANTS, &["low", "very-high", "high_priority"]);
    assert_eq!(Level::HighPriority.wire_name(), "high_priority");
}

pub async fn case_a_hook_cannot_write_a_name_the_enum_lacks(repo: &Repo) {
    let t = task(repo, "write").await;
    let run = |how: &str| params(&[("level", "low"), ("how", how)]);
    // A bad name or a non-text value is a keyed 422, never a panic.
    for how in ["bad_name", "bad_type"] {
        let err = repo
            .run_with_args(InTask::ACTION_REWRITE, t.id, &run(how))
            .await
            .unwrap_err();
        assert_eq!(keyed(&err), ["level: <inclusion>"], "{how}");
    }
    // A known name that the hook writes is read.
    let ok = repo
        .run_with_args(InTask::ACTION_REWRITE, t.id, &run("good"))
        .await
        .unwrap();
    assert_eq!(ok.note, "VeryHigh");
}

pub async fn case_an_unknown_enum_name_is_the_one_of_error(repo: &Repo) {
    let t = task(repo, "write").await;
    let bad = |level: &str| params(&[("level", level), ("ratio", "1"), ("flag", "true")]);
    let enum_err = repo
        .run_with_args(InTask::ACTION_TRIAGE, t.id, &bad("urgent"))
        .await
        .unwrap_err();
    // The same message and key as a `String` with `one_of`.
    let string_err = repo
        .run_with_args(
            InTask::ACTION_SNOOZE,
            t.id,
            &params(&[("days", "1"), ("level", "urgent"), ("notify", "true")]),
        )
        .await
        .unwrap_err();
    let e = keyed(&enum_err);
    let s = keyed(&string_err);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(e[0], s[0], "same text for an enum and for `one_of`");
    assert_eq!(e[0], "level: <inclusion>");
    // Case matters, as with `one_of`; the Rust variant name is not a wire name.
    for wrong in ["Low", "VeryHigh", "LOW"] {
        let err = repo
            .run_with_args(InTask::ACTION_TRIAGE, t.id, &bad(wrong))
            .await
            .unwrap_err();
        assert_eq!(keyed(&err), ["level: <inclusion>"], "{wrong}");
    }
    // A required enum that is absent or blank is missing.
    let err = repo
        .run_with_args(
            InTask::ACTION_TRIAGE,
            t.id,
            &params(&[("ratio", "1"), ("flag", "true")]),
        )
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["level: <missing_argument>"]);
}

pub async fn case_an_optional_enum_is_none_when_absent_or_blank(repo: &Repo) {
    let t = task(repo, "write").await;
    for fallback in [None, Some(""), Some("  ")] {
        let mut p = params(&[("level", "low"), ("ratio", "1"), ("flag", "true")]);
        if let Some(f) = fallback {
            p.insert("fallback".into(), f.into());
        }
        let done = repo
            .run_with_args(InTask::ACTION_TRIAGE, t.id, &p)
            .await
            .unwrap();
        assert!(done.note.starts_with("Low|None|"), "{}", done.note);
    }
    let p = params(&[
        ("level", "low"),
        ("fallback", "nope"),
        ("ratio", "1"),
        ("flag", "true"),
    ]);
    let err = repo
        .run_with_args(InTask::ACTION_TRIAGE, t.id, &p)
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["fallback: <inclusion>"]);
}

pub async fn case_the_schema_lists_the_enum_values(_repo: &Repo) {
    let schema = InTask::resource_schema();
    let a = schema.actions.iter().find(|a| a.name == "triage").unwrap();
    let inputs: Vec<_> = schema.action_inputs(a).collect();
    let by = |n: &str| inputs.iter().find(|i| i.field.name == n).unwrap();
    assert_eq!(by("level").field.field_type, FieldType::Text);
    assert!(
        by("level")
            .field
            .constraints
            .contains(&Constraint::Required)
    );
    let one_of = Constraint::OneOf(&["low", "very-high", "high_priority"]);
    assert!(by("level").field.constraints.contains(&one_of));
    assert!(by("fallback").field.constraints.contains(&one_of));
    assert!(by("fallback").nullable && !by("level").nullable);
    // A field without choices gets no `one_of`.
    assert!(
        !by("memo")
            .field
            .constraints
            .iter()
            .any(|c| matches!(c, Constraint::OneOf(_)))
    );
    assert_eq!(
        by("level").field.description,
        Some("How urgent the task is.")
    );
    // The one JSON mapper lists them as `enum`; a nullable field lists `null` too.
    let json =
        onrush_orm::schema::json_property(by("level"), onrush_orm::schema::JsonDialect::OpenApi);
    assert_eq!(
        json.schema["enum"],
        serde_json::json!(["low", "very-high", "high_priority"])
    );
    let json =
        onrush_orm::schema::json_property(by("fallback"), onrush_orm::schema::JsonDialect::OpenApi);
    assert_eq!(
        json.schema["enum"],
        serde_json::json!(["low", "very-high", "high_priority", null])
    );
}

pub async fn case_run_with_runs_the_typed_input(repo: &Repo) {
    let t = task(repo, "write").await;
    let input = Triage {
        level: Level::VeryHigh,
        fallback: Some(Level::Low),
        cost: Some(1234),
        memo: Some("hello".into()),
        flag: true,
        ratio: 2.5,
        due: Some(1_783_166_400),
    };
    let done = repo
        .run_with(InTask::ACTION_TRIAGE, t.id, &input)
        .await
        .unwrap();
    // The decimal goes in as minor units and comes out as minor units.
    assert_eq!(
        done.note,
        "VeryHigh|Some(Low)|Some(1234)|Some(\"hello\")|true|2.5|Some(1783166400)"
    );
    // Negative amounts and small ones keep their sign and scale.
    for cost in [-5, 0, 7, -1234, i64::MAX] {
        let mut i = triage(Level::Low);
        i.cost = Some(cost);
        let done = repo
            .run_with(InTask::ACTION_TRIAGE, t.id, &i)
            .await
            .unwrap();
        assert!(
            done.note.contains(&format!("Some({cost})")),
            "{cost}: {}",
            done.note
        );
    }
}

pub async fn case_run_with_still_validates_the_rules(repo: &Repo) {
    let t = task(repo, "write").await;
    let mut input = triage(Level::Low);
    input.memo = Some("this note is far too long".into());
    let err = repo
        .run_with(InTask::ACTION_TRIAGE, t.id, &input)
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["memo: <too_long>"]);
    // A bad value changed nothing.
    assert_eq!(repo.fetch::<InTask>(t.id).await.unwrap().unwrap().note, "");
}

pub async fn case_run_with_the_actor_and_many_and_collection_forms(repo: &Repo) {
    let (a, b) = (task(repo, "a").await, task(repo, "b").await);
    let done = repo
        .run_many_with(
            InTask::ACTION_TRIAGE,
            &[a.id, b.id],
            &triage(Level::HighPriority),
        )
        .await
        .unwrap();
    assert_eq!(done.len(), 2);
    assert!(done.iter().all(|t| t.note.starts_with("HighPriority|")));
    // One bad value fails the whole call, once.
    let mut bad = triage(Level::Low);
    bad.memo = Some("x".repeat(11));
    let err = repo
        .run_many_with(InTask::ACTION_TRIAGE, &[a.id, b.id], &bad)
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["memo: <too_long>"]);
    // A collection action.
    let made = repo
        .run_collection_with(InTask::ACTION_TRIAGED, &triage(Level::VeryHigh))
        .await
        .unwrap();
    assert_eq!(made.title, "VeryHigh");
    // The actor path is the same engine; this resource has no owner column, so it is refused
    // as any actor call is.
    let err = repo
        .as_actor(onrush_orm::Actor::user(1_i64))
        .run_with(InTask::ACTION_TRIAGE, a.id, &triage(Level::Low))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err:?}");
    // System runs trusted through the actor repo too.
    let done = repo
        .as_actor(onrush_orm::Actor::System)
        .run_with(InTask::ACTION_TRIAGE, a.id, &triage(Level::Low))
        .await
        .unwrap();
    assert!(done.note.starts_with("Low|"));
}

pub async fn case_run_with_prepares_and_keeps_the_secret(repo: &Repo) {
    let t = task(repo, "write").await;
    let ok = NewPassword {
        password: Secret::new("correct horse".into()),
        password_confirmation: Secret::new("correct horse".into()),
    };
    let done = repo
        .run_with(InTask::ACTION_SET_PASSWORD, t.id, &ok)
        .await
        .unwrap();
    // The `prepare` step saw the secret and the changeset stored its result.
    assert_eq!(done.pw_hash.as_deref(), Some("hash:correct horse"));
    // The struct hook still judges the value, and the error holds no secret.
    let bad = NewPassword {
        password: Secret::new("correct horse".into()),
        password_confirmation: Secret::new("battery staple".into()),
    };
    let err = repo
        .run_with(InTask::ACTION_SET_PASSWORD, t.id, &bad)
        .await
        .unwrap_err();
    let shown = format!("{err:?}{}", keyed(&err).join(","));
    assert!(
        !shown.contains("correct horse") && !shown.contains("battery staple"),
        "{shown}"
    );
    assert!(!keyed(&err).is_empty());
}

/// A small xorshift generator: the round trip below needs varied values, not a dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn int(&mut self) -> i64 {
        const EDGES: [i64; 6] = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX];
        match self.next() % 4 {
            0 => EDGES[(self.next() % 6) as usize],
            1 => (self.next() % 2000) as i64 - 1000,
            _ => self.next() as i64,
        }
    }
    fn float(&mut self) -> f64 {
        const EDGES: [f64; 9] = [
            0.0,
            -0.0,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
            f64::EPSILON,
            0.1,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        match self.next() % 3 {
            0 => EDGES[(self.next() % 9) as usize],
            // Any bit pattern but NaN: a subnormal, a huge exponent, a long mantissa.
            _ => {
                let f = f64::from_bits(self.next());
                if f.is_nan() { 1.5 } else { f }
            }
        }
    }
    fn text(&mut self) -> String {
        const PARTS: [&str; 10] = ["a", " ", "Zß", "é", "日本", "😀", "\t", "\"", "<b>", "1.5"];
        // Never blank: a blank text is missing on every path (see the case after this one).
        let mut s = String::from("x");
        for _ in 0..(self.next() % 6) {
            let part = PARTS[(self.next() % 10) as usize];
            if self.next().is_multiple_of(2) {
                s.push_str(part);
            } else {
                s.insert_str(0, part);
            }
        }
        s
    }
    fn uuid(&mut self) -> Uuid {
        Uuid::from_u64_pair(self.next(), self.next())
    }
    fn level(&mut self) -> Level {
        match self.next() % 3 {
            0 => Level::Low,
            1 => Level::VeryHigh,
            _ => Level::HighPriority,
        }
    }
    /// Any decimal: every scale (0 to 28), both signs, the 96-bit edges and a negative zero.
    fn exact(&mut self) -> Decimal {
        let scale = (self.next() % 29) as u32;
        let negative = self.next().is_multiple_of(2);
        match self.next() % 4 {
            0 => Decimal::from_parts(0, 0, 0, negative, scale),
            1 => Decimal::from_parts(u32::MAX, u32::MAX, u32::MAX, negative, scale),
            2 => Decimal::from_parts((self.next() % 10_000) as u32, 0, 0, negative, scale),
            _ => Decimal::from_parts(
                self.next() as u32,
                self.next() as u32,
                self.next() as u32,
                negative,
                scale,
            ),
        }
    }
    fn some<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> Option<T> {
        (!self.next().is_multiple_of(3)).then(|| f(self))
    }
}

/// Every value that a Rust caller can build reaches the action unchanged: `run_with` turns the
/// struct into text, and the cast reads the same value back.
pub async fn case_run_with_round_trips_every_type(repo: &Repo) {
    let t = task(repo, "echo").await;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..64 {
        let input = Echo {
            text: rng.text(),
            maybe_text: rng.some(Rng::text),
            int: rng.int(),
            float: rng.float(),
            maybe_float: rng.some(Rng::float),
            flag: rng.next().is_multiple_of(2),
            maybe_flag: rng.some(|r| r.next().is_multiple_of(2)),
            key: rng.uuid(),
            maybe_key: rng.some(Rng::uuid),
            token: Secret::new(rng.text()),
            at: rng.int(),
            amount: rng.int(),
            maybe_amount: rng.some(Rng::int),
            level: rng.level(),
            maybe_level: rng.some(Rng::level),
            exact: rng.exact(),
            maybe_exact: rng.some(Rng::exact),
        };
        let want = input.render();
        let done = repo
            .run_with(InTask::ACTION_ECHO, t.id, &input)
            .await
            .unwrap_or_else(|e| panic!("round {round}: {want}: {e:?}"));
        assert_eq!(done.note, want, "round {round}");
    }
    // NaN has no value to compare, but it reaches the action as NaN.
    let mut input = Echo {
        text: "x".into(),
        maybe_text: None,
        int: 0,
        float: f64::NAN,
        maybe_float: Some(f64::NAN),
        flag: false,
        maybe_flag: None,
        key: Uuid::nil(),
        maybe_key: None,
        token: Secret::new("t".into()),
        at: 0,
        amount: i64::MIN,
        maybe_amount: Some(i64::MAX),
        level: Level::Low,
        maybe_level: None,
        exact: Decimal::from_parts(0, 0, 0, true, 2),
        maybe_exact: Some("1.50".parse().unwrap()),
    };
    let done = repo
        .run_with(InTask::ACTION_ECHO, t.id, &input)
        .await
        .unwrap();
    assert_eq!(done.note, input.render());
    // A blank text is missing, as on the wire: `None` for an `Option`, a 422 otherwise.
    input.float = 0.0;
    input.maybe_text = Some("  ".into());
    let done = repo
        .run_with(InTask::ACTION_ECHO, t.id, &input)
        .await
        .unwrap();
    assert!(done.note.starts_with("\"x\"|None|"), "{}", done.note);
    input.text = String::new();
    let err = repo
        .run_with(InTask::ACTION_ECHO, t.id, &input)
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["text: <missing_argument>"]);
}

pub async fn case_input_params_zero_their_secrets(_repo: &Repo) {
    let input = NewPassword {
        password: Secret::new("correct horse".into()),
        password_confirmation: Secret::new("correct horse".into()),
    };
    let mut params = onrush_orm::input::InputParams::new(&input);
    assert_eq!(
        params.as_map().get("password").map(String::as_str),
        Some("correct horse")
    );
    // The derive names both secrets (an unnamed secret would stay).
    assert_eq!(
        <NewPassword as ActionInput>::SCHEMA.secret_names,
        &["password", "password_confirmation"]
    );
    // `Drop` runs this scrub: every secret value is zeroed in place.
    params.scrub();
    for name in ["password", "password_confirmation"] {
        assert_eq!(
            params.as_map().get(name).map(String::as_str),
            Some(""),
            "{name}"
        );
    }
    drop(params);
    // A field that is not a secret keeps its text until the map goes.
    let triage = onrush_orm::input::InputParams::new(&triage(Level::Low));
    assert_eq!(
        triage.as_map().get("level").map(String::as_str),
        Some("low")
    );
}

/// Every case, on one database (the PostgreSQL lane).
pub async fn exercise(repo: &Repo) {
    case_casts_and_reads_every_field(repo).await;
    case_optional_fields_are_none_when_absent_or_blank(repo).await;
    case_absent_or_blank_required_is_missing(repo).await;
    case_every_error_comes_at_once_with_field_keys(repo).await;
    case_a_failed_call_changes_nothing(repo).await;
    case_column_and_input_errors_are_one_422(repo).await;
    case_the_context_gives_the_same_value(repo).await;
    case_a_wrong_context_read_is_a_500_naming_both_types(repo).await;
    case_run_many_casts_once_and_runs_each_id(repo).await;
    case_a_collection_action_takes_an_input(repo).await;
    case_prepare_reads_the_input_and_the_secret(repo).await;
    case_the_struct_hook_runs_after_the_field_rules(repo).await;
    case_input_rules_match_column_rules(repo).await;
    case_the_schema_lists_the_input_fields(repo).await;
    case_an_enum_field_takes_its_wire_name(repo).await;
    case_an_unknown_enum_name_is_the_one_of_error(repo).await;
    case_a_hook_cannot_write_a_name_the_enum_lacks(repo).await;
    case_an_optional_enum_is_none_when_absent_or_blank(repo).await;
    case_the_schema_lists_the_enum_values(repo).await;
    case_run_with_runs_the_typed_input(repo).await;
    case_run_with_still_validates_the_rules(repo).await;
    case_run_with_the_actor_and_many_and_collection_forms(repo).await;
    case_run_with_prepares_and_keeps_the_secret(repo).await;
    case_run_with_round_trips_every_type(repo).await;
    case_input_params_zero_their_secrets(repo).await;
}
