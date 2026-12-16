//! `rush gen auth [Name]` — the full authentication flow, generated.
//!
//! The phx.gen.auth of rush: one command emits a `User` resource (`#[unique]` email +
//! `#[rush(private)]` password hash + a one-method `AuthUser` impl + the typed auth
//! actions `register`, `confirm_email`, `reset_password`, `change_password` and
//! `revoke_sessions`), and end-to-end tests that drive the flows through
//! `onrush_test::TestClient`. The browser flows themselves (register, log in, log out,
//! password reset, email confirmation, change password, "log out everywhere") are the
//! library router `onrush::auth::routes::<User>()`: the generator mounts it and writes no
//! handler for them (ADR 0003, slice 3). It still emits a controller for what the router
//! does not do yet: two-factor authentication and the protected `GET /dashboard` sample
//! guarded by `CurrentUser`.
//!
//! It also generates **TOTP two-factor authentication**, on top of
//! `onrush::auth::mfa`: the four `totp_*` columns and `TotpUser` impl on the
//! `User` model, a dedicated `{Name}RecoveryCode` resource + `RecoveryCodeRecord`
//! impl, and a controller surface — `GET/POST /mfa/enroll`, `POST
//! /mfa/enroll/confirm`, `GET/POST /mfa/challenge` — that collects the account
//! password before enrolling, shows the secret and recovery codes exactly once,
//! and rate-limits all four of the operations `onrush::auth::mfa`'s "Rate
//! limiting" section calls out (the password-spending `begin_enrollment`, the
//! 10⁶-guess `confirm_enrollment`, and the two challenge functions). Read that
//! module's docs before touching anything generated here — the design (and the
//! reasons behind it) lives there, not duplicated in this file's comments.
//!
//! Like every generator here, the sources are **pure functions** from a name to
//! `(path, contents)` pairs; this module also owns the `gen auth` command itself
//! (argument parsing, project detection, the best-effort Cargo.toml dependency add,
//! and the printed wiring recipe). Naming follows [`crate::inflect`]: `User` →
//! module `user`, struct `User`, controller `UserAuthController`, tests
//! `tests/user_auth.rs`, recovery-code resource `UserRecoveryCode`.
//!
//! The three large emitted bodies — the resource, the controller, the test file —
//! are `crates/onrush-cli/templates/auth_{resource,controller,tests}.rs.in`, pulled
//! in with `include_str!` and filled by [`crate::render::render`]. At roughly four
//! thousand lines of Rust (and JavaScript) between them they were unreadable as
//! brace-escaped `format!` strings; the six page templates below stay inline
//! because they are plain `const`s with no escaping to get wrong.

use std::fs;
use std::path::Path;

use crate::idkind::IdKind;
use crate::inflect::{is_rust_keyword, is_valid_name, pascal_case, prelude_collision, snake_case};
use crate::render::render;

/// The minimum password length that the generated tests assert. It is the bound of the
/// library input structs (`onrush::auth::input`), not a value of the generated code.
const PASSWORD_MIN_LEN: usize = 12;

// The two umbrella features the generated code needs turned on: `auth` for the
// auth primitives (`onrush::auth`), and `mailer` for the reset/confirmation
// email (`onrush::mailer`). Both are extensions of the single `onrush`
// dependency rather than crates of their own, so the generator enables a
// feature on the manifest's existing `onrush` line — see
// `ensure_umbrella_feature`.

/// The `serde` dependency line the passkeys JSON routes need
/// (`#[derive(serde::Deserialize/Serialize)]` on the ceremony request/response
/// bodies, plus axum's `Json` extractor) — an ordinary, **non-optional**
/// dependency, added unconditionally whether or not the app ever turns the
/// `passkeys` feature on (see [`cmd_gen_auth`] for why: making it optional,
/// gated behind the feature via `dep:serde`, has two failure modes that
/// unconditional avoids outright — (1) an app that *already* depends on serde
/// for something else (nearly every non-trivial rush app does) gets a
/// manifest `ensure_dependency` correctly leaves alone as already
/// `Present` — which then fails to parse, because `dep:serde` requires
/// `serde` to be declared `optional = true` and an app's existing serde
/// dependency almost never is; and (2), even on a fresh scaffold, a *later*
/// generator emitting plain `use serde::…` (`rush gen job`, for instance)
/// would only compile with `--features passkeys` on, because an optional
/// dependency that no *enabled* feature activates isn't linked at all).
/// serde is common and cheap enough that always depending on it is the
/// simpler, safer choice. Matches the workspace's own
/// `serde = { version = "1", features = ["derive"] }` pin (see the root
/// Cargo.toml) — no `optional = true`.
fn passkeys_serde_dep_line() -> String {
    r#"serde = { version = "1", features = ["derive"] }"#.to_string()
}

/// The three `[dev-dependencies]` the generated MFA *tests* need to compute a
/// TOTP code the way an authenticator app would (RFC 6238 over HMAC-SHA1) —
/// nothing in the generated application code needs any of these; only the
/// tests, standing in for the phone. Versions mirror onrush-auth's own
/// `Cargo.toml` (see its comments for why: `hmac`'s digest major must match
/// `sha1`'s, and both are already resolved transitively via onrush-auth, so
/// this is a direct edge onto crates already in the build, not new ones).
const MFA_TEST_DEPS: &[(&str, &str)] = &[
    ("hmac", "hmac = \"0.13\""),
    ("sha1", "sha1 = \"0.11\""),
    ("data-encoding", "data-encoding = \"2\""),
];

/// The auth controller struct name: `User` → `UserAuthController` (singular — auth
/// isn't a RESTful collection, so no pluralizing like `controller_name`).
pub fn auth_controller_name(name: &str) -> String {
    format!("{}AuthController", pascal_case(&snake_case(name)))
}

/// The ejected handlers' type: `User` → `UserAuth` (`rush eject auth --controller`).
pub fn auth_handlers_name(name: &str) -> String {
    format!("{}Auth", pascal_case(&snake_case(name)))
}

/// The ejected handlers of the auth router, as app code (`rush eject auth --controller`).
/// `model_path` is the path that the file imports the model from
/// (`crate::resources::user::User`).
#[cfg(test)]
pub fn auth_handlers_source(name: &str, model_path: &str) -> String {
    auth_handlers_source_with(name, model_path, true)
}

/// `auth_handlers_source` for a registration mode: `open_registration` is `false` for an app
/// whose router mount closes `/register` (`Registration::Closed` or `InviteOnly`).
pub fn auth_handlers_source_with(name: &str, model_path: &str, open_registration: bool) -> String {
    render(
        include_str!("../templates/auth_handlers.rs.in"),
        &[
            ("STRUCT_NAME", &pascal_case(name)),
            ("SINGULAR", &snake_case(name)),
            ("MODEL_PATH", model_path),
            ("PURPOSE_PREFIX", &token_purpose_prefix(&pascal_case(name))),
            ("HANDLERS", &auth_handlers_name(name)),
            ("CONTROLLER", &auth_controller_name(name)),
            (
                "OPEN_REGISTRATION",
                if open_registration { "true" } else { "false" },
            ),
        ],
    )
}

/// The model part of the library's default token purposes (`{model}.password_reset`): the
/// `snake` of `onrush-auth/src/router.rs`, byte for byte. It is not [`snake_case`]: `RUser` is
/// `ruser` here and `r_user` there. The ejected handlers must issue and accept the same purposes
/// as the router, or every link in an inbox stops working at the eject.
pub fn token_purpose_prefix(struct_name: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for c in struct_name.chars() {
        if c == '-' || c == ' ' {
            out.push('_');
            prev_lower = false;
        } else if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(c);
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    out
}

/// Turn the app crate's import name (`my_app`) into a human-friendly display
/// string (`My App`) — used as the default MFA issuer, the label an
/// authenticator app shows next to the account. The crate name is the only
/// "app name" a generator has to work with; it's a starting point, not
/// meant to be the last word (the generated const is easy to hand-edit).
fn humanize_app_name(app_crate: &str) -> String {
    app_crate
        .split(['_', '-'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Who may create an account in the generated app (`--registration`, ADR 0031).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Registration {
    /// `/register` is open (the default).
    #[default]
    Open,
    /// No sign-up route. Accounts come from code.
    Closed,
    /// No sign-up route. A signed link that a user mails creates the account.
    Invite,
}

impl Registration {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            "invite" => Ok(Self::Invite),
            other => Err(format!(
                "--registration: unknown mode {other:?}; use `open`, `closed` or `invite`"
            )),
        }
    }

    /// The variant of `onrush::auth::Registration` that the generated mount names.
    pub(crate) fn variant(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Closed => "Closed",
            Self::Invite => "InviteOnly",
        }
    }
}

/// Take `--registration <mode>` (or `--registration=<mode>`) out of `args`.
fn extract_registration_flag(args: &[String]) -> Result<(Registration, Vec<String>), String> {
    let mut found: Option<Registration> = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "--registration" {
            Some(iter.next().map(String::as_str).ok_or_else(|| {
                "`--registration` needs a value: `open`, `closed` or `invite`".to_string()
            })?)
        } else {
            arg.strip_prefix("--registration=")
        };
        match value {
            Some(value) => {
                if found.is_some() {
                    return Err("`--registration` given more than once".to_string());
                }
                found = Some(Registration::parse(value)?);
            }
            None => rest.push(arg.clone()),
        }
    }
    Ok((found.unwrap_or_default(), rest))
}

/// `rush gen auth [Name]` — validate, detect the app, generate, wire, explain.
pub fn cmd_gen_auth(args: &[String]) -> Result<(), String> {
    cmd_gen_auth_at(args, crate::find_app_root)
}

