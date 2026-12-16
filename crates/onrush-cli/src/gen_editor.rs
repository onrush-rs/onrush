//! Generate a complete editor in a scaffold with a browser route table.
use super::{gen_auth, idkind, inflect, wiring, write_files};
use std::path::Path;

pub(super) fn generate(root: &Path, name: &str, existing: Option<&str>) -> Result<(), String> {
    let module = inflect::snake_case(name);
    let mut path = inflect::pluralize(&module);
    let (child, source, options) = if let Some(line) = existing {
        let child_module = inflect::snake_case(line);
        verify_pair(root, name, line)?;
        path = format!("editors/{path}");
        (
            line.to_owned(),
            format!(
                "//! Edit the existing resources together. The resource rules also drive the form.\nuse onrush::prelude::*;\nuse crate::resources::{{{module}::{name}, {child_module}::{line}}};\n"
            ),
            "",
        )
    } else {
        (
            format!("{name}Line"),
            include_str!("../templates/editor.rs.in").to_owned(),
            r#".catalog("category","item",CATALOG).totals(totals)"#,
        )
    };
    let controller = format!(
        "{source}\n{}",
        include_str!("../templates/editor_handlers.rs.in")
    );
    let app = gen_auth::app_crate_name(root).ok_or("Missing package name in Cargo.toml")?;
    let key = idkind::resolve(None, root)?;
    let users = match key {
        idkind::IdKind::I64 => "(1_i64, 2_i64)",
        idkind::IdKind::Uuid => "(Uuid::from_u128(1), Uuid::from_u128(2))",
    };
    let lib = root.join("src/lib.rs");
    let modules = root.join("src/forms/mod.rs");
    let src = std::fs::read_to_string(&lib).map_err(|e| e.to_string())?;
    if inflect::is_rust_keyword(&module)
        || [
            "id",
            "category",
            "item",
            "qty",
            "unit_price",
            "revision",
            "rows",
            "b_tree_map",
        ]
        .contains(&module.as_str())
        || root.join("src/forms.rs").exists()
        || ["src", "src/forms", "templates", "templates/forms", "tests"]
            .iter()
            .any(|p| root.join(p).is_symlink())
        || lib.is_symlink()
        || modules.is_symlink()
        || (existing.is_none()
            && (root.join(format!("src/resources/{module}.rs")).exists()
                || root
                    .join(format!("src/resources/{module}_line.rs"))
                    .exists()))
        || src.contains(&format!("\"/{path}\""))
        || src.contains(&format!("\"/{path}/"))
    {
        return Err(format!(
            "Choose a new editor name and an unused route prefix instead of /{path}."
        ));
    }
    let render = |s: &str| {
        s.replace("__NAME__", name)
            .replace("__MOD__", &module)
            .replace("__CHILD__", &child)
            .replace("__OPTIONS__", options)
            .replace("__PATH__", &path)
            .replace("__KEY__", key.rust_type())
            .replace("__USERS__", users)
            .replace("__APP__", &app)
    };
    let routes = [
        render("get \"/__PATH__/new\" => crate::forms::__MOD__::new;"),
        render("get \"/__PATH__/{id}/edit\" => crate::forms::__MOD__::edit;"),
        render("post \"/__PATH__\" => crate::forms::__MOD__::create;"),
        render("post \"/__PATH__/{id}\" => crate::forms::__MOD__::update;"),
    ];
    let edit = wiring::Edit::new("editor", "src/lib.rs", "rush:routes").lines(&routes);
    let (_, wired) = wiring::apply_to(&src, &edit);
    let mut wired = wired.ok_or("Need a free // rush:routes anchor in src/lib.rs")?;
    if !src.lines().any(|l| l.trim() == "pub mod forms;") {
        wired = wiring::insert_mod_sorted(&wired, "pub mod forms;", Some("resources"))
            .ok_or("Need pub mod resources; in src/lib.rs")?;
    }
    let previous = if modules.exists() {
        std::fs::read_to_string(&modules).map_err(|e| e.to_string())?
    } else {
        String::new()
    };
    let decl = format!("pub mod {module};");
    if previous
        .lines()
        .any(|line| line.trim() == decl || line.trim() == format!("mod {module};"))
    {
        return Err(format!("The module {module} is already registered."));
    }
    let registered = wiring::insert_mod_sorted(&previous, &decl, None)
        .ok_or("Cannot add the editor to src/forms/mod.rs")?;
    let mut files = vec![
        (format!("src/forms/{module}.rs"), render(&controller)),
        (
            format!("templates/forms/{module}.html"),
            render(include_str!("../templates/editor.html")),
        ),
    ];
    let test = if existing.is_some() {
        include_str!("../templates/editor_existing_test.rs.in")
    } else {
        include_str!("../templates/editor_test.rs.in")
    };
    files.push((format!("tests/{module}_editor.rs"), render(test)));
    write_files(root, &files)?;
    std::fs::write(modules, registered).map_err(|e| e.to_string())?;
    std::fs::write(lib, wired).map_err(|e| e.to_string())?;
    println!(
        "Generated an editor for {name} and {child}. Run cargo test --test {module}_editor. Sign in to open /{path}/new."
    );
    Ok(())
}

