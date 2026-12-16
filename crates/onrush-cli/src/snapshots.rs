//! Snapshots of the default (uuid) generator output.
//!
//! The `--id i64` output (a PostgreSQL app) is pinned by `pins`. This is the default
//! side, generated without `--id`: what a new app's generated code looks like, stored
//! under `testdata/default/` as whole files, so a change to it shows up as a
//! reviewable diff of text rather than a hash.
//!
//! Regenerate after an intended change with
//! `RUSH_BLESS_SNAPSHOTS=1 cargo test -p onrush-cli snapshots`, then read the diff.
//!
//! Compiling and running this output is the CI `scaffold-smoke` job's business;
//! these tests are the fast tripwire in front of it.

use std::fs;
use std::path::PathBuf;

use crate::gen_auth::generate_auth;
use crate::generators::{
    Field, OwnerSignIn, eject_templates, generate_derived_resource_with_sign_in, generate_job,
    generate_json_resource, generate_nested_derived_resource, generate_nested_resource,
    generate_resource, pages_skeleton, parse_fields, prepare_nested, resolve_reference_types,
    scaffold_app, use_parent_attribute,
};
use crate::idkind::{Database, IdKind, ParentKey};

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/default")
        .join(format!("{name}.snap"))
}

/// Compare `actual` with the stored snapshot (or write it when blessing).
#[track_caller]
fn assert_snapshot(name: &str, actual: &str) {
    let path = snapshot_path(name);
    if std::env::var_os("RUSH_BLESS_SNAPSHOTS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing snapshot {}; run with RUSH_BLESS_SNAPSHOTS=1 to create it",
            path.display()
        )
    });
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(a, b)| a != b)
            .map_or_else(
                || "(a line count change)".to_string(),
                |n| format!("line {}", n + 1),
            );
        panic!(
            "the default output `{name}` changed (first difference at {first}).\n\
             If intended, re-bless: RUSH_BLESS_SNAPSHOTS=1 cargo test -p onrush-cli snapshots\n\
             --- expected ---\n{expected}\n--- actual ---\n{actual}"
        );
    }
}

fn fields(tokens: &[&str]) -> Vec<Field> {
    let tokens: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
    parse_fields(&tokens).expect("fields parse")
}

/// Fields with their `references` resolved against a parent of `parent`'s kind.
fn fields_with_parent(tokens: &[&str], default: IdKind, parent: IdKind) -> Vec<Field> {
    let mut f = fields(tokens);
    resolve_reference_types(&mut f, default, |_| ParentKey::Known(parent)).unwrap();
    f
}

fn file<'a>(files: &'a [(String, String)], path: &str) -> &'a str {
    files
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, body)| body.as_str())
        .unwrap_or_else(|| panic!("no {path} in the output"))
}

#[test]
fn uuid_resource_with_an_attachment() {
    let files = generate_resource(
        "Post",
        &fields(&[
            "title:string",
            "body:text",
            "published:bool",
            "cover:attachment",
        ]),
        "snap_app",
        IdKind::Uuid,
    );
    for (name, path) in [
        ("resource_post", "src/resources/post.rs"),
        (
            "resource_post_controller",
            "src/controllers/post_controller.rs",
        ),
        ("resource_post_tests", "tests/posts_crud.rs"),
    ] {
        assert_snapshot(name, file(&files, path));
    }
    // The templates are key-agnostic: byte-identical to the i64 ones.
    let i64_files = generate_resource(
        "Post",
        &fields(&[
            "title:string",
            "body:text",
            "published:bool",
            "cover:attachment",
        ]),
        "snap_app",
        IdKind::I64,
    );
    for t in ["posts_index", "posts_show", "posts_form"] {
        let path = format!("templates/{t}.html");
        assert_eq!(file(&files, &path), file(&i64_files, &path), "{path}");
    }
}

