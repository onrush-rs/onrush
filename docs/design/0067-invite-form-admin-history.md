# ADR 0067: The invite form picks foreign keys, and three small fixes of the eleventh run

Status: accepted (0.39).

## Context

The eleventh dogfood run (a clinic booking app) found four faults.

- **R7-5 (open since run 7).** The built-in `/invite` page leaves out a writable `belongs_to` column of the invite model. `authentication.md` promises "the writable columns". The page called `conn.form_for::<I>(..)`, and `form_for` leaves a foreign key out unless it has options.
- **History.** The History of a derived show page needs `can.edit`. An audited resource with `operations(list, show)` and typed actions has no edit, so nobody sees its History.
- **Admin in a test.** Under `Config::for_test()` the admin never asked an edge `Policy` for a read. A test could not check "only admins open the back office". The way out (`config.test_harness = false`) was in one paragraph only.
- **Unrouted action.** A typed action with an HTML edge that `routes!` does not list has no route. The request is a `405`, with no hint.

## Decisions

1. **The invite page renders a labelled `<select>` for a writable foreign key.** It calls `conn.choices_for::<I>()` and `conn.form_for_as(.., &choices, &actor)`. The picker is the one of the derived pages: the rows the sender may read, narrowed by `#[rush(choices = ..)]`, with a label from `#[rush(label)]` or `label_with`. The page does the same on every re-render (a 422 and a rate-limit refusal). It also reads as the sender now, so a `read_if` column shows to a sender who may read it. The POST needed no change: the `invite` action casts its `args(..)` and the data layer checks a foreign key against the read scope of its target (a hidden row is the 422 `is not a valid choice`).
2. **`form_for` keeps leaving a foreign key out.** `form_for` has no request actor and reads no rows, and a hand-written form often sets the parent key on the server. A form that wants the picker calls `choices_for` and `form_for_with` or `form_for_as`. This already holds for every derived page. We did not add a hidden database read to a synchronous builder. The docs of `form_for` and of the invite page say so.
3. **The History opens for a viewer who may change the row.** The rule is: the viewer may update the row, or may run one of the actions that the mount lists. The check is the policy check, not the `available` predicate, so the History stays after the last action hid its button (a closed ticket). `readable_by(viewer)` still decides which values show. A viewer who may only read sees no History.
4. **An installed edge `Policy` decides the admin under `for_test`.** The open-in-test rule now applies only when no `Policy` is installed. Development keeps its rule. This keeps the documented story: an app with no `Policy` still opens the admin in a test. An app that installs one gets production behaviour for the decisions that the `Policy` can make, and a test can assert a 403. This is breaking for a test that relied on the open admin with a `Policy` installed (upgrading-0.39, section 2). `test_harness = false` stays as the switch for all production rules.
5. **A mount warns about an unlisted HTML action.** `mount_with` lists the typed actions with an HTML edge that the mount omits, and logs one `warn` for each. It names the action and the line to add (`actions publish;`, `actions collection draft;`, `actions many x;`) or the narrowing (`#[action(edges(json, mcp))]`). The mount does not know the environment, so the warning appears at every boot, as the JSON mount warning about `hide` does. We did not make it a compile error: the macro of `routes!` sees the list but not the actions of the model, and a deliberate omission must stay possible.

## Consequences

- The clinic app can drop its `invite_send.html` override.
- An action-only workflow shows its audit trail to the people who run it.
- A test can check the admin gate with the default test config.
- An app that omits an action on purpose silences the warning with `edges(..)`.
