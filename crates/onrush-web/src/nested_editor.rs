//! Share the schema, actor and write rules between form previews and saves.
use crate::{Choices, Conn, Params, choices, form_for};
use axum::{
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use onrush_core::{Actor, Error, Result};
use onrush_orm::ValidationErrors;
use onrush_orm::{__ChildOf, Changeset, Constraint, DisplayPage, NestedEdit, Resource};
use onrush_view::{
    SafeHtml,
    form::{Field, Form},
    prelude::context,
};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, marker::PhantomData};

mod pickers;
mod review;
use pickers::{Picker, PickerCache};
use review::Review;

type Totals<C> = fn(&Conn, &[Changeset<C>]) -> Vec<(String, String)>;

/// A signed-in, single-level editor for a resource and its parent-scoped rows.
pub struct NestedEditor<P, C> {
    base: &'static str,
    template: &'static str,
    group: &'static str,
    catalog: Option<Picker>,
    totals: Option<Totals<C>>,
    parent_layout: fn(Form) -> Form,
    row_layout: fn(Form) -> Form,
    marker: PhantomData<fn() -> (P, C)>,
}

struct Input {
    fields: Params,
    // Set on GET only. On a failed POST we keep exactly what the editor sent.
    stored: Option<Value>,
}

impl Input {
    fn submitted(fields: Params) -> Self {
        Self {
            fields,
            stored: None,
        }
    }
    fn empty() -> Self {
        Self::submitted(Params(BTreeMap::new()))
    }
    fn record(stored: Value) -> Self {
        Self {
            fields: Params(BTreeMap::new()),
            stored: Some(stored),
        }
    }
    fn get(&self, name: &str) -> Option<String> {
        self.fields.get(name).map(str::to_owned).or_else(|| {
            match self.stored.as_ref()?.get(name)? {
                Value::Number(n) => Some(n.to_string()),
                Value::String(s) => Some(s.clone()),
                _ => None,
            }
        })
    }
    fn removed(&self) -> bool {
        matches!(self.fields.get("_remove"), Some("true" | "1" | "on"))
    }
    fn id<C: Resource>(&self) -> Result<Option<C::Id>> {
        self.fields
            .single("id")?
            .map(|id| {
                id.parse()
                    .map_err(|_| Error::bad_request("Invalid line ID"))
            })
            .transpose()
    }
    fn version<R: Resource>(&self, retry: bool) -> Result<Option<i64>> {
        let Some(name) = R::RUSH_LOCK_VERSION else {
            return Ok(None);
        };
        let value = if retry {
            self.fields.single("_reviewed")?
        } else {
            None
        };
        value
            .or(self.fields.single(name)?)
            .and_then(|v| v.parse().ok())
            .map(Some)
            .ok_or_else(|| Error::bad_request("Missing revision"))
    }
    fn changes<R: Resource>(&self, conn: &Conn) -> Result<Changeset<R>> {
        Ok(R::changeset(&form_for::localize::<R>(
            &self.fields,
            None,
            &conn.time_zone(),
            conn.locale().tag(),
        )?))
    }

    fn form<R: Resource>(
        &self,
        conn: &Conn,
        action: &str,
        choices: &Choices,
        actor: &Actor,
    ) -> Form {
        let mut form = form_for::derive_form_in(
            conn.form(action),
            R::resource_schema(),
            self.stored.as_ref(),
            &self.fields,
            choices,
            true,
            &conn.time_zone(),
            Some(conn.locale()),
            actor,
        )
        .without_submit();
        if self.stored.is_none()
            && let Some(name) = R::RUSH_LOCK_VERSION
            && let Some(version) = self.fields.get(name)
        {
            form = form.field(Field::hidden(name).value(version));
        }
        if let Some(reviewed) = self.fields.get("_reviewed") {
            form = form.field(Field::hidden("_reviewed").value(reviewed));
        }
        self.with_original::<R>(conn, action, form)
    }
}

struct Page {
    parent: Input,
    rows: BTreeMap<usize, Input>,
    errors: ValidationErrors,
    conflict: bool,
    pickers: PickerCache,
}