/// The default `rush gen resource`: the model and the tests through the framework's pages. No
/// controller, no templates; `--controller` (and the cases that need one) is the snapshots above.
#[test]
fn derived_default_resource() {
    let f = fields(&["title:string", "body:text", "published:bool"]);
    let files = generate_derived_resource_with_sign_in(
        "Post",
        &f,
        "snap_app",
        IdKind::Uuid,
        OwnerSignIn::PrimedSession,
        false,
    );
    let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["src/resources/post.rs", "tests/posts_crud.rs"]);
    assert_snapshot("derived_post", file(&files, "src/resources/post.rs"));
    assert_snapshot("derived_post_tests", file(&files, "tests/posts_crud.rs"));
    // The model is the controller path's, byte for byte: only the surface differs.
    let controller = generate_resource("Post", &f, "snap_app", IdKind::Uuid);
    assert_eq!(
        file(&files, "src/resources/post.rs"),
        file(&controller, "src/resources/post.rs")
    );
}

#[test]
fn derived_actor_owned_resource() {
    let f = fields(&["title:string", "owner_id:uuid{actor}"]);
    for (owner, name) in [
        (OwnerSignIn::PrimedSession, "derived_task_actor_tests"),
        (
            OwnerSignIn::Registered,
            "derived_task_actor_registered_tests",
        ),
    ] {
        let files = generate_derived_resource_with_sign_in(
            "Task",
            &f,
            "snap_app",
            IdKind::Uuid,
            owner,
            false,
        );
        let tests = file(&files, "tests/tasks_crud.rs");
        // No sign-up through `/register`: it is a 404 under `--registration invite|closed`.
        assert!(!tests.contains("/register"), "{tests}");
        assert_snapshot(name, tests);
    }
}

#[test]
fn ejected_templates_and_the_pages_skeleton() {
    let files = generate_derived_resource_with_sign_in(
        "BlogPost",
        &fields(&["title:string"]),
        "snap_app",
        IdKind::Uuid,
        OwnerSignIn::PrimedSession,
        true,
    );
    let ejected = eject_templates("BlogPost");
    for (path, body) in &ejected {
        assert_eq!(file(&files, path), body);
    }
    assert_snapshot(
        "eject_index",
        file(&files, "templates/blog_posts_index.html"),
    );
    assert_snapshot("eject_show", file(&files, "templates/blog_posts_show.html"));
    assert_snapshot("eject_form", file(&files, "templates/blog_posts_form.html"));
    let (path, src, ty) = pages_skeleton("BlogPost");
    assert_eq!(path, "src/controllers/blog_post_pages.rs");
    assert_eq!(ty, "crate::controllers::blog_post_pages::BlogPostPages");
    assert_snapshot("eject_pages", &src);
}

#[test]
fn uuid_references_follow_a_uuid_parent_in_a_uuid_app() {
    let f = fields_with_parent(
        &["body:text", "post:references"],
        IdKind::Uuid,
        IdKind::Uuid,
    );
    let files = generate_resource("Comment", &f, "snap_app", IdKind::Uuid);
    assert_snapshot("resource_comment", file(&files, "src/resources/comment.rs"));
    assert_snapshot(
        "resource_comment_tests",
        file(&files, "tests/comments_crud.rs"),
    );
}

#[test]
fn a_uuid_parent_in_an_i64_app_gives_a_uuid_fk_in_an_i64_resource() {
    // The i64 app is a `database = "postgres"` fixture: its tests boot on the helper.
    let f = fields_with_parent(&["body:text", "post:references"], IdKind::I64, IdKind::Uuid);
    let files = crate::generators::for_database(
        generate_resource("Comment", &f, "snap_app", IdKind::I64),
        IdKind::I64,
        Database::Postgres,
    );
    let model = file(&files, "src/resources/comment.rs");
    assert!(model.contains("pub id: i64,"), "{model}");
    assert!(model.contains("pub post_id: Uuid,"), "{model}");
    assert!(
        model.contains("#[rush(required)]\n    pub post_id: Uuid,"),
        "{model}"
    );
    // The controller reads its own path id as i64; the FK is a plain uuid column.
    let controller = file(&files, "src/controllers/comment_controller.rs");
    assert!(controller.contains("conn.id()?") && !controller.contains("id_for"));
    assert_snapshot("resource_comment_i64_with_uuid_fk", model);
    assert_snapshot(
        "resource_comment_i64_with_uuid_fk_tests",
        file(&files, "tests/comments_crud.rs"),
    );
}

