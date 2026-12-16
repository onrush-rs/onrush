//! App-wide asset configuration: the stylesheet and the htmx runtime the
//! [default layout](crate::layout) emits, plus fingerprinting, a CDN base URL, and
//! a manifest catalog for the static files a router serves under
//! `RouterExt::fingerprinted_static` (onrush-web).
//!
//! The layout is rendered from contexts that can't see app state, so — like rush's
//! dev-mode flag —
//! the asset choices live in a process-global. Call [`configure`] once early in
//! `main`, before serving (it overwrites the current value, so a later call wins).
//!
//! **The default is the vendored, checksum-pinned path, not the CDN**: htmx served
//! from `/static/vendor/htmx.min.js` — [`HtmxChoice::SelfHosted`] — with the stock
//! stylesheet inlined ([`Stylesheet::Builtin`], unchanged: it was never a CDN trust
//! to begin with). `rush new` scaffolds the vendored file itself (checked in, so
//! `cargo run` works with no extra step) plus a `rush-assets.json` declaring it, so
//! `rush assets vendor` re-verifies the same bytes on every build/CI run instead of
//! trusting a third-party host on every request. Trusting the CDN instead is an
//! explicit opt-in — [`Assets::htmx_cdn`] (or `HtmxSource::Cdn` if you're calling
//! `htmx::script_from` directly) — not the thing you get by doing nothing.
//!
//! ```
//! use onrush_view::assets::{configure, Assets, Stylesheet};
//!
//! // Dev: Tailwind via the Play CDN, htmx still self-hosted (the default).
//! configure(Assets::default().tailwind_play_daisyui());
//! ```
//!
//! For any other third-party script/stylesheet (a font, a small library), the same
//! recipe applies — vendor it, then reference it as an ordinary self-hosted asset:
//! `rush assets vendor` downloads a remote file once, verifies it against a
//! `sha256:` checksum you pinned, and writes it into your static directory, so a
//! build fails loudly the day the upstream file changes instead of silently
//! shipping whatever it changed to. The vendored file is then just another
//! self-hosted asset — `.htmx_self_hosted(...)`/`.stylesheet_href(...)` — served (and
//! fingerprinted) the same way as anything else in your `static/` directory. See
//! `docs/src/views-templating.md`'s "Vendoring remote assets" section and `rush help
//! assets`.

use std::sync::{OnceLock, RwLock};

use crate::htmx::HtmxSource;

/// Where the page's CSS comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stylesheet {
    /// rush's built-in minimal stylesheet, inlined into a `<style>` tag (default).
    Builtin,
    /// Tailwind via the [Play CDN](https://tailwindcss.com/docs/installation/play-cdn)
    /// — zero build, great for development and prototyping, **not** for production
    /// (it ships the whole engine and JIT-compiles in the browser). Optionally also
    /// pull in [DaisyUI](https://daisyui.com) components.
    TailwindPlay {
        /// Also include the DaisyUI component library (via CDN).
        daisyui: bool,
    },
    /// A self-hosted / pre-built stylesheet served at this URL — the production path
    /// (e.g. the output of the standalone Tailwind CLI, or a `rush assets vendor`ed
    /// third-party sheet, at `/static/app.css`).
    Href(String),
    /// Emit no stylesheet at all.
    None,
}

/// An owned htmx source (the borrowing [`HtmxSource`] can't live in a global).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HtmxChoice {
    /// Pinned CDN, no SRI — a third-party supply-chain trust on every request.
    /// **Not the default** (see [`Assets::htmx_cdn`]); prefer [`SelfHosted`](Self::SelfHosted).
    Cdn,
    /// A same-origin URL you serve yourself (e.g. a `rush assets vendor`ed htmx).
    /// The default (`/static/vendor/htmx.min.js`, as `rush new` scaffolds it).
    SelfHosted(String),
    /// Don't include htmx.
    None,
}

impl HtmxChoice {
    /// Borrow as a [`HtmxSource`] for rendering.
    pub fn as_source(&self) -> HtmxSource<'_> {
        match self {
            HtmxChoice::Cdn => HtmxSource::Cdn,
            HtmxChoice::SelfHosted(s) => HtmxSource::SelfHosted(s),
            HtmxChoice::None => HtmxSource::None,
        }
    }
}

