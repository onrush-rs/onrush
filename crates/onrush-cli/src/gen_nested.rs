//! `rush gen resource … --nested`: a child resource served under its parent
//! (`/posts/{post_id}/comments`), through `routes!`'s nested `resources` block.
//!
//! Compared with the flat generator the model, controller, templates and tests all change
//! shape: the foreign key is `#[rush(readonly)]` (stamped server-side from the verified
//! parent, never a form field), every action opens with `conn.parent()`, member actions read
//! their record with `conn.child_record(..)` (so another parent's record is a 404), and the
//! tests include a cross-parent and a hidden-parent case. Private to `generators` (it is a
//! child module, so it shares the flat generator's helpers).

use super::*;

/// The parent a `--nested` resource hangs under: its one non-owner `references` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedParent {
    /// The foreign-key column (`post_id`).
    pub fk: String,
    /// The relation / parent module name (`post`).
    pub rel: String,
    /// The parent's struct (`Post`).
    pub target: String,
    /// The parent's route base without the slash (`posts`).
    pub table: String,
    /// The parent's controller (`PostsController`).
    pub controller: String,
    /// Whether `routes!` derives `{post_id}` from `/posts` on its own; when not (`/people`),
    /// the generated nesting names it with `as person_id`.
    pub param_derivable: bool,
    /// Whether the parent is mounted `derived` in `routes!` (set by the caller after it reads
    /// the app's `src/lib.rs`; [`prepare_nested`] leaves it `false`). A derived parent names the
    /// placeholder after its type (`Post` -> `post_id`), whatever its path.
    pub parent_derived: bool,
}

/// The same singulariser as `onrush-macros`' `routes!` (`singularize` in `routes.rs`). Kept in
/// step by `param_derivation_agrees_with_the_macro_on_the_regular_plurals`, which pins the
/// same table the macro's own unit test pins.
fn macro_singularize(word: &str) -> Option<String> {
    if let Some(stem) = word.strip_suffix("ies").filter(|s| !s.is_empty()) {
        return Some(format!("{stem}y"));
    }
    for suffix in ["sses", "shes", "ches", "xes", "zes", "uses"] {
        if word.ends_with(suffix) {
            return Some(word[..word.len() - 2].to_string());
        }
    }
    if let Some(stem) = word.strip_suffix('s')
        && !stem.is_empty()
        && !stem.ends_with('s')
    {
        return Some(stem.to_string());
    }
    None
}

/// Validate a `--nested` field list and mark the parent's foreign key `readonly`.
///
/// The parent is the one `references` field that is not the owner column (`{actor}`): the
/// child lives under it. Zero or several is refused with guidance, and so is anything that
/// would make the stamp meaningless (constraints on the FK, attachments, which have their own
/// flat upload route).
pub fn prepare_nested(fields: &mut [Field]) -> Result<NestedParent, String> {
    if fields.iter().any(|f| f.attachment) {
        return Err(
            "`--nested` does not support `:attachment` fields yet: their upload route is a flat \
             `/{table}/{id}/{field}` route. Generate the resource without `--nested`, or drop the \
             attachment"
                .to_string(),
        );
    }
    let parents: Vec<usize> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.reference.is_some() && !has_constraint(f, "actor"))
        .map(|(i, _)| i)
        .collect();
    let idx = match parents.as_slice() {
        [one] => *one,
        [] => {
            return Err(
                "`--nested` nests the resource under a parent, so it needs a `references` field \
                 naming it: `rush gen resource Comment body:text post:references --nested` serves \
                 `/posts/{post_id}/comments`. (An `{actor}` references field is the owner, not a \
                 parent.)"
                    .to_string(),
            );
        }
        many => {
            let names: Vec<&str> = many.iter().map(|&i| fields[i].name.as_str()).collect();
            return Err(format!(
                "`--nested` needs exactly one parent, but {} are `references` fields ({}). Nest \
                 under the one that owns the URL and declare the others as plain `uuid`/`int` \
                 fields, or mark the owner column `{{actor}}`",
                many.len(),
                names.join(", ")
            ));
        }
    };
    let f = &mut fields[idx];
    if !f.constraints.is_empty() {
        return Err(format!(
            "`--nested` makes the foreign key `{}` `readonly` (stamped from the parent in the URL, \
             never a form field), so it cannot also declare constraints; write plain `{}:references`",
            f.name,
            f.reference
                .as_ref()
                .map(|r| r.rel_name.as_str())
                .unwrap_or("parent")
        ));
    }
    f.constraints.push(FieldConstraint {
        key: "readonly",
        value: None,
        decimal: None,
        list: Vec::new(),
        literal: None,
    });
    let r = f.reference.clone().expect("filtered on reference");
    let table = pluralize(&r.rel_name);
    Ok(NestedParent {
        fk: f.name.clone(),
        controller: controller_name(&r.rel_name),
        param_derivable: macro_singularize(&table.replace('-', "_")).as_deref()
            == Some(r.rel_name.as_str()),
        parent_derived: false,
        table,
        rel: r.rel_name,
        target: r.target,
    })
}

