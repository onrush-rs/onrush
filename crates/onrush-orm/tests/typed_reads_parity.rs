//! The typed reads of `Changeset<R>` (`get`, `change`, `has_change`) give what the string reads
//! of `RawChangeset` (`int`, `text`, `float`, `bool`, `decimal`, `value`, `change`) gave, on every
//! write path a hook sees: create, update with the stored row, blank, absent, an explicit null on
//! an `Option` column, and input that the field cast refuses. A value that the cast refuses reads
//! as `None` in both, and the write still fails with the error of the cast, so a hook that reads
//! it as absent cannot make the write pass.

use std::collections::BTreeMap;
use std::sync::Mutex;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionInput, Changeset, Decimal, Error, FieldRef, InputEnum, RawChangeset, ReadValue, Repo,
    Resource, Value, toasty,
};

/// What the hook saw on each write: the typed reads, and every disagreement with the old reads.
#[derive(Default, Debug)]
struct Seen {
    mismatches: Vec<String>,
    views: Option<i64>,
    maybe: Option<i64>,
    ratio: Option<f64>,
    flag: Option<bool>,
    opt_flag: Option<bool>,
    price: Option<Decimal>,
    at: Option<i64>,
    ext: Option<Uuid>,
    note: Option<String>,
    name: Option<String>,
    sent_note: bool,
    note_change: Option<String>,
}

static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

/// The old read of a `Value` as each type (`RawChangeset::int`, `text`, ...).
fn old<T: OldRead>(v: Option<&Value>) -> Option<T> {
    v.and_then(T::old)
}
trait OldRead: Sized {
    fn old(v: &Value) -> Option<Self>;
}
impl OldRead for i64 {
    fn old(v: &Value) -> Option<Self> {
        if let Value::Int(n) = v {
            Some(*n)
        } else {
            None
        }
    }
}
impl OldRead for f64 {
    fn old(v: &Value) -> Option<Self> {
        if let Value::Float(x) = v {
            Some(*x)
        } else {
            None
        }
    }
}
impl OldRead for bool {
    fn old(v: &Value) -> Option<Self> {
        if let Value::Bool(b) = v {
            Some(*b)
        } else {
            None
        }
    }
}
impl OldRead for String {
    fn old(v: &Value) -> Option<Self> {
        if let Value::Text(s) = v {
            Some(s.clone())
        } else {
            None
        }
    }
}
impl OldRead for Decimal {
    fn old(v: &Value) -> Option<Self> {
        if let Value::Decimal(d) = v {
            Some(*d)
        } else {
            None
        }
    }
}
impl OldRead for Uuid {
    fn old(v: &Value) -> Option<Self> {
        if let Value::Uuid(u) = v {
            Some(*u)
        } else {
            None
        }
    }
}

/// Compare the typed reads of one field with the old string reads.
fn check<R, T, W>(
    cs: &Changeset<R>,
    field: FieldRef<R, T, W>,
    out: &mut Vec<String>,
) -> Option<T::Inner>
where
    T: ReadValue,
    T::Inner: OldRead + PartialEq + std::fmt::Debug,
{
    let raw: &RawChangeset = cs.as_raw();
    let name = field.name();
    let (new_get, old_get) = (cs.get(field), old::<T::Inner>(raw.value(name)));
    if new_get != old_get {
        out.push(format!(
            "get({name}): typed {new_get:?}, old {old_get:?} ({:?})",
            raw.value(name)
        ));
    }
    let (new_change, old_change) = (cs.change(field), old::<T::Inner>(raw.change(name)));
    if new_change != old_change {
        out.push(format!(
            "change({name}): typed {new_change:?}, old {old_change:?}"
        ));
    }
    if cs.has_change(field) != raw.change(name).is_some() {
        out.push(format!("has_change({name})"));
    }
    new_get
}

