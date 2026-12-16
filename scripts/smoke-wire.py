#!/usr/bin/env python3
"""The edit the scaffold-smoke lanes still make by hand, after the generators ran.

Everything `rush gen resource|auth|mcp|live|job|mailer|tailwind` prints as wiring, the
generators now apply themselves at the scaffold's `// rush:…` anchors (X4), so the lanes
no longer patch `src/lib.rs` / `src/main.rs`. One thing stays here because no generator
does it, and a real owner also does it by hand: `gen auth`'s OPTIONAL passkeys step (the
`Webauthn` handle built from configuration, behind the app's `passkeys` cargo feature).
The generator leaves that to the owner on purpose. It goes in at the same `// rush:manage`
anchor.

(tests/notes_crud.rs used to be patched here to register an owner first; `gen resource`
now does that itself when `gen auth` has wired `SessionRevocationVerifier`, H1.)

Shared by both scaffold-smoke lanes (the default uuid app and the PostgreSQL `--id i64`
app). Run from the app directory. If the anchor stops matching exactly
once, the lane fails by name instead of silently testing something else.
"""
import pathlib
import sys


def apply(path, edits):
    p = pathlib.Path(path)
    src = p.read_text()
    for anchor, replacement in edits:
        if src.count(anchor) != 1:
            sys.exit(f"wiring anchor not found exactly once in {path}: {anchor!r}")
        src = src.replace(anchor, replacement, 1)
    p.write_text(src)


apply("src/lib.rs", [
    (
        "    // rush:manage\n",
        "    #[cfg(feature = \"passkeys\")]\n"
        "    let app = {\n"
        "        let rp_id = std::env::var(\"WEBAUTHN_RP_ID\")\n"
        "            .map_err(|_| onrush::Error::internal(\"WEBAUTHN_RP_ID must be set to enable passkeys\"))?;\n"
        "        let rp_origin_str = std::env::var(\"WEBAUTHN_RP_ORIGIN\")\n"
        "            .map_err(|_| onrush::Error::internal(\"WEBAUTHN_RP_ORIGIN must be set to enable passkeys\"))?;\n"
        "        let rp_origin = onrush::auth::passkey::Url::parse(&rp_origin_str)\n"
        "            .map_err(|e| onrush::Error::internal(format!(\"WEBAUTHN_RP_ORIGIN is not a valid URL: {e}\")))?;\n"
        "        let webauthn = onrush::auth::passkey::build_webauthn(&rp_id, &rp_origin, \"Smoke\")?;\n"
        "        app.manage(std::sync::Arc::new(webauthn))\n"
        "    };\n"
        "    #[cfg(not(feature = \"passkeys\"))]\n"
        "    let app = app;\n"
        "    // rush:manage\n",
    ),
])
