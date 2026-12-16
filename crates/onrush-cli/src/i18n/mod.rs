//! Fluent tooling for one application. Compute and validate every edit before writing.
mod catalog;
mod source;
use crate::{gen_auth, wiring};
use catalog::Catalog;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

type Names = BTreeSet<String>;
type Result<T> = std::result::Result<T, String>;
const HELP: &str = "rush gen i18n <default> [languages...] [--dry-run]
rush i18n init <default> [languages...] [--dry-run]
rush i18n add <language> [--dry-run]
rush i18n extract [--scan [--apply]] [--dry-run]
rush i18n audit [--strict]
rush i18n check | stats
rush i18n accept <language> <key> [--dry-run]";
const STATE: &str = "locales/.onrush.json";
fn hash(text: &str) -> String {
    format!(
        "{:016x}",
        u64::from_be_bytes(Sha256::digest(text.as_bytes())[..8].try_into().unwrap())
    )
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct State {
    default: String,
    // Source and translation fingerprints at the last review, per language and key.
    reviewed: BTreeMap<String, BTreeMap<String, (String, String)>>,
}

#[derive(Default)]
struct Message {
    default: Option<String>,
    locations: Names,
    variables: Option<Names>,
}
#[derive(Default)]
struct Messages(BTreeMap<String, Message>);
impl Messages {
    fn add(
        &mut self,
        id: &str,
        default: Option<&str>,
        variables: Option<Names>,
        at: String,
    ) -> Result<()> {
        if !id.starts_with(|c: char| c.is_ascii_alphabetic())
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        {
            return Err(format!("{at}: invalid Fluent id {id:?}"));
        }
        let entry = self.0.entry(id.to_owned()).or_default();
        if let Some(default) = default {
            if entry.default.as_deref().is_some_and(|s| s != default) {
                return Err(format!(
                    "{at}: conflicting defaults for {id} at {:?}",
                    entry.locations
                ));
            }
            entry.default = Some(default.into());
        }
        if let Some(names) = variables {
            if entry
                .variables
                .as_ref()
                .is_some_and(|other| *other != names)
            {
                return Err(format!(
                    "{at}: conflicting placeholders for {id} at {:?}",
                    entry.locations
                ));
            }
            entry.variables = Some(names);
        }
        entry.locations.insert(at);
        Ok(())
    }
}

fn language(s: &str) -> Result<String> {
    s.parse::<unic_langid::LanguageIdentifier>()
        .map(|l| l.to_string())
        .map_err(|_| format!("invalid language tag: {s}"))
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

pub(super) fn generate(args: &[String], find: impl FnOnce() -> Result<PathBuf>) -> Result<()> {
    if crate::wants_help(args) {
        println!("{HELP}");
        return Ok(());
    }
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return crate::dry_run("i18n", find, |root| generate(&args, root));
    }
    if args.is_empty() {
        return Err(HELP.into());
    }
    let root = find()?;
    for name in [
        "Cargo.toml",
        "src",
        "src/lib.rs",
        "Dockerfile",
        "templates",
        "templates/home.html",
        "templates/language_switcher.html",
    ] {
        if root.join(name).is_symlink() {
            return Err(format!("refusing to write through symlink: {name}"));
        }
    }
    let mut init = vec!["init".to_owned()];
    init.extend(args);
    run(&root, &init)?;
    wire(&root, &language(&init[1])?)?;
    switcher(&root)
}

// Only change the generated route table and welcome page. Custom apps can opt in by hand.
fn switcher(root: &Path) -> Result<()> {
    let path = root.join("src/lib.rs");
    let route = r#"post "/locale" => onrush::i18n::switch_locale;"#;
    let marker = "// rush:routes";
    if !path.exists() {
        println!("Add {route} to the browser routes.");
        return Ok(());
    }
    let mut src = read(&path)?;
    if !src.contains(route) {
        if src.contains("\"/locale\"") || src.matches(marker).count() != 1 {
            println!("Choose a free browser route for {route}");
            return Ok(());
        }
        src = src.replace(marker, &format!("{route}\n    {marker}"));
        write(&path, &src)?;
    }
    let home = root.join("templates/home.html");
    let partial = root.join("templates/language_switcher.html");
    if !partial.exists() {
        write(
            &partial,
            r#"<form method="post" action="{{ path('/locale') }}">
  {{ csrf_field() }}
  {% for code in languages %}
  <button name="language" value="{{ code }}" lang="{{ code }}" aria-pressed="{{ 'true' if code == locale else 'false' }}">{{ code }}</button>
  {% endfor %}
</form>
"#,
        )?;
    }
    let body = root.join("templates/_home.html");
    if home.exists() && !body.exists() && !body.is_symlink() {
        let html = read(&home)?;
        // Split only the unedited scaffold. An htmx request renders the same
        // switcher and live counter without swapping a second page layout.
        if html == crate::generators::HOME_PAGE {
            let (_, content) = html.split_once("{% block content %}\n").unwrap();
            let content = content.trim_end().strip_suffix("{% endblock %}").unwrap();
            write(
                &body,
                &format!("{{% include \"language_switcher.html\" %}}\n{content}"),
            )?;
            write(
                &home,
                "{% extends \"onrush:layout\" %}\n{% block content %}{% include \"_home.html\" %}{% endblock %}\n",
            )?;
        }
    }
    Ok(())
}

fn wire(root: &Path, lang: &str) -> Result<()> {
    let line = format!(".locales(\"locales\", \"{lang}\")");
    if gen_auth::ensure_umbrella_feature(root, "locales") == gen_auth::AuthDep::Manual {
        println!("Enable the onrush feature `locales` in Cargo.toml.");
    }
    let lib = root.join("src/lib.rs");
    if lib.exists() {
        let src = read(&lib)?;
        let anchor = ".templates(\"templates\")";
        if !src.contains(".locales(") && src.matches(anchor).count() == 1 {
            write(
                &lib,
                &src.replacen(anchor, &format!("{anchor}\n        {line}"), 1),
            )?;
        } else if !src.contains(&line) {
            println!("Add {line} to Onrush::new before startup.");
        }
    } else {
        println!("Add {line} to Onrush::new before startup.");
    }
    let docker = root.join("Dockerfile");
    if docker.exists() {
        let src = read(&docker)?;
        if !src.contains("COPY locales ./locales") {
            let anchor = "COPY --from=builder /app/templates ./templates";
            if src.contains(anchor) {
                write(
                    &docker,
                    &src.replacen(anchor, &format!("{anchor}\nCOPY locales ./locales"), 1),
                )?;
            } else {
                println!("Copy locales/ into the runtime image.")
            }
        }
    }
    Ok(())
}

pub(super) fn cmd(args: &[String]) -> Result<()> {
    if args.is_empty() || crate::wants_help(args) {
        println!("{HELP}");
        return Ok(());
    }
    run(&crate::find_app_root()?, args)
}

fn write(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap();
    let save = || -> std::io::Result<()> {
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(text.as_bytes())?;
        if let Ok(meta) = fs::metadata(path) {
            file.as_file().set_permissions(meta.permissions())?;
        } else {
            // Generated catalogues also need to be readable by the runtime container user.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o644))?;
            }
        }
        file.persist(path)?;
        Ok(())
    };
    save().map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn check(root: &Path) -> Result<()> {
    run(root, &["check".into()])
}

pub(crate) fn is_template(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|v| v.to_str()),
        Some("html" | "htm" | "xml" | "jinja" | "j2" | "txt")
    )
}