fn probe_rules(cs: Changeset<Probe>) -> Changeset<Probe> {
    let mut seen = Seen::default();
    let m = &mut seen.mismatches;
    seen.views = check(&cs, Probe::VIEWS, m);
    seen.maybe = check(&cs, Probe::MAYBE, m);
    seen.ratio = check(&cs, Probe::RATIO, m);
    seen.flag = check(&cs, Probe::FLAG, m);
    seen.opt_flag = check(&cs, Probe::OPT_FLAG, m);
    seen.price = check(&cs, Probe::PRICE, m);
    seen.at = check(&cs, Probe::AT, m);
    seen.ext = check(&cs, Probe::EXT, m);
    seen.note = check(&cs, Probe::NOTE, m);
    seen.name = check(&cs, Probe::NAME, m);
    seen.sent_note = cs.has_change(Probe::NOTE);
    seen.note_change = cs.change(Probe::NOTE);
    *SEEN.lock().unwrap() = Some(seen);
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = probe_rules)]
struct Probe {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    note: Option<String>,
    views: i64,
    maybe: Option<i64>,
    ratio: f64,
    flag: bool,
    opt_flag: Option<bool>,
    price: Decimal,
    #[rush(datetime)]
    at: i64,
    ext: Option<Uuid>,
}

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Probe>()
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

fn take_seen() -> Seen {
    let seen = SEEN.lock().unwrap().take().expect("the hook ran");
    assert!(seen.mismatches.is_empty(), "{:#?}", seen.mismatches);
    seen
}

const EXT: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

fn full() -> BTreeMap<String, String> {
    params(&[
        ("name", "n"),
        ("note", "hello"),
        ("views", " 12 "),
        ("maybe", "3"),
        ("ratio", "0.5"),
        ("flag", "on"),
        ("opt_flag", "no"),
        ("price", "1.50"),
        ("at", "2024-01-02"),
        ("ext", EXT),
    ])
}

#[tokio::test]
async fn create_reads_match_the_old_reads() {
    let _g = LOCK.lock().await;
    let repo = repo().await;
    repo.create::<Probe>(&full()).await.unwrap();
    let seen = take_seen();
    assert_eq!(seen.views, Some(12));
    assert_eq!(seen.flag, Some(true));
    assert_eq!(seen.opt_flag, Some(false));
    // The scale of the input is kept.
    assert_eq!(seen.price.map(|d| d.to_string()), Some("1.50".into()));
    assert_eq!(seen.at, Some(1_704_153_600));
    assert_eq!(seen.ext, Some(EXT.parse().unwrap()));
    assert!(seen.sent_note);
}

#[tokio::test]
async fn blank_and_absent_read_as_none_on_create() {
    let _g = LOCK.lock().await;
    let repo = repo().await;
    let p = params(&[
        ("name", "n"),
        ("note", ""),
        ("maybe", " "),
        ("opt_flag", ""),
        ("ext", ""),
        ("views", "1"),
        ("ratio", "1"),
        ("flag", "false"),
        ("price", "2"),
        ("at", "0"),
    ]);
    repo.create::<Probe>(&p).await.unwrap();
    let seen = take_seen();
    // A blank number, bool or uuid is "no value". A blank text stays text (`""`), as before.
    assert_eq!(
        (seen.note.as_deref(), seen.maybe, seen.opt_flag, seen.ext),
        (Some(""), None, None, None)
    );
    assert!(seen.sent_note);
    assert_eq!(seen.note_change.as_deref(), Some(""));

    repo.create::<Probe>(&params(&[("name", "n"), ("price", "2")]))
        .await
        .unwrap();
    let seen = take_seen();
    assert_eq!((seen.views, seen.note, seen.sent_note), (None, None, false));
}

#[tokio::test]
async fn update_reads_the_stored_row_for_unsent_fields() {
    let _g = LOCK.lock().await;
    let repo = repo().await;
    let row = repo.create::<Probe>(&full()).await.unwrap();
    take_seen();

    // Only `name` sent: every other read is the stored value, `change` is `None`.
    repo.update::<Probe>(row.id, &params(&[("name", "m")]))
        .await
        .unwrap();
    let seen = take_seen();
    assert_eq!(seen.views, Some(12));
    assert_eq!(seen.maybe, Some(3));
    assert_eq!(seen.ratio, Some(0.5));
    assert_eq!(seen.flag, Some(true));
    assert_eq!(seen.opt_flag, Some(false));
    assert_eq!(seen.price.map(|d| d.to_string()), Some("1.50".into()));
    assert_eq!(seen.at, Some(1_704_153_600));
    assert_eq!(seen.ext, Some(EXT.parse().unwrap()));
    assert_eq!(seen.note.as_deref(), Some("hello"));
    assert!(!seen.sent_note);

    // An explicit blank on an `Option` number clears it: `None`, and sent. A blank text is `""`.
    repo.update::<Probe>(row.id, &params(&[("note", ""), ("maybe", "")]))
        .await
        .unwrap();
    let seen = take_seen();
    assert_eq!(
        (seen.note.as_deref(), seen.maybe, seen.sent_note),
        (Some(""), None, true)
    );

    // A blank on a non-`Option` column keeps the stored value.
    repo.update::<Probe>(row.id, &params(&[("views", ""), ("price", "")]))
        .await
        .unwrap();
    let seen = take_seen();
    assert_eq!(seen.views, Some(12));
    assert_eq!(seen.price.map(|d| d.to_string()), Some("1.50".into()));
}