#[test]
fn uuid_child_of_an_i64_parent() {
    // A uuid Comment whose post.rs says `pub id: i64` (an existing app with an i64 parent).
    let mut f = fields(&["body:text", "post:references"]);
    let notes =
        resolve_reference_types(&mut f, IdKind::Uuid, |_| ParentKey::Known(IdKind::I64)).unwrap();
    assert!(
        notes.is_empty(),
        "a known parent key needs no note: {notes:?}"
    );
    let files = generate_resource("Comment", &f, "snap_app", IdKind::Uuid);
    let model = file(&files, "src/resources/comment.rs");
    assert!(model.contains("pub id: Uuid,"), "{model}");
    assert!(model.contains("pub post_id: i64,"), "{model}");
    // An i64 FK keeps the old treatment: bare column, sample value 1.
    assert!(
        !model.contains("#[rush(required)]\n    pub post_id"),
        "{model}"
    );
    assert!(file(&files, "tests/comments_crud.rs").contains("(\"post_id\", \"1\")"));
}

#[test]
fn uuid_actor_owner_columns() {
    let f = fields_with_parent(
        &["title:string", "user:references{actor}", "cover:attachment"],
        IdKind::Uuid,
        IdKind::Uuid,
    );
    let files = generate_resource("Note", &f, "snap_app", IdKind::Uuid);
    assert_snapshot("resource_note_actor", file(&files, "src/resources/note.rs"));
    assert_snapshot(
        "resource_note_actor_controller",
        file(&files, "src/controllers/note_controller.rs"),
    );
    assert_snapshot(
        "resource_note_actor_tests",
        file(&files, "tests/notes_crud.rs"),
    );
}

#[test]
fn a_plain_uuid_column_is_required_text() {
    let files = generate_resource(
        "Share",
        &fields(&["owner:uuid", "label:string"]),
        "snap_app",
        IdKind::Uuid,
    );
    let model = file(&files, "src/resources/share.rs");
    assert!(
        model.contains("#[rush(required)]\n    pub owner: Uuid,"),
        "{model}"
    );
    // A uuid column is a text input in the derived form: nothing per-field in the controller.
    let controller = file(&files, "src/controllers/share_controller.rs");
    assert!(
        controller.contains("conn.form_for::<Share>("),
        "{controller}"
    );
    let tests = file(&files, "tests/shares_crud.rs");
    assert!(tests.contains("(\"owner\", \"018f4c52-7a3b-7c1e-9a52-3f1d2b6c8e01\")"));
    assert!(tests.contains("(\"owner\", \"018f4c52-7a3b-7c1e-9a52-3f1d2b6c8e02\")"));
}

#[test]
fn uuid_json_resource() {
    let f = fields_with_parent(
        &["title:string", "post:references", "price:money"],
        IdKind::Uuid,
        IdKind::Uuid,
    );
    let files = generate_json_resource("Article", &f, "snap_app", IdKind::Uuid);
    assert_snapshot("json_article", file(&files, "src/resources/article.rs"));
    assert_snapshot("json_article_tests", file(&files, "tests/articles_api.rs"));
}

#[test]
fn default_auth_output() {
    let uuid = generate_auth("User", "snap_app", IdKind::default());
    assert_eq!(uuid, generate_auth("User", "snap_app", IdKind::Uuid));
    let i64_ = generate_auth("User", "snap_app", IdKind::I64);
    assert_eq!(uuid.len(), i64_.len());
    for (name, path) in [
        ("auth_resource", "src/resources/user.rs"),
        ("auth_controller", "src/controllers/user_auth_controller.rs"),
        ("auth_tests", "tests/user_auth.rs"),
    ] {
        assert_snapshot(name, file(&uuid, path));
    }
    // The page templates carry no key type.
    for (p, body) in &uuid {
        if p.starts_with("templates/") {
            assert_eq!(body, file(&i64_, p), "{p}");
        }
    }
    // The pieces that must follow the key, spelled out so a regression names itself.
    let model = file(&uuid, "src/resources/user.rs");
    assert_eq!(
        model.matches("pub id: Uuid,").count(),
        3,
        "user, passkey, recovery code"
    );
    assert_eq!(
        model.matches("pub user_id: Uuid,").count(),
        2,
        "passkey, recovery code"
    );
    assert!(!model.contains("-> i64 {\n        self.id"), "{model}");
    let controller = file(&uuid, "src/controllers/user_auth_controller.rs");
    assert!(!controller.contains("tokens::verify_any("));
    // The key type is the library's business now: the controller names no id type at all.
    assert!(!controller.contains("Uuid") && !controller.contains("i64"));
    assert!(controller.contains("has_confirmed_factor::<UserPasskey>"));
    let tests = file(&uuid, "tests/user_auth.rs");
    assert!(tests.contains("async fn account(state: &AppState, email: &str) -> User"));
    assert!(!tests.contains("fetch::<User>(1)") && !tests.contains("999999"));
}