// Read declarations only. Rust verifies the final typed parent link. Field
// kinds, labels, visibility and validation come from the schema at runtime.
fn verify_pair(root: &Path, parent: &str, child: &str) -> Result<(), String> {
    let model = |name: &str| {
        let path = root.join(format!("src/resources/{}.rs", inflect::snake_case(name)));
        if path.is_symlink() || root.join("src/resources").is_symlink() {
            return Err("Use a regular resource file".to_owned());
        }
        let source =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let file = syn::parse_file(&source).map_err(|e| e.to_string())?;
        file.items
            .into_iter()
            .find_map(|item| match item {
                syn::Item::Struct(s)
                    if s.ident == name && matches!(s.vis, syn::Visibility::Public(_)) =>
                {
                    Some(s)
                }
                _ => None,
            })
            .ok_or_else(|| format!("Expected pub struct {name} in {}", path.display()))
    };
    let flag = |field: &syn::Field, flag: &str| {
        field.attrs.iter().any(|a| {
            a.path().is_ident("rush")
                && a.parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
                .is_ok_and(|args| args.iter().any(|arg| arg.path().is_ident(flag)))
        })
    };
    let owner = model(parent)?;
    let line = model(child)?;
    if !owner.fields.iter().any(|f| flag(f, "actor")) {
        return Err(format!(
            "Use an owner-scoped {parent} with #[rush(actor)] for the generated editor."
        ));
    }
    let missing = || {
        format!(
            "Expected a #[rush(parent)] key and a belongs_to relation from {child} to {parent}."
        )
    };
    let key = line
        .fields
        .iter()
        .find(|f| flag(f, "parent"))
        .and_then(|f| f.ident.as_ref())
        .ok_or_else(missing)?;
    for field in &line.fields {
        let syn::Type::Path(ty) = &field.ty else {
            continue;
        };
        let Some(segment) = ty.path.segments.last() else {
            continue;
        };
        let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
            continue;
        };
        let Some(syn::GenericArgument::Type(syn::Type::Path(target))) = args.args.first() else {
            continue;
        };
        if segment.ident != "BelongsTo"
            || target
                .path
                .segments
                .last()
                .is_none_or(|s| s.ident != parent)
        {
            continue;
        }
        for attr in field
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("belongs_to"))
        {
            let args = attr
                .parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
                .map_err(|e| e.to_string())?;
            let points_to = |property: &str, name: &str| {
                args.iter().any(|arg| {
                    let syn::Meta::NameValue(pair) = arg else {
                        return false;
                    };
                    pair.path.is_ident(property)
                        && matches!(&pair.value, syn::Expr::Path(p) if p.path.is_ident(name))
                })
            };
            if points_to("key", &key.to_string()) && points_to("references", "id") {
                return Ok(());
            }
        }
    }
    Err(missing())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn checks_the_parent_field_and_related_type_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let models = root.join("src/resources");
        fs::create_dir_all(&models).unwrap();
        let bill = models.join("bill.rs");
        let line = models.join("line.rs");
        fs::write(&bill, "pub struct Bill {#[rush(actor)] user_id:i64}").unwrap();
        let source = "pub struct Line {#[index] #[rush(parent)] bill_id:i64, #[belongs_to(key=bill_id,references=id)] bill:BelongsTo<Bill>}";
        for wrong in [
            source.replace("key=bill_id", "key=other_id"),
            source.replace("<Bill>", "<Other>"),
            source.replace("references=id", "references=name"),
            source.replace("#[rush(parent)]", "#[rush(readonly)]"),
            source.replace("#[rush(parent)]", ""),
        ] {
            fs::write(&line, &wrong).unwrap();
            let err = generate(root, "Bill", Some("Line")).unwrap_err();
            assert!(err.contains("#[rush(parent)]"));
            assert_eq!(fs::read_to_string(&line).unwrap(), wrong);
            assert!(!root.join("src/forms").exists());
        }
        fs::write(&line, source).unwrap();
        verify_pair(root, "Bill", "Line").unwrap();
        fs::write(&bill, "pub struct Bill { user_id:i64 }").unwrap();
        assert!(verify_pair(root, "Bill", "Line").is_err());
    }

    #[test]
    fn editor_needs_free_routes_and_keeps_existing_forms() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Cargo.toml"), "[package]\nname=\"bookshop\"\n").unwrap();
        fs::create_dir_all(root.join("src/forms")).unwrap();
        let lib = root.join("src/lib.rs");
        let modules = root.join("src/forms/mod.rs");
        fs::write(&modules, "pub mod search;\n").unwrap();
        let src = "onrush::routes! {\n    // rush:routes\n}\npub mod forms;\npub mod resources;\n";
        for blocked in [
            src.replace("// rush:routes", ""),
            src.replace(
                "// rush:routes",
                "get \"/bills/new\" => new;\n    // rush:routes",
            ),
        ] {
            fs::write(&lib, &blocked).unwrap();
            assert!(generate(root, "Bill", None).is_err());
            assert_eq!(fs::read_to_string(&lib).unwrap(), blocked);
            assert!(!root.join("src/forms/bill.rs").exists());
        }
        fs::write(&lib, src).unwrap();
        generate(root, "Bill", None).unwrap();
        let wired = fs::read_to_string(&lib).unwrap();
        assert_eq!(wired.matches("crate::forms::bill::").count(), 4);
        assert_eq!(wired.matches("pub mod forms;").count(), 1);
        assert_eq!(
            fs::read_to_string(&modules).unwrap(),
            "pub mod bill;\npub mod search;\n"
        );
        assert!(generate(root, "Bill", None).is_err());
        assert_eq!(fs::read_to_string(&lib).unwrap(), wired);
    }
}
