#!/usr/bin/env python3
"""Aim the generated auth tests at the ejected handlers (scaffold-smoke lane).

`rush eject auth --controller` swaps the app's mount from the library router to
`src/controllers/<name>_auth.rs`. The generated tests/<name>_auth.rs builds one router by hand for
the tests that need a tiny limiter window or a peer limit: it calls `onrush::auth::routes_with`
with an `AuthConfig`. The ejected handlers take an `AuthSettings` of the same shape, so this script
rewrites the lines that build that router and nothing else. Every other test then runs unchanged against the
ejected code: it must pass the same flows as the library router.

Run from the app directory, after the eject. If the helper stops matching exactly once, the lane
fails by name instead of silently testing the library router.
"""
import pathlib
import re
import sys

tests = sorted(pathlib.Path("tests").glob("*_auth.rs"))
if len(tests) != 1:
    sys.exit(f"expected exactly one tests/*_auth.rs, found {[str(t) for t in tests]}")
path = tests[0]
singular = path.stem[: -len("_auth")]
src = path.read_text()

crate = re.search(r"(\w+)::build_app\(", src)
model = re.search(r"onrush::auth::routes_with::<(\w+)>\(", src)
if not crate or not model:
    sys.exit(f"the auth_routes helpers in {path} no longer match what this script rewrites")
handlers = f"{model.group(1)}Auth"
module = f"{crate.group(1)}::controllers::{singular}_auth"

# Every build of the router by hand: `routes_with::<User>(AuthConfig::new().…)`.
calls = src.count(f"onrush::auth::routes_with::<{model.group(1)}>(")
configs = src.count("AuthConfig::new()")
if calls < 2 or calls != configs:
    sys.exit(f"expected the same number (2 or more) of routes_with calls and AuthConfig::new() in {path}: {calls} / {configs}")
src = src.replace(f"onrush::auth::routes_with::<{model.group(1)}>(", f"{module}::{handlers}::routes_with(")
src = src.replace("AuthConfig::new()", f"{module}::AuthSettings::new()")
old_use = "use onrush::auth::router::{AuthConfig, LOCKOUT_MESSAGE, MAX_LOGIN_ATTEMPTS};"
if src.count(old_use) != 1:
    sys.exit(f"the AuthConfig import in {path} is not there exactly once")
src = src.replace(old_use, "use onrush::auth::router::{LOCKOUT_MESSAGE, MAX_LOGIN_ATTEMPTS};")
path.write_text(src)