impl<P: Resource + Serialize, C: Resource + Serialize + __ChildOf<P>> NestedEditor<P, C> {
    /// Mount at a local path. The page template prints the safe editor
    /// fragment inside an element with id rush-editor.
    pub fn new(base: &'static str, group: &'static str, template: &'static str) -> Self {
        Self {
            base,
            group,
            template,
            catalog: None,
            totals: None,
            parent_layout: std::convert::identity,
            row_layout: std::convert::identity,
            marker: PhantomData,
        }
    }

    /// Customize the visible controls once for new, edit and review.
    /// Use `Form::fields_first` or `Form::map_field` to keep schema rules.
    pub fn layout(mut self, parent: fn(Form) -> Form, row: fn(Form) -> Form) -> Self {
        self.parent_layout = parent;
        self.row_layout = row;
        self
    }

    /// Show live, escaped label/value pairs from the visible, active lines.
    /// Keep this callback pure. It runs on incomplete input while typing.
    /// Recompute any amounts needed by a write in your data layer.
    pub fn totals(mut self, compute: Totals<C>) -> Self {
        self.totals = Some(compute);
        self
    }

    /// Use a small application catalog in place of inferred database choices.
    pub fn catalog(
        mut self,
        driver: &'static str,
        dependent: &'static str,
        items: &'static [(&'static str, &'static [&'static str])],
    ) -> Self {
        self.catalog = Some(Picker::catalog(driver, dependent, items));
        self
    }

    async fn pickers(&self, conn: &Conn) -> Result<PickerCache> {
        if !conn.actor().await.is_authenticated() {
            return Err(Error::unauthorized("Sign in"));
        }
        PickerCache::new::<C>(conn, self.catalog).await
    }

    /// Start a new record with one empty row.
    pub async fn new_page(&self, conn: Conn) -> Result<Response> {
        self.render(
            &conn,
            None,
            Page {
                parent: Input::empty(),
                rows: BTreeMap::from([(0, Input::empty())]),
                errors: ValidationErrors::default(),
                conflict: false,
                pickers: self.pickers(&conn).await?,
            },
        )
        .await
    }

    /// Load the parent and its lines through the viewer's scope.
    pub async fn edit(&self, conn: Conn) -> Result<Response> {
        let id = conn.id_for::<P>()?;
        let db = conn.as_actor().await;
        let record = db.fetch_or_404::<P>(id).await?;
        let children = db.under::<P>(id).await?.list::<C>().await?;
        let parent = Input::record(conn.view(&record).await);
        let mut rows = BTreeMap::new();
        for (i, line) in children.iter().enumerate() {
            rows.insert(i, Input::record(conn.view(line).await));
        }
        self.render(
            &conn,
            Some(id),
            Page {
                parent,
                rows,
                errors: ValidationErrors::default(),
                conflict: false,
                pickers: self.pickers(&conn).await?,
            },
        )
        .await
    }
    /// Handle a POST to the collection.
    pub async fn create(&self, conn: Conn) -> Result<Response> {
        self.submit(&conn, None).await
    }
    /// Handle a POST to a member.
    pub async fn update(&self, conn: Conn) -> Result<Response> {
        self.submit(&conn, Some(conn.id_for::<P>()?)).await
    }

    async fn submit(&self, conn: &Conn, id: Option<P::Id>) -> Result<Response> {
        if !conn.actor().await.is_authenticated() {
            return Err(Error::unauthorized("Sign in"));
        }
        // Check the parent before rendering any preview or picker for an edit.
        if let Some(key) = id {
            conn.as_actor().await.fetch_or_404::<P>(key).await?;
        }
        let fields = conn.input();
        let intent = fields.single("_intent")?.unwrap_or("");
        let mut page = Page {
            parent: Input::submitted(fields.clone()),
            rows: BTreeMap::new(),
            errors: ValidationErrors::default(),
            conflict: false,
            pickers: self.pickers(conn).await?,
        };
        for (i, row) in fields.rows(self.group)? {
            let row = Input::submitted(row);
            if !row.removed() || row.id::<C>()?.is_some() {
                page.rows.insert(i, row);
            }
        }
        match intent {
            "add" => {
                page.rows
                    .insert(fields.next_row_index(self.group)?, Input::empty());
            }
            "check" | "save" | "retry" => {
                let mut attempt = intent;
                loop {
                    match self.write(conn, id, &mut page, attempt).await {
                        Ok(Some(key)) => {
                            return Ok(conn.redirect(&format!("{}/{key}/edit", self.base)));
                        }
                        Ok(None) => {}
                        Err(Error::Validation(errors)) => page.errors = errors,
                        Err(e @ (Error::Conflict(_) | Error::NotFound(_))) => {
                            let Some(id) = id else { return Err(e) };
                            match self.review(conn, id, &mut page, attempt == "retry").await? {
                                Review::Unchanged => return Err(e),
                                Review::Merged => {
                                    // At most one automatic retry. A second race needs review.
                                    attempt = "retry";
                                    continue;
                                }
                                Review::Manual => {}
                            }
                        }
                        Err(e) => return Err(e),
                    }
                    break;
                }
            }
            // A select change only refreshes the form.
            _ => {}
        }
        self.render(conn, id, page).await
    }

    async fn review(&self, conn: &Conn, id: P::Id, page: &mut Page, retry: bool) -> Result<Review> {
        let action = format!("{}/{id}", self.base);
        let db = conn.as_actor().await;
        let record = db.fetch_or_404::<P>(id).await?;
        let mut changed = page
            .parent
            .review(
                conn,
                &action,
                &record,
                &mut page.errors,
                retry,
                &conn.choices_for::<P>().await?,
            )
            .await?;
        let scope = db.under::<P>(id).await?;
        // A conflict can involve the whole invoice. Read the submitted IDs
        // in batches and check that each still belongs to this parent.
        let ids = page
            .rows
            .values()
            .filter_map(|row| row.id::<C>().transpose())
            .collect::<Result<Vec<_>>>()?;
        let mut saved = BTreeMap::new();
        for chunk in ids.chunks(onrush_orm::CHOICES_MAX) {
            let filter = onrush_orm::FilterNode::InList {
                field: "id",
                values: chunk.iter().copied().map(Into::into).collect(),
                not: false,
            };
            for record in scope.query::<C>()?.filter_dyn(filter).all().await? {
                let key = record
                    .rush_key()
                    .ok_or_else(|| Error::internal("Missing line ID"))?;
                saved.insert(key, record);
            }
        }
        for (&i, row) in &mut page.rows {
            let Some(key) = row.id::<C>()? else { continue };
            let mut errors = ValidationErrors::default();
            if let Some(current) = saved.get(&key) {
                let (choices, _) = page.pickers.for_row(conn, row).await?;
                changed = changed.max(
                    row.review(conn, &action, current, &mut errors, retry, &choices)
                        .await?,
                );
            } else {
                row.missing::<C>(conn, &action, key)?;
                errors.add("_remove", conn.t("editor_missing"));
                changed = Review::Manual;
            }
            page.errors.extend_row(self.group, i, errors);
        }
        if changed == Review::Manual {
            page.errors.add_base(conn.t("editor_conflict"));
            page.conflict = true;
        }
        Ok(changed)
    }

    async fn write(
        &self,
        conn: &Conn,
        id: Option<P::Id>,
        page: &mut Page,
        intent: &str,
    ) -> Result<Option<P::Id>> {
        let db = conn.as_actor().await;
        let parent = page.parent.changes::<P>(conn)?;
        let check = intent == "check";
        let retry = intent == "retry";
        let mut inserts = BTreeMap::new();
        let mut edits = BTreeMap::new();
        let pickers = &mut page.pickers;
        for (&i, row) in &page.rows {
            if !row.removed() {
                let mut errors = ValidationErrors::default();
                pickers.validate(conn, row, &mut errors).await?;
                if check {
                    errors.absorb_new(
                        row.changes::<C>(conn)
                            .map_err(|e| e.in_row(self.group, i))?
                            .validated()
                            .errors(),
                    );
                }
                page.errors.extend_row(self.group, i, errors);
            }
            if check {
                continue;
            }
            let edit = if let Some(key) = row.id::<C>()? {
                if id.is_none() {
                    return Err(Error::bad_request("Unexpected line ID"));
                }
                let version = row.version::<C>(retry)?;
                if row.removed() {
                    NestedEdit::Remove { id: key, version }
                } else {
                    NestedEdit::Update {
                        id: key,
                        version,
                        changes: row
                            .changes::<C>(conn)
                            .map_err(|e| e.in_row(self.group, i))?,
                    }
                }
            } else {
                let changes = row
                    .changes::<C>(conn)
                    .map_err(|e| e.in_row(self.group, i))?;
                if id.is_none() {
                    inserts.insert(i, changes);
                    continue;
                }
                NestedEdit::Create(changes)
            };
            edits.insert(i, edit);
        }
        if check {
            page.errors.absorb_new(parent.validated().errors());
            return Ok(None);
        }
        if !page.errors.is_empty() {
            return Ok(None);
        }
        let (saved, _) = match id {
            Some(id) => {
                db.update_nested(
                    id,
                    page.parent.version::<P>(retry)?,
                    parent,
                    self.group,
                    edits,
                )
                .await?
            }
            None => db.create_nested_rows(parent, self.group, inserts).await?,
        };
        Ok(saved.rush_key())
    }

    async fn render(&self, conn: &Conn, id: Option<P::Id>, page: Page) -> Result<Response> {
        let actor = conn.actor().await;
        let action = id.map_or_else(
            || self.base.to_string(),
            |key| format!("{}/{key}", self.base),
        );
        let target = "#rush-editor";
        let mut form = page
            .parent
            .form::<P>(conn, &action, &conn.choices_for::<P>().await?, &actor)
            .hx()
            .hx_target(target)
            .hx_swap("innerHTML")
            .errors(&conn.locale().localize_errors(&page.errors));
        form = (self.parent_layout)(form);
        let mut inputs = Vec::new();
        let mut pickers = page.pickers;
        for (pos, (index, row)) in page.rows.into_iter().enumerate() {
            let (choices, searchable) = pickers.for_row(conn, &row).await?;
            let mut child = row.form::<C>(conn, &action, &choices, &actor);
            if self.totals.is_some() && !row.removed() {
                let visible = child
                    .field_values()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                inputs.push(Input::submitted(Params(visible)).changes::<C>(conn));
            }
            child = (self.row_layout)(child);
            for name in searchable {
                let term = row
                    .fields
                    .get(&format!("_rush_find_{name}"))
                    .unwrap_or_default();
                child = child.search_select(name, term, &conn.t("editor_search"), target);
            }
            for name in pickers.drivers() {
                child = child.refresh_on_change(name, target);
            }
            if let Some(id) = row.get("id") {
                child = child.field(Field::hidden("id").value(id));
            }
            child = child.field(
                Field::checkbox("_remove")
                    .label(conn.t("editor_remove"))
                    .checked(row.removed()),
            );
            form = form.nested_row(
                self.group,
                index,
                &format!("{} {}", C::resource_schema().name, pos + 1),
                child,
            );
        }
        if let Some(compute) = self.totals {
            let outputs = match inputs.into_iter().collect::<Result<Vec<_>>>() {
                Ok(rows) if rows.iter().all(Changeset::is_valid) => compute(conn, &rows),
                _ => vec![(conn.t("editor_incomplete"), String::new())],
            };
            form = form.live_outputs("rush-totals", &outputs);
        }
        let button = |intent: &str, key: &str| {
            let label = onrush_view::escape_html(&conn.t(key));
            SafeHtml::from_trusted(format!(
                r#"<button formnovalidate name="_intent" value="{intent}">{label}</button>"#
            ))
        };
        let editor = form
            .html(button("add", "editor_add"))
            .html(button("check", "editor_check"))
            .html(if page.conflict {
                button("retry", "editor_retry")
            } else {
                button("save", "save")
            })
            .finish();
        let status = if page.conflict {
            StatusCode::CONFLICT
        } else if page.errors.is_empty() {
            StatusCode::OK
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        if conn.session().wants_fragment() {
            if conn.input().get("_rush_calculate") == Some("true")
                && conn.input().get("_intent").is_none()
            {
                return Ok(Html(editor.to_string()).into_response());
            }
            Ok((
                status,
                [("HX-Retarget", target), ("HX-Reswap", "innerHTML")],
                Html(editor.to_string()),
            )
                .into_response())
        } else {
            Ok(conn.render_status(
                status,
                self.template,
                context! {title=>P::resource_schema().name,editor=>editor},
            ))
        }
    }
}
