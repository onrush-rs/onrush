# Review an article before publication

An editor wants to agree on a headline, a deadline and a fee. The public post should never show the fee. The editor also needs to see what changed after a correction.

This exercise uses the blog example and a temporary SQLite database in memory. You can start after [chapter 5](relationships.md). You do not need a cluster or a running server.

## Run the finished example

From the Onrush repository root, run

```sh
cargo run --locked -p blog --example editor_review
```

You should see `City guide due 2028-02-29. Version 2 changed one field.`

Open [editor_review.rs](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/editor_review.rs) beside this page. The program uses synthetic editor ids. In a controller, get the editor from the signed-in session.

## Generate the form

Run these commands in the `blog` app from chapter 5. If you already generated
`ReviewForm` in the Getting Started app, keep that app separate. This exercise
adds an `issue` month.

```sh
rush gen form ReviewForm headline:string due:date issue:month fee:decimal --locale pl-PL --dry-run
rush gen form ReviewForm headline:string due:date issue:month fee:decimal --locale pl-PL
cargo test --test review_form
```

The first command lists the changes. The second writes a request type in `src/forms/review_form.rs`, a template in `templates/forms/review_form.html` and the test you just ran. The template includes the CSRF field and posts to the current page. You choose the route and check the editor's access in its handler.

The deadline is a day. The issue is a month. A browser sends `2028-03` for March even on a Polish page. The generated test uses `Params::from_pairs` to submit the same values without a browser. Repeat a name in that list to test a repeated control.

## Add a review stage

Add a select inside the generated form in `templates/forms/review_form.html`.

```html
<label>Stage
  <select name="stage">
    <option value="in_review">In review</option>
    <option value="approved">Approved</option>
  </select>
</label>
```

The `FormValue` derive below maps `in_review` to `Stage::InReview` and `approved` to `Stage::Approved`. A missing control defaults to `InReview`. An unknown value gives a field error. The handler still decides who may approve a review.

## Reject a negative fee

Replace the contents of `src/forms/review_form.rs` with the following code. The field check puts the error on `fee` so the page can show it next to the right input.

```rust
use onrush::prelude::*;

#[derive(FormValue, Default)]
pub enum Stage {
    #[default]
    InReview,
    Approved,
}

#[derive(FromParams)]
#[form(locale = "pl-PL")]
pub struct ReviewForm {
    #[form(required, trim)]
    pub headline: String,
    pub due: BusinessDate,
    pub issue: BusinessMonth,
    #[form(default)]
    pub stage: Stage,
    #[form(validate = check_fee)]
    pub fee: Decimal,
}

fn check_fee(fee: &Decimal) -> Result<()> {
    if *fee < Decimal::ZERO {
        return Err(Error::invalid("Enter a nonnegative fee."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_fee_and_stage() -> Result<()> {
        let mut fields = Params([
            ("headline".into(), "  City guide  ".into()),
            ("due".into(), "29.02.2028".into()),
            ("issue".into(), "2028-03".into()),
            ("fee".into(), "-1,00".into()),
        ].into());
        let Err(Error::Validation(errors)) = fields.parse_form::<ReviewForm>() else {
            panic!("expected a fee error");
        };
        assert!(errors.get("fee").is_some());

        fields.0.insert("fee".into(), "120,00".into());
        let form = fields.parse_form::<ReviewForm>()?;
        assert_eq!(form.headline, "City guide");
        assert_eq!(form.due.key(), 20280229);
        assert_eq!(form.issue.to_string(), "2028-03");
        assert_eq!(form.fee, Decimal::from(120));
        assert!(matches!(form.stage, Stage::InReview));
        fields.0.insert("stage".into(), "unknown".into());
        let Err(Error::Validation(errors)) = fields.parse_form::<ReviewForm>() else {
            panic!("expected a stage error");
        };
        assert!(errors.get("stage").is_some());
        Ok(())
    }
}
```

Run `cargo test` to check the generated test and the new test together. Try a blank headline and an impossible date together. The parser reports both errors. In a handler, replace `fields` with `conn.input()`. If the locale follows the request, remove the fixed locale and call `parse_form_in::<ReviewForm>(conn.locale().tag())`.

## Save the first review and correct it

Follow `main` in the finished example. The resource `Publication` owns the reviews. Its editor opens a workspace with `workspace_for`. The second editor cannot open it.

1. The form and stage types also derive `Clone`, `Debug`, `Serialize` and `Deserialize`. The resource stores it as `#[rush(private)] draft: JsonDoc<ReviewForm>`. Use `put_json` to encode the checked form. Read the headline through `saved.draft.headline`.
2. The first save gives version 1. Submit a fee of `135,00` with the version you read. `update_with_version` rejects a stale version with HTTP 409. Try submitting version 1 twice.
3. The editor counts reviews across publications with `tx.across::<Publication, Review>()`. SQL checks which publications the editor can see. The server can count the rows without loading all the publications.

## See what changed

The example opts into `#[rush(history = draft)]`. **This keeps private copies in the audit table, even after deletion.** Check your retention requirements first. Ordinary audit entries show a redacted change for `draft`.

Before the example reads private revisions, it checks that the editor can open the workspace and read this review. The trusted query specifies both ids and calls `trusted_history(desk.actor(), None, 10)`. Each item pairs an event with its optional revision in a single read. Find the assertion that checks the event hides `draft`. The revision still holds both full documents, so only show the differences the editor may see. `document_diff` finds just the fee change. Edit the headline too and update the assertion to expect two changes.

For pagination, access checks and older entries, see [Keeping document versions](../audit-trail.md#keeping-document-versions).

## Try several expenses on one form

From the Onrush repository root, run `cargo run --locked -p blog --example expense_rows`.
The [example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/expense_rows.rs)
uses the test client and an in-memory database.

1. Look at `expenses/form.html` beside the example. **Add expense** sends the form and appends the HTML for one row.
2. The test submits rows 0 and 5, as if the editor removed four rows. The handler calls `next_row_index("costs")` and returns row 6. Change 5 to 9 in the pair of amounts and check that the new input is named `costs[10][amount]`.
3. Submit an invalid amount. The handler uses `conn.invalid_fragment` to send just the message to `#errors`. A valid submission updates the total and clears the error. The input controls stay in place throughout.

## Try the same form in Polish

Look at `expenses/form.html`. The button uses `{{ t("expense-add", "Add expense") }}`.
The example loads `expense_locales` at startup. Compare the requests to `/` and
`/?locale=pl`. The second test looks for **Dodaj wydatek**. Change that translation
in `expense_locales/pl/main.ftl`, update the assertion and rerun the example.

Back in your chapter 5 app, run `rush gen i18n en pl`. The generator moves
the home page content into `templates/_home.html`. Add this button there
to preview its label.

```jinja
<button>{{ t("expense-add", "Add expense") }}</button>
```

Run `rush i18n extract`. In `locales/pl/main.ftl`, replace the two commented
lines for `expense-add` with `expense-add = Dodaj wydatek`. Run `rush i18n check`.
Both languages should show `1/1` translated.

Run `cargo run` and open <http://localhost:4321>. Click **pl** to see
**Dodaj wydatek**. The other English text stays as it was. Stop the
server with Ctrl+C and run `rush i18n extract --scan` to find those labels.

See the [localization guide](../i18n.md) for named arguments and plurals.