/// Why a `--nested` resource cannot take derived pages (it gets the controller form instead);
/// empty when it can. Call after [`prepare_nested`], so the parent's FK is `readonly`.
pub fn nested_derived_blockers(fields: &[Field], id: IdKind) -> Vec<&'static str> {
    let mut why = Vec::new();
    if id != IdKind::Uuid {
        why.push(
            "--id i64 keeps the controller output: derived nested pages are tested \
             against uuid keys only",
        );
    }
    let refs: Vec<&Field> = fields.iter().filter(|f| f.reference.is_some()).collect();
    if refs.iter().any(|f| f.rust_type != "Uuid") {
        why.push(
            "the parent's key is not a uuid: `#[rush(parent)]` pages are generated for uuid keys only",
        );
    }
    if refs.len() > 1 {
        why.push(
            "a second `references` field (an `{actor}` owner) is a foreign key the derived form \
             leaves out; the controller wires it",
        );
    }
    why
}

/// For derived nested pages: the foreign key is `#[rush(parent)]` (which implies `readonly`)
/// instead of the controller form's plain `readonly`. Call after [`prepare_nested`].
pub fn use_parent_attribute(fields: &mut [Field], parent: &NestedParent) {
    if let Some(f) = fields.iter_mut().find(|f| f.name == parent.fk) {
        f.constraints.retain(|c| c.key != "readonly");
        f.constraints.push(FieldConstraint {
            key: "parent",
            value: None,
            decimal: None,
            list: Vec::new(),
            literal: None,
        });
    }
}

/// The nested controller (`resource_nested_controller.rs.in`).
pub fn nested_controller_source(name: &str, fields: &[Field], parent: &NestedParent) -> String {
    let struct_name = pascal_case(name);
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let show_ctx_lines = fields
        .iter()
        .filter(|f| field_is_shown(f))
        .map(|f| format!("                {n} => &record.{n},", n = f.name))
        .collect::<Vec<_>>()
        .join("\n");
    let source = render(
        include_str!("../templates/resource_nested_controller.rs.in"),
        &[
            ("HUMAN_PLURAL", &title_case(&table)),
            ("HUMAN_SINGULAR", &title_case(&singular)),
            ("TABLE", &table),
            ("SINGULAR", &singular),
            ("STRUCT_NAME", &struct_name),
            ("CONTROLLER", &controller_name(name)),
            ("PARENT_STRUCT", &parent.target),
            ("PARENT_MODULE", &parent.rel),
            ("PARENT_TABLE", &parent.table),
            ("PARENT_CONTROLLER", &parent.controller),
            ("PARENT_PARAM", &parent.fk),
            ("FK", &parent.fk),
            ("FK_CONST", &parent.fk.to_uppercase()),
            ("SHOW_CTX_LINES", &show_ctx_lines),
        ],
    );
    if fields.iter().any(|f| has_constraint(f, "actor")) {
        // The child is owner-scoped: writes go through the actor-scoped repo, which stamps the
        // owner. Reads already do (`child_query` / `child_record` scope by the child's rule).
        source.replace("conn.repo().", "conn.as_actor().await.")
    } else {
        source
    }
}

