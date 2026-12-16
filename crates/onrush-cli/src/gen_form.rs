//! Generate a request type independently of a database resource or a route.
use super::{gen_auth, inflect, wiring};
use std::path::PathBuf;

const USAGE: &str = "usage: rush gen form <Name> field:type ... [--locale pl-PL] [--dry-run]\n       rush gen form <Name> --editor [--lines <Child>] [--dry-run]";
pub(super) fn generate(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if super::wants_help(args) {
        println!(
            "{USAGE}\nTypes: string, int, decimal, date, month, bool. Add ? for optional or [] for repeated.\nExample: rush gen form OrderForm title:string total:decimal day:date"
        );
        return Ok(());
    }
    super::reject_json_flag(args, "form")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return super::dry_run("form", find_root, |root| generate(&args, root));
    }
    let (name, fields) = args.split_first().ok_or(USAGE)?;
    super::validate_type_name(name, "form")?;
    let module = inflect::snake_case(name);
    let name = inflect::pascal_case(name);
    if matches!(
        name.as_str(),
        "String" | "Decimal" | "BusinessDate" | "BusinessMonth" | "Vec" | "Option" | "FromParams"
    ) {
        return Err(format!("Choose a form name other than {name}."));
    }
    if fields.first().is_some_and(|s| s == "--editor") {
        let child = match &fields[1..] {
            [] => None,
            [flag, line] if flag == "--lines" => {
                super::validate_type_name(line, "child")?;
                Some(inflect::pascal_case(line))
            }
            _ => return Err(USAGE.into()),
        };
        return super::gen_editor::generate(&find_root()?, &name, child.as_deref());
    }
    let mut body = String::new();
    let mut html = String::from("<form method=\"post\">\n  {{ csrf_field() }}\n");
    let mut values = String::new();
    let mut names = std::collections::BTreeSet::new();
    let mut locale = String::new();
    let mut specs = fields.iter();
    while let Some(spec) = specs.next() {
        if spec == "--locale" {
            let tag = specs.next().ok_or(USAGE)?;
            if !locale.is_empty()
                || tag
                    .split('-')
                    .any(|part| part.is_empty() || !part.bytes().all(|c| c.is_ascii_alphanumeric()))
            {
                return Err("Use one language tag such as pl-PL.".into());
            }
            locale = format!("#[form(locale={tag:?})]");
            continue;
        }
        let (key, kind) = spec.split_once(':').ok_or(USAGE)?;
        if !inflect::is_valid_name(key)
            || inflect::snake_case(key) != key
            || inflect::is_rust_keyword(key)
            || !names.insert(key)
            || matches!(key, "_csrf_token" | "csrf_token" | "_method")
        {
            return Err(format!(
                "Use a unique snake_case field name instead of {key:?}."
            ));
        }
        let repeated = kind.ends_with("[]");
        let kind = kind.strip_suffix("[]").unwrap_or(kind);
        let optional = kind.ends_with('?');
        let (base, input, sample) = match kind.strip_suffix('?').unwrap_or(kind) {
            "string" => ("String", "type=\"text\"", "Sample"),
            "int" => ("i64", "type=\"number\"", "1"),
            "decimal" => ("Decimal", "type=\"text\" inputmode=\"decimal\"", "12.50"),
            "date" => ("BusinessDate", "type=\"date\"", "2024-02-29"),
            "month" => ("BusinessMonth", "type=\"month\"", "2024-02"),
            "bool" => ("bool", "type=\"checkbox\"", "on"),
            _ => return Err(format!("Invalid field {spec:?}. {USAGE}")),
        };
        let ty = if optional {
            format!("Option<{base}>")
        } else {
            base.into()
        };
        let ty = if repeated { format!("Vec<{ty}>") } else { ty };
        let attr = match (repeated, base, optional) {
            (true, _, _) => "#[form(repeated)]",
            (_, "String", true) => "#[form(trim)]",
            (_, "String", false) => "#[form(required,trim)]",
            _ => "",
        };
        body.push_str(&format!("{attr} pub {key}:{ty},\n"));
        let required = if optional || base == "bool" || repeated {
            ""
        } else {
            " required"
        };
        let label = key.replace('_', " ");
        html.push_str(&format!(
            "  <label>{label} <input name=\"{key}\" {input}{required}></label>\n"
        ));
        let pair = format!("({key:?},{sample:?}),");
        values.push_str(&pair);
        if repeated {
            values.push_str(&pair);
        }
    }
    let first = names.first().ok_or(USAGE)?;
    html.push_str("  <button type=\"submit\">Submit</button>\n</form>\n");
    let root = find_root()?;
    let app = gen_auth::app_crate_name(&root).ok_or("Missing package name in Cargo.toml")?;
    let files = [
        (
            format!("src/forms/{module}.rs"),
            format!(
                "//! Parse with conn.input().parse_form::<{name}>()? in the POST handler.\nuse onrush::prelude::*;\n#[derive(FromParams)]\n{locale}\npub struct {name}{{{body}}}\n"
            ),
        ),
        (format!("templates/forms/{module}.html"), html),
        (
            format!("tests/{module}.rs"),
            format!(
                r#"use {app}::forms::{module}::{name};
use onrush::prelude::*;
#[test]
fn parses_controls_and_rejects_malformed_indices(){{
    let mut params=Params::from_pairs([{values}]);
    params.parse_form::<{name}>().unwrap();
    params.0.insert("{first}[3]".into(),"unexpected".into());
    assert!(params.parse_form::<{name}>().is_err());
}}
"#
            ),
        ),
    ];
    super::write_files(&root, &files)?;
    if !super::ensure_module_root(&root, "forms", &module)? {
        println!("Add `pub mod forms;` in your crate root.");
    }
    println!("Generated {name}. Include forms/{module}.html on a page with a POST handler.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_bad_specs_before_writing() {
        for spec in ["fn:int", "count:money", "x:y:z", "a/b:string", "count:int"] {
            let args = ["OrderForm", "count:int", spec].map(String::from);
            assert!(generate(&args, || panic!("read app root")).is_err());
        }
    }
}
