//! Cross-feature checks for the 0.19 resource slices meeting in one model:
//! `#[onrush::resource]` (A11), `///` descriptions (A9), the declarative text rules
//! (`email`/`url`/`one_of`/`readonly`) and the resource-level `#[rush(validate = ..)]`
//! hook (A8). Each piece has its own tests; these pin that they compose: a documented
//! field keeps both its description and its format/enum/readOnly keyword, and the
//! forwarder passes the struct-level hook through to the write path.

use std::collections::BTreeMap;

use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::prelude::*;

/// A newsletter signup.
#[onrush_orm::resource]
#[rush(validate = signup_rules)]
struct Signup {
    /// Where the newsletter goes.
    #[rush(required, email)]
    email: String,
    /// The subscriber's site
    #[rush(url)]
    website: String,
    /// How often to send it.
    #[rush(required, one_of = ["daily", "weekly"])]
    cadence: String,
    /// Set by the server when the signup is confirmed.
    #[rush(readonly)]
    confirmed: bool,
}

/// A daily cadence needs a website (a cross-field rule only the hook can express).
fn signup_rules(cs: Changeset<Signup>) -> Changeset<Signup> {
    let daily = cs.get(Signup::CADENCE).as_deref() == Some("daily");
    let has_site = cs
        .get(Signup::WEBSITE)
        .is_some_and(|s| !s.trim().is_empty());
    if daily && !has_site {
        cs.add_error(Signup::WEBSITE, "is required for a daily cadence")
    } else {
        cs
    }
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn documented_rule_fields_keep_both_description_and_keyword() {
    let doc = JsonApi::new()
        .resource::<Signup>("/api/signups")
        .document(OpenApiInfo::default());
    let schemas = &doc["components"]["schemas"];
    for name in ["SignupCreate", "SignupUpdate"] {
        let props = &schemas[name]["properties"];
        assert_eq!(
            schemas[name]["description"], "A newsletter signup.",
            "{name}"
        );
        assert_eq!(props["email"]["format"], "email", "{name}");
        assert_eq!(
            props["email"]["description"], "Where the newsletter goes.",
            "{name}"
        );
        assert_eq!(props["website"]["format"], "uri", "{name}");
        assert_eq!(
            props["website"]["description"], "The subscriber's site",
            "{name}"
        );
        assert_eq!(
            props["cadence"]["enum"],
            serde_json::json!(["daily", "weekly"]),
            "{name}"
        );
        assert_eq!(
            props["cadence"]["description"], "How often to send it.",
            "{name}"
        );
        // Readonly is not writable: absent from the input schemas.
        assert!(props.get("confirmed").is_none(), "{name}: {props}");
    }
    let out = &schemas["SignupOutput"]["properties"]["confirmed"];
    assert_eq!(out["readOnly"], true, "{out}");
    assert_eq!(
        out["description"], "Set by the server when the signup is confirmed.",
        "{out}"
    );

    // The derive's schema carries both too.
    let schema = Signup::resource_schema();
    let email = schema.fields.iter().find(|f| f.name == "email").unwrap();
    assert_eq!(email.description, Some("Where the newsletter goes."));
    assert!(email.constraints.contains(&Constraint::Email));
}

#[tokio::test]
async fn the_forwarder_passes_the_validate_hook_to_the_write_path() {
    let repo = Repo::builder()
        .register::<Signup>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // The hook's cross-field rule.
    let err = repo
        .create::<Signup>(&params(&[("email", "a@example.com"), ("cadence", "daily")]))
        .await
        .unwrap_err();
    let onrush_orm::Error::Validation(errors) = err else {
        panic!("expected a validation error, got {err:?}")
    };
    assert!(errors.get("website").is_some(), "{errors:?}");

    // The declarative rules still run alongside it.
    let err = repo
        .create::<Signup>(&params(&[("email", "nope"), ("cadence", "hourly")]))
        .await
        .unwrap_err();
    let onrush_orm::Error::Validation(errors) = err else {
        panic!("expected a validation error, got {err:?}")
    };
    assert!(errors.get("email").is_some(), "{errors:?}");
    assert!(errors.get("cadence").is_some(), "{errors:?}");

    // A valid weekly signup passes; a client cannot set the readonly column.
    let ok: Signup = repo
        .create(&params(&[
            ("email", "a@example.com"),
            ("cadence", "weekly"),
            ("confirmed", "true"),
        ]))
        .await
        .unwrap();
    assert!(!ok.confirmed);
    let _: Uuid = ok.id;
}
