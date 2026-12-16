//! Tiny string inflection helpers for code generation.
//!
//! Just enough to turn `BlogPost` into `blog_post`, `blog_posts`, etc. Not a
//! linguistics engine — generators favor predictable, boring output you can read
//! and correct, over clever pluralization.

/// Convert PascalCase / camelCase / kebab-case to snake_case.
pub fn snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if matches!(ch, '-' | ' ') {
            out.push('_');
        } else if ch.is_ascii_uppercase() {
            if i != 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Convert snake_case / kebab-case to PascalCase.
pub fn pascal_case(s: &str) -> String {
    s.split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

/// Capitalize each word of a snake/kebab-case name for user-visible text:
/// `blog_post` → `"Blog Post"`. Generators use it for headings, page titles, and
/// form labels, always after [`pluralize`]/[`snake_case`], so the words are real.
pub fn title_case(s: &str) -> String {
    s.split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A name is safe to interpolate into generated source / file paths when it's a plain
/// identifier: an ASCII letter followed by letters, digits, `_`, or `-` (the latter two
/// for snake/kebab multi-word names). This is the guard against **path traversal** in
/// `rush new` (a name like `../../etc` contains `/` and `.`, so it's rejected) and
/// **code injection** in `rush gen` (a name with quotes/braces/semicolons/parens that
/// `snake_case`/`pascal_case` would otherwise pass straight into the emitted Rust).
pub fn is_valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Every Rust keyword (strict, reserved, and the weak ones that matter in item
/// position), per the reference. A resource/field/app name whose `snake_case` form is
/// one of these would generate non-compiling code (`pub mod type;`, `pub type: …`), so
/// the generators reject them up front.
const RUST_KEYWORDS: &[&str] = &[
    // strict (2015+)
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", // strict (2018+)
    "async", "await", "dyn", // reserved
    "abstract", "become", "box", "do", "final", "macro", "override", "priv", "try", "typeof",
    "unsized", "virtual", "yield", // reserved (2024+)
    "gen",
];

/// Whether `s` (compared via its [`snake_case`] form, which is what lands in `mod`
/// declarations and field names) is a Rust keyword.
pub fn is_rust_keyword(s: &str) -> bool {
    let snake = snake_case(s);
    RUST_KEYWORDS.contains(&snake.as_str())
}

/// Type names exported by `onrush::prelude`. A resource whose PascalCase name collides
/// with one of these shadows the prelude type in the generated controller (`use
/// crate::resources::session::Session;`), producing a wall of confusing trait-mismatch
/// errors — so the generator refuses the name and says why.
const PRELUDE_TYPES: &[&str] = &[
    "Action",
    "ActionCall",
    "ActionInput",
    "ActionOutput",
    "Actions",
    "Actor",
    "ActorRepo",
    "AllowAll",
    "ApiError",
    "AppRouter",
    "AppState",
    "Assets",
    "AuthzContext",
    "Changeset",
    "Config",
    "Controller",
    "Environment",
    "Error",
    "Field",
    "Form",
    "Html",
    "IntoResponse",
    "Json",
    "LiveRegistry",
    "LiveSession",
    "LiveView",
    "Onrush",
    "Params",
    "Path",
    "Policy",
    "PubSub",
    "Query",
    "ManyToMany",
    "NestedEdit",
    "NestedEditor",
    "Repo",
    "Resource",
    "Response",
    "Result",
    "Router",
    "RouterExt",
    "Secret",
    "Session",
    "SharedPolicy",
    "Socket",
    "State",
    "StaticCache",
    "StaticPage",
    "Stylesheet",
    "ValidationErrors",
    "Value",
    "View",
];

/// If `name`'s [`pascal_case`] form collides with an `onrush::prelude` type, return
/// that type name so the caller can refuse with a precise message.
pub fn prelude_collision(name: &str) -> Option<&'static str> {
    let pascal = pascal_case(&snake_case(name));
    PRELUDE_TYPES.iter().copied().find(|t| *t == pascal)
}

/// Irregular singular → plural pairs — the single table both [`pluralize`]
/// (forward) and [`singular_candidate`] (reversed) consume, so the plural-name
/// guard can never silently lag a new irregular added here.
const IRREGULAR_PLURALS: &[(&str, &str)] = &[
    ("person", "people"),
    ("man", "men"),
    ("woman", "women"),
    ("child", "children"),
    ("tooth", "teeth"),
    ("foot", "feet"),
    ("goose", "geese"),
    ("mouse", "mice"),
    ("datum", "data"),
    ("quiz", "quizzes"),
    ("hero", "heroes"),
    ("potato", "potatoes"),
    ("tomato", "tomatoes"),
];

/// Words whose plural is themselves — the suffix rules would mangle them.
const UNCOUNTABLE: &[&str] = &[
    "news",
    "data",
    "series",
    "species",
    "fish",
    "sheep",
    "deer",
    "equipment",
    "information",
];

/// English pluralization for table/route names: a small irregular table, then the common
/// `-y → -ies`, sibilant `-es`, and default `+s` rules. Targets snake/lowercase names.
pub fn pluralize(s: &str) -> String {
    if s.is_empty() {
        return s.to_string();
    }
    let lower = s.to_ascii_lowercase();
    if let Some((_, plural)) = IRREGULAR_PLURALS.iter().find(|(sing, _)| *sing == lower) {
        return (*plural).to_string();
    }
    if UNCOUNTABLE.contains(&lower.as_str()) {
        return lower;
    }
    if lower.ends_with('y') && !ends_with_vowel_before_y(&lower) {
        format!("{}ies", &s[..s.len() - 1])
    } else if lower.ends_with('s')
        || lower.ends_with("x")
        || lower.ends_with("z")
        || lower.ends_with("ch")
        || lower.ends_with("sh")
    {
        format!("{s}es")
    } else {
        format!("{s}s")
    }
}

fn ends_with_vowel_before_y(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    matches!(bytes[bytes.len() - 2], b'a' | b'e' | b'i' | b'o' | b'u')
}

/// If `name` (any case style) looks like an English plural, return its snake_case
/// singular. `rush gen resource` refuses plural names — the generator derives the
/// plural forms itself, so `Posts` would mangle into `/postses` +
/// `PostsesController` — and suggests the singular instead.
///
/// Deliberately conservative, because a false positive hard-blocks a legitimate
/// name: a candidate only counts when [`pluralize`] round-trips it back to the
/// input, uncountables (whose plural *is* the input — nothing would mangle) are
/// never flagged, and s-final singulars (`status`, `analysis`, `canvas`, `lens`)
/// are screened out.
pub fn probably_plural(name: &str) -> Option<String> {
    let snake = snake_case(name);
    // Only the last word inflects ("blog_posts" → "blog_post").
    let (prefix, last) = match snake.rsplit_once('_') {
        Some((prefix, last)) => (format!("{prefix}_"), last.to_string()),
        None => (String::new(), snake.clone()),
    };
    // An uncountable pluralizes to itself — the generated names stay sane, so a
    // "news" resource is not flagged.
    if pluralize(&last) == last {
        return None;
    }
    let singular = singular_candidate(&last)?;
    // Only a candidate the pluralizer maps straight back is trusted.
    (pluralize(&singular) == last).then(|| format!("{prefix}{singular}"))
}

/// S-final words that are singular despite passing the suffix heuristics below.
const SINGULAR_S_WORDS: &[&str] = &["canvas", "atlas", "alias", "bias", "lens", "gas"];

/// The best-guess singular of a lowercase word, or `None` when it doesn't look
/// plural. The caller round-trips the guess through [`pluralize`] before trusting it.
fn singular_candidate(word: &str) -> Option<String> {
    // The shared irregular table, reversed (people → person). Uncountables never
    // reach here — `probably_plural` screens them out first — so the ambiguous
    // reverse pairs (data → datum) are harmless.
    if let Some((singular, _)) = IRREGULAR_PLURALS.iter().find(|(_, plural)| *plural == word) {
        return Some((*singular).to_string());
    }
    if SINGULAR_S_WORDS.contains(&word) {
        return None;
    }
    // categories → category.
    if let Some(stem) = word.strip_suffix("ies").filter(|stem| !stem.is_empty()) {
        return Some(format!("{stem}y"));
    }
    // boxes/dishes/classes → box/dish/class (only after a sibilant — "shoes" is a
    // plain +s plural, handled below).
    if let Some(stem) = word.strip_suffix("es")
        && (stem.ends_with(['s', 'x', 'z']) || stem.ends_with("ch") || stem.ends_with("sh"))
    {
        return Some(stem.to_string());
    }
    // posts → post. Not plural-looking: an `ss` ending ("class", "address"), and
    // the Latin-ish `-us`/`-is` singulars ("status", "analysis", "campus").
    if let Some(stem) = word.strip_suffix('s')
        && stem.len() >= 2
        && !stem.ends_with(['s', 'u', 'i'])
    {
        return Some(stem.to_string());
    }
    None
}

/// `word` with its indefinite article: `an Order`, `a Post`, `a User`, `an i64`.
/// Goes by the sound, not the letter: a leading vowel takes `an`, except the `yoo` and
/// `wun` starts (`User`, `Uuid`, `One`), and a silent `h` (`Hour`) takes `an`.
pub fn with_article(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| lower.starts_with(p));
    let an = if starts(&["hour", "honest", "honor", "heir"]) {
        true
    } else if starts(&[
        "uni", "use", "usa", "usu", "uti", "uuid", "ur", "one", "eu", "ewe",
    ]) {
        false
    } else {
        lower.starts_with(['a', 'e', 'i', 'o', 'u'])
    };
    format!("{} {word}", if an { "an" } else { "a" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snake_cases() {
        assert_eq!(snake_case("BlogPost"), "blog_post");
        assert_eq!(snake_case("Post"), "post");
        assert_eq!(snake_case("HTTPServer"), "h_t_t_p_server");
        assert_eq!(snake_case("already_snake"), "already_snake");
        assert_eq!(snake_case("kebab-case"), "kebab_case");
    }

    #[test]
    fn pascal_cases() {
        assert_eq!(pascal_case("blog_post"), "BlogPost");
        assert_eq!(pascal_case("post"), "Post");
        assert_eq!(pascal_case("user-account"), "UserAccount");
    }

    #[test]
    fn pluralizes() {
        assert_eq!(pluralize("post"), "posts");
        assert_eq!(pluralize("category"), "categories");
        assert_eq!(pluralize("box"), "boxes");
        assert_eq!(pluralize("dish"), "dishes");
        assert_eq!(pluralize("day"), "days"); // vowel before y
        assert_eq!(pluralize("class"), "classes");
    }

    #[test]
    fn pluralizes_irregulars_and_uncountables() {
        assert_eq!(pluralize("person"), "people");
        assert_eq!(pluralize("child"), "children");
        assert_eq!(pluralize("quiz"), "quizzes");
        assert_eq!(pluralize("hero"), "heroes");
        // Uncountable: unchanged (and idempotent).
        assert_eq!(pluralize("news"), "news");
        assert_eq!(pluralize("data"), "data");
        assert_eq!(pluralize("species"), "species");
    }

    #[test]
    fn probably_plural_flags_plurals_conservatively() {
        // Plural inputs are caught in any case style, on the last word only.
        assert_eq!(probably_plural("posts"), Some("post".to_string()));
        assert_eq!(probably_plural("Posts"), Some("post".to_string()));
        assert_eq!(probably_plural("categories"), Some("category".to_string()));
        assert_eq!(probably_plural("boxes"), Some("box".to_string()));
        assert_eq!(probably_plural("classes"), Some("class".to_string()));
        assert_eq!(probably_plural("people"), Some("person".to_string()));
        assert_eq!(probably_plural("heroes"), Some("hero".to_string()));
        assert_eq!(probably_plural("BlogPosts"), Some("blog_post".to_string()));
        // Singulars pass — including the s-final ones a naive strip would mangle.
        assert_eq!(probably_plural("post"), None);
        assert_eq!(probably_plural("status"), None);
        assert_eq!(probably_plural("analysis"), None);
        assert_eq!(probably_plural("address"), None);
        assert_eq!(probably_plural("class"), None);
        assert_eq!(probably_plural("canvas"), None);
        assert_eq!(probably_plural("lens"), None);
        assert_eq!(probably_plural("bus"), None);
        // Uncountables pluralize to themselves — nothing would mangle, not flagged.
        assert_eq!(probably_plural("news"), None);
        assert_eq!(probably_plural("series"), None);
    }

    #[test]
    fn title_cases() {
        assert_eq!(title_case("blog_post"), "Blog Post");
        assert_eq!(title_case("post"), "Post");
        assert_eq!(title_case("blog_posts"), "Blog Posts");
        assert_eq!(title_case("categories"), "Categories");
    }

    #[test]
    fn keywords_are_detected_in_any_case_style() {
        assert!(is_rust_keyword("type"));
        assert!(is_rust_keyword("match"));
        assert!(is_rust_keyword("struct"));
        assert!(is_rust_keyword("Type")); // snake_cased before the check
        assert!(is_rust_keyword("gen")); // reserved in edition 2024
        assert!(!is_rust_keyword("post"));
        assert!(!is_rust_keyword("typewriter"));
    }

    #[test]
    fn prelude_collisions_are_detected() {
        assert_eq!(prelude_collision("session"), Some("Session"));
        assert_eq!(prelude_collision("Form"), Some("Form"));
        assert_eq!(prelude_collision("field"), Some("Field"));
        assert_eq!(prelude_collision("config"), Some("Config"));
        assert_eq!(prelude_collision("post"), None);
        assert_eq!(prelude_collision("user_session"), None);
    }

    #[test]
    fn name_validation_rejects_traversal_and_injection() {
        // Plain identifiers (snake / kebab / Pascal) are fine.
        assert!(is_valid_name("blog"));
        assert!(is_valid_name("BlogPost"));
        assert!(is_valid_name("blog-post"));
        assert!(is_valid_name("user_account"));
        // Path traversal / separators.
        assert!(!is_valid_name("../../tmp/evil"));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name("/etc"));
        assert!(!is_valid_name(".."));
        // Code-injection characters.
        assert!(!is_valid_name("Post; fn evil(){}"));
        assert!(!is_valid_name("Post\")]"));
        assert!(!is_valid_name("a b"));
        // Must start with a letter; never empty.
        assert!(!is_valid_name("2cool"));
        assert!(!is_valid_name("_x"));
        assert!(!is_valid_name(""));
    }
}

#[cfg(test)]
mod article_tests {
    use super::with_article;

    #[test]
    fn the_article_follows_the_sound() {
        for (word, want) in [
            ("Order", "an Order"),
            ("Item", "an Item"),
            ("Post", "a Post"),
            ("User", "a User"),
            ("uuid", "a uuid"),
            ("i64", "an i64"),
            ("Hour", "an Hour"),
            ("Unit", "a Unit"),
            ("Umbrella", "an Umbrella"),
        ] {
            assert_eq!(with_article(word), want);
        }
    }
}
