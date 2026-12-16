//! Parse Fluent for checks. Only append to the original files, never reserialize translator edits.
use super::{Names, Result, hash};
use fluent_syntax::{ast, parser};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Catalog {
    pub main: String,
    pub entries: BTreeMap<String, Entry>,
    pub references: Names,
}

pub(super) struct Entry {
    pub variables: Names,
    pub hash: String,
}

// Walk selector arms and nested function arguments too. Literal "$name" text is not a variable.
fn visit(value: &serde_json::Value, variables: &mut Names, refs: &mut Names) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(name) = value["id"]["name"].as_str() {
                match value["type"].as_str() {
                    Some("VariableReference") => {
                        variables.insert(name.into());
                    }
                    Some("MessageReference") => {
                        refs.insert(name.into());
                    }
                    _ => {}
                }
            }
            for item in map.values() {
                visit(item, variables, refs)
            }
        }
        serde_json::Value::Array(list) => {
            for item in list {
                visit(item, variables, refs)
            }
        }
        _ => {}
    }
}

impl Catalog {
    pub fn parse(&mut self, file: &str, text: &str) -> Result<()> {
        let resource = parser::parse(text)
            .map_err(|(_, errors)| format!("{file}: invalid Fluent: {errors:?}"))?;
        for entry in resource.body {
            let ast::Entry::Message(msg) = entry else {
                continue;
            };
            let mut variables = Names::new();
            let pattern =
                serde_json::to_value((&msg.value, &msg.attributes)).map_err(|e| e.to_string())?;
            visit(&pattern, &mut variables, &mut self.references);
            let name = msg.id.name;
            let hash = hash(&pattern.to_string());
            if self
                .entries
                .insert(name.to_string(), Entry { variables, hash })
                .is_some()
            {
                return Err(format!("{file}: duplicate message {name}"));
            }
        }
        Ok(())
    }

    pub fn append(
        &mut self,
        id: &str,
        default: Option<&str>,
        locations: &Names,
        source: bool,
    ) -> Result<()> {
        if self.entries.contains_key(id) {
            return Ok(());
        }
        let todo = format!("# TODO {id}");
        if self.main.lines().any(|line| line == todo) && !(source && default.is_some()) {
            return Ok(());
        }
        if !self.main.is_empty() {
            if !self.main.ends_with('\n') {
                self.main.push('\n')
            }
            self.main.push('\n');
        }
        for location in locations {
            self.main.push_str(&format!("# {location}\n"));
        }
        if let Some(text) = default.filter(|_| source) {
            let line = format!("{id} = {}\n", text.replace('\n', "\n    "));
            self.parse(id, &line)?;
            self.main.push_str(&line);
        } else {
            // Leave fallback active until a translator supplies real copy.
            self.main.push_str(&format!(
                "{todo}\n# {id} = {}\n",
                default.unwrap_or("").replace('\n', "\n#     ")
            ));
        }
        Ok(())
    }
}