/// The full asset configuration the layout consults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assets {
    /// The stylesheet to emit.
    pub stylesheet: Stylesheet,
    /// The htmx runtime to load.
    pub htmx: HtmxChoice,
    /// Extra stylesheets, linked **after** the one above, in order. See
    /// [`extra_stylesheet`](Assets::extra_stylesheet).
    pub extra_stylesheets: Vec<String>,
}

impl Default for Assets {
    fn default() -> Self {
        Assets {
            stylesheet: Stylesheet::Builtin,
            // Vendored + checksum-pinned, not the CDN — see the module docs for why
            // this is the honest default rather than a documented-but-opt-in
            // recommendation. `rush new` scaffolds the file this path expects
            // and the `rush-assets.json` declaration that lets `rush assets vendor`
            // re-verify it. Shares `htmx::DEFAULT_HTMX_PATH` with
            // `HtmxSource::default` so the crate's two defaults can't disagree.
            htmx: HtmxChoice::SelfHosted(crate::htmx::DEFAULT_HTMX_PATH.to_string()),
            extra_stylesheets: Vec::new(),
        }
    }
}

impl Assets {
    /// Set the stylesheet (builder style).
    pub fn stylesheet(mut self, stylesheet: Stylesheet) -> Self {
        self.stylesheet = stylesheet;
        self
    }

    /// Set the htmx source directly (builder style) — the general escape hatch,
    /// mirroring [`stylesheet`](Self::stylesheet). Prefer
    /// [`htmx_self_hosted`](Self::htmx_self_hosted)/[`htmx_cdn`](Self::htmx_cdn)
    /// when they say what you mean; reach for this for [`HtmxChoice::None`] (no
    /// htmx at all — e.g. a page that never uses `hx-*` attributes) or a variant
    /// with no dedicated builder.
    pub fn htmx(mut self, htmx: HtmxChoice) -> Self {
        self.htmx = htmx;
        self
    }

    /// Use Tailwind via the Play CDN (dev convenience), without DaisyUI.
    pub fn tailwind_play(mut self) -> Self {
        self.stylesheet = Stylesheet::TailwindPlay { daisyui: false };
        self
    }

    /// Use Tailwind via the Play CDN **with** the DaisyUI component library.
    pub fn tailwind_play_daisyui(mut self) -> Self {
        self.stylesheet = Stylesheet::TailwindPlay { daisyui: true };
        self
    }

    /// Serve a pre-built stylesheet from `href` (production Tailwind, your own CSS,
    /// or a `rush assets vendor`ed third-party sheet).
    pub fn stylesheet_href(mut self, href: impl Into<String>) -> Self {
        self.stylesheet = Stylesheet::Href(href.into());
        self
    }

    /// Emit no stylesheet at all: neither the built-in one nor a framework. The
    /// layout, the built-in error pages and the derived pages then carry plain
    /// class names only. Use it when the app links its own CSS in a layout that it owns.
    pub fn no_stylesheet(mut self) -> Self {
        self.stylesheet = Stylesheet::None;
        self
    }

    /// Link one more stylesheet **after** the base one, so its rules win. Call it again for
    /// more; they render in call order. It adds to the built-in stylesheet, to
    /// [`stylesheet_href`](Self::stylesheet_href) and to [`no_stylesheet`](Self::no_stylesheet).
    /// A self-hosted `href` is content-hashed like any other static asset; an absolute URL
    /// is linked as written. The layout and the built-in error page both link it. A
    /// same-origin `href` is a plain `<link>`, so a CSP of `style-src 'self'` allows it; a
    /// CDN `href` needs its host in the `style-src` of your CSP.
    pub fn extra_stylesheet(mut self, href: impl Into<String>) -> Self {
        self.extra_stylesheets.push(href.into());
        self
    }

    /// Load htmx from a same-origin URL you serve yourself. This is the default
    /// (`/static/vendor/htmx.min.js`, as scaffolded by `rush new` and produced by
    /// `rush assets vendor`) — call this to point at a different self-hosted path.
    pub fn htmx_self_hosted(mut self, href: impl Into<String>) -> Self {
        self.htmx = HtmxChoice::SelfHosted(href.into());
        self
    }

