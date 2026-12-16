//! Upstream-Toasty guard matrix for record key types on SQLite (U1a): bare
//! `#[key] #[auto] id: Uuid` (`bu`), bare `#[key] #[auto] id: i64` (`bi`) and the i64
//! reproducer cases (`rep`). Plain Toasty only, like its predecessor
//! `toasty_auto_i64_key.rs`, whose cases are in `rep` (and are named below). The cases
//! live in `common/toasty_key_matrix.rs` so the PostgreSQL lane (`postgres.rs`) runs the
//! same assertions.
//!
//! Where the old file's cases went (`rep::` unless noted):
//!
//! - `auto_i64_key_has_many_include` -> `has_many_include`
//! - `auto_i64_key_belongs_to_include` -> `belongs_to_include`
//! - `auto_i64_key_above_i32_max_round_trips` -> `above_i32_max`
//! - `control_manual_i64_key_has_many_include` -> `control_manual_i64_has_many_include`
//! - `control_auto_u64_key_includes` -> `control_u64_includes`
//!
//! The toasty#1200 background (SQLite capped an auto-increment column at `Integer(4)`, and
//! since 0.9 that bridged as `I32`) is in the workspace Cargo.toml next to the toasty pin. Toasty
//! 0.12 stores the column in 8 bytes, so the nine cases that failed on 0.11 are plain tests
//! now. They guard against a regression upstream (tests/auto_keys.rs is the onrush-level twin).

#[macro_use]
#[path = "common/toasty_key_matrix.rs"]
mod matrix;

const SQLITE: &str = "sqlite::memory:";

/// A case that failed on SQLite under toasty 0.11 (toasty#1200). It runs as a plain test.
macro_rules! canary {
    ($name:ident, $call:expr) => {
        #[tokio::test]
        async fn $name() {
            $call.await
        }
    };
}

/// One SQLite test per case. The toasty#1200 cases (a bare `#[auto] i64` key is an `I32` on
/// SQLite) failed under toasty 0.11 and pass on 0.12. Their PostgreSQL twins run in
/// `postgres.rs`.
macro_rules! sqlite_case {
    (bi, includes) => {
        canary!(includes, super::matrix::bi::includes(super::SQLITE, false));
    };
    (bi, any_none) => {
        canary!(any_none, super::matrix::bi::any_none(super::SQLITE, false));
    };
    (bi, nullable_fk_include) => {
        canary!(
            nullable_fk_include,
            super::matrix::bi::nullable_fk_include(super::SQLITE, false)
        );
    };
    (bi, nullable_fk_any) => {
        canary!(
            nullable_fk_any,
            super::matrix::bi::nullable_fk_any(super::SQLITE, false)
        );
    };
    ($f:ident, $c:ident) => {
        #[tokio::test]
        async fn $c() {
            super::matrix::$f::$c(super::SQLITE, false).await
        }
    };
}

macro_rules! sqlite_rep_case {
    (has_many_include) => {
        canary!(
            has_many_include,
            super::matrix::rep::has_many_include(super::SQLITE, false)
        );
    };
    (belongs_to_include) => {
        canary!(
            belongs_to_include,
            super::matrix::rep::belongs_to_include(super::SQLITE, false)
        );
    };
    (any_none) => {
        canary!(any_none, super::matrix::rep::any_none(super::SQLITE, false));
    };
    (above_i32_max) => {
        canary!(
            above_i32_max,
            super::matrix::rep::above_i32_max(super::SQLITE, false)
        );
    };
    (above_i32_max_via_create_and_include) => {
        canary!(
            above_i32_max_via_create_and_include,
            super::matrix::rep::above_i32_max_via_create_and_include(super::SQLITE, false)
        );
    };
    ($r:ident) => {
        #[tokio::test]
        async fn $r() {
            super::matrix::rep::$r(super::SQLITE, false).await
        }
    };
}

macro_rules! sqlite_suite {
    (families: [$($f:ident),*]; cases: [$($c:ident),*]; rep: [$($r:ident),*];) => {
        sqlite_suite!(@fam [$($c),*] $($f),*);
        mod rep {
            $( sqlite_rep_case!($r); )*
        }
    };
    (@fam $cases:tt $($f:ident),*) => {
        $( sqlite_suite!(@one $f $cases); )*
    };
    (@one $f:ident [$($c:ident),*]) => {
        mod $f {
            $( sqlite_case!($f, $c); )*
        }
    };
}

matrix!(sqlite_suite);
