# ADR 0040: Run 4 polish: CSV for people, a picker label, trusted labels for anonymous viewers

Status: accepted (0.32).

## Context

The fourth dogfood run left small findings. Four of them add or change API.

- **R4-15.** The CSV header mixed titles and raw names. A foreign key printed a raw uuid. A time printed as epoch seconds.
- **R4-16.** `label_with` is one text for the picker and the pages. A shop wanted the live price in the picker and the stored price on the page.
- **R4-6.** With no edge policy, an anonymous viewer got a text input and `(hidden)` labels for a reference to a trusted target, although the same viewer could open the pages of that target.
- **R4-13.** `conn.param(name)` read a path segment and `conn.params()` read the query. `route_param::<T>(name)` already existed.

## Decisions

1. **CSV headers use the column title, then the humanized name.** This is the rule of the derived pages (`column_label_in`), so the file and the page agree and a locale applies. `?headers=names` stays raw and machine-friendly.
2. **A labelled foreign key gets an extra column after the key.** The key keeps its own column (`Customer id`), because a program needs the key. The label column (`Customer`) is for people. We chose an extra column over replacing the key because a join on the file needs the key. The label is read as the viewer with the rules of the pages: an actor-aware target decides in the data layer; another target needs the edge policy to allow `List` (one check for each export, not for each key), or a signed-in viewer, or derived pages of the target. A row that the viewer may not read prints `(hidden)`.
3. **Times are ISO 8601 with a numeric offset in the app zone**, in both header modes. A program can parse them, and a person reads the local time. `Decimal` and numbers are unchanged.
4. **`ExportViewer` carries who reads the export** (actor, impersonator, session, edge policy, zone, locale). `respond` needs it for the labels and the zone. The JSON edge and the derived edge build it.
5. **`picker_label_with = path::fn`** is a second struct-level function. It needs `label` or `label_with`, so the page text is always defined. A one-function app is unchanged. We did not add a second argument to `label_with`, because the macro keeps one value for each key.
6. **A trusted target with no edge policy is readable by an anonymous viewer when the app mounts its derived pages (`show` or `list` on the HTML edge).** Those pages are open to the same viewer, so the label or the picker adds no row that the viewer could not open. A target with no pages stays closed to an anonymous viewer (ADR 0011). A layer of the app that guards the pages is invisible to onrush: the rule is that the mount is the declaration of "this resource is open".
7. **`Conn::param` and `param_i64` go.** `route_param::<T>` is typed and fails loudly on a typo. `param` returned `None` for a typo, which hid the bug. Pre-1.0, so no shim.
8. **The CSV body ends with an error when the table outgrows the maximum while it streams.** The next window is read only after the client took the last chunk, so the check sees rows that arrive during the download.
9. **The MCP idempotency scope includes the mount path.** Two mounts can define a tool of the same name for the same user.

## Consequences

- An app that called `csv::respond` itself adds an `ExportViewer`.
- An anonymous form of a mounted trusted target shows a select. An app that wanted it closed adds an edge `Policy` or does not mount the target.
- Reading a window after the previous chunk was taken costs a little latency for a slow client. It keeps memory at one window.