    /// Load htmx from the CDN, unpinned — a third-party supply-chain trust on
    /// every request. **Not the default.** Prefer the default
    /// ([`HtmxChoice::SelfHosted`], vendored + checksum-pinned by `rush assets
    /// vendor`); reach for this only when vendoring genuinely isn't an option
    /// (e.g. a static export with no build step of its own to run `rush assets
    /// vendor` in).
    pub fn htmx_cdn(mut self) -> Self {
        self.htmx = HtmxChoice::Cdn;
        self
    }
}

static ASSETS: OnceLock<RwLock<Assets>> = OnceLock::new();

fn cell() -> &'static RwLock<Assets> {
    ASSETS.get_or_init(|| RwLock::new(Assets::default()))
}

/// Set the process-wide asset configuration. Call once at startup, before serving.
pub fn configure(assets: Assets) {
    *cell()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = assets;
}

/// The current asset configuration (a clone).
pub fn current() -> Assets {
    cell()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

// --- Fingerprinting (content-hashed URLs + immutable caching) -----------------

pub mod digest;
use std::collections::HashMap;
use std::path::Path;

/// One mount's fingerprint entries: an original path relative to the mount
/// (`"css/app.css"`) to its content-hashed path, also relative to the mount
/// (`"css/app-1a2b3c4d5e6f7080.css"`).
type MountManifest = HashMap<String, String>;

/// The manifest maps a mount (`/static`) to its [`MountManifest`]. Populated by
/// [`fingerprint_dir`] (hash the files) or [`load_manifest`] (trust a manifest
/// written earlier); consulted by [`asset`].
static MANIFEST: OnceLock<RwLock<HashMap<String, MountManifest>>> = OnceLock::new();

fn manifest() -> &'static RwLock<HashMap<String, MountManifest>> {
    MANIFEST.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Registered CDN base URLs, keyed by mount — populated by [`hosted_at`].
static CDN_BASES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();

fn cdn_bases() -> &'static RwLock<HashMap<String, String>> {
    CDN_BASES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register `mount`'s fingerprint entries (a hashed-path → original-path reverse
/// map, as returned by [`fingerprint_dir`] and [`load_manifest`]) into the global
/// registry [`asset`] consults.
fn register_mount(mount: &str, reverse: &HashMap<String, String>) {
    let forward: MountManifest = reverse
        .iter()
        .map(|(hashed, original)| (original.clone(), hashed.clone()))
        .collect();
    manifest()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(mount.to_string(), forward);
}

/// The content-hashed URL for `path`, or `path` unchanged when it isn't a
/// registered static asset (nothing fingerprinted, or a foreign/CDN URL). Wrap any
/// self-hosted static URL you reference so it becomes cache-bustable — the default
/// layout already runs a self-hosted [`Stylesheet::Href`] and a
/// [`HtmxChoice::SelfHosted`] URL through it, and app templates get an `asset()`
/// global for `<img src>`/`<script src>`:
///
/// ```
/// // Before any fingerprint_dir call, asset() is the identity (safe default):
/// assert_eq!(onrush_view::assets::asset("/static/app.css"), "/static/app.css");
/// ```
///
/// The returned URL is content-addressed, so it can be served `immutable` with a
/// one-year `max-age` — see [`fingerprint_dir`] and `RouterExt::fingerprinted_static`.
/// When [`hosted_at`] has registered a CDN base URL for the matching mount, the
/// returned URL points there instead of at this app's own routes — see [`hosted_at`].
pub fn asset(path: &str) -> String {
    let m = manifest()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Find the mount `path` is registered under — the longest matching "{mount}/"
    // prefix, so one mounted directory nesting inside another resolves to the more
    // specific mount — and the hashed, mount-relative name it maps to.
    let hit = m
        .iter()
        .filter_map(|(mount, entries)| {
            let rel = path.strip_prefix(mount)?.strip_prefix('/')?;
            entries.get(rel).map(|hashed_rel| (mount, hashed_rel))
        })
        .max_by_key(|(mount, _)| mount.len());
    let Some((mount, hashed_rel)) = hit else {
        return path.to_string();
    };
    match cdn_bases()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(mount)
    {
        Some(base) => format!("{}/{hashed_rel}", base.trim_end_matches('/')),
        None => format!("{mount}/{hashed_rel}"),
    }
}

/// Point every asset URL under `mount` at an external host — a CDN, an object
/// store, or a reverse proxy in front of the app — instead of this app's own
/// routes. Topcoat calls the equivalent `AssetConfig::hosted_at`.
///
/// After calling this, [`asset`] resolves a path under `mount` to
/// `{base_url}/{hashed-relative-path}` instead of `{mount}/{hashed-relative-path}`.
/// Register **no** router for `mount` — don't call
/// `RouterExt::fingerprinted_static`/`static_files` for it, since the files aren't
/// served by this app at all. Populate the mapping instead with [`fingerprint_dir`]
/// (hash a local copy of the files, e.g. in a build step that then uploads them to
/// the CDN) or [`load_manifest`] (resolve URLs from a manifest written earlier,
/// with no local copy of the files needed at all — the deploy-time answer to "the
/// CDN case" this module's docs mention).
///
/// Call before serving; `mount` must match what you fingerprinted/loaded.
///
/// ```
/// use onrush_view::assets::{asset, fingerprint_dir, hosted_at};
/// # let dir = std::env::temp_dir().join(format!("onrush-hosted-at-doctest-{}", std::process::id()));
/// # std::fs::create_dir_all(&dir).unwrap();
/// # std::fs::write(dir.join("app.css"), b"body{}").unwrap();
/// fingerprint_dir("/cdn-assets", &dir).unwrap();
/// hosted_at("/cdn-assets", "https://cdn.example.com/assets");
///
/// let url = asset("/cdn-assets/app.css");
/// assert!(url.starts_with("https://cdn.example.com/assets/app-"), "{url}");
/// # std::fs::remove_dir_all(&dir).unwrap();
/// ```
pub fn hosted_at(mount: &str, base_url: impl Into<String>) {
    let mount = mount.trim_end_matches('/').to_string();
    cdn_bases()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(mount, base_url.into());
}

/// Write `mount`'s fingerprint entries — as populated by [`fingerprint_dir`] or a
/// previous [`load_manifest`] call — to `path` as JSON: original path relative to
/// `mount` → content-hashed path, also relative to `mount`
/// (`{"app.css": "app-1a2b3c4d5e6f7080.css", …}`). Creates `path`'s parent
/// directories if needed.
///
/// Pair with [`load_manifest`] so a later boot (or a different process entirely —
/// `rush assets fingerprint` writes this same file offline, without starting the
/// app) can resolve [`asset`] URLs without re-reading and re-hashing every file.
///
/// Errs with `NotFound` if `mount` hasn't been fingerprinted yet — there is nothing
/// to write.
pub fn write_manifest(mount: &str, path: impl AsRef<Path>) -> std::io::Result<()> {
    let mount = mount.trim_end_matches('/');
    let entries = manifest()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(mount)
        .cloned()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "mount {mount:?} has not been fingerprinted — call fingerprint_dir(\"{mount}\", \
                     ...) (or load_manifest) before write_manifest"
                ),
            )
        })?;
    let json = serde_json::to_string_pretty(&entries)
        .expect("a HashMap<String, String> of asset paths always serializes to JSON");
    let path = path.as_ref();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, json)
}