#[test]
fn uuid_job() {
    let files = generate_job("SendWelcomeEmail", "snap_app", IdKind::Uuid);
    assert_snapshot("job", file(&files, "src/jobs/send_welcome_email.rs"));
    assert_snapshot("job_tests", file(&files, "tests/send_welcome_email_job.rs"));
}

#[test]
fn default_scaffold_records_the_key_type_and_says_so_to_agents() {
    let uuid = scaffold_app("snap_app", IdKind::default(), Database::default());
    assert_eq!(
        uuid,
        scaffold_app("snap_app", IdKind::Uuid, Database::Sqlite)
    );
    let rev = crate::generators::release_revision();
    for (path, body) in &uuid {
        // lib.rs and main.rs carry the `// rush:…` anchors the generators wire at (X4).
        if path.ends_with("/Cargo.toml")
            || path.ends_with("/AGENTS.md")
            || path.ends_with("/src/lib.rs")
            || path.ends_with("/src/main.rs")
        {
            assert_snapshot(
                &format!("scaffold_{}", path.rsplit('/').next().unwrap()),
                &body.replace(&rev, "<REV>"),
            );
        }
    }
    // The SQLite scaffold has the shared test helper too: in-memory `test_config()`, or a
    // fresh PostgreSQL database when `TEST_DATABASE_URL` names one.
    let helper = file(&uuid, "snap_app/tests/common/mod.rs");
    assert!(helper.contains("onrush_test::test_config()") && helper.contains("TEST_DATABASE_URL"));
    let web = file(&uuid, "snap_app/tests/web.rs");
    assert!(web.contains("mod common;") && web.contains("use common::client;"));
    assert!(!web.contains("Config::for_test()"), "{web}");
}

#[test]
fn i64_scaffold_is_a_postgres_app() {
    let files = scaffold_app("snap_app", IdKind::I64, Database::Postgres);
    let manifest = file(&files, "snap_app/Cargo.toml");
    assert!(
        manifest.contains("[package.metadata.onrush]\nid = \"i64\"\ndatabase = \"postgres\"\n")
    );
    assert!(manifest.contains("default = [\"postgres\"]"));
    assert!(file(&files, "snap_app/.env.example").contains("DATABASE_URL=postgres://"));
    let helper = file(&files, "snap_app/tests/common/mod.rs");
    assert!(helper.contains("TEST_DATABASE_URL") && !helper.contains("sqlite"));
    let web = file(&files, "snap_app/tests/web.rs");
    assert!(web.contains("mod common;") && web.contains("use common::client;"));
    assert!(!web.contains("Config::for_test()"), "{web}");
    let agents = file(&files, "snap_app/AGENTS.md");
    assert!(agents.contains("`i64` keys run on SQLite and PostgreSQL"));
    assert!(!agents.contains("sqlite::memory:"), "{agents}");
    // uuid keys on a PostgreSQL app: the same switch, uuid metadata.
    let pg_uuid = scaffold_app("snap_app", IdKind::Uuid, Database::Postgres);
    let manifest = file(&pg_uuid, "snap_app/Cargo.toml");
    assert!(manifest.contains("id = \"uuid\"\ndatabase = \"postgres\"\n"));
    // Every other file is the same across key types (the README's "Generate a resource" says
    // what `gen resource` writes for the app's key type).
    for (path, body) in &files {
        if !(path.ends_with("/Cargo.toml")
            || path.ends_with("/AGENTS.md")
            || path.ends_with("/README.md"))
        {
            assert_eq!(body, file(&pg_uuid, path), "{path}");
        }
    }
}

#[test]
fn an_i64_sqlite_app_gets_the_shared_helper_with_an_in_memory_database() {
    let f = fields(&["title:string"]);
    let files = crate::generators::for_database(
        generate_resource("Post", &f, "snap_app", IdKind::I64),
        IdKind::I64,
        Database::Sqlite,
    );
    let tests = file(&files, "tests/posts_crud.rs");
    assert!(!tests.contains("Config::for_test()"), "{tests}");
    assert!(tests.contains("mod common;"), "{tests}");
}

