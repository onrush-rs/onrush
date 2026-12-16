# Experimental extensions

Some extensions are **experimental**. They are not part of the supported release.

## What "experimental" means

- The API can change or go away in any release.
- A change needs no Breaking entry in the changelog.
- The compatibility policy and the promises of the release checks do not cover them.
- The workspace still builds and tests them in CI.
- The headline lists of the project do not advertise them. Full lists, such as the crate tables, mark them "experimental".

Use an experimental extension only if you accept these terms. Pin the exact release, and read the changelog before you upgrade.

## The experimental extensions

- **Clustering** (`onrush-cluster`, feature `cluster`): multi-node pub/sub over iroh. See [Clustering](clustering.md).
- **WebMCP** (`onrush-webmcp`, feature `webmcp`): server-side WebMCP tools for browser agents. See [WebMCP](webmcp.md).
- **Cloud storage** (`onrush-storage-cloud`, feature `storage-cloud`): S3, GCS and Azure adapters for the `Storage` trait. See [Cloud storage](cloud-storage.md).

The decision is recorded in ADR 0007 (`docs/design/0007-release-scope-experimental-extensions.md`).