/// Load a manifest previously written by [`write_manifest`], registering `mount`'s
/// content-hashed URLs into the same global registry [`fingerprint_dir`]
/// populates — [`asset`] resolves them identically either way — **without reading
/// the asset files themselves**.
///
/// Use this when the files aren't present locally at all (served by a CDN — see
/// [`hosted_at`]) or when re-hashing every file at boot would be wasted work on an
/// immutable deploy that already trusts a manifest baked in at build time (see
/// `RouterExt::fingerprinted_static_with_manifest`, which loads a manifest **and**
/// still serves the files locally from the resulting mapping).
///
/// Returns the same reverse map [`fingerprint_dir`] does
/// (hashed-relative-path → original-relative-path).
///
/// ```
/// use onrush_view::assets::{asset, fingerprint_dir, load_manifest, write_manifest};
///
/// # let dir = std::env::temp_dir().join(format!("onrush-manifest-doctest-{}", std::process::id()));
/// # let manifest_path = dir.join("manifest.json");
/// # std::fs::create_dir_all(&dir).unwrap();
/// # std::fs::write(dir.join("app.js"), b"console.log(1)").unwrap();
/// fingerprint_dir("/round-trip", &dir).unwrap();
/// let hashed = asset("/round-trip/app.js");
/// write_manifest("/round-trip", &manifest_path).unwrap();
///
/// // A second mount, loaded from the manifest alone — no hashing, no reading app.js.
/// load_manifest("/round-trip-2", &manifest_path).unwrap();
/// assert_eq!(
///     asset("/round-trip-2/app.js"),
///     hashed.replace("/round-trip/", "/round-trip-2/"),
/// );
/// # std::fs::remove_dir_all(&dir).unwrap();
/// ```
pub fn load_manifest(
    mount: &str,
    path: impl AsRef<Path>,
) -> std::io::Result<HashMap<String, String>> {
    let mount = mount.trim_end_matches('/');
    let raw = std::fs::read_to_string(path)?;
    let forward: MountManifest = serde_json::from_str(&raw).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("malformed asset manifest: {e}"),
        )
    })?;
    let reverse: HashMap<String, String> = forward
        .iter()
        .map(|(original, hashed)| (hashed.clone(), original.clone()))
        .collect();
    register_mount(mount, &reverse);
    Ok(reverse)
}

