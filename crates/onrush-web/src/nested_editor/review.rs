//! Compare the submitted form with the visible values from the original GET.
//! The signatures attest to displayed values only. Every write still checks
//! the actor, parent scope, validation rules and the latest reviewed revision.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Review {
    Unchanged,
    Merged,
    Manual,
}

struct Original<'a> {
    conn: &'a Conn,
    domain: String,
}

impl<'a> Original<'a> {
    fn new<R: Resource>(conn: &'a Conn, action: &str, id: &str, version: &str) -> Self {
        let session = conn.session().csrf_token();
        let model = R::resource_schema().name;
        let domain = format!("onrush.editor.v1:{session}:{model}:{action}:{id}:{version}");
        Self { conn, domain }
    }

    fn sign(&self, form: &Form) -> String {
        std::iter::once(("", ""))
            .chain(form.field_values())
            .map(|(field, value)| {
                let mac = crate::session::sign_domain(
                    self.conn.state().secret(),
                    &format!("{}:{field}", self.domain),
                    value,
                );
                format!("{field}={mac}")
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    fn matches(&self, token: &str, field: &str, value: &str) -> bool {
        token
            .split(',')
            .filter_map(|s| s.split_once('='))
            .any(|(name, mac)| {
                name == field
                    && crate::session::verify_domain(
                        self.conn.state().secret(),
                        &format!("{}:{field}", self.domain),
                        value,
                        mac,
                    )
            })
    }
}

impl Input {
    pub(super) fn with_original<R: Resource>(&self, conn: &Conn, action: &str, form: Form) -> Form {
        let Some(name) = R::RUSH_LOCK_VERSION else {
            return form;
        };
        let token = if self.stored.is_some()
            && let (Some(key), Some(version)) = (self.get("id"), self.get(name))
        {
            Original::new::<R>(conn, action, &key, &version).sign(&form)
        } else if let Some(token) = self.fields.get("_original") {
            token.to_owned()
        } else {
            return form;
        };
        form.field(Field::hidden("_original").value(token))
    }

    pub(super) fn missing<C: Resource>(
        &mut self,
        conn: &Conn,
        action: &str,
        id: C::Id,
    ) -> Result<()> {
        let version = self.version::<C>(false)?.unwrap_or_default();
        let proof = Original::new::<C>(conn, action, &id.to_string(), &version.to_string());
        if !proof.matches(self.fields.single("_original")?.unwrap_or_default(), "", "") {
            return Err(Error::not_found("Line not found"));
        }
        // Never restore a missing row or reveal why it is unavailable.
        // Leave the typed values for an explicit new create or discard.
        for name in [
            "id",
            "_reviewed",
            "_original",
            C::RUSH_LOCK_VERSION.unwrap_or_default(),
        ] {
            self.fields.0.remove(name);
        }
        self.fields.0.insert("_remove".into(), "true".into());
        Ok(())
    }

    pub(super) async fn review<R: Resource + Serialize>(
        &mut self,
        conn: &Conn,
        action: &str,
        record: &R,
        errors: &mut ValidationErrors,
        retry: bool,
        choices: &Choices,
    ) -> Result<Review> {
        let Some(current) = record.rush_lock_version() else {
            return Ok(Review::Unchanged);
        };
        let version = self
            .version::<R>(retry)?
            .ok_or_else(|| Error::bad_request("Missing revision"))?;
        if current == version {
            return Ok(Review::Unchanged);
        }
        let stored = Input::record(conn.view(record).await);
        let id = stored
            .get("id")
            .ok_or_else(|| Error::internal("Missing record ID"))?;
        let proof = Original::new::<R>(conn, action, &id, &version.to_string());
        let token = self
            .fields
            .single("_original")?
            .unwrap_or_default()
            .to_owned();
        let merge = !retry && !self.removed() && proof.matches(&token, "", "");
        let mut outcome = if merge {
            Review::Merged
        } else {
            Review::Manual
        };
        let latest = stored.form::<R>(conn, action, choices, &conn.actor().await);
        for (field, saved) in latest.field_values() {
            let Some(submitted) = self.fields.get(field) else {
                continue;
            };
            if submitted == saved || (merge && proof.matches(&token, field, saved)) {
                continue;
            }
            if merge && proof.matches(&token, field, submitted) {
                self.fields.0.insert(field.into(), saved.into());
            } else {
                outcome = Review::Manual;
                errors.add(field, conn.t_with("editor_current", &[("value", saved)]));
            }
        }
        self.fields
            .0
            .insert("_reviewed".into(), current.to_string());
        Ok(outcome)
    }
}