/// [`cmd_gen_auth`] with the app root supplied (tests pass a temp dir).
pub(crate) fn cmd_gen_auth_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<std::path::PathBuf, String>,
) -> Result<(), String> {
    if crate::wants_help(args) {
        print_auth_help();
        return Ok(());
    }
    crate::reject_json_flag(args, "auth")?;
    let (upgrade, args) = crate::wiring::take_flag(args, "--upgrade");
    if upgrade {
        // A report only: `--dry-run` is accepted and changes nothing, since nothing is written.
        let (_, args) = crate::wiring::take_flag(&args, "--dry-run");
        return upgrade_report(&args, find_root);
    }
    let (dry, args) = crate::wiring::take_flag(&args, "--dry-run");
    if dry {
        return crate::dry_run("auth", find_root, |root| cmd_gen_auth_at(&args, root));
    }
    let (id_flag, args) = crate::idkind::extract_id_flag(&args)?;
    let (registration, args) = extract_registration_flag(&args)?;
    let name = args.first().map(String::as_str).unwrap_or("User");
    if args.len() > 1 {
        return Err(format!(
            "`rush gen auth` takes only a resource name (default \"User\"), `--id uuid|i64`, `--registration open|closed|invite` and `--dry-run`; unexpected argument {:?}.\n       \
             The email + password_hash fields are fixed — add more fields to the generated resource afterwards.",
            args[1]
        ));
    }
    // The same guards as `gen resource`: the name lands in generated Rust
    // (module/struct/import paths), so it must be a plain, non-keyword,
    // non-prelude-shadowing identifier.
    if !is_valid_name(name) {
        return Err(format!(
            "invalid resource name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    if is_rust_keyword(name) {
        return Err(format!(
            "{name:?} is a Rust keyword, so the generated module/struct wouldn't compile; pick another resource name"
        ));
    }
    if let Some(collision) = prelude_collision(name) {
        return Err(format!(
            "resource name {name:?} collides with `onrush::prelude::{collision}` — the generated controller would shadow it and fail to compile; pick another name (e.g. \"User\")"
        ));
    }

    // Generators only run inside an onrush app, writing relative to its root.
    let root = find_root()?;
    let app_crate = app_crate_name(&root).ok_or_else(|| {
        "could not read the package name from Cargo.toml at the app root — the generated \
         tests import the app crate (`my_app::build_app`), so a `[package] name = \"…\"` \
         entry is required"
            .to_string()
    })?;

    // `--id`, then `[package.metadata.onrush] id`, then uuid: the user's key type, which
    // the recovery-code and passkey tables' `user_id` columns follow. Both key types run on
    // SQLite and PostgreSQL.
    let (id, database) = crate::idkind::resolve_app(id_flag, &root)?;

    let singular = snake_case(name);
    let struct_name = pascal_case(name);
    let controller = auth_controller_name(name);
    let files = crate::generators::for_database(
        generate_auth_with(name, &app_crate, id, registration),
        id,
        database,
    );

    // Idempotence: a re-run finds everything in place and refuses with one clear
    // message (a *partial* collision is refused by `write_files`' pre-flight, which
    // names the first existing file and writes nothing). When the existing files
    // came from an *older* `rush gen auth` (no reset/confirmation columns), the
    // refusal carries the manual upgrade recipe instead.
    if files.iter().all(|(path, _)| root.join(path).exists()) {
        return Err(regenerate_refusal(&root, name, &files));
    }
    let edits = crate::wiring::auth_edits_with(&singular, &struct_name, &controller, registration);
    crate::write_files(&root, &files)?;
    crate::ensure_test_helper(&root, database, &app_crate)?;
    crate::fill_signed_in_client(&root, &app_crate, &singular, &struct_name);

    // Register the new modules in the scaffold's mod roots (best-effort, like
    // `gen resource`) so the files compile in without manual edits.
    let registered_modules = crate::register_module(
        &root.join("src/resources/mod.rs"),
        &format!("pub mod {singular};"),
    ) && (registration != Registration::Invite
        || crate::register_module(&root.join("src/resources/mod.rs"), "pub mod invite;"))
        && crate::register_module(
            &root.join("src/controllers/mod.rs"),
            &format!("pub mod {singular}_auth_controller;"),
        );

    // The generated code uses `onrush::auth` (primitives) and `onrush::mailer`
    // (reset/confirmation email); turn both features on in Cargo.toml when we can
    // do so safely (extend the `onrush` dependency's features list), otherwise
    // fall back to printed instructions. The generated *tests* also need three
    // [dev-dependencies] (hmac/sha1/data-encoding) to compute a TOTP code the way
    // an authenticator app would — see `MFA_TEST_DEPS`.
    // The route declarations, the controller mount and the session-revocation install
    // go in at the lib.rs anchors; the steps below are printed only for the ones whose
    // anchor is missing.
    let report = crate::wiring::run(&root, edits, true)?;
    let auth_dep = ensure_umbrella_feature(&root, "auth");
    let mailer_dep = ensure_umbrella_feature(&root, "mailer");
    let mfa_test_deps: Vec<(AuthDep, &str, &str)> = MFA_TEST_DEPS
        .iter()
        .map(|(krate, line)| (ensure_dev_dependency(&root, krate, line), *krate, *line))
        .collect();
    // Passkeys (onrush::auth::passkey — the `passkeys` cargo feature, off by
    // default): declared for the app to opt into whenever it likes, never
    // forcing `webauthn-rs` into a build that never asks for it — see the
    // printed recipe below for the one thing this CANNOT auto-wire (the
    // `#[cfg(feature = "passkeys")]` resource registration and the boot-time
    // `Webauthn` config, both of which touch `build_app`'s actual code, not
    // just its manifest).
    //
    // `serde` (the passkeys JSON routes' `#[derive(Deserialize/Serialize)]`)
    // is added as an ordinary, always-on dependency — deliberately NOT gated
    // behind the feature via `dep:serde`. See `passkeys_serde_dep_line`'s doc
    // for why: `dep:serde` requires `serde` to be declared `optional = true`,
    // and `ensure_dependency` correctly leaves an *existing* serde dependency
    // untouched (never risking a rewrite) — on the very common app that
    // already depends on serde non-optionally for something else, `passkeys
    // = [.., "dep:serde"]` would then fail to parse the manifest at all, with
    // the feature off, for every build. Depending on serde unconditionally
    // sidesteps that trap in both directions.
    let passkeys_feature = ensure_feature(&root, "passkeys", &["onrush/auth-passkeys"]);
    let serde_dep = ensure_dependency(&root, "serde", &passkeys_serde_dep_line());
    // The generated controller logs mail failures through `tracing`.
    let tracing_dep = ensure_dependency(&root, "tracing", r#"tracing = "0.1""#);
    // argon2 hashes passwords (blake2 is its inner hash): both are slow when unoptimised.
    let hash_opt = [
        ensure_dev_opt_level(&root, "argon2"),
        ensure_dev_opt_level(&root, "blake2"),
    ];

    println!("\x1b[32mGenerated\x1b[0m password authentication for {struct_name}:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    if registered_modules {
        println!("  ~ src/resources/mod.rs, src/controllers/mod.rs (registered modules)");
    }
    for line in report.summary_lines() {
        println!("{line}");
    }
    // Every Cargo.toml change, one line each, with the reason.
    for (dep, feature, why) in [
        (
            auth_dep,
            "the `auth` feature of onrush",
            "the router, sessions and two-factor",
        ),
        (
            mailer_dep,
            "the `mailer` feature of onrush",
            "reset and confirmation emails",
        ),
    ] {
        if dep == AuthDep::Added {
            println!("  ~ Cargo.toml: enabled {feature} ({why})");
        }
    }
    for (dep, krate, _) in &mfa_test_deps {
        if *dep == AuthDep::Added {
            println!(
                "  ~ Cargo.toml: added `{krate}` under [dev-dependencies] (tests/{singular}_auth.rs computes a TOTP code with it)"
            );
        }
    }
    if passkeys_feature == AuthDep::Added {
        println!(
            "  ~ Cargo.toml: added the optional `passkeys` feature (off until you turn it on)"
        );
    }
    if hash_opt.contains(&AuthDep::Added) {
        println!(
            "  ~ Cargo.toml: added `[profile.dev.package.argon2]` and `blake2` with opt-level = 3 (unoptimised password hashing makes the auth tests about 7 times slower)"
        );
    }
    if hash_opt.contains(&AuthDep::Manual) {
        // A workspace member: cargo reads profiles from the workspace root only.
        let at = workspace_root_above(&root)
            .map(|r| r.join("Cargo.toml").display().to_string())
            .unwrap_or_else(|| "Cargo.toml".to_string());
        println!(
            "  ! the auth tests run about 7 times slower without optimised password hashing. Add to {at} (cargo reads profiles at the workspace root only):"
        );
        println!("        [profile.dev.package.argon2]\n        opt-level = 3");
        println!("        [profile.dev.package.blake2]\n        opt-level = 3");
    }
    if tracing_dep == AuthDep::Added {
        println!(
            "  ~ Cargo.toml: added `tracing` (the handlers of `rush eject auth --controller` log mail failures with it)"
        );
    }
    if serde_dep == AuthDep::Added {
        println!("  ~ Cargo.toml: added `serde` (the JSON routes of the `passkeys` feature)");
    }

    // The printed recipe must compile verbatim: dependencies, module declarations
    // (when the scaffold roots are absent), imports, repo registration, the mount.
    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    // Only the steps that could not be done automatically are printed, each in a few lines.
    // The reasons and the options live in docs/src/authentication.md.
    let manual = auth_dep == AuthDep::Manual
        || mailer_dep == AuthDep::Manual
        || mfa_test_deps
            .iter()
            .any(|(dep, ..)| *dep == AuthDep::Manual)
        || tracing_dep == AuthDep::Manual
        || !registered_modules
        || !report.wired("router")
        || !report.wired("mount")
        || !report.wired("revocation")
        || !report.wired("login-page")
        || !report.wired("actor-model")
        || !report.wired("declare");
    if manual {
        println!("\nStill to do by hand ({wiring_file}):");
    }
    if auth_dep == AuthDep::Manual || mailer_dep == AuthDep::Manual {
        let missing: Vec<&str> = [(auth_dep, "auth"), (mailer_dep, "mailer")]
            .into_iter()
            .filter(|(dep, _)| *dep == AuthDep::Manual)
            .map(|(_, feature)| feature)
            .collect();
        println!(
            "  • enable the onrush features {} on your `onrush` dependency in Cargo.toml:",
            missing.join(" + ")
        );
        println!(
            "        onrush = {{ git = \"https://github.com/onrush-rs/onrush\", rev = \"{}\", features = [{}] }}",
            crate::generators::release_revision(),
            missing
                .iter()
                .map(|f| format!("\"{f}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if mfa_test_deps
        .iter()
        .any(|(dep, ..)| *dep == AuthDep::Manual)
    {
        println!(
            "  • add the crates that tests/{singular}_auth.rs uses for a TOTP code, under [dev-dependencies]:"
        );
        for (dep, _krate, line) in &mfa_test_deps {
            if *dep == AuthDep::Manual {
                println!("        {line}");
            }
        }
    }
    if tracing_dep == AuthDep::Manual {
        println!("  • add the dependency the controller logs through: tracing = \"0.1\"");
    }
    if !registered_modules {
        println!("  • declare the generated modules (top of {wiring_file}):");
        println!("        mod resources {{ pub mod {singular}; }}");
        if registration == Registration::Invite {
            println!("        mod resources {{ pub mod invite; }}");
        }
        println!("        mod controllers {{ pub mod {singular}_auth_controller; }}");
    }
    if !report.wired("router") {
        println!("  • mount the auth router inside the browser pipeline (session + CSRF):");
        match registration {
            Registration::Open => {
                println!("        .merge(onrush::auth::routes::<{struct_name}>())");
            }
            Registration::Closed => {
                println!("        let auth = onrush::auth::AuthConfig::new()");
                println!("            .registration(onrush::auth::Registration::Closed);");
                println!("        .merge(onrush::auth::routes_with::<{struct_name}>(auth))");
            }
            Registration::Invite => {
                println!("        let auth = onrush::auth::AuthConfig::new()");
                println!("            .registration(onrush::auth::Registration::InviteOnly);");
                println!(
                    "        .merge(onrush::auth::routes_with::<{struct_name}>(auth.clone()))"
                );
                println!(
                    "        .merge(onrush::auth::invite_routes_with::<{struct_name}, crate::resources::invite::Invite>(auth))"
                );
            }
        }
    }
    if !report.wired("mount") {
        println!("  • import and mount the controller (sample pages and the two-factor routes),");
        println!("    inside the browser pipeline:");
        println!("        use crate::controllers::{singular}_auth_controller::{controller};");
        println!("        .merge({controller}::routes())");
    }
    if !report.wired("revocation") {
        println!("  • install \"log out everywhere\" right after `Onrush::new(config, repo)`:");
        println!("        use crate::resources::{singular}::{struct_name};");
        println!(
            "        .manage(onrush::auth::SessionRevocationVerifier::<{struct_name}>::shared())"
        );
        println!("    tests/{singular}_auth.rs fails until this line is in place.");
    }
    if !report.wired("actor-model") {
        println!("  • name the user model where you build the repo (`connect_repo`), so the boot");
        println!("    knows who History and owner columns name:");
        println!("        .actor_model::<{struct_name}>()");
    }
    if !report.wired("login-page") {
        println!("  • send an anonymous browser on a derived page to the login page:");
        println!("        .manage(onrush::auth::login_page::<{struct_name}>())");
    }
    if !report.wired("declare") {
        println!(
            "  • add these to `onrush::routes! {{ ... }}` (the app does not compile without them):"
        );
        let register = if registration == Registration::Open {
            "\"/register\", "
        } else {
            ""
        };
        println!("        declare {register}\"/login\", \"/logout\", \"/password/reset\",");
        println!(
            "            \"/password/reset/{{token}}\", \"/confirm/{{token}}\", \"/confirm\", \"/mfa/enroll\","
        );
        println!(
            "            \"/mfa/enroll/confirm\", \"/mfa/challenge\", \"/mfa/disable\", \"/dashboard\","
        );
        println!("            \"/settings/security\",");
        println!(
            "            \"/mfa/passkeys\", \"/mfa/passkeys/register\", \"/mfa/passkeys/register/begin\","
        );
        println!("            \"/mfa/passkeys/register/finish\", \"/mfa/passkeys/{{id}}/rename\",");
        println!("            \"/mfa/passkeys/{{id}}/remove\", \"/mfa/challenge/passkey/begin\",");
        if registration == Registration::Invite {
            println!(
                "            \"/mfa/challenge/passkey/finish\", \"/password/change\", \"/sessions/revoke\","
            );
            println!("            \"/invite\", \"/invite/{{token}}\", \"/invite/accept\";");
        } else {
            println!(
                "            \"/mfa/challenge/passkey/finish\", \"/password/change\", \"/sessions/revoke\";"
            );
        }
    }
    if passkeys_feature == AuthDep::Manual || serde_dep == AuthDep::Manual {
        println!("  • (optional) add the `passkeys` feature and a serde dependency to Cargo.toml:");
        if passkeys_feature == AuthDep::Manual {
            println!(r#"        [features]  passkeys = ["onrush/auth-passkeys"]"#);
        }
        if serde_dep == AuthDep::Manual {
            println!("        [dependencies]  {}", passkeys_serde_dep_line());
        }
    }
    match registration {
        Registration::Open => {}
        Registration::Closed => {
            println!("\nRegistration is closed: the router has no /register route and the login");
            println!("page has no link to it. Create accounts in code (`src/bin/seed.rs`) with");
            println!("`onrush::auth::actions::run_register::<{struct_name}>`.");
        }
        Registration::Invite => {
            println!("\nRegistration is by invitation only: the router has no /register route.");
            println!(
                "  • A signed-in user opens /invite, enters an address and the router mails a"
            );
            println!("    single-use link. The link creates the account (`accept_invite`).");
            println!(
                "  • The policy of `invite` in src/resources/invite.rs refuses EVERY user. Edit it"
            );
            println!("    to allow a role, and judge a role that the invitation grants in a");
            println!("    `#[policy(create)]` (a cashier must not invite a manager).");
            println!("  • Nobody can sign in on a new database. Create the first account in");
            println!(
                "    `src/bin/seed.rs` with `onrush::auth::actions::run_register::<{struct_name}>`."
            );
            println!("  • To list and withdraw invitations, add to `routes!`:");
            println!(
                "        resources \"/invites\" => derived crate::resources::invite::Invite {{ actions revoke; }};"
            );
        }
    }
    println!("\nGood to know:");
    println!(
        "  • Email is optional. With no mailer, reset and confirmation links go to the server"
    );
    println!(
        "    log in dev (look for `==> [{singular} auth]`). `rush gen mailer <Name>` sends real mail."
    );
    println!(
        "  • Passkeys are off by default (cargo feature `passkeys`). The boot wiring, and what"
    );
    println!("    to check before you turn them off again, are in the authentication chapter.");
    println!(
        "  • The authenticator app shows MFA_ISSUER; edit it in {singular}_auth_controller.rs."
    );
    println!(
        "  Details: docs/src/authentication.md (\"One command\", \"Passkeys: turn the feature on\")."
    );
    if let Some(note) = primed_sign_in_note(&root) {
        println!("\n{note}");
        println!(
            "{}",
            primed_sign_in_recipe(&app_crate, &singular, &struct_name)
        );
    }
    crate::print_migration_reminder_for(
        &root,
        &format!("the tables of `{struct_name}` and its recovery codes do"),
        &format!("{singular}_auth"),
    );
    println!("\nThen:");
    println!("  cargo test    # tests/{singular}_auth.rs drives register → login, password reset,");
    println!("                # email confirmation, two-factor enrollment + challenge, and both");
    println!("                # rate limiters end to end");
    if registration == Registration::Open {
        println!("  cargo run     # then open http://localhost:4321/register");
    } else {
        println!("  cargo run     # then open http://localhost:4321/login");
    }
    Ok(())
}

/// A note naming every `tests/*_crud.rs` and `tests/*_api.rs` that signs in with a primed
/// `client.log_in(..)` (an actor-owned `rush gen resource`, HTML or `--json`, made before
/// auth existed). Once `gen auth` wires
/// `SessionRevocationVerifier` a session with no account behind it is refused, so those
/// tests turn into 401s until their `sign_in` registers a real owner. `None` when no
/// test file does.
pub(crate) fn primed_sign_in_note(root: &Path) -> Option<String> {
    let mut files: Vec<String> = std::fs::read_dir(root.join("tests"))
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with("_crud.rs") || n.ends_with("_api.rs"))
        .filter(|n| {
            std::fs::read_to_string(root.join("tests").join(n))
                .is_ok_and(|s| s.contains("client.log_in("))
        })
        .map(|n| format!("tests/{n}"))
        .collect();
    if files.is_empty() {
        return None;
    }
    files.sort();
    let many = files.len() > 1;
    Some(format!(
        "note: {} sign{} in with a primed `client.log_in(..)`, so no account stands behind the \
         session. The app now checks sessions against real accounts, so {} will get a 401: \
         replace the `log_in` in the `sign_in` helper with a `client.log_in_new(..)` sign-in (what \
         the tests `rush gen resource` writes from now on do), or regenerate {}.",
        files.join(", "),
        if many { "" } else { "s" },
        if many { "they" } else { "it" },
        if many { "them" } else { "it" },
    ))
}

/// The code that replaces a primed `sign_in` helper (see [`primed_sign_in_note`]): the helper
/// that `rush gen resource` writes for an app with accounts, and the `.await` its calls need.
pub(crate) fn primed_sign_in_recipe(app_crate: &str, singular: &str, struct_name: &str) -> String {
    format!(
        "  In each file, replace `fn sign_in` with this helper:\n\n    \
         async fn sign_in(client: &TestClient, n: u8) {{\n        \
         type User = {app_crate}::resources::{singular}::{struct_name};\n        \
         let email = format!(\"owner{{n}}@example.test\");\n        \
         client\n            \
         .log_in_new(\n                \
         onrush::prelude::Changeset::<User>::new()\n                    \
         .put(User::EMAIL, email)\n                    \
         .put(User::PASSWORD_HASH, \"not-a-real-hash\".to_string()),\n            \
         )\n            \
         .await;\n    \
         }}\n\n  \
         Then add `.await` to each `sign_in(..)` call, and drop `use onrush::prelude::*;` if\n  \
         nothing else uses it. A row that the test makes for owner `n` (`Actor::user(..)` with\n  \
         a made-up id) must name that account: read it with\n  \
         `state.repo().find_by(User::EMAIL, ..)`."
    )
}

/// The message a re-run gets when every generated file already exists: a plain
/// refusal — or, if `src/resources/<name>.rs` predates the password-reset /
/// confirmation columns, the manual **upgrade recipe** (the new columns, the
/// trait impl, and the migration note), since deleting and regenerating would
/// discard the user's edits and silently changing their resource is not ours to do.
fn regenerate_refusal(root: &Path, name: &str, files: &[(String, String)]) -> String {
    let singular = snake_case(name);
    let struct_name = pascal_case(name);
    let file_list = files
        .iter()
        .map(|(p, _)| p.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let resource_file = format!("src/resources/{singular}.rs");
    let existing = fs::read_to_string(root.join(&resource_file)).ok();
    let missing_reset = existing
        .as_deref()
        .map(|src| !src.contains("password_reset_token_digest"))
        .unwrap_or(false);
    let missing_revocation = existing
        .as_deref()
        .map(|src| !src.contains("auth_version"))
        .unwrap_or(false);
    let missing_mfa = existing
        .as_deref()
        .map(|src| !src.contains("totp_secret_encrypted"))
        .unwrap_or(false);
    let missing_passkeys = existing
        .as_deref()
        .map(|src| !src.contains("webauthn_reg_state"))
        .unwrap_or(false);
    if !missing_reset && !missing_revocation && !missing_mfa && !missing_passkeys {
        return format!(
            "auth for {struct_name} is already generated ({file_list} all exist) — delete those files first to regenerate.\n       \
             For an app from an older `rush gen auth`, `rush gen auth --upgrade {struct_name}` prints the steps to the library router."
        );
    }
    let recovery_struct_name = format!("{struct_name}RecoveryCode");
    // Steps 1-3 (reset/confirm columns, revocation) are unconditional; MFA and
    // passkeys each claim the next free number only when actually missing, so
    // an app upgrading straight from "no MFA at all" sees …4, 5, 6, 7 while one
    // that already has TOTP but predates passkeys sees …4, 5 (passkeys takes
    // the slot MFA would have, not a fixed "5").
    let mut next_step = 4;
    let mfa_step_no = missing_mfa.then(|| {
        let n = next_step;
        next_step += 1;
        n
    });
    let passkeys_step_no = missing_passkeys.then(|| {
        let n = next_step;
        next_step += 1;
        n
    });
    let migrate_no = next_step;
    let regen_no = next_step + 1;
    let mfa_step = if let Some(n) = mfa_step_no {
        format!(
            "\n\n  \
             {n}. for two-factor authentication (onrush::auth::mfa), add the four columns:\n\n         \
             #[rush(private)]\n         \
             pub totp_secret_encrypted: Option<String>,\n         \
             #[rush(private)]\n         \
             pub totp_pending_secret_encrypted: Option<String>,\n         \
             #[rush(private)]\n         \
             pub totp_verified_at: Option<i64>,\n         \
             #[rush(private)]\n         \
             pub totp_last_used_step: Option<i64>,\n\n     \
             …the trait impls next to AuthUser:\n\n         \
             impl onrush::auth::mfa::MfaUser for {struct_name} {{\n             \
             fn account_label(&self) -> Option<String> {{ Some(self.email.clone()) }}\n         \
             }}\n         \
             impl onrush::auth::mfa::TotpUser for {struct_name} {{\n             \
             fn totp_secret_encrypted(&self) -> Option<&str> {{ self.totp_secret_encrypted.as_deref() }}\n             \
             fn totp_pending_secret_encrypted(&self) -> Option<&str> {{ self.totp_pending_secret_encrypted.as_deref() }}\n             \
             fn totp_verified_at(&self) -> Option<i64> {{ self.totp_verified_at }}\n             \
             fn totp_last_used_step(&self) -> Option<i64> {{ self.totp_last_used_step }}\n         \
             }}\n\n     \
             …and a dedicated {recovery_struct_name} resource (see onrush::auth::mfa's\n     \
             `RecoveryCodeRecord` doc for its four columns and trait impl). It needs no\n     \
             wiring: `register_all()` on the repo builder picks it up like any other model."
        )
    } else {
        String::new()
    };
    let passkeys_step = if let Some(n) = passkeys_step_no {
        format!(
            "\n\n  \
             {n}. OPTIONAL — for WebAuthn passkeys as a SECOND kind of second factor (behind\n     \
             the `passkeys` cargo feature, off by default — see onrush::auth::passkey's docs,\n     \
             especially \"The cross-factor gate\"), add four more columns, all cfg-gated so a\n     \
             build without the feature carries none of them:\n\n         \
             #[cfg(feature = \"passkeys\")]\n         \
             #[rush(private)]\n         \
             pub webauthn_reg_state: Option<String>,\n         \
             #[cfg(feature = \"passkeys\")]\n         \
             #[rush(private)]\n         \
             pub webauthn_reg_state_expires_at: Option<i64>,\n         \
             #[cfg(feature = \"passkeys\")]\n         \
             #[rush(private)]\n         \
             pub webauthn_auth_state: Option<String>,\n         \
             #[cfg(feature = \"passkeys\")]\n         \
             #[rush(private)]\n         \
             pub webauthn_auth_state_expires_at: Option<i64>,\n\n     \
             …a cfg-gated `impl onrush::auth::passkey::WebauthnUser for {struct_name} {{}}` (see\n     \
             that trait's doc for its four accessor methods), and a dedicated, also cfg-gated\n     \
             `{struct_name}Passkey` resource implementing `onrush::auth::passkey::PasskeyRecord` —\n     \
             a fresh scaffold's generated src/resources/{singular}.rs is the exact reference shape\n     \
             to copy from. THE ROUTE SIDE — the cross-factor gate that is what makes this safe\n     \
             to enable at all — is NOT something to hand-patch: mount `passkey_routes_with` (the\n     \
             generated controller does) rather than writing the gate yourself; a hand-written\n     \
             predicate that gets it wrong is exactly the authentication bypass this feature exists\n     \
             to close, reopened."
        )
    } else {
        String::new()
    };
    format!(
        "auth for {struct_name} is already generated ({file_list} all exist), by an older `rush gen auth` —\n       \
         the {struct_name} resource predates some columns this version generates. Refusing to overwrite\n       \
         your files. To upgrade by hand:\n\n  \
         1. add any missing columns to {resource_file} (all `#[rush(private)]`):\n\n         \
         #[rush(private)]\n         \
         pub confirmed_at: Option<i64>,\n         \
         #[rush(private)]\n         \
         pub password_reset_token_digest: Option<String>,\n         \
         #[rush(private)]\n         \
         pub password_reset_sent_at: Option<i64>,\n         \
         #[rush(private)]\n         \
         pub auth_version: Option<i64>,          // session revocation (M-38)\n\n  \
         2. implement the traits next to AuthUser, and add the revocation opt-in:\n\n         \
         impl onrush::auth::ConfirmableUser for {struct_name} {{\n             \
         fn confirmed_at(&self) -> Option<i64> {{ self.confirmed_at }}\n         \
         }}\n         \
         // inside `impl AuthUser`:\n         \
         fn auth_version(&self) -> i64 {{ self.auth_version.unwrap_or(0) }}\n\n  \
         3. stamp the version at login so revocation works: replace `session.log_in(user.id)`\n     \
         with `session.log_in_revocable(user.id, user.auth_version())`.{mfa_step}{passkeys_step}\n\n  \
         {migrate_no}. migrate the database: in dev, delete the *.db file (sync_schema recreates it);\n     \
         with managed migrations, `rush db diff add_{singular}_auth_columns` then `rush db migrate`.\n\n  \
         {regen_no}. for the new flows (password reset, /confirm, change password, two-factor enrollment +\n     \
         challenge, passkeys, rate-limited login), regenerate the resource, controller and tests: delete\n     \
         the generated files and re-run `rush gen auth`, then re-apply your customizations. To keep your\n     \
         files instead, `rush gen auth --upgrade {struct_name}` prints the steps to the library router."
    )
}

/// The account actions that the router runs, in the order of the generated block.
const ROUTER_ACTIONS: [&str; 5] = [
    "register",
    "confirm_email",
    "reset_password",
    "change_password",
    "revoke_sessions",
];

/// The `#[onrush::actions]` block of a fresh `gen auth` resource, for the recipe.
fn fresh_actions_block(name: &str) -> String {
    let src = auth_resource_source(name, IdKind::Uuid);
    let start = src.find("#[onrush::actions]").unwrap_or(0);
    let end = src[start..]
        .find("\n}\n")
        .map_or(src.len(), |i| start + i + 3);
    src[start..end].to_string()
}

/// `rush gen auth --upgrade [Name]`: what an app from an older `rush gen auth` changes to use the
/// library router. It reads the app and writes nothing.
fn upgrade_report(
    args: &[String],
    find_root: impl FnOnce() -> Result<std::path::PathBuf, String>,
) -> Result<(), String> {
    let (_, args) = crate::idkind::extract_id_flag(args)?;
    let name = args.first().map(String::as_str).unwrap_or("User");
    if args.len() > 1 {
        return Err(format!(
            "`rush gen auth --upgrade` takes only a resource name (default \"User\"); unexpected argument {:?}",
            args[1]
        ));
    }
    if !is_valid_name(name) {
        return Err(format!(
            "invalid resource name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    let root = find_root()?;
    let singular = snake_case(name);
    let struct_name = pascal_case(name);
    let resource_file = format!("src/resources/{singular}.rs");
    let controller_file = format!("src/controllers/{singular}_auth_controller.rs");
    let Ok(resource) = fs::read_to_string(root.join(&resource_file)) else {
        return Err(format!(
            "no auth resource {struct_name}: {resource_file} does not exist. `rush gen auth \
             {struct_name}` generates it, already on the router"
        ));
    };
    let read = |rel: &str| fs::read_to_string(root.join(rel)).unwrap_or_default();
    let controller = read(&controller_file);
    let wiring = format!("{}{}", read("src/lib.rs"), read("src/main.rs"));
    let model = format!("crate::resources::{singular}::{struct_name}");

    let mut steps: Vec<String> = Vec::new();
    let missing_columns: Vec<&str> = [
        "confirmed_at",
        "password_reset_token_digest",
        "password_reset_sent_at",
        "auth_version",
    ]
    .into_iter()
    .filter(|c| !resource.contains(c))
    .collect();
    if !missing_columns.is_empty() {
        steps.push(format!(
            "{resource_file} lacks the columns {}. Run `rush gen auth {struct_name}` (it \
             refuses, and prints the recipe for the columns), and do that first.",
            missing_columns.join(", ")
        ));
    }
    let missing_actions: Vec<&str> = ROUTER_ACTIONS
        .into_iter()
        .filter(|a| !resource.contains(&format!("fn {a}(")))
        .collect();
    if !missing_actions.is_empty() {
        let mut step = format!(
            "{resource_file}: declare the account actions that the router runs (missing: {}). \
             Add the import and the block below. Keep one `#[onrush::actions]` block for each \
             model: if the model has one, move these methods into it.\n\n        \
             use onrush::auth::{{actions as auth, input}};\n",
            missing_actions.join(", ")
        );
        for line in fresh_actions_block(name).lines() {
            step.push_str("\n        ");
            step.push_str(line);
        }
        steps.push(step.trim_end().to_string());
    }
    // `rush eject auth --controller` swapped the router mount for the app's own handlers. Those
    // serve the same paths, so a second mount of the router would panic at boot.
    let ejected = root
        .join(format!("src/controllers/{singular}_auth.rs"))
        .exists()
        && wiring.contains(&format!("{}::routes", auth_handlers_name(name)));
    if !ejected && !wiring.contains("auth::routes::<") && !wiring.contains("auth::routes_with::<") {
        steps.push(format!(
            "src/lib.rs: mount the router in the browser pipeline, beside the controller:\n\n        \
             .merge(onrush::auth::routes::<{model}>())"
        ));
    }
    let undeclared: Vec<&str> = ["/password/change", "/sessions/revoke", "/mfa/disable"]
        .into_iter()
        .filter(|p| !wiring.contains(&format!("\"{p}\"")))
        .collect();
    if !undeclared.is_empty() {
        steps.push(format!(
            "src/lib.rs: add {} to the `declare` list in `routes!`.",
            {
                let quoted: Vec<String> = undeclared.iter().map(|p| format!("\"{p}\"")).collect();
                match quoted.split_last() {
                    Some((last, rest)) if !rest.is_empty() => {
                        format!("{} and {last}", rest.join(", "))
                    }
                    _ => quoted.concat(),
                }
            }
        ));
    }
    let old_routes: Vec<&str> = [
        "/register",
        "/login",
        "/logout",
        "/password/reset",
        "/password/reset/{token}",
        "/confirm/{token}",
        "/confirm",
    ]
    .into_iter()
    .filter(|p| controller.contains(&format!(".route(\"{p}\"")))
    .collect();
    if !old_routes.is_empty() || controller.contains("consume_password_reset") {
        steps.push(format!(
            "{controller_file}: delete the handlers and the `.route(..)` lines that the router \
             now serves ({}), and the `consume_password_reset` call with them. Keep the \
             two-factor code and `dashboard`. Two mounts of one path panic at boot.",
            if old_routes.is_empty() {
                "the reset handler".to_string()
            } else {
                old_routes.join(", ")
            }
        ));
    }
    // Slice 5: the two-factor handlers moved into the library too. A slice-3 app still has
    // them in the controller (and no router mount of its own); a 0.24 app has them as well.
    let has_mfa_handlers = controller.contains("MfaRateLimiter")
        || controller.contains("fn mfa_enroll")
        || controller.contains(".route(\"/mfa/");
    if has_mfa_handlers {
        steps.push(format!(
            "{controller_file}: delete the two-factor handlers, `MfaRateLimiter`, `mfa_key`, the \
             passkey JSON handlers and their `.route(\"/mfa/..\")` lines. The library serves them. \
             Keep `MFA_ISSUER`, `dashboard` and `security_settings`, and mount \
             `onrush::auth::mfa_routes_with::<{struct_name}, {struct_name}RecoveryCode>(AuthConfig::new()\
             .mfa_issuer(MFA_ISSUER))` (with the `passkeys` feature: `passkey_routes_with::<{struct_name}, \
             {struct_name}RecoveryCode, {struct_name}Passkey>(..)` instead, never both). Re-export \
             `MAX_MFA_ATTEMPTS`, `MFA_LOCKOUT_MESSAGE` and `MFA_LOCKOUT_WINDOW` from \
             `onrush::auth::router`. `rush gen auth` prints the new controller in full."
        ));
        if !resource.contains("fn account_label(") {
            steps.push(format!(
                "{resource_file}: add `fn account_label(&self) -> Option<String> {{ \
                 Some(self.email.clone()) }}` to `impl onrush::auth::mfa::MfaUser`. The enrol page \
                 shows it in the authenticator app."
            ));
        }
        steps.push(
            "templates: the library renders the two-factor pages (`onrush:auth/mfa_*.html`, \
             `passkeys.html`, `passkey_register.html`). Delete templates/mfa_*.html. To change a \
             page, write templates/auth/<page>.html (`rush eject auth` copies them). A successful \
             second factor now cycles the session: store again what must survive it."
                .to_string(),
        );
    }
    if root.join("templates/form_page.html").exists() && !old_routes.is_empty() {
        steps.push(
            "templates: the router renders its own pages. Move your changes of the auth pages \
             to templates/auth/<page>.html (`rush eject auth` copies the built-in ones)."
                .to_string(),
        );
    }
    let tests_file = format!("tests/{singular}_auth.rs");
    if read(&tests_file).contains("routes_with_limiters") {
        steps.push(format!(
            "{tests_file}: the router replaces `routes_with_limiters`. Set limits with \
             `onrush::auth::routes_with::<{struct_name}>(AuthConfig::new()...)`, as the tests of \
             a fresh `rush gen auth` do, and expect the message \"should be at least 12 \
             character(s)\"."
        ));
    }

    if steps.is_empty() {
        println!("{struct_name} already uses the auth router: nothing to change.");
        return Ok(());
    }
    println!("To move {struct_name} to the library auth router (nothing was written):");
    for (n, step) in steps.iter().enumerate() {
        println!("\n  {}. {step}", n + 1);
    }
    println!(
        "\nThen run `cargo test`. The schema, the token purposes and the session keys do not \
         change,\nso links in an inbox keep working and nobody is logged out."
    );
    Ok(())
}

fn print_auth_help() {
    println!(
        "usage: rush gen auth [Name] [--id uuid|i64] [--registration open|closed|invite] [--dry-run]"
    );
    println!("       rush gen auth --upgrade [Name]");
    println!();
    println!("Generate the full password-authentication flow for a resource (default \"User\"),");
    println!("including TOTP two-factor authentication. The wiring goes into src/lib.rs at its");
    println!("`// rush:` anchors; --dry-run writes nothing and prints, as JSON, every path the");
    println!("run would create or modify and each anchored edit:");
    println!();
    println!("    src/resources/user.rs                     the resource: #[unique] email,");
    println!("                                              #[rush(private)] password_hash +");
    println!("                                              confirmation/reset/MFA columns;");
    println!("                                              AuthUser, ConfirmableUser, MfaUser");
    println!(
        "                                              and TotpUser impls; a UserRecoveryCode"
    );
    println!("                                              resource + RecoveryCodeRecord impl");
    println!("                                              the actions register, confirm_email,");
    println!("                                              reset_password, change_password and");
    println!("                                              revoke_sessions (one-line bodies that");
    println!("                                              call onrush::auth::actions)");
    println!("    src/controllers/user_auth_controller.rs   the issuer name, the mount of the");
    println!("                                              library two-factor routes (rate-");
    println!("                                              limited, session-cycling) and two");
    println!("                                              protected sample pages");
    println!("    tests/user_auth.rs                        end-to-end tests for every flow above");
    println!();
    println!(
        "The sign-up, log-in, log-out, password-reset, email-confirmation, change-password and"
    );
    println!("\"log out everywhere\" pages are not generated code: the wiring mounts the library");
    println!("router `onrush::auth::routes::<User>()`. A template at templates/auth/<page>.html");
    println!("replaces a built-in page; `AuthConfig` changes a limit or a redirect.");
    println!();
    println!("Passwords are hashed with Argon2id (onrush-auth); login state lives in the signed");
    println!("session. Reset/confirmation links are signed single-use tokens, emailed through");
    println!("onrush-mailer — with no mailer configured they land in the dev logs, so the flows");
    println!("work with zero mail setup. Logins are rate-limited per identity (lockout window);");
    println!("two-factor enrollment and challenges are separately rate-limited per account, since");
    println!("they happen after login and the login limiter never sees them (onrush-auth's `mfa`");
    println!("module docs explain why). Two-factor is opt-in per user (nothing requires it by");
    println!("default) — guard a sensitive route with `onrush::auth::mfa::RequireMfa<User>` to");
    println!("demand an elevated session. The mounted paths are fixed, so generate one auth");
    println!("resource per app — or edit the generated paths afterwards.");
    println!();
    println!("Also generates WebAuthn passkeys as a SECOND kind of second factor (a UserPasskey");
    println!("resource, /mfa/passkeys management + registration, and a passkey option on");
    println!("/mfa/challenge), all behind an off-by-default `passkeys` cargo feature — a build");
    println!("that never enables it links no webauthn-rs and gets no extra routes. Enrollment,");
    println!("confirmation, and removal of EITHER factor type share one elevated-session gate,");
    println!("so a passkey-only account is never mistaken for one with no factor at all; removal");
    println!("also refuses to strip an account's last confirmed factor. See the printed wiring");
    println!("recipe's OPTIONAL step for how to turn the feature on.");
    println!();
    println!("--registration picks who may create an account. `open` (the default) mounts");
    println!("/register. `closed` mounts no sign-up route: create accounts in code. `invite`");
    println!("also mounts no sign-up route, and adds an Invite resource (src/resources/");
    println!("invite.rs), an `accept_invite` action on the user and the pages /invite (send)");
    println!("and /invite/{{token}} (accept). A signed-in user invites an address, the router");
    println!("mails a single-use, expiring link, and the link creates the account.");
    println!();
    println!("--id picks the key type of the user, recovery-code and passkey tables (and so of");
    println!("every user id the flows carry): the default is uuid; `--id i64` generates i64 keys");
    println!("(SQLite and PostgreSQL). The flag wins over");
    println!("`[package.metadata.onrush] id` in Cargo.toml (which every `rush new` writes).");
    println!();
    println!("Re-running refuses to overwrite the generated files (delete them to regenerate);");
    println!("if they came from an older `rush gen auth`, the refusal prints the upgrade recipe.");
    println!();
    println!("--upgrade reads an app from an older `rush gen auth` and prints the steps to move");
    println!("it to the library router: the actions block, the router mount, the `declare` list");
    println!("and the controller handlers to delete. It writes nothing.");
}

/// The files for one `rush gen auth` invocation, relative to the app root (open registration).
#[cfg(test)]
pub fn generate_auth(name: &str, app_crate: &str, id: IdKind) -> Vec<(String, String)> {
    generate_auth_with(name, app_crate, id, Registration::Open)
}

/// `generate_auth` for a registration mode. `Invite` adds the `Invite` resource and its tests.
pub fn generate_auth_with(
    name: &str,
    app_crate: &str,
    id: IdKind,
    registration: Registration,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let mut files = vec![
        (
            format!("src/resources/{singular}.rs"),
            auth_resource_source_with(name, id, registration),
        ),
        (
            format!("src/controllers/{singular}_auth_controller.rs"),
            auth_controller_source(name, app_crate, id),
        ),
        (
            format!("tests/{singular}_auth.rs"),
            auth_tests_source_with(name, app_crate, id, registration),
        ),
        // The two sample pages that the controller renders. `form_page.html` is the shell of
        // the security sample page; `dashboard.html` is the protected dashboard. Both
        // `{% extends "onrush:layout" %}`, so they pick up the app chrome (CSRF meta, flash,
        // assets). The two-factor pages are built in: `onrush:auth/mfa_*.html` and
        // `passkeys.html`, which `rush eject auth` copies to `templates/auth/`.
        (
            "templates/form_page.html".to_string(),
            AUTH_FORM_PAGE_TEMPLATE.to_string(),
        ),
        (
            "templates/dashboard.html".to_string(),
            AUTH_DASHBOARD_TEMPLATE.to_string(),
        ),
    ];
    if registration == Registration::Invite {
        files.push((
            "src/resources/invite.rs".to_string(),
            auth_invite_source(name, id),
        ));
        files.push((
            format!("tests/{singular}_invites.rs"),
            auth_invite_tests_source(name, app_crate, id),
        ));
    }
    files
}

/// The shared form-page shell: an `<h1>` from `title` and the controller-built form
/// HTML, injected with `| safe` (it is already escaped — `Field::render` escapes every
/// value, and the login banner runs through `escape_html`). Authored with literal Jinja
/// braces, so it is a plain `const`, not a `format!`.
const AUTH_FORM_PAGE_TEMPLATE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<h1>{{ title }}</h1>
{{ form | safe }}
{% endblock %}
"#;

/// The protected dashboard sample page: greets the signed-in user, reports whether their
/// email is confirmed and whether two-factor is set up, and renders the log-out form
/// (`| safe` — it is framework-built HTML). `email` is auto-escaped by minijinja.
const AUTH_DASHBOARD_TEMPLATE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<h1>{{ title }}</h1>
<p>Signed in as <strong>{{ email }}</strong>.</p>
{% if confirmed %}
<p>Email confirmed.</p>
{% else %}
<p>Email not confirmed yet — check your inbox for the link.</p>
{% endif %}
{% if mfa_enabled %}
<p>Two-factor authentication is <strong>on</strong>. <a href="/mfa/enroll">Reconfigure it</a> or <a href="/mfa/disable">turn it off</a>.</p>
{% else %}
<p>Two-factor authentication is off. <a href="/mfa/enroll">Set it up</a>.</p>
{% endif %}
{% if passkeys_enabled %}
<p><a href="/mfa/passkeys">Manage passkeys</a></p>
{% endif %}
<p><a href="/password/change">Change password</a></p>
{{ logout | safe }}
{% endblock %}
"#;

/// The generated resource: a Toasty model with the two authentication columns and a
/// one-method `AuthUser` impl. The email's *format* is declared on the model
/// (`#[rush(required, email)]`) and repeated by the hand-built registration changeset
/// (`validate_email`, which doesn't go through the derived rules); its *uniqueness* is
/// the database's `#[unique]` constraint.
pub fn auth_resource_source(name: &str, id: IdKind) -> String {
    auth_resource_source_with(name, id, Registration::Open)
}

/// The `accept_invite` action of an invite-only user, in the shape of the other actions.
const ACCEPT_INVITE_ACTION: &str = r#"

    /// Create an account from an invitation (`resources::invite::Invite`). The router runs it
    /// after it checked the signed link: the email comes from the invitation, not the request.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn accept_invite(input: &input::AcceptInvite, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::accept_invite::<crate::resources::invite::Invite>(ctx).await
    }"#;

/// [`auth_resource_source`] for a registration mode: an invite-only user also declares
/// `accept_invite`.
pub fn auth_resource_source_with(name: &str, id: IdKind, registration: Registration) -> String {
    let struct_name = pascal_case(name);
    let accept = if registration == Registration::Invite {
        ACCEPT_INVITE_ACTION
    } else {
        ""
    };
    render(
        include_str!("../templates/auth_resource.rs.in"),
        &[
            ("STRUCT_NAME", &struct_name),
            ("ID_TYPE", id.rust_type()),
            ("ACCEPT_INVITE", accept),
        ],
    )
}

/// The generated `Invite` resource (`--registration invite`).
pub fn auth_invite_source(name: &str, id: IdKind) -> String {
    render(
        include_str!("../templates/auth_invite.rs.in"),
        &[
            ("STRUCT_NAME", &pascal_case(name)),
            ("SINGULAR", &snake_case(name)),
            ("ID_TYPE", id.rust_type()),
        ],
    )
}

/// The generated auth controller: registration (validate → hash → create → log in,
/// plus the confirmation email), rate-limited login (generic failure — no user
/// enumeration), logout, the forgot-password flow (single-use, expiring, signed
/// tokens), email confirmation, and a protected sample page guarded by
/// `CurrentUser`.
pub fn auth_controller_source(name: &str, app_crate: &str, _id: IdKind) -> String {
    let struct_name = pascal_case(name);
    let controller = auth_controller_name(name);
    let singular = snake_case(name);
    let issuer = humanize_app_name(app_crate);
    render(
        include_str!("../templates/auth_controller.rs.in"),
        &[
            ("CONTROLLER", &controller),
            ("STRUCT_NAME", &struct_name),
            ("SINGULAR", &singular),
            ("ISSUER", &issuer),
        ],
    )
}

/// The generated end-to-end tests: the register/login/logout flows of round one,
/// plus the password-reset round trip (single-use + expiry + no-enumeration), the
/// confirmation round trip, and the login rate limiter (lockout + unlock). They
/// boot the app's real `build_app` against `sqlite::memory:`.
#[cfg(test)]
pub fn auth_tests_source(name: &str, app_crate: &str, id: IdKind) -> String {
    auth_tests_source_with(name, app_crate, id, Registration::Open)
}

/// The marker above a test that needs an open `/register` (and its confirmation mail).
const OPEN_ONLY_MARKER: &str = "// rush:open-registration-only\n";

/// Adapt the generated tests to a registration mode. `Open` only drops the markers. Another mode
/// has no `/register` route, so the `register_as` helper creates the account in code and the
/// tests that exercise the sign-up form are removed.
fn adapt_tests(source: String, struct_name: &str, registration: Registration) -> String {
    if registration == Registration::Open {
        return source.replace(OPEN_ONLY_MARKER, "");
    }
    // Each sign-up through the form becomes `register_as`: a helper that creates the account in
    // code. The old text is the exact text of the template: a change there fails the assert.
    let form_post = |client: &str, email: &str| {
        format!(
            "    {client}\n        .post_form(\"/register\", &[(\"email\", {email}), (\"password\", PASSWORD)])\n        .await\n        .assert_redirect(\"/dashboard\");\n"
        )
    };
    let mut out = source;
    for (client, email, next) in [
        ("owner", "EMAIL", "    let owner_user"),
        (
            "attacker",
            "\"attacker@example.com\"",
            "    let attacker_user",
        ),
        ("alice", "EMAIL", "    mallory"),
    ] {
        let old = format!("{}{next}", form_post(client, email));
        assert!(out.contains(&old), "the sign-up of `{client}` changed");
        out = out.replace(
            &old,
            &format!("    register_as(&{client}, {email}).await;\n{next}"),
        );
    }
    let open_helper = r#"async fn register(client: &TestClient) {
    client
        .post_form("/register", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}"#;
    assert!(out.contains(open_helper), "the register helper changed");
    let closed_helper = format!(
        r#"async fn register(client: &TestClient) {{
    register_as(client, EMAIL).await;
}}

/// Create the account `email` and sign the client in. The router has no sign-up route in this
/// app (`Registration::{variant}`), so the test creates the account in code (a primed session,
/// no password check).
async fn register_as(client: &TestClient, email: &str) {{
    let hash = onrush::auth::hash_password_async(PASSWORD).await.expect("hashing works");
    client
        .log_in_new(
            Changeset::<{struct_name}>::new()
                .put({struct_name}::EMAIL, email)
                .put({struct_name}::PASSWORD_HASH, hash),
        )
        .await;
}}"#,
        variant = registration.variant(),
    );
    let mut out = out.replace(open_helper, &closed_helper);
    // Remove each marked test: from its marker to the closing brace at column 0.
    while let Some(start) = out.find(OPEN_ONLY_MARKER) {
        let end = out[start..]
            .find("\n}\n")
            .map(|i| start + i + "\n}\n".len())
            .expect("a marked test ends with a closing brace");
        // Also drop the blank line after it.
        let end = if out[end..].starts_with('\n') {
            end + 1
        } else {
            end
        };
        out.replace_range(start..end, "");
    }
    if registration == Registration::Closed {
        // An invite-only app proves this in `tests/<name>_invites.rs`.
        out.push_str(&CLOSED_REGISTRATION_TEST.replace("__STRUCT_NAME__", struct_name));
    }
    out
}

/// The test of a closed app: no sign-up route, no link to it, no account.
const CLOSED_REGISTRATION_TEST: &str = r#"
/// Registration is closed: `/register` does not exist and the login page does not link to it.
#[tokio::test]
async fn there_is_no_sign_up_page() {
    let (client, _mailbox, state) = harness().await;
    client.get("/register").await.assert_status(404);
    client
        .post_form("/register", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_status(404);
    let login = client.get("/login").await;
    login.assert_ok();
    assert!(!login.text().contains("/register"));
    assert_eq!(state.repo().count::<__STRUCT_NAME__>().await.unwrap(), 0);
}
"#;

/// `auth_tests_source` for a registration mode.
pub fn auth_tests_source_with(
    name: &str,
    app_crate: &str,
    id: IdKind,
    registration: Registration,
) -> String {
    let source = auth_tests_source_open(name, app_crate, id);
    adapt_tests(source, &pascal_case(name), registration)
}

fn auth_tests_source_open(name: &str, app_crate: &str, id: IdKind) -> String {
    let singular = snake_case(name);
    let struct_name = pascal_case(name);
    let controller = auth_controller_name(name);
    let min = PASSWORD_MIN_LEN;
    let t = AuthTestIds::new(&struct_name, id);
    crate::generators::pg_tests_for(
        id,
        render(
            include_str!("../templates/auth_tests.rs.in"),
            &[
                ("SINGULAR", &singular),
                ("STRUCT_NAME", &struct_name),
                ("CONTROLLER", &controller),
                ("APP_CRATE", app_crate),
                ("MIN", &min.to_string()),
                ("ID_TYPE", id.rust_type()),
                ("FIRST_USER", &t.first_user),
                ("SECOND_USER", &t.second_user),
                ("REGISTERED_USER", &t.registered_user),
                ("EXPIRED_TOKEN_SUBJECT", &t.expired_token_subject),
                ("MISSING_PASSKEY_REMOVE", &t.missing_passkey_remove),
                ("MISSING_PASSKEY_RENAME", &t.missing_passkey_rename),
                ("FIRST_ROW", t.first_row),
                ("ID_ONE", t.id_one),
                ("STATE_CLONE", t.state_clone),
                ("ENROLL_KEY", &t.enroll_key),
                ("ACCOUNT_HELPER", &t.account_helper),
            ],
        ),
    )
}

/// The generated tests of the invitation flow (`--registration invite`).
pub fn auth_invite_tests_source(name: &str, app_crate: &str, id: IdKind) -> String {
    crate::generators::pg_tests_for(
        id,
        render(
            include_str!("../templates/auth_invite_tests.rs.in"),
            &[
                ("SINGULAR", &snake_case(name)),
                ("STRUCT_NAME", &pascal_case(name)),
                ("APP_CRATE", app_crate),
            ],
        ),
    )
}

/// The id-dependent fragments of the generated auth tests. An i64 app reads its users
/// by row number (the first registered account is id 1); a uuid app has no such
/// thing, so it looks the account up by its unique email, and names a missing record
/// with a fresh `Uuid::now_v7()`.
struct AuthTestIds {
    first_user: String,
    second_user: String,
    registered_user: String,
    expired_token_subject: String,
    missing_passkey_remove: String,
    missing_passkey_rename: String,
    first_row: &'static str,
    id_one: &'static str,
    state_clone: &'static str,
    enroll_key: String,
    account_helper: String,
}

impl AuthTestIds {
    fn new(struct_name: &str, id: IdKind) -> Self {
        match id {
            IdKind::I64 => Self {
                first_user: format!(
                    "state.repo().fetch::<{struct_name}>(1).await.unwrap().unwrap()"
                ),
                second_user: format!(
                    "state.repo().fetch::<{struct_name}>(2).await.unwrap().unwrap()"
                ),
                registered_user: format!(
                    "state\n        .repo()\n        .fetch::<{struct_name}>(1)\n        .await\n        .unwrap()\n        .expect(\"register created account 1\")"
                ),
                expired_token_subject: "1".to_string(),
                missing_passkey_remove: "\"/mfa/passkeys/999999/remove\"".to_string(),
                missing_passkey_rename: "\"/mfa/passkeys/999999/rename\"".to_string(),
                first_row: " // first row → id 1",
                id_one: " (id 1)",
                state_clone: "",
                enroll_key: "\"enroll:1\"".to_string(),
                account_helper: String::new(),
            },
            IdKind::Uuid => Self {
                first_user: "account(&state, EMAIL).await".to_string(),
                second_user: "account(&state, \"attacker@example.com\").await".to_string(),
                registered_user: "account(&state, EMAIL).await".to_string(),
                expired_token_subject: "account(&state, EMAIL).await.id".to_string(),
                missing_passkey_remove: "&format!(\"/mfa/passkeys/{}/remove\", Uuid::now_v7())"
                    .to_string(),
                missing_passkey_rename: "&format!(\"/mfa/passkeys/{}/rename\", Uuid::now_v7())"
                    .to_string(),
                first_row: "",
                id_one: "",
                // The limiter key is `enroll:{user id}`, and the user id is a uuid read
                // back from the freshly registered account.
                state_clone: ".clone()",
                enroll_key: "&format!(\"enroll:{}\", account(&state, EMAIL).await.id)".to_string(),
                account_helper: format!(
                    "\n\n/// The account registered with `email`, read back through its unique column (a uuid\n/// key has no \"first row\" to fetch by).\nasync fn account(state: &AppState, email: &str) -> {struct_name} {{\n    state\n        .repo()\n        .find_by_column::<{struct_name}>(\"email\", email)\n        .await\n        .unwrap()\n        .expect(\"the account was registered\")\n}}"
                ),
            },
        }
    }
}

/// Make sure the app's Cargo.toml builds `krate` with `opt-level = 3` in the dev
/// and test profiles (`[profile.dev.package.<krate>]`). Password hashing is slow
/// by design: unoptimised, it dominates the auth tests. Appends the table at the
/// end of the manifest. An existing table for the crate (any settings) is left
/// alone, so a re-run changes nothing.
///
/// In a workspace member, cargo ignores the profiles of the member (with a warning).
/// Then the table must be in the workspace root: present there is `Present`, absent is
/// `Manual` (the root is not the app's file, so it is not edited).
pub fn ensure_dev_opt_level(root: &Path, krate: &str) -> AuthDep {
    let header = format!("[profile.dev.package.{krate}]");
    // `[profile.dev.package."argon2"]` is the same table: a second one is a TOML error.
    let has_table = |m: &str| {
        m.lines().any(|l| {
            l.split('#')
                .next()
                .unwrap_or("")
                .replace(['"', ' ', '\''], "")
                == header
        })
    };
    if let Some(ws) = workspace_root_above(root) {
        return match fs::read_to_string(ws.join("Cargo.toml")) {
            Ok(m) if has_table(&m) => AuthDep::Present,
            _ => AuthDep::Manual,
        };
    }
    let path = root.join("Cargo.toml");
    let Ok(manifest) = fs::read_to_string(&path) else {
        return AuthDep::Manual;
    };
    if has_table(&manifest) {
        return AuthDep::Present;
    }
    let mut lines: Vec<String> = manifest.lines().map(str::to_string).collect();
    if lines.last().is_some_and(|l| !l.trim().is_empty()) {
        lines.push(String::new());
    }
    lines.push(header);
    lines.push("opt-level = 3".to_string());
    write_manifest(&path, &lines)
}

/// The root of the workspace that the app at `root` is a member of, when the app's
/// own manifest is not the root (it declares no `[workspace]`) and an ancestor
/// directory's `Cargo.toml` does.
pub fn workspace_root_above(root: &Path) -> Option<std::path::PathBuf> {
    let is_root = |m: &str| m.lines().any(|l| l.trim_start().starts_with("[workspace"));
    let own = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    if is_root(&own) {
        return None;
    }
    root.ancestors().skip(1).find_map(|dir| {
        let m = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
        is_root(&m).then(|| dir.to_path_buf())
    })
}

/// What [`ensure_dependency`] did to the app's Cargo.toml.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthDep {
    /// The dependency (or umbrella feature) is already declared — nothing to do.
    Present,
    /// The dependency was added (a commented line was uncommented, or a line was
    /// inserted after `[dependencies]`) — or, for [`ensure_umbrella_feature`],
    /// the feature name was added to the `onrush` dependency's features list.
    Added,
    /// The manifest couldn't be edited safely — the recipe prints the line to add.
    Manual,
}

/// Make sure the app's Cargo.toml depends on `krate` — one of the ordinary
/// third-party crates the generated code imports (`serde`, `serde_json`,
/// `tracing`), *not* an onrush extension: those ship as features of the umbrella
/// and go through [`ensure_umbrella_feature`] instead. Adds `dep_line` when it's
/// missing. Best-effort and line-based (like the CLI's manifest *detection*): an
/// already-active dependency is left alone; a commented-out `# {krate} = …` line
/// is uncommented in place; otherwise the dependency is inserted right after the
/// `[dependencies]` header. Anything else falls back to [`Manual`] (the printed
/// recipe carries the line), never a risky rewrite.
///
/// Only lines inside the `[dependencies]` table count — a `{krate}` entry in
/// `[patch.…]` or `[dev-dependencies]` doesn't satisfy the *dependency* the
/// generated code needs, so it must not mask a missing one.
///
/// [`Manual`]: AuthDep::Manual
pub fn ensure_dependency(root: &Path, krate: &str, dep_line: &str) -> AuthDep {
    ensure_dependency_in(root, krate, dep_line, "dependencies")
}

/// Like [`ensure_dependency`], but for `[dev-dependencies]` — for a crate only
/// generated *tests* import (e.g. the TOTP-code arithmetic `rush gen auth`'s own
/// MFA tests need to act as the "authenticator app" side of a code, which no
/// generated application code itself requires). A fresh scaffold's Cargo.toml
/// already ships a `[dev-dependencies]` table (for `onrush-test`), so this
/// degrades to [`AuthDep::Manual`] only for a manifest that's been edited to
/// remove it.
pub fn ensure_dev_dependency(root: &Path, krate: &str, dep_line: &str) -> AuthDep {
    ensure_dependency_in(root, krate, dep_line, "dev-dependencies")
}

/// The shared engine behind [`ensure_dependency`]/[`ensure_dev_dependency`]:
/// best-effort and line-based (like the CLI's manifest *detection*), scoped to
/// one table (`section`, e.g. `"dependencies"` or `"dev-dependencies"`). An
/// already-active dependency in that table is left alone; a commented-out
/// `# {krate} = …` line is uncommented in place; otherwise the dependency
/// is inserted right after the table's header. Anything else falls back to
/// [`AuthDep::Manual`] (the printed recipe carries the line), never a risky
/// rewrite.
///
/// Only lines inside the target table count — a `{krate}` entry in `[patch.…]`
/// or the *other* dependency table doesn't satisfy the one being checked, so it
/// must not mask a missing one.
fn ensure_dependency_in(root: &Path, krate: &str, dep_line: &str, section: &str) -> AuthDep {
    let path = root.join("Cargo.toml");
    let Ok(manifest) = fs::read_to_string(&path) else {
        return AuthDep::Manual;
    };
    let header = format!("[{section}]");
    // Walk the manifest tracking the current table, looking only at `section`.
    let mut in_section = false;
    let mut commented_at: Option<usize> = None;
    for (i, line) in manifest.lines().enumerate() {
        let t = line.trim();
        if t.starts_with('[') {
            if t == format!("[{section}.{krate}]") {
                return AuthDep::Present;
            }
            in_section = t == header;
            continue;
        }
        if !in_section {
            continue;
        }
        // `name =` or `name=` — but not a longer crate name sharing the prefix
        // (`onrush-mailer-extras` must not satisfy `onrush-mailer`).
        if t.strip_prefix(krate)
            .is_some_and(|rest| rest.trim_start().starts_with('='))
        {
            return AuthDep::Present;
        }
        if commented_at.is_none()
            && let Some(rest) = t.strip_prefix('#')
            && rest
                .trim_start()
                .strip_prefix(krate)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        {
            commented_at = Some(i);
        }
    }
    let mut lines: Vec<String> = manifest.lines().map(str::to_string).collect();
    // The scaffold ships the line commented out — uncomment it in place.
    if let Some(at) = commented_at {
        lines[at] = lines[at]
            .trim_start()
            .trim_start_matches('#')
            .trim_start()
            .to_string();
        return write_manifest(&path, &lines);
    }
    // No commented line: insert right after the table's header.
    if let Some(at) = lines.iter().position(|l| l.trim() == header) {
        lines.insert(at + 1, dep_line.to_string());
        return write_manifest(&path, &lines);
    }
    AuthDep::Manual
}

/// Make sure the app's Cargo.toml declares `feature = [requires...]` under
/// `[features]`, adding it when missing — the same best-effort, line-based,
/// never-a-risky-rewrite posture [`ensure_dependency`] uses for
/// `[dependencies]`. An already-declared feature (any `feature = …` line
/// inside `[features]`, whatever it requires) is left alone — this function
/// only ever *adds* a missing declaration, never edits an existing one, so a
/// user who already customized the feature's requirement list never has it
/// silently overwritten by a re-run. Inserts right after `[features]`'s own
/// header when that table exists; otherwise creates a new `[features]` table
/// right before `[dependencies]` (every scaffolded app has one); falls back
/// to [`AuthDep::Manual`] only if neither anchor exists.
pub fn ensure_feature(root: &Path, feature: &str, requires: &[&str]) -> AuthDep {
    let path = root.join("Cargo.toml");
    let Ok(manifest) = fs::read_to_string(&path) else {
        return AuthDep::Manual;
    };
    let mut in_features = false;
    for line in manifest.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_features = t == "[features]";
            continue;
        }
        if in_features
            && t.strip_prefix(feature)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        {
            return AuthDep::Present;
        }
    }
    let requires_str = requires
        .iter()
        .map(|r| format!("\"{r}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let decl = format!("{feature} = [{requires_str}]");
    let mut lines: Vec<String> = manifest.lines().map(str::to_string).collect();
    if let Some(at) = lines.iter().position(|l| l.trim() == "[features]") {
        lines.insert(at + 1, decl);
        return write_manifest(&path, &lines);
    }
    if let Some(at) = lines.iter().position(|l| l.trim() == "[dependencies]") {
        lines.insert(at, String::new());
        lines.insert(at, decl);
        lines.insert(at, "[features]".to_string());
        return write_manifest(&path, &lines);
    }
    AuthDep::Manual
}

/// Make sure the app's `onrush` dependency enables `feature` — the way every
/// extension is turned on now that they ship as features of the umbrella crate
/// rather than as separate `git = …, tag = …` dependencies (one pin instead of
/// eight that can skew against each other).
///
/// Same best-effort, line-based, never-a-risky-rewrite posture as
/// [`ensure_dependency`]: it edits the single `onrush = { … }` inline table
/// inside `[dependencies]`, either extending its existing `features = [...]`
/// list or adding one. An `onrush` entry that isn't a one-line inline table (a
/// `[dependencies.onrush]` section, a bare version string, a table split over
/// several lines) degrades to [`AuthDep::Manual`] and the caller prints
/// [`umbrella_feature_line`] instead — this never guesses at a shape it can't
/// round-trip.
pub fn ensure_umbrella_feature(root: &Path, feature: &str) -> AuthDep {
    let path = root.join("Cargo.toml");
    let Ok(manifest) = fs::read_to_string(&path) else {
        return AuthDep::Manual;
    };
    let mut lines: Vec<String> = manifest.lines().map(str::to_string).collect();
    let mut in_deps = false;
    let mut at = None;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with('[') {
            in_deps = t == "[dependencies]";
            continue;
        }
        if in_deps
            && t.strip_prefix("onrush")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        {
            at = Some(i);
            break;
        }
    }
    let Some(at) = at else {
        return AuthDep::Manual;
    };

    let line = lines[at].clone();
    // Only an inline table can carry a features list we can edit in place.
    let Some(close) = line.rfind('}') else {
        return AuthDep::Manual;
    };
    if !line[..close].contains('{') {
        return AuthDep::Manual;
    }
    let quoted = format!("\"{feature}\"");
    let edited = match line.find("features") {
        Some(f) => {
            // `features = [ … ]` — extend it, unless the name is already there.
            let Some(open) = line[f..].find('[').map(|o| f + o) else {
                return AuthDep::Manual;
            };
            let Some(end) = line[open..].find(']').map(|e| open + e) else {
                return AuthDep::Manual;
            };
            let inner = &line[open + 1..end];
            if inner
                .split(',')
                .any(|entry| entry.trim().trim_matches('"') == feature)
            {
                return AuthDep::Present;
            }
            let separator = if inner.trim().is_empty() { "" } else { ", " };
            format!("{}{separator}{quoted}{}", &line[..end], &line[end..])
        }
        // No features list at all — add one just inside the closing brace.
        None => format!(
            "{}, features = [{quoted}] {}",
            line[..close].trim_end(),
            &line[close..]
        ),
    };
    lines[at] = edited;
    write_manifest(&path, &lines)
}

/// The `onrush` dependency line a user should end up with when
/// [`ensure_umbrella_feature`] couldn't edit the manifest itself — the same
/// git+tag pin the scaffold emits, with the extension's feature named.
pub fn umbrella_feature_line(feature: &str) -> String {
    format!(
        r#"onrush = {{ git = "https://github.com/onrush-rs/onrush", rev = "{}", features = ["{feature}"] }}"#,
        crate::generators::release_revision()
    )
}

/// Write the edited manifest back; an IO failure degrades to [`AuthDep::Manual`]
/// (the recipe still tells the user what to add).
fn write_manifest(path: &Path, lines: &[String]) -> AuthDep {
    let mut contents = lines.join("\n");
    contents.push('\n');
    if fs::write(path, contents).is_ok() {
        AuthDep::Added
    } else {
        AuthDep::Manual
    }
}

/// The app's crate name (the `[package] name`, with `-` mapped to `_` the way cargo
/// does for the library target) — the generated tests import `my_app::build_app`.
pub fn app_crate_name(root: &Path) -> Option<String> {
    Some(app_package_name(root)?.replace('-', "_"))
}

/// The `[package] name` exactly as written in the app's Cargo.toml — the name
/// cargo's `--bin` selector expects for the auto-discovered `src/main.rs` target
/// (hyphens intact, unlike the `_`-mapped import name from [`app_crate_name`]).
pub fn app_package_name(root: &Path) -> Option<String> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let mut in_package = false;
    for line in manifest.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = t.strip_prefix("name")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let name = value.trim().trim_matches('"');
            if name.is_empty() {
                return None;
            }
            return Some(name.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R10-s5-1: the dev profile optimises the password-hash crates, once, and a re-run
    /// (or the scaffold's own table) changes nothing.
    #[test]
    fn ensure_dev_opt_level_adds_the_table_once() {
        let base = std::env::temp_dir().join(format!("rush-gen-auth-opt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert_eq!(ensure_dev_opt_level(&base, "argon2"), AuthDep::Added);
        assert_eq!(ensure_dev_opt_level(&base, "argon2"), AuthDep::Present);
        assert_eq!(ensure_dev_opt_level(&base, "blake2"), AuthDep::Added);
        let manifest = fs::read_to_string(base.join("Cargo.toml")).unwrap();
        assert_eq!(manifest.matches("[profile.dev.package.argon2]").count(), 1);
        assert!(
            manifest.contains("[profile.dev.package.blake2]\nopt-level = 3"),
            "{manifest}"
        );
        // An existing table with other settings is left alone.
        fs::write(
            base.join("Cargo.toml"),
            "[profile.dev.package.argon2]\nopt-level = 1\n",
        )
        .unwrap();
        assert_eq!(ensure_dev_opt_level(&base, "argon2"), AuthDep::Present);
        // A quoted key or a trailing comment names the same table: no duplicate.
        fs::write(
            base.join("Cargo.toml"),
            "[profile.dev.package.\"argon2\"] # fast\nopt-level = 2\n",
        )
        .unwrap();
        assert_eq!(ensure_dev_opt_level(&base, "argon2"), AuthDep::Present);
        let _ = fs::remove_dir_all(&base);
    }

    /// A workspace member: cargo ignores profiles outside the workspace root (with a
    /// warning), so nothing is written to the member; the root decides.
    #[test]
    fn ensure_dev_opt_level_in_a_workspace_member_reads_the_root() {
        let base = std::env::temp_dir().join(format!("rush-gen-auth-ws-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let app = base.join("apps/shop");
        fs::create_dir_all(&app).unwrap();
        let member = "[package]\nname = \"shop\"\n";
        fs::write(app.join("Cargo.toml"), member).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[workspace]\nmembers = [\"apps/shop\"]\n",
        )
        .unwrap();
        assert_eq!(workspace_root_above(&app), Some(base.clone()));
        assert_eq!(ensure_dev_opt_level(&app, "argon2"), AuthDep::Manual);
        assert_eq!(fs::read_to_string(app.join("Cargo.toml")).unwrap(), member);
        fs::write(
            base.join("Cargo.toml"),
            "[workspace]\nmembers = [\"apps/shop\"]\n\n[profile.dev.package.argon2]\nopt-level = 3\n",
        )
        .unwrap();
        assert_eq!(ensure_dev_opt_level(&app, "argon2"), AuthDep::Present);
        // An app that is its own workspace root is edited as usual.
        fs::write(
            app.join("Cargo.toml"),
            "[package]\nname = \"shop\"\n\n[workspace]\n",
        )
        .unwrap();
        assert_eq!(workspace_root_above(&app), None);
        assert_eq!(ensure_dev_opt_level(&app, "argon2"), AuthDep::Added);
        let _ = fs::remove_dir_all(&base);
    }

    /// `#[onrush::resource]` publishes the first `///` paragraph of every non-private
    /// field and of each model struct as its schema description (JSON `/schema`, OpenAPI,
    /// MCP). The generated auth models document their columns for maintainers, so each
    /// publishable doc must open with a short public summary paragraph and keep the
    /// implementation notes after a blank `///` line.
    #[test]
    fn generated_auth_models_publish_only_a_short_summary() {
        for id in [IdKind::Uuid, IdKind::I64] {
            let files = generate_auth("User", "my_app", id);
            let model = &files
                .iter()
                .find(|(p, _)| p == "src/resources/user.rs")
                .unwrap()
                .1;
            let lines: Vec<&str> = model.lines().map(str::trim).collect();
            let mut checked = 0;
            for (i, line) in lines.iter().enumerate() {
                let publishable = line.starts_with("pub email:")
                    || line.starts_with("pub struct UserPasskey")
                    || line.starts_with("pub struct UserRecoveryCode");
                if !publishable {
                    continue;
                }
                // Walk back over attributes to the doc block, then find its first line.
                let mut j = i;
                while j > 0 && (lines[j - 1].starts_with("#[")) {
                    j -= 1;
                }
                let mut start = j;
                while start > 0 && lines[start - 1].starts_with("///") {
                    start -= 1;
                }
                let first_para: Vec<&str> = lines[start..j]
                    .iter()
                    .take_while(|l| **l != "///")
                    .copied()
                    .collect();
                assert_eq!(
                    first_para.len(),
                    1,
                    "{line}: the published summary should be one short line, got {first_para:?}"
                );
                assert!(
                    !first_para[0].contains('`'),
                    "{line}: the published summary names implementation details: {}",
                    first_para[0]
                );
                checked += 1;
            }
            assert_eq!(checked, 3, "email, passkey and recovery-code docs");
        }
    }

    #[test]
    fn controller_names_are_singular_auth_controllers() {
        assert_eq!(auth_controller_name("User"), "UserAuthController");
        assert_eq!(auth_controller_name("account"), "AccountAuthController");
        assert_eq!(auth_controller_name("AdminUser"), "AdminUserAuthController");
    }

    #[test]
    fn generate_auth_produces_resource_controller_tests_and_templates() {
        let files = generate_auth("User", "my_app", IdKind::I64);
        let paths: Vec<_> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "src/resources/user.rs",
                "src/controllers/user_auth_controller.rs",
                "tests/user_auth.rs",
                "templates/form_page.html",
                "templates/dashboard.html",
            ]
        );
        // The page templates extend the onrush layout and inject the form with `| safe`.
        let form_page = &files
            .iter()
            .find(|(p, _)| p == "templates/form_page.html")
            .unwrap()
            .1;
        assert!(form_page.contains(r#"{% extends "onrush:layout" %}"#));
        assert!(form_page.contains("{{ form | safe }}"));
        let dashboard = &files
            .iter()
            .find(|(p, _)| p == "templates/dashboard.html")
            .unwrap()
            .1;
        assert!(dashboard.contains("{% if confirmed %}"));
        assert!(dashboard.contains("{% if mfa_enabled %}"));
        assert!(dashboard.contains("{{ logout | safe }}"));
        // The two-factor pages are built into the library (`onrush:auth/mfa_*.html`,
        // `passkeys.html`), so the scaffold writes none of them.
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("mfa_") || p.contains("passkey"))
        );
        // A custom name flows through the same inflection everywhere (the templates are
        // shared, so they keep their fixed names).
        let files = generate_auth("AdminUser", "my_app", IdKind::I64);
        let paths: Vec<_> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"src/resources/admin_user.rs"));
        assert!(paths.contains(&"src/controllers/admin_user_auth_controller.rs"));
        assert!(paths.contains(&"tests/admin_user_auth.rs"));
        assert!(paths.contains(&"templates/form_page.html"));
    }

    #[test]
    fn resource_source_declares_the_auth_columns() {
        let src = auth_resource_source("User", IdKind::I64);
        // The derive path, exactly like `gen resource` (no Debug/Serialize — E0119).
        assert!(src.contains("#[onrush::resource]\npub struct User"));
        assert!(!src.contains("derive(Debug"));
        assert!(!src.contains("derive(Serialize"));
        // The identity is unique + required; the hash is private (never cast, never
        // serialized) — the two invariants the whole flow rests on.
        assert!(src.contains("#[unique]\n    #[rush(required, email)]\n    pub email: String"));
        // No label: the User has no read policy, so a label would print every email to every
        // signed-in viewer (owner columns, History, CSV, a user `<select>`).
        assert!(
            !src.lines()
                .any(|l| l.trim_start().starts_with("#[rush(") && l.contains("label")),
            "the generated User must not label the email"
        );
        assert!(src.contains("#[rush(private)]\n    pub password_hash: String"));
        // The one-method AuthUser impl wires it into onrush-auth.
        assert!(src.contains("impl onrush::auth::AuthUser for User"));
        assert!(src.contains("fn password_hash(&self) -> &str"));
        // The confirmation + single-use-reset columns: all private (server-managed,
        // never mass-assigned, never serialized), all nullable.
        assert!(src.contains("#[rush(private)]\n    pub confirmed_at: Option<i64>"));
        assert!(
            src.contains("#[rush(private)]\n    pub password_reset_token_digest: Option<String>")
        );
        assert!(src.contains("#[rush(private)]\n    pub password_reset_sent_at: Option<i64>"));
        // The session-revocation counter (M-38) + its AuthUser opt-in.
        assert!(src.contains("#[rush(private)]\n    pub auth_version: Option<i64>"));
        assert!(src.contains("fn auth_version(&self) -> i64"));
        // …and the trait that exposes the confirmation state to onrush-auth.
        assert!(src.contains("impl onrush::auth::ConfirmableUser for User"));
        assert!(src.contains("fn confirmed_at(&self) -> Option<i64>"));
        // The four MFA columns + TotpUser/MfaUser impls (onrush::auth::mfa) — all
        // private, all nullable, none of it mass-assignable or serialized. The
        // active and pending secrets are separate columns (F1's fix, in the
        // library `onrush::auth::mfa` underneath this generator): a pending
        // re-enrollment must never demote a confirmed factor.
        assert!(src.contains("#[rush(private)]\n    pub totp_secret_encrypted: Option<String>"));
        assert!(
            src.contains("#[rush(private)]\n    pub totp_pending_secret_encrypted: Option<String>")
        );
        assert!(src.contains("#[rush(private)]\n    pub totp_verified_at: Option<i64>"));
        assert!(src.contains("#[rush(private)]\n    pub totp_last_used_step: Option<i64>"));
        assert!(src.contains("impl onrush::auth::mfa::MfaUser for User"));
        assert!(src.contains("impl onrush::auth::mfa::TotpUser for User"));
        assert!(src.contains("fn totp_secret_encrypted(&self) -> Option<&str>"));
        assert!(src.contains("fn totp_pending_secret_encrypted(&self) -> Option<&str>"));
        assert!(src.contains("fn totp_verified_at(&self) -> Option<i64>"));
        assert!(src.contains("fn totp_last_used_step(&self) -> Option<i64>"));
        // The dedicated recovery-code resource + its RecoveryCodeRecord impl.
        assert!(src.contains("pub struct UserRecoveryCode"));
        assert!(src.contains("impl onrush::auth::mfa::RecoveryCodeRecord for UserRecoveryCode"));
        assert!(src.contains("fn code_id(&self) -> i64"));
        assert!(src.contains("#[rush(private)]\n    pub code_hash: String"));
        assert!(src.contains("#[rush(private)]\n    pub used_at: Option<i64>"));
    }

    #[test]
    fn controller_source_holds_only_the_issuer_and_the_sample_pages() {
        let src = auth_controller_source("User", "my_app", IdKind::I64);
        assert!(src.contains("pub struct UserAuthController"));
        assert!(src.contains("use crate::resources::user::{User, UserRecoveryCode};"));
        // The protected sample routes stay: a login guard and an elevated-session guard.
        assert!(src.contains("CurrentUser(user): CurrentUser<User>"));
        assert!(src.contains("mfa::RequireMfa<User>"));
        assert!(src.contains(".route(\"/dashboard\", get(Self::dashboard))"));
        assert!(src.contains(".route(\"/settings/security\", get(Self::security_settings))"));
        assert!(src.contains("onrush::web::routes::register(\"GET\", \"/dashboard\""));
        // Every flow moved to the library: no handler, limiter, form or script stays here.
        for gone in [
            "fn register",
            "fn login",
            "fn logout",
            "fn forgot",
            "fn reset",
            "fn confirm_page",
            "fn mfa_enroll",
            "fn mfa_challenge",
            "fn passkey_",
            "fn require_elevated_to_touch_mfa",
            "MfaRateLimiter",
            "mfa_key",
            "PASSKEY_JS_HELPERS",
            "begin_enrollment",
            "confirm_enrollment",
            "verify_and_consume_totp_code",
            "consume_recovery_code",
            "elevate_session",
            "consume_password_reset",
            "hash_password_async",
            "ResetWork",
            "\"/register\"",
            "\"/login\"",
            "\"/mfa/enroll\"",
            "\"/mfa/challenge\"",
            "/mfa/passkeys",
            "html!",
            "Markup",
            "PASSWORD_MIN_LEN",
        ] {
            assert!(!src.contains(gone), "the controller must not keep `{gone}`");
        }
        // The library routes are the mounts: TOTP alone, or one mount with the passkeys.
        assert!(src.contains("onrush::auth::mfa_routes_with::<User, UserRecoveryCode>(config)"));
        assert!(src.contains("onrush::auth::passkey_routes_with::<"));
        assert!(src.contains("pub fn routes_with_limiter(mfa_limiter: RateLimiter)"));
        assert!(src.contains("pub fn routes_with(config: AuthConfig)"));
        assert!(src.contains("config.mfa_issuer(MFA_ISSUER)"));
        // The tests read the budget and the message from the library.
        assert!(src.contains(
            "pub use onrush::auth::router::{MAX_MFA_ATTEMPTS, MFA_LOCKOUT_MESSAGE, MFA_LOCKOUT_WINDOW};"
        ));
    }

    #[test]
    fn the_dashboard_asks_the_same_factor_question_as_the_library_gate() {
        let src = auth_controller_source("User", "my_app", IdKind::I64);
        // With passkeys, TOTP or a live passkey; without the feature a passkey cannot exist.
        assert!(src.contains("passkey::has_confirmed_factor::<UserPasskey>(\n            state.repo(),\n            user.id,\n            user.totp_verified_at.is_some(),\n            None,\n        )"));
        assert!(src.contains("Ok(user.totp_verified_at.is_some())"));
    }

    #[test]
    fn the_resource_labels_the_account_for_the_authenticator() {
        let src = auth_resource_source("User", IdKind::I64);
        assert!(src.contains(
            "fn account_label(&self) -> Option<String> {\n        Some(self.email.clone())"
        ));
    }

    #[test]
    fn controller_source_derives_the_mfa_issuer_from_the_app_crate_name() {
        assert_eq!(humanize_app_name("my_app"), "My App");
        assert_eq!(humanize_app_name("blog"), "Blog");
        assert_eq!(humanize_app_name("acme-widgets"), "Acme Widgets");
        let src = auth_controller_source("User", "my_app", IdKind::I64);
        assert!(src.contains("const MFA_ISSUER: &str = \"My App\";"));
    }

    #[test]
    fn tests_source_boots_the_real_app_and_covers_the_flows() {
        let src = auth_tests_source("User", "my_app", IdKind::Uuid);
        assert!(src.contains("my_app::build_app(Config::for_test())"));
        // A PostgreSQL app boots on the test helper instead.
        let pg = crate::generators::common_tests(&auth_tests_source("User", "my_app", IdKind::I64));
        assert!(pg.contains("my_app::build_app(common::test_config().await)"));
        assert!(!pg.contains("Config::for_test()") && !pg.contains("sqlite"));
        assert!(src.contains(".assert_redirect(\"/dashboard\")"));
        assert!(src.contains(".assert_redirect(\"/login\")"));
        assert!(src.contains("assert_status(303)"));
        assert!(src.contains("has already been taken"));
        assert!(src.contains("Invalid email or password."));
        assert!(src.contains("submit(\"delete\", \"/logout\""));
        // The password-length assertion matches the controller's bound.
        assert!(src.contains(&format!(
            "should be at least {PASSWORD_MIN_LEN} character(s)"
        )));
        // The test passwords satisfy the generated minimum.
        assert!("correct horse battery".chars().count() >= PASSWORD_MIN_LEN);
        assert!("brand new horse battery".chars().count() >= PASSWORD_MIN_LEN);
    }

    #[test]
    fn tests_source_covers_both_halves_of_log_out_everywhere() {
        let src = auth_tests_source("User", "my_app", IdKind::I64);
        // The half every generated app gets for free: a page that loads the account
        // row compares `auth_version` while it is there.
        assert!(src.contains("async fn password_reset_revokes_other_sessions()"));
        // The half that needs the printed `.manage(...)` line — and fails until it is
        // there, which is the only thing standing between a generated app and a
        // revocation counter nothing reads (issue #191). Its assertion names the
        // install, so the failure output is the fix.
        assert!(src.contains(
            "async fn a_session_is_dead_after_revocation_even_without_loading_the_row()"
        ));
        assert!(src.contains("revoke_sessions::<User>(state.repo(), user.id)"));
        assert!(src.contains("actor_from_session_checked(&session, &state).await"));
        assert!(src.contains("SessionRevocationVerifier::<User>::shared())"));
    }

    #[test]
    fn tests_source_covers_reset_confirmation_and_rate_limiting() {
        let src = auth_tests_source("User", "my_app", IdKind::I64);
        // The mail-capturing harness: a MemoryAdapter-backed Mailer that replaces the managed
        // one through `Config::manage_override`, so handlers and jobs both deliver to it.
        assert!(src.contains("MemoryAdapter::new()"));
        assert!(src.contains("manage_override(mailer)"));
        assert!(!src.contains("Extension(mailer)"));
        // Reset: round trip, scraped link, single use, expiry, no enumeration.
        assert!(src.contains("async fn password_reset_round_trip()"));
        assert!(src.contains("scrape_link("));
        assert!(src.contains("async fn reset_token_is_single_use()"));
        assert!(src.contains("async fn expired_reset_token_is_rejected()"));
        assert!(src.contains("reset_token_purpose::<User>()"));
        assert!(src.contains("async fn reset_request_reveals_nothing_about_accounts()"));
        assert!(src.contains("If that email exists"));
        // F2: a completed password reset must leave a second factor fully
        // intact AND must not leave the post-reset session elevated — the
        // "same bypass wearing a different hat" as begin_enrollment's own
        // fix, and previously the only one of the two with zero coverage.
        assert!(src.contains(
            "async fn password_reset_leaves_two_factor_intact_and_does_not_elevate_the_session()"
        ));
        // Confirmation round trip (and the second-visit latch).
        assert!(src.contains("async fn email_confirmation_round_trip()"));
        assert!(src.contains("already confirmed"));
        // Rate limiting: lockout via the controller's own constants, unlock via a
        // tiny-window limiter on the same controller routes.
        assert!(src.contains("for _ in 0..MAX_LOGIN_ATTEMPTS"));
        assert!(src.contains("LOCKOUT_MESSAGE"));
        assert!(src.contains("UserAuthController::routes_with_limiter"));
        assert!(src.contains("RateLimiter::new(1, Duration::from_millis(500))"));
        assert!(src.contains("tokio::time::sleep"));
    }

    #[test]
    fn tests_source_covers_two_factor_enrollment_and_challenge() {
        let src = auth_tests_source("User", "my_app", IdKind::I64);
        // The test-only TOTP arithmetic (standing in for the authenticator app)
        // and its [dev-dependencies] — nothing in the generated app itself
        // needs these.
        assert!(src.contains("fn totp_code(secret_base32: &str, unix_time: i64) -> String"));
        assert!(src.contains("use hmac::{Hmac, KeyInit, Mac};"));
        assert!(src.contains("use sha1::Sha1;"));
        assert!(src.contains("data_encoding::BASE32_NOPAD"));
        // The full happy-path round trip: enroll, confirm, recovery codes shown
        // once, dashboard reflects it, challenge with a TOTP code, challenge
        // with a recovery code, and the recovery code's single use enforced.
        assert!(src.contains("async fn mfa_enrollment_confirmation_and_challenge_round_trip()"));
        assert!(src.contains("only time they will ever be shown"));
        assert!(src.contains("Two-factor authentication is <strong>on</strong>"));
        assert!(src.contains(r#"post_form("/mfa/challenge", &[("code", &recovery_codes[0])])"#));
        // Enrollment requires the real password; a wrong code at confirm
        // RE-RENDERS in place without leaking the secret; the challenge
        // doesn't exist before enrollment; an anonymous caller never reaches
        // the MFA-status branch at all.
        assert!(src.contains("async fn mfa_enrollment_requires_the_correct_password()"));
        assert!(src.contains(
            "async fn mfa_confirm_with_a_wrong_code_re_renders_without_leaking_the_secret()"
        ));
        assert!(src.contains("async fn mfa_challenge_before_enrollment_redirects_to_enroll()"));
        assert!(src.contains(
            "async fn mfa_challenge_rejects_anonymous_visitors_without_revealing_mfa_status()"
        ));
        // Both MFA-limiter lockouts, independent of the login limiter and of
        // each other (namespaced by action) — the default MAX_MFA_ATTEMPTS
        // threshold, and a tiny-window unlock like the login limiter's.
        assert!(src.contains("async fn mfa_enroll_locks_out_after_repeated_wrong_passwords()"));
        assert!(src.contains(
            "async fn mfa_challenge_locks_out_after_max_attempts_with_the_default_limiter()"
        ));
        assert!(src.contains("async fn mfa_challenge_locks_out_after_repeated_wrong_codes()"));
        assert!(src.contains("auth_routes("));
        assert!(src.contains("MFA_LOCKOUT_MESSAGE"));
        // F3: confirm_enrollment is a 10^6-guess oracle too (it just doesn't
        // look like a login-shaped "challenge" route) — it gets its own
        // lockout test, the only one of the three MFA buckets that had none.
        assert!(src.contains("async fn mfa_confirm_locks_out_after_repeated_wrong_codes()"));
        // F4: every leak assertion in the generated tests goes through the
        // raw-or-escaped helper, never a bare `.contains("otpauth://")` that
        // a minijinja auto-escaped leak (`otpauth:&#x2f;&#x2f;…`) would sail
        // straight past.
        assert!(src.contains("fn leaks_provisioning_uri(html: &str) -> bool"));
        assert!(
            src.contains(r#"html.contains("otpauth://") || html.contains("otpauth:&#x2f;&#x2f;")"#)
        );
        assert!(!src.contains("!resp.text().contains(\"otpauth://\")"));
    }

    #[test]
    fn tests_source_covers_the_two_hijack_attacks_and_the_require_mfa_route() {
        let src = auth_tests_source("User", "my_app", IdKind::I64);
        // Findings 1 & 2: the account password alone must not be enough to
        // hijack or silently disable an existing factor — both attacks are
        // driven end to end through a real second session on the same
        // account, and both assert the victim's original factor AND all ten
        // original recovery codes still work afterwards.
        assert!(src.contains("async fn victim_and_attacker_sharing_one_account()"));
        assert!(src.contains("async fn password_alone_cannot_hijack_an_existing_factor()"));
        assert!(
            src.contains("async fn password_alone_cannot_silently_disable_an_existing_factor()")
        );
        assert!(src.contains(r#"resp.assert_redirect("/mfa/challenge");"#));
        // Finding 5: confirming enrollment elevates on the spot — tested WITHOUT
        // the +30s skew every other TOTP code in this file uses.
        assert!(src.contains("async fn confirming_enrollment_elevates_the_session_immediately()"));
        assert!(src.contains("let code = totp_code(&secret, tokens::now_secs());\n    client\n        .post_form(\"/mfa/enroll/confirm\""));
        // Finding 3: the RequireMfa-guarded sample route, asserted both ways —
        // unelevated refused, elevated admitted — and that logging back in
        // (without the challenge) demands it again.
        assert!(
            src.contains(
                "async fn require_mfa_route_demands_an_elevated_session_not_just_a_login()"
            )
        );
        assert!(src.contains(
            r#".get("/settings/security")
        .await
        .assert_redirect("/mfa/challenge");"#
        ));
        // Findings 4 & 6: garbage input (including a hyphenated near-miss TOTP
        // code) is rejected fast — proof no recovery-code Argon2 work ran.
        assert!(src.contains(
            "async fn mfa_challenge_rejects_garbage_without_expensive_verification_work()"
        ));
        assert!(src.contains("started.elapsed()"));
        // F1: a password-only session must not be able to complete an
        // enrollment while a legitimate re-enrollment is pending — the
        // scenario the two hijack tests above don't cover, since both of
        // them attack an account with no enrollment in flight.
        assert!(src.contains("async fn password_alone_cannot_complete_a_pending_re_enrollment()"));
        assert!(src.contains("a fresh pending secret must differ from the active one"));
    }

    #[test]
    fn custom_names_flow_through_the_templates() {
        let src = auth_controller_source("account", "my_app", IdKind::I64);
        assert!(src.contains("pub struct AccountAuthController"));
        assert!(src.contains("use crate::resources::account::{Account, AccountRecoveryCode};"));
        assert!(src.contains("CurrentUser<Account>"));
        // MFA types are name-scoped too.
        assert!(src.contains("mfa_routes_with::<Account, AccountRecoveryCode>(config)"));
        let src = auth_resource_source("account", IdKind::I64);
        assert!(src.contains("pub struct Account"));
        assert!(src.contains("impl onrush::auth::AuthUser for Account"));
        assert!(src.contains("impl onrush::auth::ConfirmableUser for Account"));
        assert!(src.contains("impl onrush::auth::mfa::TotpUser for Account"));
        assert!(src.contains("pub struct AccountRecoveryCode"));
        assert!(src.contains("impl onrush::auth::mfa::RecoveryCodeRecord for AccountRecoveryCode"));
        let src = auth_tests_source("account", "my_app", IdKind::I64);
        assert!(src.contains("account_auth_controller::"));
        assert!(src.contains("AccountAuthController::routes_with_limiter"));
    }

    #[test]
    fn app_crate_name_reads_the_package_table_only() {
        let base = std::env::temp_dir().join(format!("rush-gen-auth-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"my-app\"\nedition = \"2024\"\n[dependencies]\nonrush = { git = \"x\" }\n",
        )
        .unwrap();
        // Dashes map to underscores, the way cargo names the lib target — while the
        // raw package name (what `cargo run --bin` selects) keeps them.
        assert_eq!(app_crate_name(&base), Some("my_app".to_string()));
        assert_eq!(app_package_name(&base), Some("my-app".to_string()));
        // A `name` outside [package] (e.g. a dependency table) is not the package name.
        fs::write(
            base.join("Cargo.toml"),
            "[workspace]\n[dependencies.foo]\nname = \"nope\"\n",
        )
        .unwrap();
        assert_eq!(app_crate_name(&base), None);
        assert_eq!(app_package_name(&base), None);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn ensure_dependency_uncomments_inserts_or_detects() {
        let base = std::env::temp_dir().join(format!("rush-gen-auth-dep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let manifest = |body: &str| {
            fs::write(base.join("Cargo.toml"), body).unwrap();
        };
        let read = || fs::read_to_string(base.join("Cargo.toml")).unwrap();
        // `ensure_dependency` still serves the plain third-party crates the
        // generators need (serde, serde_json, tracing, and the MFA tests'
        // dev-dependencies). The onrush extension crates are no longer added this
        // way — they are features of the umbrella now (`ensure_umbrella_feature`) —
        // but the machinery is the same, so exercise it with the same shapes.
        let auth_line = r#"onrush-auth = { git = "https://github.com/onrush-rs/onrush" }"#;
        let mailer_line = r#"onrush-mailer = { git = "https://github.com/onrush-rs/onrush" }"#;
        let ensure_auth = || ensure_dependency(&base, "onrush-auth", auth_line);

        // Already present → untouched.
        manifest("[dependencies]\nonrush-auth = { git = \"x\" }\n");
        assert_eq!(ensure_auth(), AuthDep::Present);
        manifest("[dependencies.onrush-auth]\ngit = \"x\"\n");
        assert_eq!(ensure_auth(), AuthDep::Present);

        // The scaffold's commented line is uncommented in place (trailing comment kept).
        manifest(
            "[dependencies]\nonrush = { git = \"x\" }\n# onrush-auth = { git = \"x\" }    # password authentication on the Session\n",
        );
        assert_eq!(ensure_auth(), AuthDep::Added);
        let out = read();
        assert!(out.contains("\nonrush-auth = { git = \"x\" }    # password authentication"));
        assert!(!out.contains("# onrush-auth"));
        // …and a re-run now sees it as present (idempotent).
        assert_eq!(ensure_auth(), AuthDep::Present);

        // No commented line → inserted right after [dependencies].
        manifest("[package]\nname = \"a\"\n\n[dependencies]\nonrush = { git = \"x\" }\n");
        assert_eq!(ensure_auth(), AuthDep::Added);
        let out = read();
        assert!(out.contains("[dependencies]\nonrush-auth = { git = "));

        // No [dependencies] table at all → manual (the recipe prints the line).
        manifest("[package]\nname = \"a\"\n");
        assert_eq!(ensure_auth(), AuthDep::Manual);
        assert!(!read().contains("onrush-auth"));

        // Section-aware: an onrush-auth line in [patch.…] (or any other table) must
        // not mask a missing [dependencies] entry — the real dependency is added.
        manifest(
            "[dependencies]\nonrush = { git = \"x\" }\n\n[patch.\"x\"]\nonrush-auth = { path = \"../onrush-auth\" }\n",
        );
        assert_eq!(ensure_auth(), AuthDep::Added);
        let out = read();
        assert!(out.contains("[dependencies]\nonrush-auth = { git = "));
        // …and the patch entry is untouched.
        assert!(out.contains("[patch.\"x\"]\nonrush-auth = { path = "));

        // The same machinery serves onrush-mailer: the scaffold's commented line is
        // uncommented, and the two crates are independent (auth present doesn't
        // satisfy mailer).
        manifest(
            "[dependencies]\nonrush-auth = { git = \"x\" }\n# onrush-mailer = { git = \"x\" }  # email with pluggable transports\n",
        );
        assert_eq!(
            ensure_dependency(&base, "onrush-mailer", mailer_line),
            AuthDep::Added
        );
        let out = read();
        assert!(out.contains("\nonrush-mailer = { git = \"x\" }  # email"));
        assert_eq!(
            ensure_dependency(&base, "onrush-mailer", mailer_line),
            AuthDep::Present
        );

        // Name matching is exact up to `=`: a longer crate name sharing the prefix
        // must not satisfy the dependency.
        manifest("[dependencies]\nonrush-mailer-extras = { git = \"x\" }\n");
        assert_eq!(
            ensure_dependency(&base, "onrush-mailer", mailer_line),
            AuthDep::Added
        );
        assert!(read().contains("[dependencies]\nonrush-mailer = { git = "));

        fs::remove_dir_all(&base).ok();
    }

    // Regression test for the HIGH-2 defect: the `passkeys` feature used to be
    // declared as `passkeys = ["onrush-auth/passkeys", "dep:serde"]`, which is
    // only valid manifest TOML when `serde` itself is declared
    // `optional = true`. `ensure_dependency` correctly leaves an *already
    // present* `serde` line alone (the same "never a risky rewrite" posture
    // every other `ensure_dependency` call takes) — so on any app that already
    // depended on serde non-optionally (the common case: `rush gen job` alone
    // puts `use serde::{Deserialize, Serialize}` in generated code), the
    // resulting Cargo.toml failed to parse with `feature "passkeys" includes
    // "dep:serde", but "serde" is not an optional dependency` — every build,
    // even with the feature off. The fix: `passkeys` never references
    // `dep:serde`, and `serde` is added as an ordinary, always-on dependency
    // (see `passkeys_serde_dep_line`'s doc for the reverse trap this also
    // closes — a fresh scaffold's serde silently gated behind the feature
    // would break a *later* `rush gen job`, which needs it unconditionally).
    #[test]
    fn passkeys_feature_and_an_existing_serde_dependency_do_not_conflict() {
        let base = std::env::temp_dir().join(format!("rush-gen-auth-serde-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let manifest = |body: &str| {
            fs::write(base.join("Cargo.toml"), body).unwrap();
        };
        let read = || fs::read_to_string(base.join("Cargo.toml")).unwrap();

        // The app already depends on serde, non-optionally, for its own reasons
        // (e.g. a prior `rush gen job`) — exactly the shape that broke before.
        manifest(
            "[package]\nname = \"a\"\n\n[dependencies]\nonrush = { git = \"x\" }\n\
             serde = { version = \"1\", features = [\"derive\"] }\n",
        );
        let before = read();

        // `ensure_dependency` must see it as already satisfied and leave it
        // byte-for-byte untouched — in particular, it must NOT gain
        // `optional = true` (that would be the risky rewrite this generator's
        // whole `ensure_dependency` design refuses to attempt).
        assert_eq!(
            ensure_dependency(&base, "serde", &passkeys_serde_dep_line()),
            AuthDep::Present
        );
        assert_eq!(
            read(),
            before,
            "an already-present serde dependency must be untouched"
        );
        assert!(
            !read().contains("optional"),
            "must not have injected `optional = true` into the app's own serde dependency"
        );

        // The feature declaration itself must not reference `dep:serde` — that
        // is the other half of the fix: with serde depended on unconditionally,
        // nothing needs to gate it behind the feature at all.
        assert_eq!(
            ensure_feature(&base, "passkeys", &["onrush-auth/passkeys"]),
            AuthDep::Added
        );
        let out = read();
        assert!(
            out.contains(r#"passkeys = ["onrush-auth/passkeys"]"#),
            "got: {out}"
        );
        assert!(
            !out.contains("dep:serde"),
            "the passkeys feature must not require serde to be optional: {out}"
        );

        fs::remove_dir_all(&base).ok();
    }

    // The reverse trap: on a *fresh* scaffold with no serde dependency yet,
    // `rush gen auth` must add serde as an ordinary dependency — not one gated
    // behind the `passkeys` feature — so a later `rush gen job` (which emits
    // plain `use serde::{Deserialize, Serialize}`, unconditionally) still
    // compiles with the `passkeys` feature off.
    #[test]
    fn a_fresh_scaffolds_serde_dependency_is_not_gated_behind_the_passkeys_feature() {
        let base =
            std::env::temp_dir().join(format!("rush-gen-auth-serde-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"a\"\n\n[dependencies]\nonrush = { git = \"x\" }\n",
        )
        .unwrap();

        assert_eq!(
            ensure_dependency(&base, "serde", &passkeys_serde_dep_line()),
            AuthDep::Added
        );
        let out = fs::read_to_string(base.join("Cargo.toml")).unwrap();
        assert!(out.contains("serde = "), "got: {out}");
        assert!(
            !out.contains("optional"),
            "a fresh scaffold's serde dependency must be unconditional, not `optional = true`: {out}"
        );

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn upgrade_reports_the_steps_to_the_router_and_writes_nothing() {
        let base =
            std::env::temp_dir().join(format!("rush-gen-auth-upgrade-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/resources")).unwrap();
        fs::create_dir_all(base.join("src/controllers")).unwrap();
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let root = base.clone();
            crate::quiet::capture(|| cmd_gen_auth_at(&args, || Ok(root)))
        };
        // No resource: refused, and the message names `rush gen auth`.
        let (result, _) = run(&["--upgrade"]);
        assert!(result.unwrap_err().contains("rush gen auth User"));

        // A 0.24 app: no actions, no router mount, the old handlers and the old reset call.
        let fresh = auth_resource_source("User", IdKind::Uuid);
        let start = fresh.find("#[onrush::actions]").unwrap();
        let end = start + fresh[start..].find("\n}\n").unwrap() + 3;
        let old_resource = format!("{}{}", &fresh[..start], &fresh[end..]);
        fs::write(base.join("src/resources/user.rs"), &old_resource).unwrap();
        fs::write(
            base.join("src/controllers/user_auth_controller.rs"),
            ".route(\"/login\", get(Self::login_form).post(Self::login))\n\
             onrush::auth::consume_password_reset::<User>(..)\n",
        )
        .unwrap();
        fs::write(
            base.join("src/lib.rs"),
            "declare \"/login\", \"/logout\";\n",
        )
        .unwrap();
        let before = fs::read_to_string(base.join("src/resources/user.rs")).unwrap();
        let (result, out) = run(&["--upgrade", "--dry-run"]);
        result.unwrap();
        assert!(out.contains("nothing was written"), "{out}");
        for want in [
            "missing: register, confirm_email, reset_password, change_password, revoke_sessions",
            "use onrush::auth::{actions as auth, input};",
            "async fn reset_password(&self, input: &input::ResetPassword",
            ".merge(onrush::auth::routes::<crate::resources::user::User>())",
            "\"/password/change\", \"/sessions/revoke\" and \"/mfa/disable\"",
            "(/login)",
            "consume_password_reset",
        ] {
            assert!(out.contains(want), "missing {want:?} in: {out}");
        }
        assert!(!out.contains("__STRUCT_NAME__"), "{out}");
        assert_eq!(
            fs::read_to_string(base.join("src/resources/user.rs")).unwrap(),
            before
        );

        // A current app: nothing to change.
        fs::write(base.join("src/resources/user.rs"), &fresh).unwrap();
        fs::write(base.join("src/controllers/user_auth_controller.rs"), "").unwrap();
        fs::write(
            base.join("src/lib.rs"),
            "declare \"/password/change\", \"/sessions/revoke\", \"/mfa/disable\";\n\
             browser.merge(onrush::auth::routes::<crate::resources::user::User>());\n",
        )
        .unwrap();
        let (result, out) = run(&["--upgrade"]);
        result.unwrap();
        assert!(out.contains("already uses the auth router"), "{out}");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn regenerate_refusal_prints_the_upgrade_recipe_for_old_resources() {
        let base = std::env::temp_dir().join(format!("rush-gen-auth-rerun-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/resources")).unwrap();
        let files = generate_auth("User", "demo", IdKind::I64);

        // Current-generation resource (has the reset columns) → the plain refusal.
        fs::write(
            base.join("src/resources/user.rs"),
            auth_resource_source("User", IdKind::I64),
        )
        .unwrap();
        let msg = regenerate_refusal(&base, "User", &files);
        assert!(msg.contains("already generated"), "got: {msg}");
        assert!(!msg.contains("To upgrade by hand"), "got: {msg}");
        assert!(msg.contains("rush gen auth --upgrade User"), "got: {msg}");

        // Old-generation resource (no reset columns) → the refusal carries the
        // manual upgrade recipe: columns, trait impl, migration note, regeneration.
        fs::write(
            base.join("src/resources/user.rs"),
            "pub struct User { pub id: i64, pub email: String, pub password_hash: String }\n",
        )
        .unwrap();
        let msg = regenerate_refusal(&base, "User", &files);
        assert!(msg.contains("older `rush gen auth`"), "got: {msg}");
        assert!(msg.contains("pub confirmed_at: Option<i64>"), "got: {msg}");
        assert!(
            msg.contains("pub password_reset_token_digest: Option<String>"),
            "got: {msg}"
        );
        assert!(
            msg.contains("pub password_reset_sent_at: Option<i64>"),
            "got: {msg}"
        );
        assert!(
            msg.contains("impl onrush::auth::ConfirmableUser for User"),
            "got: {msg}"
        );
        assert!(
            msg.contains("rush db diff add_user_auth_columns"),
            "got: {msg}"
        );
        assert!(msg.contains("re-run `rush gen auth`"), "got: {msg}");
        // The same old resource also predates the MFA columns, so the recipe
        // covers those too.
        assert!(
            msg.contains("pub totp_secret_encrypted: Option<String>"),
            "got: {msg}"
        );
        assert!(
            msg.contains("pub totp_pending_secret_encrypted: Option<String>"),
            "got: {msg}"
        );
        assert!(
            msg.contains("impl onrush::auth::mfa::TotpUser for User"),
            "got: {msg}"
        );
        assert!(msg.contains("UserRecoveryCode"), "got: {msg}");

        // A resource with the reset/revocation columns but NOT the MFA ones
        // still gets the upgrade recipe, MFA step included (the recipe is one
        // fixed sequence — step 1's "add any missing columns" phrasing is
        // what absorbs the columns this resource already has).
        fs::write(
            base.join("src/resources/user.rs"),
            auth_resource_source("User", IdKind::I64).replace("totp_secret_encrypted", "not_totp"),
        )
        .unwrap();
        let msg = regenerate_refusal(&base, "User", &files);
        assert!(msg.contains("older `rush gen auth`"), "got: {msg}");
        assert!(
            msg.contains("pub totp_secret_encrypted: Option<String>"),
            "got: {msg}"
        );

        // A resource with TOTP already (current-generation MFA columns) but
        // predating passkeys gets ONLY the passkeys upgrade step, not the MFA
        // one again — and it points at regenerating the controller for the
        // cross-factor gate rather than hand-patching it.
        fs::write(
            base.join("src/resources/user.rs"),
            auth_resource_source("User", IdKind::I64),
        )
        .unwrap();
        // `auth_resource_source` already carries the passkey columns (this
        // version generates them unconditionally, cfg-gated), so writing it
        // verbatim above means the resource is NOT actually missing
        // `webauthn_reg_state` — strip it back out to simulate a resource
        // from a version that had TOTP but not yet passkeys.
        fs::write(
            base.join("src/resources/user.rs"),
            auth_resource_source("User", IdKind::I64).replace("webauthn_reg_state", "wa_reg_state"),
        )
        .unwrap();
        let msg = regenerate_refusal(&base, "User", &files);
        assert!(msg.contains("older `rush gen auth`"), "got: {msg}");
        assert!(
            !msg.contains("pub totp_secret_encrypted: Option<String>,\n"),
            "MFA step must not repeat when TOTP columns already exist: {msg}"
        );
        assert!(
            msg.contains("pub webauthn_reg_state: Option<String>"),
            "got: {msg}"
        );
        assert!(
            msg.contains("impl onrush::auth::passkey::WebauthnUser for User"),
            "got: {msg}"
        );
        assert!(msg.contains("UserPasskey"), "got: {msg}");
        assert!(
            msg.contains("NOT something to hand-patch"),
            "the cross-factor gate must point at regenerating the controller, not a hand-patch: {msg}"
        );

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn cmd_rejects_bad_names_and_extra_args() {
        let s = String::from;
        // Help is help anywhere.
        assert!(cmd_gen_auth(&[s("--help")]).is_ok());
        assert!(cmd_gen_auth(&[s("Account"), s("-h")]).is_ok());
        // Keywords and prelude collisions are refused before any IO.
        let err = cmd_gen_auth(&[s("type")]).unwrap_err();
        assert!(err.contains("Rust keyword"), "got: {err}");
        let err = cmd_gen_auth(&[s("session")]).unwrap_err();
        assert!(err.contains("onrush::prelude::Session"), "got: {err}");
        assert!(cmd_gen_auth(&[s("../evil")]).is_err());
        // Field specs (or any second argument) are refused — the columns are fixed.
        let err = cmd_gen_auth(&[s("User"), s("email:string")]).unwrap_err();
        assert!(err.contains("takes only a resource name"), "got: {err}");
    }

    #[test]
    fn cmd_outside_a_project_is_refused() {
        // Same guard as `gen resource` (skip when an ancestor is a real onrush app —
        // running there would write into it).
        if crate::find_app_root().is_err() {
            let err = cmd_gen_auth(&[]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
    }

    #[test]
    fn cmd_generates_and_refuses_to_regenerate() {
        // A miniature onrush app in a temp dir; run the command from inside it via
        // the pure pieces (cmd_gen_auth resolves the root from the cwd, which tests
        // must not change — parallel-unsafe — so exercise the write path directly).
        let base = std::env::temp_dir().join(format!("rush-gen-auth-app-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"demo\"\n[dependencies]\nonrush = { git = \"x\" }\n",
        )
        .unwrap();

        let files = generate_auth("User", &app_crate_name(&base).unwrap(), IdKind::I64);
        crate::write_files(&base, &files).unwrap();
        assert!(base.join("src/resources/user.rs").exists());
        assert!(
            base.join("src/controllers/user_auth_controller.rs")
                .exists()
        );
        assert!(base.join("tests/user_auth.rs").exists());
        // Re-running refuses (the write_files pre-flight) and writes nothing new.
        let err = crate::write_files(&base, &files).unwrap_err();
        assert!(err.contains("refusing to overwrite"), "got: {err}");

        fs::remove_dir_all(&base).ok();
    }
}