/// First 8 bytes of the SHA-256 of `bytes`, as 16 lowercase hex chars — enough to
/// make an accidental collision between two *versions of the same asset*
/// astronomically unlikely, while keeping URLs short.
fn digest_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let out = Sha256::digest(bytes);
    let mut s = String::with_capacity(16);
    for b in &out[..8] {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Insert `-<hash>` before the final extension of the file name, preserving any
/// subdirectory: `css/app.css` → `css/app-<hash>.css`, `LICENSE` → `LICENSE-<hash>`.
/// Returns a forward-slashed relative path (URLs use `/` on every platform).
fn fingerprint_rel(rel: &Path, hash: &str) -> String {
    let name = rel.file_name().unwrap_or_default().to_string_lossy();
    let hashed = match name.rfind('.') {
        Some(i) => format!("{}-{}{}", &name[..i], hash, &name[i..]),
        None => format!("{name}-{hash}"),
    };
    match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => format!("{}/{}", p.to_string_lossy().replace('\\', "/"), hashed),
        None => hashed,
    }
}

/// Content-hash every file under `dir` and register it, so [`asset`] returns a
/// fingerprinted URL for each. `mount` is the URL prefix the files are served at
/// (matching the `RouterExt::fingerprinted_static(mount, dir)` that serves them) —
/// or, with [`hosted_at`], the mount identifying assets served from a CDN instead.
///
/// Returns the **reverse map** the static handler uses to resolve a hashed request
/// back to the real file: `fingerprinted-relative-path → original-relative-path`
/// (both relative to `mount`). Idempotent and side-effect-free on disk — the hash
/// lives only in the URL; the file on disk keeps its plain name.
pub fn fingerprint_dir(
    mount: &str,
    dir: impl AsRef<Path>,
) -> std::io::Result<HashMap<String, String>> {
    let dir = dir.as_ref();
    let mount = mount.trim_end_matches('/');
    let mut reverse = HashMap::new();
    walk(dir, dir, &mut reverse)?;
    register_mount(mount, &reverse);
    Ok(reverse)
}

