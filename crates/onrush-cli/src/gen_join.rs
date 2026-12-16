//! Generate a join without publishing a second CRUD route to its rows.
use std::fs;
use std::path::Path;

use crate::generators::{Field, Reference};
use crate::{
    generators, idkind, inflect, print_migration_reminder, rustfmt_source, wiring, write_files,
};

pub fn generate(
    root: &Path,
    name: &str,
    fields: &[Field],
    id: idkind::IdKind,
    editable: bool,
) -> Result<(), String> {
    let refs: Vec<_> = fields
        .iter()
        .filter_map(|f| f.reference.as_ref().map(|r| (f, r)))
        .collect();
    let [(left, a), (right, b)] = refs.as_slice() else {
        return Err(
            "--join needs two references, for example post:references tag:references".into(),
        );
    };
    if a.target == b.target
        || [left, right]
            .iter()
            .any(|f| f.optional || !f.constraints.is_empty())
        || fields
            .iter()
            .any(|f| f.constraints.iter().any(|c| c.key == "soft_delete"))
    {
        return Err(
            "use two distinct, non-null, unconstrained references and hard deletes for --join"
                .into(),
        );
    }
    let module = inflect::snake_case(name);
    let model = inflect::pascal_case(name);
    let file = format!("src/resources/{module}.rs");
    let join = format!("crate::resources::{module}::{model}");
    let body = generators::model_source(name, fields, id, false, Some((&left.name, &right.name)));
    // Check both destinations before writing. A custom model can always declare
    // the field by hand. Never guess where its struct ends.
    let first = endpoint(root, a, b, &join, editable)?;
    let second = endpoint(root, b, a, &join, false)?;
    let modules = root.join("src/resources/mod.rs");
    let src = fs::read_to_string(&modules).map_err(|e| e.to_string())?;
    let decl = format!("pub mod {module};");
    if src.lines().any(|s| s.trim() == decl) || modules.is_symlink() {
        return Err("cannot add the join to src/resources/mod.rs".into());
    }
    let updated = wiring::insert_mod_sorted(&src, &decl, None)
        .ok_or("cannot add the join to src/resources/mod.rs")?;
    write_files(root, &[(file.clone(), body)])?;
    for (path, text) in [first, second, (modules, updated)] {
        fs::write(&path, text).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    }
    println!(
        "Generated {file} and linked {} and {}. Use attach_with for extra join columns.",
        a.target, b.target
    );
    if editable {
        println!(
            "The picker needs a label on {} and a derived or admin edit page. Custom controllers can call sync.",
            b.target
        );
    }
    print_migration_reminder(root, &inflect::pluralize(&module), &module);
    Ok(())
}

fn endpoint(
    root: &Path,
    from: &Reference,
    to: &Reference,
    join: &str,
    editable: bool,
) -> Result<(std::path::PathBuf, String), String> {
    let path = root.join(format!("src/resources/{}.rs", from.rel_name));
    let model = &from.target;
    let src = fs::read_to_string(&path).map_err(|_| format!("generate {model} before its join"))?;
    let field = inflect::pluralize(&to.rel_name);
    let opt = if editable { ", editable" } else { "" };
    let snippet = format!(
        "    #[many_to_many(through = {join}{opt})]\n    pub {field}: ManyToMany<crate::resources::{}::{}>,\n",
        to.rel_name, to.target
    );
    let head = format!("\npub struct {model} {{\n");
    if path.is_symlink()
        || !src.starts_with(&format!("//! The `{model}` resource"))
        || !src.contains("#[onrush::resource]")
        || src.matches(&head).count() != 1
        || !matches!(
            idkind::parent_key(root, &from.rel_name, model),
            idkind::ParentKey::Known(_)
        )
        || src.contains(&format!(" {field}:"))
        || src.contains(&format!(" {field}_links:"))
    {
        return Err(format!(
            "cannot safely add {field} to {}. Check the generated model or add the relation manually:\n{snippet}",
            path.display()
        ));
    }
    let start = src.find(&head).unwrap() + head.len();
    let end = start
        + src[start..]
            .find("\n}")
            .ok_or("expected the end of the resource struct")?
        + 1;
    let mut out = src;
    out.insert_str(end, &snippet);
    Ok((path, rustfmt_source(root, &out)))
}