/// The three page templates of a nested resource: the index and show pages link through the
/// parent's id (`parent_id` in the context); the form is the flat one.
pub fn nested_templates(
    name: &str,
    fields: &[Field],
    parent: &NestedParent,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let link_field = fields
        .iter()
        .find(|f| f.rust_type == "String")
        .map(|f| f.name.clone())
        .unwrap_or_else(|| "id".to_string());
    let pt = &parent.table;
    let fk = &parent.fk;
    let index = format!(
        r#"{{% extends "onrush:layout" %}}
{{% block content %}}
<div style="display:flex; justify-content:space-between; align-items:center;">
  <h1>{plural}</h1>
  <a class="btn" href='{{{{ path("/{pt}/{{{fk}}}/{table}/new", parent_id) }}}}'>New {human}</a>
</div>
<ul>
{{% for record in records.items %}}  <li><a href='{{{{ path("/{pt}/{{{fk}}}/{table}/{{id}}", parent_id, record.id) }}}}'>{{{{ record.{link_field} }}}}</a></li>
{{% endfor %}}</ul>
{{% if records.meta.total_pages > 1 %}}<nav style="display:flex; gap:1rem;">
  {{% if records.meta.has_prev %}}<a href='{{{{ path("/{pt}/{{{fk}}}/{table}", parent_id, page=records.meta.page - 1) }}}}'>← Prev</a>{{% endif %}}
  <span>Page {{{{ records.meta.page }}}} of {{{{ records.meta.total_pages }}}}</span>
  {{% if records.meta.has_next %}}<a href='{{{{ path("/{pt}/{{{fk}}}/{table}", parent_id, page=records.meta.page + 1) }}}}'>Next →</a>{{% endif %}}
</nav>
{{% endif %}}<a href='{{{{ path("/{pt}/{{id}}", parent_id) }}}}'>← Back to {parent_human}</a>
{{% endblock %}}
"#,
        plural = title_case(&table),
        human = title_case(&singular),
        parent_human = title_case(&parent.rel),
    );
    let show = format!(
        r#"{{% extends "onrush:layout" %}}
{{% block content %}}
<h1>{human} #{{{{ record.id }}}}</h1>
<dl>
{rows}
</dl>
<a class="btn" href='{{{{ path("/{pt}/{{{fk}}}/{table}/{{id}}/edit", parent_id, record.id) }}}}'>Edit</a> <a href='{{{{ path("/{pt}/{{{fk}}}/{table}", parent_id) }}}}'>← Back</a>
{{{{ delete_form }}}}
{{% endblock %}}
"#,
        human = title_case(&singular),
        rows = show_rows_html(fields),
    );
    vec![
        (format!("templates/{table}_index.html"), index),
        (format!("templates/{table}_show.html"), show),
        (
            format!("templates/{table}_form.html"),
            RESOURCE_FORM_TEMPLATE.to_string(),
        ),
    ]
}

/// The owner the generated nested tests act as, per [`OwnerSignIn`]: a literal for a primed
/// session, the registered account's row for the real auth flow.
fn owner_helper(user_is_uuid: bool, owner: OwnerSignIn) -> (String, String, &'static str) {
    match owner {
        OwnerSignIn::PrimedSession => {
            let key = if user_is_uuid {
                "Uuid::from_u128(u128::from(n))"
            } else {
                "i64::from(n)"
            };
            (String::new(), format!("Actor::user({key})"), "")
        }
        OwnerSignIn::Registered => (
            "\n/// The account `sign_in(_, n)` registered.\n\
             async fn owner(state: &AppState, n: u8) -> Actor {\n    \
             let email = format!(\"owner{n}@example.test\");\n    \
             let user = state\n        \
             .repo()\n        \
             .find_by(User::EMAIL, &email)\n        \
             .await\n        \
             .expect(\"account lookup\")\n        \
             .expect(\"sign_in registered it\");\n    \
             Actor::user(user.id)\n}"
                .to_string(),
            "owner(state, n).await".to_string(),
            ".await",
        ),
    }
}