#[test]
fn the_postgres_test_helper_is_applied_to_every_test_file_of_a_postgres_i64_app() {
    let f = fields(&["title:string"]);
    let mut tests: Vec<(String, String)> = Vec::new();
    let generated = generate_resource("Post", &f, "snap_app", IdKind::I64)
        .into_iter()
        .chain(generate_json_resource(
            "Article",
            &f,
            "snap_app",
            IdKind::I64,
        ))
        .chain(generate_job("Sync", "snap_app", IdKind::I64))
        .chain(generate_auth("User", "snap_app", IdKind::I64))
        .collect();
    for (path, body) in crate::generators::for_database(generated, IdKind::I64, Database::Postgres)
    {
        if path.starts_with("tests/") {
            tests.push((path, body));
        }
    }
    assert_eq!(tests.len(), 4);
    for (path, body) in &tests {
        assert!(body.contains("mod common;\n"), "{path}");
        assert!(!body.contains("Config::for_test()"), "{path}");
        assert!(
            !body.contains("sqlite:"),
            "{path}: a SQLite URL is left in an i64 test"
        );
    }
    // …and no uuid output mentions the helper.
    for (path, body) in generate_resource("Post", &f, "snap_app", IdKind::Uuid) {
        assert!(!body.contains("common::test_config"), "{path}");
    }
}

#[test]
fn no_flag_is_uuid_in_every_generator() {
    let f = fields(&["title:string", "cover:attachment"]);
    let (none, uuid) = (IdKind::default(), IdKind::Uuid);
    assert_eq!(none, uuid);
    assert_eq!(
        generate_resource("Post", &f, "snap_app", none),
        generate_resource("Post", &f, "snap_app", uuid)
    );
    assert_eq!(
        generate_json_resource("Post", &f, "snap_app", none),
        generate_json_resource("Post", &f, "snap_app", uuid)
    );
    assert_eq!(
        generate_job("Sync", "snap_app", none),
        generate_job("Sync", "snap_app", uuid)
    );
    let resource = generate_resource("Post", &f, "snap_app", none);
    assert!(file(&resource, "src/resources/post.rs").contains("pub id: Uuid,"));
    assert!(file(&resource, "tests/posts_crud.rs").contains("Config::for_test()")); // raw output
}

/// `rush gen resource Comment body:text post:references --nested` (uuid app): the model, the
/// nested controller, its templates and its tests.
fn nested_files(tokens: &[&str], owner: OwnerSignIn) -> Vec<(String, String)> {
    let mut f = fields_with_parent(tokens, IdKind::Uuid, IdKind::Uuid);
    let parent = prepare_nested(&mut f).expect("a nested parent");
    generate_nested_resource(
        "Comment",
        &f,
        "snap_app",
        IdKind::Uuid,
        owner,
        true,
        &parent,
    )
}

#[test]
fn uuid_nested_resource() {
    let files = nested_files(
        &["body:text", "post:references"],
        OwnerSignIn::PrimedSession,
    );
    let model = file(&files, "src/resources/comment.rs");
    // The foreign key is stamped from the URL: off the writable surface, not `required`.
    assert!(
        model.contains("#[index]\n    #[rush(readonly)]\n    pub post_id: Uuid,"),
        "{model}"
    );
    assert_snapshot("nested_comment", model);
    assert_snapshot(
        "nested_comment_controller",
        file(&files, "src/controllers/comment_controller.rs"),
    );
    assert_snapshot(
        "nested_comment_tests",
        file(&files, "tests/comments_crud.rs"),
    );
    assert_snapshot(
        "nested_comment_index",
        file(&files, "templates/comments_index.html"),
    );
    assert_snapshot(
        "nested_comment_show",
        file(&files, "templates/comments_show.html"),
    );
}