#[tokio::test]
async fn input_the_cast_refuses_reads_as_none_and_the_write_still_fails() {
    let _g = LOCK.lock().await;
    let repo = repo().await;
    let row = repo.create::<Probe>(&full()).await.unwrap();
    take_seen();
    let bad = params(&[
        ("views", "abc"),
        ("ratio", "x"),
        ("flag", "maybe"),
        ("price", "1_000"),
        ("at", "garbage"),
        ("ext", "nope"),
    ]);
    for result in [
        repo.update::<Probe>(row.id, &bad).await.map(|_| ()),
        repo.create::<Probe>(&{
            let mut p = full();
            p.extend(bad.clone());
            p
        })
        .await
        .map(|_| ()),
    ] {
        let seen = SEEN.lock().unwrap().take();
        // The hook runs after the field rules; if it runs, it reads each refused value as
        // `None`, exactly as the old reads did.
        if let Some(seen) = seen {
            assert!(seen.mismatches.is_empty(), "{:#?}", seen.mismatches);
            assert_eq!(
                (
                    seen.views, seen.ratio, seen.flag, seen.price, seen.at, seen.ext
                ),
                (None, None, None, None, None, None)
            );
        }
        let Err(Error::Validation(errors)) = result else {
            panic!("a refused cast must fail the write: {result:?}");
        };
        for field in ["views", "ratio", "flag", "price", "at", "ext"] {
            assert!(errors.get(field).is_some(), "{field}: {errors:?}");
        }
    }
}

/// A closed choice of an action input.
#[derive(InputEnum, Debug, PartialEq, Clone, Copy)]
enum Mode {
    Now,
    #[rush(rename = "much-later")]
    Later,
}

/// An action input with an enum field.
#[derive(ActionInput)]
#[allow(dead_code)]
struct Plan {
    mode: Mode,
    other: Option<Mode>,
}

#[test]
fn an_input_enum_reads_as_the_old_text_read_plus_from_wire() {
    for (wire, want) in [
        ("now", Some(Mode::Now)),
        (" much-later ", Some(Mode::Later)),
        ("later", None),
        ("", None),
    ] {
        let cs = Changeset::<Plan>::from_raw(RawChangeset::new().put("mode", wire));
        let old = cs
            .as_raw()
            .text("mode")
            .and_then(|t| Mode::from_wire(t.trim()));
        assert_eq!(cs.get(Plan::MODE), old, "{wire:?}");
        assert_eq!(cs.get(Plan::MODE), want, "{wire:?}");
    }
    let cs = Changeset::<Plan>::from_raw(RawChangeset::new().put("other", Value::Null));
    assert_eq!(cs.get(Plan::OTHER), None);
    assert!(cs.has_change(Plan::OTHER));
}

/// A resource whose action reads an argument through a handle in a variable, which the macro
/// cannot see: the model check runs when the action runs.
#[derive(Clone, toasty::Model, Resource)]
struct Tally {
    #[key]
    #[auto]
    id: Uuid,
    count: i64,
}

#[onrush_orm::actions]
impl Tally {
    #[action(args(Tally::COUNT))]
    async fn peek(
        &self,
        ctx: &onrush_orm::ActionContext<'_, '_>,
    ) -> onrush_orm::Result<Changeset<Self>> {
        let handle = Probe::VIEWS;
        let _ = ctx.arg(handle)?;
        Ok(Changeset::new())
    }
}

#[tokio::test]
async fn a_handle_of_another_model_in_a_variable_is_a_500_that_names_both() {
    let repo = Repo::builder()
        .register::<Tally>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let row: Tally = repo
        .create::<Tally>(&params(&[("count", "1")]))
        .await
        .unwrap();
    let err = repo
        .run_with_args(Tally::ACTION_PEEK, row.id, &params(&[("count", "2")]))
        .await
        .unwrap_err();
    let shown = format!("{err:?}");
    assert_eq!(err.status_code(), 500, "{shown}");
    assert!(
        shown.contains("views") && shown.contains("Tally") && shown.contains("Probe"),
        "{shown}"
    );
}