/// The generated end-to-end tests of a nested resource (`resource_nested_tests.rs.in`).
#[allow(clippy::too_many_arguments)]
pub fn nested_tests_source(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
    user_is_uuid: bool,
    parent: &NestedParent,
    derived: bool,
) -> String {
    let struct_name = pascal_case(name);
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let pair_lines = |edited: bool| {
        fields
            .iter()
            .filter(|f| field_is_form_input(f))
            .map(|f| format!("        (\"{}\", \"{}\"),", f.name, sample_value(f, edited)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (show_probe, update_probe) = match probe_field(fields) {
        Some(f) => (
            format!(
                "client\n        .get(&show)\n        .await\n        .assert_ok()\n        .assert_text_contains(\"{}\");",
                sample_value(f, false)
            ),
            format!(
                "client\n        .get(&show)\n        .await\n        .assert_ok()\n        .assert_text_contains(\"{}\");",
                sample_value(f, true)
            ),
        ),
        None => (
            "client.get(&show).await.assert_ok();".to_string(),
            "client.get(&show).await.assert_ok();".to_string(),
        ),
    };
    // A resource with no form fields has nothing to edit: the update is a form-wide "no changes"
    // validation error (422), which is the behaviour that actually applies.
    let update_step = if fields.iter().any(field_is_form_input) {
        "    // Update through the edit form's action (a POST carrying the `_method=PUT` override).\n    \
         client\n        .submit(\"put\", &show, &updated_params())\n        .await\n        .assert_redirect(&show);\n    "
            .to_string()
            + &update_probe
    } else {
        "    // No form fields: there is nothing to edit, so an update changes nothing and is refused\n    \
         // as a form-wide validation error (422), leaving the record as it was.\n    \
         client\n        .submit(\"put\", &show, &updated_params())\n        .await\n        .assert_status(422);\n    \
         client.get(&show).await.assert_ok();"
            .to_string()
    };
    let invalid_test = match failing_case(fields) {
        Some(FailingCase {
            payload,
            message,
            comment,
        }) => {
            let pairs = payload
                .iter()
                .map(|(k, v)| format!("(\"{k}\", \"{v}\")"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                r#"#[tokio::test]
async fn create_with_invalid_params_re_renders_the_form() {{
    let (client, state) = world().await;
    let a = parent(&state, 1).await;
    // {comment}
    let resp = client.post_form(&base(&a), &[{pairs}]).await;
    resp.assert_status(422);
    resp.assert_text_contains("{message}");
    // …and nothing was created.
    assert_eq!(
        state.repo().count::<{struct_name}>().await.expect("count"),
        0,
        "a record was created"
    );
}}

"#
            )
        }
        None => "// No failing-validation test: none of the declared fields carries a violable\n\
                 // constraint (a bare bool can never be blank).\n\n"
            .to_string(),
    };

    let (owner_fn, actor_call, await_) = owner_helper(user_is_uuid, owner);
    let (sign_in_fn, _) = sign_in_source(
        user_is_uuid,
        owner,
        app_crate,
        "An actor-owned parent refuses an anonymous request with a 401, so sign in. A parent that is not actor-owned ignores the session.",
    );
    let boot_lines = format!(
        "    let (app, router) = {app_crate}::build_app(Config::for_test())\n        \
         .await\n        \
         .expect(\"the app should build against sqlite::memory:\");\n    \
         let state = app.state().clone();\n    \
         let router = app.final_router(router).await.expect(\"final router boots\");\n"
    );
    let boot = format!(
        "/// Boot the real application (the same `build_app` that `main` serves) in-memory.\n\
         /// Clients built from one `app()` share its database, so a test can be two people at once.\n\
         async fn app() -> (Router, AppState) {{\n{boot_lines}    (router, state)\n}}\n\n\
         {sign_in_fn}\n{owner_fn}"
    );
    let extra_use = if owner == OwnerSignIn::Registered {
        format!("use {app_crate}::resources::user::User;\n")
    } else {
        String::new()
    };
    // An id no parent has: the hidden-parent test's stand-in while nothing hides a parent.
    let ghost_id = match fields
        .iter()
        .find(|f| f.name == parent.fk)
        .map(|f| f.rust_type)
    {
        Some("i64") => "9223372036854775807",
        _ => "ffffffff-ffff-ffff-ffff-ffffffffffff",
    };
    // `parent(state, n)` is `async fn parent(state: &AppState, n: u8)`; the actor expression
    // is spelled for that scope.
    let owner_test = if fields.iter().any(|f| has_constraint(f, "actor")) {
        format!(
            r#"
#[tokio::test]
async fn another_owner_cannot_see_it() {{
    // Two browsers on ONE app: the owner, and a different signed-in user.
    let (router, state) = app().await;
    let client = TestClient::from_final(router.clone(), state.clone());
    sign_in(&client, 1){await_};
    let intruder = TestClient::from_final(router, state.clone());
    sign_in(&intruder, 2){await_};
    // When `{parent_struct}` is owner-scoped too, the parent check answers first; otherwise
    // the child's own rule does. Either way the other owner gets the same 404.
    let a = parent(&state, 1).await;
    let show = create_under(&client, &a).await;
    // The other owner is told nothing exists: every read and write is a 404…
    intruder.get(&show).await.assert_status(404);
    intruder.get(&format!("{{show}}/edit")).await.assert_status(404);
    intruder
        .submit("put", &show, &updated_params())
        .await
        .assert_status(404);
    intruder.submit("delete", &show, &[]).await.assert_status(404);
    // …and the owner's record is untouched.
    client.get(&show).await.assert_ok();
}}
"#,
            parent_struct = parent.target,
        )
    } else {
        String::new()
    };

    // What the header names as the mount, and how a record's link reads on the index: the
    // controller's templates single-quote `href`, the derived table double-quotes it.
    let parent_mount = if parent.parent_derived {
        format!(
            "derived crate::resources::{}::{}",
            parent.rel, parent.target
        )
    } else {
        parent.controller.clone()
    };
    // Another parent's index must not show the record at all. Both forms link each row under the
    // requested parent's URL (the controller's index template builds it from the URL's parent id),
    // so an unfiltered listing would print `b`'s URL for `a`'s record and the record's own link
    // could never appear: both forms look for the record's id under `b`'s URL (a bare id would match any digit of
    // an i64 key), not for `a`'s link.
    let absent = "&format!(\"{}/{}\", base(&b), show.rsplit('/').next().expect(\"a show path ends in the id\"))";
    let (mount, href) = if derived {
        (
            format!("derived crate::resources::{singular}::{struct_name}"),
            "href=\\\"{show}\\\"",
        )
    } else {
        (controller_name(name), "href='{show}'")
    };
    // The derived pages' own `new` and `edit` pages, and an invalid update re-rendering the edit
    // form (a required field is blanked explicitly: an update keeps a field that is not sent).
    let owner_test = if derived {
        let invalid_update = match failing_case(fields) {
            Some(case) => {
                let payload: Vec<(String, String)> = if case.payload.is_empty() {
                    fields
                        .iter()
                        .filter(|f| field_is_required(f) && field_is_form_input(f))
                        .map(|f| (f.name.clone(), String::new()))
                        .collect()
                } else {
                    case.payload.clone()
                };
                let pairs = payload
                    .iter()
                    .map(|(k, v)| format!("(\"{k}\", \"{v}\")"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "    // An invalid update re-renders the edit form with a 422…\n    \
                     let resp = client.submit(\"put\", &show, &[{pairs}]).await;\n    \
                     resp.assert_status(422);\n    \
                     resp.assert_text_contains(\"{}\");\n",
                    case.message
                )
            }
            None => String::new(),
        };
        format!(
            r#"
#[tokio::test]
async fn new_and_edit_forms_render() {{
    let (client, state) = world().await;
    let a = parent(&state, 1).await;
    client.get(&format!("{{}}/new", base(&a))).await.assert_ok();
    let show = create_under(&client, &a).await;
    client.get(&format!("{{show}}/edit")).await.assert_ok();
{invalid_update}}}
{owner_test}"#
        )
    } else {
        owner_test
    };

    let body = render(
        include_str!("../templates/resource_nested_tests.rs.in"),
        &[
            ("TABLE", &table),
            ("STRUCT_NAME", &struct_name),
            ("SINGULAR", &singular),
            ("CONTROLLER", &mount),
            ("PARENT_MOUNT", &parent_mount),
            ("HREF", href),
            ("ABSENT", absent),
            ("APP_CRATE", app_crate),
            ("PARENT_STRUCT", &parent.target),
            ("PARENT_MODULE", &parent.rel),
            ("PARENT_TABLE", &parent.table),
            ("FK", &parent.fk),
            ("GHOST_ID", ghost_id),
            ("EXTRA_USE", &extra_use),
            ("BOOT", &boot),
            ("AWAIT", await_),
            ("ACTOR_CALL", &actor_call),
            ("VALID_PAIRS", &pair_lines(false)),
            ("UPDATED_PAIRS", &pair_lines(true)),
            ("SHOW_PROBE", &show_probe),
            ("UPDATE_STEP", &update_step),
            ("INVALID_TEST", &invalid_test),
            ("OWNER_TEST", &owner_test),
        ],
    );
    pg_tests_for(id, body)
}

/// The files for `rush gen resource <Name> … --nested`: the model (foreign key `readonly`),
/// the nested controller, its page templates and the end-to-end tests.
pub fn generate_nested_resource(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
    user_is_uuid: bool,
    parent: &NestedParent,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let mut files = vec![
        (
            format!("src/resources/{singular}.rs"),
            resource_source(name, fields, id),
        ),
        (
            format!("src/controllers/{singular}_controller.rs"),
            nested_controller_source(name, fields, parent),
        ),
        (
            format!("tests/{table}_crud.rs"),
            nested_tests_source(
                name,
                fields,
                app_crate,
                id,
                owner,
                user_is_uuid,
                parent,
                false,
            ),
        ),
    ];
    files.extend(nested_templates(name, fields, parent));
    files
}

/// The files for `rush gen resource <Name> … --nested` as **derived pages**: the model (foreign
/// key `#[rush(parent)]`) and the end-to-end tests, plus with `eject` the three page templates
/// (named after the child's own segment: `comments_index.html`). No controller, no templates.
/// `fields` went through [`prepare_nested`] and [`use_parent_attribute`].
#[allow(clippy::too_many_arguments)]
pub fn generate_nested_derived_resource(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
    user_is_uuid: bool,
    parent: &NestedParent,
    eject: bool,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let mut files = vec![
        (
            format!("src/resources/{singular}.rs"),
            resource_source(name, fields, id),
        ),
        (
            format!("tests/{table}_crud.rs"),
            nested_tests_source(
                name,
                fields,
                app_crate,
                id,
                owner,
                user_is_uuid,
                parent,
                true,
            ),
        ),
    ];
    if eject {
        files.extend(eject_templates(name));
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(tokens: &[&str]) -> Vec<Field> {
        let tokens: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
        parse_fields(&tokens).expect("fields parse")
    }

    #[test]
    fn nested_needs_exactly_one_parent() {
        let err = prepare_nested(&mut fields(&["body:text"])).unwrap_err();
        assert!(err.contains("needs a `references` field"), "{err}");
        let err =
            prepare_nested(&mut fields(&["post:references", "author:references"])).unwrap_err();
        assert!(err.contains("exactly one parent"), "{err}");
        // The owner column is not a parent.
        let mut f = fields(&["body:text", "post:references", "user:references{actor}"]);
        let parent = prepare_nested(&mut f).unwrap();
        assert_eq!(parent.fk, "post_id");
        assert!(
            f.iter()
                .find(|f| f.name == "user_id")
                .unwrap()
                .constraints
                .iter()
                .all(|c| c.key == "actor")
        );
    }

    #[test]
    fn nested_marks_the_foreign_key_readonly_and_refuses_what_would_defeat_it() {
        let mut f = fields(&["body:text", "post:references"]);
        let parent = prepare_nested(&mut f).unwrap();
        assert_eq!(parent.table, "posts");
        assert_eq!(parent.controller, "PostsController");
        assert!(parent.param_derivable);
        let fk = f.iter().find(|f| f.name == "post_id").unwrap();
        assert!(fk.constraints.iter().any(|c| c.key == "readonly"));
        assert!(
            !field_is_form_input(fk),
            "a readonly FK is not a form field"
        );

        let err = prepare_nested(&mut fields(&["post:references{required}"])).unwrap_err();
        assert!(err.contains("`readonly`"), "{err}");
        let err =
            prepare_nested(&mut fields(&["post:references", "cover:attachment"])).unwrap_err();
        assert!(err.contains("attachment"), "{err}");
    }

    #[test]
    fn derived_nested_marks_the_foreign_key_as_the_parent_column() {
        let mut f = fields(&["body:text", "post:references"]);
        // A uuid app's foreign key (the generator resolves it from the parent's key).
        f.iter_mut()
            .find(|f| f.name == "post_id")
            .unwrap()
            .rust_type = "Uuid";
        let parent = prepare_nested(&mut f).unwrap();
        use_parent_attribute(&mut f, &parent);
        let fk = f.iter().find(|f| f.name == "post_id").unwrap();
        assert!(fk.constraints.iter().any(|c| c.key == "parent"));
        assert!(fk.constraints.iter().all(|c| c.key != "readonly"));
        assert!(!field_is_form_input(fk));
        let model = resource_source("Comment", &f, IdKind::Uuid);
        assert!(
            model.contains("#[index]\n    #[rush(parent)]\n    pub post_id:"),
            "{model}"
        );
        assert!(nested_derived_blockers(&f, IdKind::Uuid).is_empty());
        // Other keys and a second foreign key (the owner) keep the controller.
        assert_eq!(nested_derived_blockers(&f, IdKind::I64).len(), 1);
        let mut g = fields(&["post:references", "user:references{actor}"]);
        for f in g.iter_mut().filter(|f| f.reference.is_some()) {
            f.rust_type = "Uuid";
        }
        prepare_nested(&mut g).unwrap();
        assert_eq!(nested_derived_blockers(&g, IdKind::Uuid).len(), 1);
    }

    #[test]
    fn param_derivation_agrees_with_the_macro_on_the_regular_plurals() {
        // The macro's own table (`singularize_covers_the_regular_plurals…` in routes.rs).
        for (plural, singular) in [
            ("posts", "post"),
            ("categories", "category"),
            ("addresses", "address"),
            ("boxes", "box"),
            ("batches", "batch"),
            ("buses", "bus"),
            ("blog_posts", "blog_post"),
        ] {
            assert_eq!(macro_singularize(plural).as_deref(), Some(singular));
        }
        for word in ["staff", "people", "address", "s", ""] {
            assert_eq!(macro_singularize(word), None, "{word:?}");
        }
        // An irregular parent gets the explicit `as` name.
        let parent = prepare_nested(&mut fields(&["person:references"])).unwrap();
        assert_eq!(parent.table, "people");
        assert!(!parent.param_derivable);
        // Every resource name the flat generator pluralizes round-trips, or is flagged.
        for rel in [
            "post",
            "category",
            "address",
            "tax",
            "company",
            "bus",
            "blog_post",
            "person",
            "child",
        ] {
            let table = pluralize(rel);
            let derivable = macro_singularize(&table) == Some(rel.to_string());
            let mut f = fields(&[&format!("{rel}:references")]);
            assert_eq!(
                prepare_nested(&mut f).unwrap().param_derivable,
                derivable,
                "{rel}"
            );
        }
    }
}
