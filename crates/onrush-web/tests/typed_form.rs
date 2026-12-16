use onrush_web::{FromParams, Params};
use std::collections::BTreeMap;

#[derive(Debug, FromParams)]
#[form(validate=validate)]
struct Invoice {
    #[form(rows)]
    items: BTreeMap<usize, Line>,
    #[form(repeated)]
    payments: Vec<Option<i64>>,
    #[form(prefix = "hours_")]
    hours: BTreeMap<i64, u32>,
    #[form(default)]
    revision: i64,
    paid: bool,
}
fn validate(invoice: &Invoice) -> onrush_core::Result<()> {
    if invoice.items.is_empty() {
        return Err(onrush_core::Error::invalid("Missing items."));
    }
    Ok(())
}
#[derive(Debug, FromParams)]
struct Line {
    #[form(present)]
    price: Option<i64>,
}
fn params() -> Params {
    Params::from_pairs([
        ("items[70001][price]", ""),
        ("items[2][price]", "45"),
        ("payments", "1"),
        ("payments", ""),
        ("hours_42", "8"),
    ])
}
#[test]
fn typed_inputs_keep_indices_and_order() {
    let invoice = params().parse_form::<Invoice>().unwrap();
    assert_eq!(invoice.items[&2].price, Some(45));
    assert_eq!(invoice.items[&70001].price, None);
    assert_eq!(invoice.payments, [Some(1), None]);
    assert_eq!(invoice.hours[&42], 8);
    assert_eq!(invoice.revision, 0);
    assert!(!invoice.paid);
}
#[test]
fn ambiguous_controls_and_partial_rows_are_errors() {
    for key in [
        "paid[0]",
        "hours_042",
        "hours_42[1]",
        "payments[4]",
        "items[3][other]",
        "revision",
    ] {
        let mut p = params();
        p.0.insert(key.into(), "x".into());
        assert!(p.parse_form::<Invoice>().is_err(), "{key}");
    }
    let mut p = params();
    p.0.insert("items[2][price]".into(), "bad".into());
    let e = p.parse_form::<Invoice>().unwrap_err();
    assert!(e.to_string().contains("items[2]"), "{e}");
    assert!(Params(BTreeMap::new()).parse_form::<Invoice>().is_err());
}

#[test]
fn nested_locale_and_all_field_errors() {
    use onrush_core::{Decimal, Error, Result, time::BusinessDate};
    #[derive(Debug, FromParams)]
    #[form(locale = "pl-PL")]
    struct Form {
        #[form(trim, required)]
        name: String,
        date: BusinessDate,
        #[form(rows)]
        lines: BTreeMap<usize, Item>,
    }
    #[derive(Debug, FromParams)]
    struct Item {
        #[form(validate=positive)]
        cost: Decimal,
    }
    fn positive(value: &Decimal) -> Result<()> {
        if *value <= Decimal::ZERO {
            Err(Error::invalid("Must be positive."))
        } else {
            Ok(())
        }
    }
    let mut p = Params(
        [
            ("name", " "),
            ("date", "29.02.2025"),
            ("lines[3][cost]", "-1,2"),
            ("lines[7][cost]", "1,0.2"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect(),
    );
    let Error::Validation(errors) = p.parse_form::<Form>().unwrap_err() else {
        panic!()
    };
    for k in ["name", "date", "lines[3][cost]", "lines[7][cost]"] {
        assert!(errors.get(k).is_some(), "{errors:?}");
    }
    for (k, v) in [
        ("name", " Ada "),
        ("date", "29.02.2024"),
        ("lines[3][cost]", "1 200,50"),
        ("lines[7][cost]", "1.02"),
    ] {
        p.0.insert(k.into(), v.into());
    }
    let form = p.parse_form::<Form>().unwrap();
    assert_eq!(form.name, "Ada");
    assert_eq!(form.date.key(), 20240229);
    assert_eq!(form.lines[&3].cost.to_string(), "1200.50");
    assert_eq!(form.lines[&7].cost.to_string(), "1.02");
    assert!(p.parse_form_in::<Form>("en-US").is_ok());
}

#[test]
fn enum_controls_share_action_names_and_report_field_errors() {
    use onrush_orm::{InputEnum, audit::AuditMetadata};
    use onrush_web::FormValue;

    #[derive(Debug, Default, PartialEq, FormValue, InputEnum)]
    enum Stage {
        #[default]
        InReview,
        #[rush(rename = "send")]
        ReadyToSend,
    }

    #[derive(Debug, FromParams)]
    #[form(locale = "pl-PL")]
    struct Review {
        #[form(default)]
        stage: Stage,
        #[form(repeated)]
        prior: Vec<Option<Stage>>,
        #[form(default, trim, validate = AuditMetadata::validate_reason)]
        reason: String,
    }

    for name in Stage::VARIANTS {
        assert_eq!(Stage::parse_value(name).ok(), Stage::from_wire(name));
    }
    let mut fields = Params(onrush_web::extract::parse_query("prior=send&prior="));
    let parsed = fields.parse_form::<Review>().unwrap();
    assert_eq!(parsed.stage, Stage::InReview);
    assert_eq!(parsed.prior, [Some(Stage::ReadyToSend), None]);
    assert!(parsed.reason.is_empty());
    fields.0.insert(
        "reason".into(),
        "x".repeat(AuditMetadata::MAX_REASON_BYTES + 1),
    );
    for wrong in ["", "SEND", "send ", "ready_to_send"] {
        fields.0.insert("stage".into(), wrong.into());
        let onrush_core::Error::Validation(errors) = fields.parse_form::<Review>().unwrap_err()
        else {
            panic!("expected field errors")
        };
        assert!(errors.get("stage").is_some());
        assert!(errors.get("reason").is_some());
    }
}

#[test]
fn next_row_index_handles_gaps_and_rejects_invalid_keys() {
    let empty = Params(BTreeMap::new());
    assert_eq!(empty.next_row_index("items").unwrap(), 0);
    assert_eq!(params().next_row_index("items").unwrap(), 70002);
    for index in ["01".to_string(), usize::MAX.to_string()] {
        let fields = Params([(format!("items[{index}][price]"), "2".into())].into());
        assert!(fields.next_row_index("items").is_err());
    }
}

#[test]
fn months_and_repeated_pairs_match_browser_input() {
    use onrush_core::time::BusinessMonth;
    #[derive(FromParams)]
    #[form(locale = "pl-PL")]
    struct Period {
        month: BusinessMonth,
        until: Option<BusinessMonth>,
        #[form(repeated)]
        scores: Vec<i64>,
    }
    let input = Params::from_pairs([
        ("scores[]", "12"),
        ("month", " 2024-02 "),
        ("scores[]", "4"),
        ("until", ""),
    ]);
    let period = input.parse_form::<Period>().unwrap();
    assert_eq!(period.month.last_day().to_string(), "2024-02-29");
    assert_eq!(period.until, None);
    assert_eq!(period.scores, [12, 4]);
    assert!(input.single("scores").is_err());
    for bad in ["2024-13", "02.2024", "2024-2", "2024-02-01", ""] {
        let input = Params::from_pairs([("month", bad)]);
        let Err(onrush_core::Error::Validation(errors)) = input.parse_form::<Period>() else {
            panic!("expected invalid month for {bad:?}");
        };
        assert!(errors.get("month").is_some());
    }
    assert!(
        Params::from_pairs([("month", "2024-01"), ("month", "2024-02")])
            .parse_form::<Period>()
            .is_err()
    );
}
