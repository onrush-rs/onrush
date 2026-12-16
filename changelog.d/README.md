# Changelog fragments

Every PR that changes behaviour adds **one new file here** instead of editing
`CHANGELOG.md`. Concurrent PRs then never conflict on the changelog, and a stacked
PR keeps its entry when the PR below it merges. The release step
(`RELEASING.md` step 2) folds every fragment into the `## X.Y.Z (unreleased)`
section of `CHANGELOG.md` and deletes them.

## Format

Name the file `<slug>.md` — lowercase letters, digits, `.`, `_` or `-`; the
slice or branch name is a good slug (`x4-generator-anchors.md`). Inside, use the
same `###` headings and bullet style as `CHANGELOG.md`:

```md
### Breaking

- **Short title (slice id).** What changed and why. Upgrade: what an app
  must do.

### Added

- **`NewApi::method`.** What it does.
```

Before 1.0 there are no deprecation periods (`RELEASING.md`, "Compatibility policy before
1.0"). A removal goes under `### Breaking`, with the replacement. Do not use `### Deprecated` for onrush's own API.

Allowed headings, in the order the release section lists them: `Breaking`,
`Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, `Security`,
`Upgrade notes`. Each section starts with a `- ` bullet; continuation lines are
indented as usual. Behaviour changes go under `### Changed` as a
`Behaviour change:` bullet.

```sh
python3 scripts/changelog.py check      # what CI runs
python3 scripts/changelog.py collect --dry-run   # preview the folded CHANGELOG.md
```

Collected entries keep the fragments' file-name order (alphabetical) within
each heading, after the entries already in `CHANGELOG.md`.
