//! Pin the derive's diagnostics — the misuse cases below used to compile silently (and
//! fail at runtime in baffling ways) or error with bare messages. Each `.stderr`
//! expectation is the contract: a regression in the message quality fails this suite.
//!
//! The happy-path *behavior* of the generated code (CRUD bridge, changeset,
//! validations, query bridge, field handles) is covered end-to-end in
//! `onrush-orm`'s unit and integration tests.
//!
//! The `mcp_*` cases pin the MCP authoring macros (`#[mcp_tool]`, `#[mcp_resource]`,
//! `#[mcp_prompt]`) the same way: uri-template/parameter mismatches, a misplaced
//! `McpCtx`, wrong return shapes, and the `ArgSchema` on_unimplemented output, with
//! the combined pass case in `tests/ui/pass/mcp_all_macros.rs`. Their happy-path
//! behavior runs end-to-end in `onrush-mcp`'s `macro_tool` / `macro_resource_prompt`
//! integration tests.

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    // Generated code must compile and run for a model using every attribute kind.
    t.pass("tests/ui/pass/*.rs");
    // Misuse must fail at compile time, with the pinned diagnostics.
    t.compile_fail("tests/ui/*.rs");
}