fn run(root: &Path, args: &[String]) -> Result<()> {
    if args.first().is_some_and(|s| s == "audit") {
        let (strict, args) = wiring::take_flag(args, "--strict");
        if args.len() != 1 {
            return Err(HELP.into());
        }
        let mut count = 0;
        for file in crate::app_files(root)? {
            if file.starts_with("templates/") && is_template(Path::new(&file)) {
                for line in source::audit(&file, &read(&root.join(&file))?)? {
                    println!("{line}");
                    count += 1;
                }
            }
        }
        println!("{count} possible untranslated strings");
        if strict && count > 0 {
            return Err("review the literal template text above".into());
        }
        return Ok(());
    }
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    let (scan, args) = wiring::take_flag(&args, "--scan");
    let (apply, args) = wiring::take_flag(&args, "--apply");
    let (cmd, tags) = args.split_first().ok_or(HELP)?;
    let cmd = cmd.as_str();
    if scan && cmd != "extract" || apply && !scan {
        return Err(HELP.into());
    }
    let mut messages = Messages::default();
    let mut catalogs = BTreeMap::<String, Catalog>::new();
    let mut edits = BTreeMap::new();
    for file in crate::app_files(root)? {
        let path = root.join(&file);
        if file.starts_with("templates/") && is_template(&path) {
            let mut text = read(&path)?;
            if scan {
                let updated = source::scan(&file, &text, apply)?;
                if updated != text {
                    edits.insert(file.clone(), updated.clone());
                    text = updated;
                }
            }
            source::template(&file, &text, &mut messages)?;
        } else if file.starts_with("src/") && file.ends_with(".rs") {
            source::rust(&file, &read(&path)?, &mut messages)?;
        } else if let Some(rel) = file.strip_prefix("locales/")
            && file.ends_with(".ftl")
            && let Some((tag, name)) = rel.split_once('/')
        {
            let catalog = catalogs.entry(language(tag)?).or_default();
            let text = read(&path)?;
            catalog.parse(&file, &text)?;
            if name == "main.ftl" {
                catalog.main = text;
            }
        }
    }
    if scan && !apply {
        return Ok(());
    }
    let state_path = root.join(STATE);
    let mut state: State = if state_path.exists() {
        serde_json::from_str(&read(&state_path)?).map_err(|e| format!("{STATE}: {e}"))?
    } else {
        State::default()
    };
    let mut accept = None;
    match cmd {
        "init" if !tags.is_empty() => {
            let first = language(&tags[0])?;
            if !state.default.is_empty() && state.default != first {
                return Err(format!("already initialized with {}", state.default));
            }
            state.default = first;
            for tag in tags {
                catalogs.entry(language(tag)?).or_default();
            }
        }
        "add" if tags.len() == 1 => {
            catalogs.entry(language(&tags[0])?).or_default();
        }
        "accept" if tags.len() == 2 => {
            accept = Some((language(&tags[0])?, tags[1].clone()));
        }
        "stats" | "check" | "extract" if tags.is_empty() => {}
        _ => return Err(HELP.into()),
    }
    if state.default.is_empty() || !catalogs.contains_key(&state.default) {
        return Err("Set the source language with rush i18n init <language>.".into());
    }
    for tag in state.reviewed.keys() {
        if !catalogs.contains_key(tag) {
            return Err(format!(
                "missing locales/{tag} catalogue. Restore it or run rush i18n add {tag}."
            ));
        }
    }
    let extracting = matches!(cmd, "init" | "add" | "extract");
    if extracting {
        for (tag, catalog) in &mut catalogs {
            for (id, m) in &messages.0 {
                catalog.append(
                    id,
                    m.default.as_deref(),
                    &m.locations,
                    tag == &state.default,
                )?;
            }
            let file = format!("locales/{tag}/main.ftl");
            if !root.join(&file).exists() || read(&root.join(&file))? != catalog.main {
                edits.insert(file, catalog.main.clone());
            }
        }
    }
    let source = &catalogs[&state.default];
    let mut problems = Vec::new();
    println!("Locale  Translated  Missing  Outdated");
    for (tag, catalog) in &catalogs {
        let mut missing = 0;
        let mut stale = 0;
        let known = state.reviewed.entry(tag.clone()).or_default();
        for (id, m) in &messages.0 {
            let Some(entry) = catalog.entries.get(id) else {
                problems.push(format!(
                    "{tag}: missing {id} ({})",
                    m.locations.first().unwrap()
                ));
                missing += 1;
                continue;
            };
            let original = source.entries.get(id);
            if let Some(vars) = m
                .variables
                .as_ref()
                .or_else(|| original.map(|o| &o.variables))
                && &entry.variables != vars
            {
                problems.push(format!(
                    "{tag}: placeholders for {id}: expected {vars:?}, got {:?}",
                    entry.variables
                ));
            }
            let source_hash = hash(&format!(
                "{:?}:{:?}",
                m.default,
                if tag == &state.default {
                    None
                } else {
                    original.map(|o| &o.hash)
                }
            ));
            let pair = (source_hash, entry.hash.clone());
            let accepting = accept
                .as_ref()
                .is_some_and(|(lang, key)| lang == tag && key == id);
            if accepting {
                accept = None;
            }
            if !accepting
                && known
                    .get(id)
                    .is_some_and(|old| old.0 != pair.0 && old.1 == pair.1)
            {
                stale += 1;
                problems.push(format!("{tag}: outdated {id}"));
            } else if extracting || accepting {
                known.insert(id.clone(), pair);
            }
        }
        for id in catalog.entries.keys().filter(|id| {
            !id.starts_with("onrush-")
                && !messages.0.contains_key(*id)
                && !catalog.references.contains(*id)
        }) {
            problems.push(format!("{tag}: unused {id}"));
        }
        println!(
            "{tag:7} {}/{}          {missing}        {stale}",
            messages.0.len() - missing - stale,
            messages.0.len()
        );
    }
    if accept.is_some() {
        return Err("unknown locale or message".into());
    }
    if cmd == "check" && !problems.is_empty() {
        return Err(problems.join("\n"));
    }
    if cmd == "stats" || cmd == "check" {
        return Ok(());
    }
    let json = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())? + "\n";
    if !state_path.exists() || read(&state_path)? != json {
        edits.insert(STATE.into(), json);
    }
    for (name, text) in &edits {
        let mut path = root.to_path_buf();
        for part in name.split('/') {
            path.push(part);
            if path.is_symlink() {
                return Err(format!("refusing to write through symlink: {name}"));
            }
        }
        println!("{} {name}", if dry { "would update" } else { "update" });
        if !dry {
            write(&path, text)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn app() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for path in ["src", "templates", "locales/en", "locales/pl"] {
            fs::create_dir_all(dir.path().join(path)).unwrap();
        }
        dir
    }
    fn invoke(dir: &tempfile::TempDir, args: &str) -> Result<()> {
        run(
            dir.path(),
            &args
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>(),
        )
    }
    #[test]
    fn audit_finds_mixed_nodes_and_attributes_without_changing_templates() {
        let text = r#"<p>Hello {{ user }}</p>
<input title="{{ t('tip') }}" placeholder="Your name"><img alt='Photo'>
<script>const a = "Skip";</script>{# Hidden #}{{ t("id","Translated") }}"#;
        let found = source::audit("a.html", text).unwrap();
        assert_eq!(
            found,
            [
                "a.html:1 text: Hello",
                "a.html:2 placeholder: Your name",
                "a.html:2 alt: Photo"
            ]
        );
    }

    #[test]
    fn generator_wires_each_installer_once() {
        let dir = app();
        let root = dir.path();
        let lib = root.join("src/lib.rs");
        let manifest = root.join("Cargo.toml");
        let docker = root.join("Dockerfile");
        fs::write(
            &lib,
            r#"fn build() { app.templates("templates").startup(); }"#,
        )
        .unwrap();
        fs::write(
            &manifest,
            "[dependencies]\nonrush = { path = \"../onrush\" }\n",
        )
        .unwrap();
        fs::write(&docker, "COPY --from=builder /app/templates ./templates\n").unwrap();
        for _ in 0..2 {
            generate(&["pl".into(), "en".into()], || Ok(root.to_owned())).unwrap();
        }
        assert_eq!(
            read(&lib)
                .unwrap()
                .matches(r#".locales("locales", "pl")"#)
                .count(),
            1
        );
        assert_eq!(read(&manifest).unwrap().matches("\"locales\"").count(), 1);
        assert_eq!(
            read(&docker)
                .unwrap()
                .matches("COPY locales ./locales")
                .count(),
            1
        );
        invoke(&dir, "check").unwrap();
    }

    #[test]
    fn extract_keeps_translator_text_and_checks_nested_placeholders() {
        let dir = app();
        let root = dir.path();
        let src = root.join("templates/order.html");
        fs::write(
            &src,
            r#"{# {{ t("ignored") }} #}
{{ t("title", "An order") }}
{{ t("item-count", count=rows|length) }}"#,
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            r##"// t!("skip","skip")
fn update(){conn.flash(Flash::Success, t!("saved", r#"Saved { $n }"#, n = 3));}"##,
        )
        .unwrap();
        let special =
            "# Keep my comment\nitem-count = { $count ->\n    [one] One\n   *[other] Many\n    }\n";
        fs::write(root.join("locales/en/other.ftl"), special).unwrap();
        let old = "# Translator note\ntitle = A different title\n";
        let en = root.join("locales/en/main.ftl");
        fs::write(&en, old).unwrap();
        invoke(&dir, "init en pl --dry-run").unwrap();
        assert_eq!(read(&en).unwrap(), old);
        invoke(&dir, "init en pl").unwrap();
        let first = read(&en).unwrap();
        assert!(first.starts_with(old));
        assert!(first.contains("saved = Saved { $n }"));
        assert!(
            !first.contains("ignored") && !first.contains("skip") && !first.contains("item-count")
        );
        assert_eq!(read(&root.join("locales/en/other.ftl")).unwrap(), special);
        let pl = root.join("locales/pl/main.ftl");
        assert!(read(&pl).unwrap().contains("# TODO title"));
        assert!(invoke(&dir, "check").unwrap_err().contains("pl: missing"));
        let translated =
            "title = Zamówienie\nsaved = Zapisano { $n }\nitem-count = { $count } sztuk\n";
        fs::write(&pl, translated).unwrap();
        invoke(&dir, "extract").unwrap();
        invoke(&dir, "check").unwrap();
        let meta = read(&root.join(STATE)).unwrap();
        invoke(&dir, "extract").unwrap();
        assert_eq!(meta, read(&root.join(STATE)).unwrap());
        assert_eq!(read(&en).unwrap(), first);
        fs::write(
            &src,
            read(&src).unwrap().replace("An order", "Updated order"),
        )
        .unwrap();
        invoke(&dir, "extract").unwrap();
        assert!(
            invoke(&dir, "check")
                .unwrap_err()
                .contains("pl: outdated title")
        );
        invoke(&dir, "accept en title").unwrap();
        invoke(&dir, "accept pl title").unwrap();
        invoke(&dir, "check").unwrap();
        fs::write(&pl, translated.replace("$count", "$wrong") + "old = Old\n").unwrap();
        let error = invoke(&dir, "check").unwrap_err();
        assert!(error.contains("unused old") && error.contains("placeholders for item-count"));
        fs::write(&src, r#"{{ t("a","One") }} {{ t("a","Two") }}"#).unwrap();
        assert!(
            invoke(&dir, "extract")
                .unwrap_err()
                .contains("conflicting defaults")
        );
        assert_eq!(read(&en).unwrap(), first);
    }

    #[test]
    fn scan_only_changes_standalone_labels_and_preserves_everything_else() {
        let dir = app();
        invoke(&dir, "init pl").unwrap();
        let path = dir.path().join("templates/edit.html");
        let text = r#"<!-- <h1>skip</h1> --><script>let x = "<p>skip</p>";</script>
<p>Hello {{ name }}</p><button>  Zapisz "teraz"  </button><a href="/news">News</a>"#;
        fs::write(&path, text).unwrap();
        invoke(&dir, "extract --scan").unwrap();
        invoke(&dir, "extract --scan --apply --dry-run").unwrap();
        assert_eq!(read(&path).unwrap(), text);
        invoke(&dir, "extract --scan --apply").unwrap();
        let changed = read(&path).unwrap();
        assert_eq!(changed.matches("{{ t(").count(), 2);
        assert!(
            changed.contains("<p>Hello {{ name }}</p>")
                && changed.contains("  {{ t(\"ui-edit-zapisz-teraz-")
        );
        invoke(&dir, "extract --scan --apply").unwrap();
        assert_eq!(read(&path).unwrap(), changed);
        invoke(&dir, "check").unwrap();
        invoke(&dir, "add en").unwrap();
        assert!(invoke(&dir, "check").unwrap_err().contains("en: missing"));
        assert!(invoke(&dir, "add ../other").is_err());
        fs::remove_file(dir.path().join("locales/en/main.ftl")).unwrap();
        assert!(
            invoke(&dir, "check")
                .unwrap_err()
                .contains("missing locales/en")
        );
    }

    #[test]
    fn method_calls_skip_only_framework_messages_and_raw_examples_stay_intact() {
        let mut messages = Messages::default();
        source::rust(
            "handler.rs",
            r#"conn.t("title"); conn.t("save");"#,
            &mut messages,
        )
        .unwrap();
        assert!(messages.0.contains_key("title"));
        assert!(!messages.0.contains_key("save"));
        let raw = "{%- raw -%}<p>Example</p>{%- endraw -%}";
        assert_eq!(source::scan("demo.html", raw, true).unwrap(), raw);
    }
}