fn walk(root: &Path, cur: &Path, reverse: &mut HashMap<String, String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(cur)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        // Never fingerprint a dotfile (`.env`, `.git/…`): its hashed name would start
        // with `-`, sneaking past the static handler's `reject_dotfiles` guard (which
        // keys off a leading `.`) and serving the secret. Skipping it here keeps the
        // fingerprint path's dotfile handling identical to plain `static_files`.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if file_type.is_dir() {
            walk(root, &path, reverse)?;
        } else if file_type.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let bytes = std::fs::read(&path)?;
            let hash = digest_hex(&bytes);
            let rel_url = rel.to_string_lossy().replace('\\', "/");
            let fp_rel = fingerprint_rel(rel, &hash);
            reverse.insert(fp_rel, rel_url);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_builtin_stylesheet_and_vendored_self_hosted_htmx() {
        // The honest default: no CDN trust anywhere out of the box. `rush new`
        // scaffolds the vendored file this path expects.
        let a = Assets::default();
        assert_eq!(a.stylesheet, Stylesheet::Builtin);
        assert_eq!(
            a.htmx,
            HtmxChoice::SelfHosted(crate::htmx::DEFAULT_HTMX_PATH.into())
        );
    }

    #[test]
    fn htmx_cdn_is_an_explicit_opt_in() {
        let a = Assets::default().htmx_cdn();
        assert_eq!(a.htmx, HtmxChoice::Cdn);
        assert!(matches!(a.htmx.as_source(), HtmxSource::Cdn));
    }

    #[test]
    fn htmx_builder_sets_any_variant_directly() {
        let a = Assets::default().htmx(HtmxChoice::None);
        assert_eq!(a.htmx, HtmxChoice::None);
        assert!(matches!(a.htmx.as_source(), HtmxSource::None));
    }

    #[test]
    fn builder_sets_choices() {
        let a = Assets::default()
            .tailwind_play_daisyui()
            .htmx_self_hosted("/static/htmx.min.js");
        assert_eq!(a.stylesheet, Stylesheet::TailwindPlay { daisyui: true });
        assert_eq!(a.htmx, HtmxChoice::SelfHosted("/static/htmx.min.js".into()));
        assert!(matches!(
            a.htmx.as_source(),
            HtmxSource::SelfHosted("/static/htmx.min.js")
        ));
    }

    #[test]
    fn asset_is_identity_until_fingerprinted() {
        // An unregistered URL (or a foreign CDN one) passes through untouched.
        assert_eq!(asset("/never/registered.css"), "/never/registered.css");
        assert_eq!(
            asset("https://cdn.example.com/x.js"),
            "https://cdn.example.com/x.js"
        );
    }

    #[test]
    fn fingerprint_rel_inserts_hash_before_extension() {
        assert_eq!(
            fingerprint_rel(Path::new("app.css"), "deadbeef"),
            "app-deadbeef.css"
        );
        assert_eq!(
            fingerprint_rel(Path::new("css/app.min.css"), "deadbeef"),
            "css/app.min-deadbeef.css"
        );
        assert_eq!(
            fingerprint_rel(Path::new("LICENSE"), "deadbeef"),
            "LICENSE-deadbeef"
        );
    }

    #[test]
    fn fingerprint_dir_registers_hashed_urls_and_reverse_map() {
        // A private temp tree with a distinct mount so the process-global manifest
        // can't collide with another test running in parallel.
        let dir = onrush_test::unique_temp_dir("fp");
        std::fs::create_dir_all(dir.join("css")).unwrap();
        std::fs::write(dir.join("app.js"), b"console.log(1)").unwrap();
        std::fs::write(dir.join("css/app.css"), b"body{}").unwrap();

        let reverse = fingerprint_dir("/fpstatic", &dir).unwrap();

        // asset() now returns the content-hashed URL for each registered file…
        let js = asset("/fpstatic/app.js");
        assert!(
            js.starts_with("/fpstatic/app-") && js.ends_with(".js"),
            "{js}"
        );
        let css = asset("/fpstatic/css/app.css");
        assert!(
            css.starts_with("/fpstatic/css/app-") && css.ends_with(".css"),
            "{css}"
        );
        // …and the same content always hashes the same (idempotent).
        assert_eq!(asset("/fpstatic/app.js"), js);

        // The reverse map resolves the hashed relative path back to the real file.
        let hashed_rel = js.strip_prefix("/fpstatic/").unwrap();
        assert_eq!(reverse.get(hashed_rel).map(String::as_str), Some("app.js"));

        // Changing the bytes changes the hash (cache-bust on edit).
        std::fs::write(dir.join("app.js"), b"console.log(2)").unwrap();
        fingerprint_dir("/fpstatic", &dir).unwrap();
        assert_ne!(asset("/fpstatic/app.js"), js);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fingerprint_dir_skips_dotfiles() {
        // A dotfile must never be fingerprinted: its hashed name would start with `-`,
        // sneaking past the static handler's leading-`.` dotfile guard.
        let dir = onrush_test::unique_temp_dir("fp-dot");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), b"SECRET=1").unwrap();
        std::fs::write(dir.join("ok.css"), b"body{}").unwrap();

        let reverse = fingerprint_dir("/dotstatic", &dir).unwrap();
        // The public file is registered; the dotfile is not (no `-<hash>.env` key).
        assert!(reverse.values().any(|v| v == "ok.css"));
        assert!(!reverse.values().any(|v| v == ".env"));
        assert!(!reverse.keys().any(|k| k.ends_with(".env")));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hosted_at_redirects_asset_urls_to_the_cdn_base() {
        let dir = onrush_test::unique_temp_dir("cdn");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.css"), b"body{}").unwrap();

        fingerprint_dir("/cdnstatic", &dir).unwrap();
        // Before hosted_at, the URL points at this app's own mount.
        assert!(asset("/cdnstatic/app.css").starts_with("/cdnstatic/app-"));

        hosted_at("/cdnstatic", "https://cdn.example.com/assets/");
        let url = asset("/cdnstatic/app.css");
        assert!(
            url.starts_with("https://cdn.example.com/assets/app-") && url.ends_with(".css"),
            "{url}"
        );
        // No double slash from the trailing slash on the configured base.
        assert!(!url.contains("assets//"), "{url}");

        // A different, un-hosted mount is unaffected.
        std::fs::write(dir.join("other.css"), b"body{color:red}").unwrap();
        fingerprint_dir("/plainstatic", &dir).unwrap();
        assert!(asset("/plainstatic/other.css").starts_with("/plainstatic/other-"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_round_trips_through_a_file() {
        let dir = onrush_test::unique_temp_dir("manifest");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.js"), b"console.log(1)").unwrap();
        std::fs::write(dir.join("logo.png"), b"\x89PNG").unwrap();

        fingerprint_dir("/manistatic", &dir).unwrap();
        let hashed_js = asset("/manistatic/app.js");
        let hashed_png = asset("/manistatic/logo.png");

        let manifest_path = dir.join("manifest.json");
        write_manifest("/manistatic", &manifest_path).unwrap();

        // A fresh mount, populated purely from the manifest file — no re-hashing, and
        // (conceptually) no need for the underlying files to be present at all.
        let reverse = load_manifest("/loaded-manistatic", &manifest_path).unwrap();
        assert_eq!(
            asset("/loaded-manistatic/app.js"),
            hashed_js.replace("/manistatic/", "/loaded-manistatic/")
        );
        assert_eq!(
            asset("/loaded-manistatic/logo.png"),
            hashed_png.replace("/manistatic/", "/loaded-manistatic/")
        );
        // The returned reverse map matches what fingerprint_dir would have produced
        // (hashed-relative-path → original-relative-path, not the other way round).
        assert!(!reverse.contains_key("app.js"));
        let hashed_js_rel = hashed_js.strip_prefix("/manistatic/").unwrap();
        assert_eq!(
            reverse.get(hashed_js_rel).map(String::as_str),
            Some("app.js")
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_manifest_without_fingerprinting_first_is_a_named_error() {
        let dir = onrush_test::unique_temp_dir("manifest-err");
        let err = write_manifest("/never-fingerprinted", dir.join("manifest.json")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(err.to_string().contains("never-fingerprinted"));
    }

    #[test]
    fn load_manifest_rejects_malformed_json() {
        let dir = onrush_test::unique_temp_dir("manifest-bad");
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("manifest.json");
        std::fs::write(&bad, b"not json").unwrap();

        let err = load_manifest("/bad-manifest", &bad).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