#[test]
fn uuid_nested_resource_with_an_owner_column_and_real_accounts() {
    // The child is owner-scoped (writes go through `as_actor`, plus the other-owner test) and
    // the app checks sessions against accounts (`gen auth`): owners are looked up, not primed.
    let files = nested_files(
        &["body:text", "post:references", "user:references{actor}"],
        OwnerSignIn::Registered,
    );
    let controller = file(&files, "src/controllers/comment_controller.rs");
    assert!(
        controller.contains("conn.as_actor().await.create_with")
            && !controller.contains("conn.repo()."),
        "{controller}"
    );
    assert_snapshot("nested_comment_actor_controller", controller);
    // The account is made in code: the test passes with `/register` closed (invite or closed).
    let tests = file(&files, "tests/comments_crud.rs");
    assert!(
        !tests.contains("/register") && tests.contains(".log_in_new("),
        "{tests}"
    );
    assert_snapshot("nested_comment_actor_registered_tests", tests);
}

/// `rush gen resource Comment body:text post:references --nested` as derived pages (uuid app):
/// the model with `#[rush(parent)]` and the tests; `parent_derived` is what the generator read
/// off `routes!` (a derived parent, or a controller one).
fn nested_derived_files(
    tokens: &[&str],
    owner: OwnerSignIn,
    parent_derived: bool,
) -> Vec<(String, String)> {
    let mut f = fields_with_parent(tokens, IdKind::Uuid, IdKind::Uuid);
    let mut parent = prepare_nested(&mut f).expect("a nested parent");
    parent.parent_derived = parent_derived;
    use_parent_attribute(&mut f, &parent);
    generate_nested_derived_resource(
        "Comment",
        &f,
        "snap_app",
        IdKind::Uuid,
        owner,
        true,
        &parent,
        true,
    )
}

#[test]
fn uuid_nested_derived_resource() {
    let files = nested_derived_files(
        &["body:text", "post:references"],
        OwnerSignIn::PrimedSession,
        true,
    );
    let model = file(&files, "src/resources/comment.rs");
    assert!(
        model.contains("#[index]\n    #[rush(parent)]\n    pub post_id: Uuid,"),
        "{model}"
    );
    assert_snapshot("nested_derived_comment", model);
    assert_snapshot(
        "nested_derived_comment_tests",
        file(&files, "tests/comments_crud.rs"),
    );
    // `--eject` adds the three templates, named after the child's own segment.
    for page in ["index", "show", "form"] {
        file(&files, &format!("templates/comments_{page}.html"));
    }
    assert!(files.iter().all(|(p, _)| !p.contains("controller")));
}

#[test]
fn uuid_nested_derived_under_a_controller_parent_differs_only_in_the_header() {
    let derived = nested_derived_files(
        &["body:text", "post:references"],
        OwnerSignIn::PrimedSession,
        true,
    );
    let controller = nested_derived_files(
        &["body:text", "post:references"],
        OwnerSignIn::PrimedSession,
        false,
    );
    let a = file(&derived, "tests/comments_crud.rs");
    let b = file(&controller, "tests/comments_crud.rs");
    assert_ne!(a, b);
    assert_eq!(
        a.replace("derived crate::resources::post::Post", "PostsController"),
        b
    );
}

/// `rush eject auth --controller` for the default `User`: the whole file, as a reviewable diff.
#[test]
fn eject_auth_handlers_default_user() {
    let src = crate::gen_auth::auth_handlers_source("User", "crate::resources::user::User");
    assert_snapshot("eject_auth_handlers", &src);
}

/// The same template, rendered for the test model `RUser` of onrush-auth, is a fixture there:
/// `crates/onrush-auth/tests/ejected_router.rs` runs the flow tests of the library router
/// against it. This test keeps the fixture equal to the template. `RUSH_BLESS_SNAPSHOTS=1`
/// rewrites it.
#[test]
fn eject_auth_handlers_fixture_of_onrush_auth() {
    let src = crate::gen_auth::auth_handlers_source("RUser", "crate::router_app::RUser");
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../onrush-auth/tests/ejected/r_user_auth.rs");
    if std::env::var_os("RUSH_BLESS_SNAPSHOTS").is_some() {
        fs::write(&path, &src).unwrap();
        return;
    }
    let fixture = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()));
    assert!(
        fixture == src,
        "{} is not the rendered template any more. Run \
         RUSH_BLESS_SNAPSHOTS=1 cargo test -p onrush-cli snapshots, then \
         cargo test -p onrush-auth --test ejected_router",
        path.display()
    );
}
