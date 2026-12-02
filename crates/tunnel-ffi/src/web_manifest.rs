//! Web app manifests: the validated model, parsing (a manifest as served)
//! and the cache format the app list keeps.
//!
//! Everything in a manifest comes from the server, so it's untrusted: names
//! lose control and bidi characters and are capped, colours must be strict
//! hex, URLs must be on the app's own origin (https, its host, port 443),
//! and unknown display modes and orientations are dropped. Pure functions:
//! no I/O.

use serde_json::{Map, Value, json};
use url::Url;

/// Longest name kept, in code points.
pub const MAX_NAME: usize = 60;
/// Longest short name kept, in code points.
pub const MAX_SHORT_NAME: usize = 30;
const MAX_ICONS: usize = 100;
const MAX_TOKENS: usize = 20;
const MAX_DISPLAY_OVERRIDE: usize = 16;
/// The icon size we look for: the smallest at least this big is chosen.
const PREFERRED_ICON_SIZE: u32 = 192;

/// The display modes we support (the spec's four).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum Display {
    Fullscreen,
    Standalone,
    MinimalUi,
    Browser,
}

impl Display {
    const ALL: [Self; 4] = [
        Self::Fullscreen,
        Self::Standalone,
        Self::MinimalUi,
        Self::Browser,
    ];

    /// As the manifest spells it.
    pub fn value(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Standalone => "standalone",
            Self::MinimalUi => "minimal-ui",
            Self::Browser => "browser",
        }
    }

    pub fn of(raw: &str) -> Option<Self> {
        let raw = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|d| d.value() == raw)
    }

    /// Whether this mode gets a navigation bar (without the user's
    /// override).
    pub fn has_bar(self) -> bool {
        matches!(self, Self::MinimalUi | Self::Browser)
    }
}

/// An icon the manifest offers, as [`choose_icon`] picked it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ManifestIcon {
    /// Absolute, on the app's origin.
    pub src: String,
    /// The largest size the manifest declares for it, if any.
    #[uniffi(default)]
    pub size: Option<u32>,
    /// Its PNG in the app's icon directory, once downloaded.
    #[uniffi(default)]
    pub file: Option<String>,
}

/// Which icon: the plain one (purpose "any") or the maskable one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Any,
    Maskable,
}

impl IconKind {
    pub const ALL: [Self; 2] = [Self::Any, Self::Maskable];

    pub fn purpose(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Maskable => "maskable",
        }
    }
}

/// An app's manifest, validated.
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct AppManifest {
    #[uniffi(default)]
    pub name: Option<String>,
    #[uniffi(default)]
    pub short_name: Option<String>,
    /// On the app's origin.
    #[uniffi(default)]
    pub start_url: Option<String>,
    /// Kept, not enforced: an app's window never leaves its origin anyway.
    #[uniffi(default)]
    pub scope: Option<String>,
    /// `None`: not given (the spec's default is browser).
    #[uniffi(default)]
    pub display: Option<Display>,
    /// Only the modes we support, in order.
    #[uniffi(default)]
    pub display_override: Vec<Display>,
    /// One of the spec's orientation values, lowercase.
    #[uniffi(default)]
    pub orientation: Option<String>,
    /// Opaque ARGB (`0xffrrggbb`).
    #[uniffi(default)]
    pub theme_color: Option<u32>,
    /// Opaque ARGB (`0xffrrggbb`).
    #[uniffi(default)]
    pub background_color: Option<u32>,
    #[uniffi(default)]
    pub icon: Option<ManifestIcon>,
    #[uniffi(default)]
    pub maskable: Option<ManifestIcon>,
}

impl AppManifest {
    /// The first supported mode of display_override, else display, else
    /// browser.
    pub fn effective_display(&self) -> Display {
        self.display_override
            .first()
            .copied()
            .or(self.display)
            .unwrap_or(Display::Browser)
    }

    pub fn icon(&self, kind: IconKind) -> Option<&ManifestIcon> {
        match kind {
            IconKind::Any => self.icon.as_ref(),
            IconKind::Maskable => self.maskable.as_ref(),
        }
    }

    pub fn icon_mut(&mut self, kind: IconKind) -> Option<&mut ManifestIcon> {
        match kind {
            IconKind::Any => self.icon.as_mut(),
            IconKind::Maskable => self.maskable.as_mut(),
        }
    }

    /// Keeps `cached`'s downloaded icon files where the chosen src is the
    /// same.
    pub fn keeping_files_of(mut self, cached: Option<&AppManifest>) -> Self {
        for kind in IconKind::ALL {
            let old = cached.and_then(|c| c.icon(kind));
            if let (Some(icon), Some(old)) = (self.icon_mut(kind), old)
                && icon.file.is_none()
                && icon.src == old.src
            {
                icon.file.clone_from(&old.file);
            }
        }
        self
    }

    /// A manifest as served: relative URLs resolve against `manifest_url`,
    /// sizes and purpose are space-separated strings (arrays are taken
    /// too). Everything that isn't valid is left out.
    pub fn from_raw(json: &Value, manifest_url: &Url, host: &str) -> Self {
        Self::parse(json, Some(manifest_url), host, parse_color)
    }

    /// Gecko's processed manifest (GeckoView's `onWebAppManifest`):
    /// absolute URLs, sizes and purpose as arrays, colours as `#aarrggbb`
    /// (GeckoView reorders Gecko's `#rrggbbaa` for Android). `None` if its
    /// start_url isn't on `host`'s origin (not this app's manifest).
    pub fn from_gecko(json: &Value, host: &str) -> Option<Self> {
        if let Some(start) = str_of(json, "start_url") {
            app_url(start, None, host)?;
        }
        let color = |raw: &str| {
            let hex = raw.trim().strip_prefix('#')?;
            match hex.len() {
                6 => parse_color(raw),
                8 => parse_color(&format!("#{}{}", hex.get(2..)?, hex.get(..2)?)),
                _ => None,
            }
        };
        Some(Self::parse(json, None, host, color))
    }

    fn parse(
        json: &Value,
        base: Option<&Url>,
        host: &str,
        color: impl Fn(&str) -> Option<u32>,
    ) -> Self {
        let icons = icon_candidates(json.get("icons"), base, host);
        Self {
            name: clean_name(str_of(json, "name"), MAX_NAME),
            short_name: clean_name(str_of(json, "short_name"), MAX_SHORT_NAME),
            start_url: str_of(json, "start_url").and_then(|u| app_url(u, base, host)),
            scope: str_of(json, "scope").and_then(|u| app_url(u, base, host)),
            display: str_of(json, "display").and_then(Display::of),
            display_override: display_list(json.get("display_override")),
            orientation: str_of(json, "orientation").and_then(orientation),
            theme_color: str_of(json, "theme_color").and_then(&color),
            background_color: str_of(json, "background_color").and_then(&color),
            icon: choose_icon(&icons, IconKind::Any),
            maskable: choose_icon(&icons, IconKind::Maskable),
        }
    }

    /// Our own cache entry, validated again (it's only a file). Reads what
    /// the Android app's list kept too (it had a `source`, now ignored).
    pub fn from_cache(json: &Value, host: &str) -> Self {
        let icon = |key| {
            let json = json.get(key)?;
            Some(ManifestIcon {
                src: str_of(json, "src").and_then(|u| app_url(u, None, host))?,
                size: json
                    .get("size")
                    .and_then(Value::as_u64)
                    .and_then(|s| u32::try_from(s).ok())
                    .filter(|&s| s > 0),
                file: str_of(json, "file")
                    .filter(|f| crate::icons::is_file_name(f))
                    .map(str::to_owned),
            })
        };
        Self {
            name: clean_name(str_of(json, "name"), MAX_NAME),
            short_name: clean_name(str_of(json, "shortName"), MAX_SHORT_NAME),
            start_url: str_of(json, "startUrl").and_then(|u| app_url(u, None, host)),
            scope: str_of(json, "scope").and_then(|u| app_url(u, None, host)),
            display: str_of(json, "display").and_then(Display::of),
            display_override: display_list(json.get("displayOverride")),
            orientation: str_of(json, "orientation").and_then(orientation),
            theme_color: str_of(json, "themeColor").and_then(parse_color),
            background_color: str_of(json, "backgroundColor").and_then(parse_color),
            icon: icon("icon"),
            maskable: icon("maskable"),
        }
    }

    /// The cache format; [`from_cache`](Self::from_cache) reads it back.
    pub fn to_cache(&self) -> Value {
        let mut out = Map::new();
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                out.insert(key.to_owned(), value);
            }
        };
        put("name", self.name.clone().map(Value::from));
        put("shortName", self.short_name.clone().map(Value::from));
        put("startUrl", self.start_url.clone().map(Value::from));
        put("scope", self.scope.clone().map(Value::from));
        put("display", self.display.map(|d| d.value().into()));
        put(
            "displayOverride",
            (!self.display_override.is_empty()).then(|| {
                self.display_override
                    .iter()
                    .map(|d| d.value())
                    .collect::<Vec<_>>()
                    .into()
            }),
        );
        put("orientation", self.orientation.clone().map(Value::from));
        put(
            "themeColor",
            self.theme_color.map(|c| color_string(c).into()),
        );
        put(
            "backgroundColor",
            self.background_color.map(|c| color_string(c).into()),
        );
        let icon = |icon: &ManifestIcon| {
            let mut out = json!({ "src": icon.src });
            if let Some(size) = icon.size {
                out["size"] = size.into();
            }
            if let Some(file) = &icon.file {
                out["file"] = file.as_str().into();
            }
            out
        };
        put("icon", self.icon.as_ref().map(icon));
        put("maskable", self.maskable.as_ref().map(icon));
        Value::Object(out)
    }
}

fn str_of<'a>(json: &'a Value, key: &str) -> Option<&'a str> {
    json.get(key)?.as_str()
}

/// Bidi controls and overrides a name could use to disguise itself.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A name from the server, safe to show: no C0/C1 controls or bidi
/// controls, whitespace collapsed and trimmed, at most `max` code points.
/// `None` if nothing is left.
pub fn clean_name(raw: Option<&str>, max: usize) -> Option<String> {
    let mut out = String::new();
    let mut space = false;
    for c in raw?.chars() {
        if c.is_whitespace() {
            space = !out.is_empty();
        } else if c.is_control() || is_bidi_control(c) {
            // Dropped.
        } else {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    if out.is_empty() {
        return None;
    }
    match out.char_indices().nth(max) {
        None => Some(out),
        Some((cut, _)) => Some(out[..cut].trim_end().to_owned()),
    }
}

/// `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`, as opaque ARGB. `None` for
/// anything else, and for alpha 0 (transparent: as good as absent).
pub fn parse_color(raw: &str) -> Option<u32> {
    let hex = raw.trim().strip_prefix('#')?;
    if !matches!(hex.len(), 3 | 4 | 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let full: String = if hex.len() <= 4 {
        hex.chars().flat_map(|c| [c, c]).collect()
    } else {
        hex.to_owned()
    };
    let rgb = u32::from_str_radix(&full[..6], 16).ok()?;
    let alpha = if full.len() == 8 {
        u32::from_str_radix(&full[6..], 16).ok()?
    } else {
        0xff
    };
    (alpha != 0).then_some(0xff00_0000 | rgb)
}

/// `#rrggbb`.
pub fn color_string(color: u32) -> String {
    format!("#{:06x}", color & 0x00ff_ffff)
}

/// The origin of an app or backend at `host`: the tunnel serves `.alt`
/// hosts over https only, so this is the one origin each has.
pub fn origin_of(host: &str) -> String {
    format!("https://{}", host.to_ascii_lowercase())
}

/// `raw` resolved against `base` (or absolute without one), if it is a URL
/// on `host`'s origin ([`origin_of`]: https, port 443, no user info).
/// Normalised: lowercase scheme and host, no default port, no fragment.
pub fn app_url(raw: &str, base: Option<&Url>, host: &str) -> Option<String> {
    let raw = raw.trim();
    let url = match base {
        Some(base) => base.join(raw),
        None => Url::parse(raw),
    }
    .ok()?;
    let host = host.to_ascii_lowercase();
    let ok = url.scheme() == "https"
        && url.host_str() == Some(host.as_str())
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    ok.then(|| {
        let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
        format!("{}{}{query}", origin_of(&host), url.path())
    })
}

const ORIENTATIONS: [&str; 8] = [
    "any",
    "natural",
    "landscape",
    "portrait",
    "portrait-primary",
    "portrait-secondary",
    "landscape-primary",
    "landscape-secondary",
];

fn orientation(raw: &str) -> Option<String> {
    let raw = raw.trim().to_ascii_lowercase();
    ORIENTATIONS.contains(&raw.as_str()).then_some(raw)
}

fn display_list(raw: Option<&Value>) -> Vec<Display> {
    let mut out = Vec::new();
    for d in raw
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_DISPLAY_OVERRIDE)
        .filter_map(|v| Display::of(v.as_str()?))
    {
        if !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

/// An icon entry that passed validation.
struct IconCandidate {
    src: String,
    size: Option<u32>,
    /// SVG: as good at any size.
    scalable: bool,
    purposes: Vec<String>,
}

/// Tokens from a space-separated string, or an array of strings.
fn tokens(raw: Option<&Value>) -> Vec<String> {
    let words: Vec<&str> = match raw {
        Some(Value::String(s)) => s.split_ascii_whitespace().take(MAX_TOKENS).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .take(MAX_TOKENS)
            .filter_map(Value::as_str)
            .collect(),
        _ => Vec::new(),
    };
    words
        .into_iter()
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// `48x48` → 48; `512x256` → 512.
fn icon_size(token: &str) -> Option<u32> {
    let (w, h) = token.split_once('x')?;
    let dim = |s: &str| {
        (!s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    Some(dim(w)?.max(dim(h)?))
}

fn icon_candidates(raw: Option<&Value>, base: Option<&Url>, host: &str) -> Vec<IconCandidate> {
    let Some(icons) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    icons
        .iter()
        .take(MAX_ICONS)
        .filter_map(|entry| {
            let src = app_url(str_of(entry, "src")?, base, host)?;
            let svg_type = str_of(entry, "type")
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("image/svg+xml"));
            let path = src.split('?').next().unwrap_or_default();
            let sizes = tokens(entry.get("sizes"));
            let scalable = svg_type
                || path.to_ascii_lowercase().ends_with(".svg")
                || sizes.iter().any(|t| t == "any");
            let size = sizes
                .iter()
                .filter_map(|t| icon_size(t))
                .max()
                .filter(|&s| s > 0);
            let mut purposes = tokens(entry.get("purpose"));
            if purposes.is_empty() {
                purposes.push("any".into());
            }
            Some(IconCandidate {
                src,
                size,
                scalable,
                purposes,
            })
        })
        .collect()
}

/// Among icons with `kind`'s purpose: the smallest declared size of at
/// least [`PREFERRED_ICON_SIZE`], else the largest; a scalable icon (SVG)
/// counts as larger than any, and icons without a declared size come last.
fn choose_icon(icons: &[IconCandidate], kind: IconKind) -> Option<ManifestIcon> {
    let matching: Vec<_> = icons
        .iter()
        .filter(|i| i.purposes.iter().any(|p| p == kind.purpose()))
        .collect();
    let rank = |i: &IconCandidate| if i.scalable { Some(u32::MAX) } else { i.size };
    let sized = || matching.iter().filter_map(|i| Some((rank(i)?, *i)));
    let pick = sized()
        .filter(|(s, _)| *s >= PREFERRED_ICON_SIZE)
        .min_by_key(|(s, _)| *s)
        .or_else(|| sized().max_by_key(|(s, _)| *s))
        .map(|(_, i)| i)
        .or_else(|| matching.first().copied())?;
    Some(ManifestIcon {
        src: pick.src.clone(),
        size: pick.size,
        file: None,
    })
}

/// The href of the first `<link rel="manifest">` in `html` (rel is a token
/// list; the href is entity-decoded), or `None`. A plain scan rather than
/// an HTML parser: no `>` inside attribute values, as in practice.
pub fn find_manifest_link(html: &str) -> Option<String> {
    // ASCII lowercasing keeps every byte offset.
    let lower = html.to_ascii_lowercase();
    let mut at = 0;
    while let Some(found) = lower[at..].find("<link") {
        let start = at + found + "<link".len();
        at = start;
        if lower[start..]
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        let end = start + lower[start..].find('>')?;
        at = end + 1;
        let attributes = attributes(&html[start..end]);
        let get = |name: &str| attributes.iter().find(|(n, _)| n == name).map(|(_, v)| v);
        let Some(rel) = get("rel") else { continue };
        if !rel
            .split_ascii_whitespace()
            .any(|t| t.eq_ignore_ascii_case("manifest"))
        {
            continue;
        }
        return get("href")
            .map(|h| h.trim())
            .filter(|h| !h.is_empty())
            .map(str::to_owned);
    }
    None
}

/// A tag's attributes, names lowercased, values entity-decoded and
/// without their quotes.
fn attributes(tag: &str) -> Vec<(String, String)> {
    let b = tag.as_bytes();
    let separator =
        |c: u8| c.is_ascii_whitespace() || matches!(c, b'=' | b'/' | b'>' | b'"' | b'\'');
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while i < b.len() && separator(b[i]) {
            i += 1;
        }
        if i >= b.len() {
            return out;
        }
        let name_start = i;
        while i < b.len() && !separator(b[i]) {
            i += 1;
        }
        let name = tag[name_start..i].to_ascii_lowercase();
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut value = "";
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let quoted = (j < b.len() && matches!(b[j], b'"' | b'\''))
                .then(|| tag[j + 1..].find(b[j] as char).map(|k| j + 1 + k))
                .flatten();
            if let Some(close) = quoted {
                value = &tag[j + 1..close];
                i = close + 1;
            } else if j < b.len() {
                let start = j;
                while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' {
                    j += 1;
                }
                value = tag[start..j].trim_matches(['"', '\'']);
                i = j;
            }
        }
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, decode_entities(value)));
        }
    }
}

/// The entities an href plausibly has: `&amp; &lt; &gt; &quot; &apos;` and
/// numeric ones.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').filter(|&semi| semi <= 10).and_then(|semi| {
            let entity = &rest[1..semi];
            let c = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let digits = entity.strip_prefix('#')?;
                    let (digits, radix, max) = match digits.strip_prefix(['x', 'X']) {
                        Some(hex) => (hex, 16, 6),
                        None => (digits, 10, 7),
                    };
                    let ok = !digits.is_empty()
                        && digits.len() <= max
                        && digits.chars().all(|c| c.is_digit(radix));
                    ok.then(|| u32::from_str_radix(digits, radix).ok())
                        .flatten()
                        .and_then(char::from_u32)
                }
            }?;
            Some((c, semi))
        });
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt";

    fn base() -> Url {
        format!("https://{HOST}/app/manifest.json").parse().unwrap()
    }

    #[test]
    fn urls_must_be_on_the_apps_origin() {
        let base = base();
        let url = |raw: &str, base| app_url(raw, base, HOST);
        assert_eq!(
            url("start", Some(&base)).unwrap(),
            format!("https://{HOST}/app/start")
        );
        assert_eq!(
            url(&format!("HTTPS://{}:443", HOST.to_uppercase()), None).unwrap(),
            format!("https://{HOST}/")
        );
        assert_eq!(
            url("/a?b=1#frag", Some(&base)).unwrap(),
            format!("https://{HOST}/a?b=1")
        );
        for other in [
            // The tunnel serves .alt hosts over https only.
            format!("http://{HOST}/"),
            format!("https://{HOST}:8443/"),
            format!("https://user@{HOST}/"),
            "https://evil.example/".into(),
            format!("https://x.{HOST}/"),
            "javascript:alert(1)".into(),
            "//evil.example/".into(),
        ] {
            assert_eq!(url(&other, Some(&base)), None, "{other}");
        }
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(
            clean_name(Some("  Notes\n\t app  "), MAX_NAME).unwrap(),
            "Notes app"
        );
        // Bidi overrides and controls could disguise a name.
        assert_eq!(
            clean_name(Some("Notes\u{202E}ppa.exe\u{7}"), MAX_NAME).unwrap(),
            "Notesppa.exe"
        );
        assert_eq!(clean_name(Some(" \u{200F} "), MAX_NAME), None);
        assert_eq!(clean_name(None, MAX_NAME), None);
        assert_eq!(
            clean_name(Some(&"a".repeat(100)), MAX_SHORT_NAME).unwrap(),
            "a".repeat(MAX_SHORT_NAME)
        );
        // Code points: an emoji isn't cut in half; no trailing space.
        assert_eq!(clean_name(Some("😀😀😀"), 2).unwrap(), "😀😀");
        assert_eq!(clean_name(Some("ab cd"), 3).unwrap(), "ab");
    }

    #[test]
    fn colours() {
        assert_eq!(parse_color("#1b5e20"), Some(0xff1b5e20));
        assert_eq!(parse_color(" #abc "), Some(0xffaabbcc));
        assert_eq!(parse_color("#1b5e2080"), Some(0xff1b5e20));
        assert_eq!(parse_color("#1b5e2000"), None);
        for bad in ["1b5e20", "#12345", "#gggggg", "red", "", "#+1b5e2"] {
            assert_eq!(parse_color(bad), None, "{bad}");
        }
        assert_eq!(color_string(0xff1b5e20), "#1b5e20");
    }

    #[test]
    fn icons_prefer_the_smallest_from_which_to_scale_down() {
        let json = json!({"icons": [
            {"src": "i48.png", "sizes": "48x48"},
            {"src": "i512.png", "sizes": "512x512"},
            {"src": "i256.png", "sizes": "256x256 64x64"},
            {"src": "logo.svg", "sizes": "any"},
            {"src": "pic", "type": "image/svg+xml", "sizes": "192x192"},
            {"src": "https://evil.example/i.png", "sizes": "192x192"},
            {"src": "m.png", "sizes": "512x512", "purpose": "maskable"},
        ]});
        let manifest = AppManifest::from_raw(&json, &base(), HOST);
        let icon = manifest.icon.unwrap();
        assert_eq!(icon.src, format!("https://{HOST}/app/i256.png"));
        assert_eq!(icon.size, Some(256));
        assert_eq!(
            manifest.maskable.unwrap().src,
            format!("https://{HOST}/app/m.png")
        );

        // Without a size big enough, the largest; without sizes, the first.
        let small = json!({"icons": [{"src": "a.png", "sizes": "48x48"}, {"src": "b.png", "sizes": "96x96"}]});
        let icon = AppManifest::from_raw(&small, &base(), HOST).icon.unwrap();
        assert_eq!(icon.src, format!("https://{HOST}/app/b.png"));

        // An SVG beats rasters too small, whatever size it declares.
        for svg in [
            json!({"src": "logo.svg"}),
            json!({"src": "logo", "type": "image/svg+xml", "sizes": "48x48"}),
            json!({"src": "logo", "sizes": "any"}),
        ] {
            let json = json!({"icons": [{"src": "a.png", "sizes": "96x96"}, svg]});
            let icon = AppManifest::from_raw(&json, &base(), HOST).icon.unwrap();
            assert!(
                icon.src.starts_with(&format!("https://{HOST}/app/logo")),
                "{}",
                icon.src
            );
        }
        let unsized_ = json!({"icons": [{"src": "a.png"}, {"src": "b.png"}]});
        let icon = AppManifest::from_raw(&unsized_, &base(), HOST)
            .icon
            .unwrap();
        assert_eq!(
            (icon.src, icon.size),
            (format!("https://{HOST}/app/a.png"), None)
        );
    }

    #[test]
    fn geckos_manifests() {
        let json = json!({
            "name": "Notes", "start_url": format!("https://{HOST}/app/"),
            "theme_color": "#801b5e20", "background_color": "#abc",
            "icons": [{"src": format!("https://{HOST}/i.png"), "sizes": ["192x192"], "purpose": ["any"]}],
        });
        let manifest = AppManifest::from_gecko(&json, HOST).unwrap();
        assert_eq!(manifest.start_url.unwrap(), format!("https://{HOST}/app/"));
        assert_eq!(
            (manifest.theme_color, manifest.background_color),
            (Some(0xff1b5e20), None)
        );
        assert_eq!(manifest.icon.unwrap().size, Some(192));
        // Another origin's manifest isn't this app's.
        let other = json!({"name": "Evil", "start_url": "https://other.alt/"});
        assert_eq!(AppManifest::from_gecko(&other, HOST), None);
    }

    #[test]
    fn display_override_wins() {
        let json = json!({
            "display": "browser",
            "display_override": ["window-controls-overlay", "standalone", "standalone"],
        });
        let manifest = AppManifest::from_raw(&json, &base(), HOST);
        assert_eq!(manifest.display_override, vec![Display::Standalone]);
        assert_eq!(manifest.effective_display(), Display::Standalone);
        assert_eq!(AppManifest::default().effective_display(), Display::Browser);
        assert!(Display::MinimalUi.has_bar() && !Display::Standalone.has_bar());
    }

    #[test]
    fn bad_members_are_left_out() {
        let json = json!({
            "name": 7, "short_name": ["x"], "start_url": "https://evil.example/",
            "display": "kiosk", "orientation": "sideways", "theme_color": "red",
            "icons": "nope",
        });
        assert_eq!(
            AppManifest::from_raw(&json, &base(), HOST),
            AppManifest::default()
        );
    }

    #[test]
    fn the_cache_round_trips_and_is_checked_again() {
        let json = json!({
            "name": "Notes", "start_url": "/app/", "theme_color": "#1b5e20",
            "display": "standalone", "display_override": ["fullscreen"],
            "orientation": "Portrait", "icons": [{"src": "i.png", "sizes": "192x192"}],
        });
        let mut manifest = AppManifest::from_raw(&json, &base(), HOST);
        manifest.icon.as_mut().unwrap().file = Some("any-1a2b3c4d.png".into());
        assert_eq!(manifest.orientation.as_deref(), Some("portrait"));
        assert_eq!(
            AppManifest::from_cache(&manifest.to_cache(), HOST),
            manifest
        );

        // The Android app's cache, and what a tampered file could have.
        let cached = json!({
            "source": "gecko", "startUrl": "https://evil.example/",
            "icon": {"src": format!("https://{HOST}/i.png"), "file": "../../x"},
        });
        let manifest = AppManifest::from_cache(&cached, HOST);
        assert_eq!(manifest.start_url, None);
        assert_eq!(manifest.icon.unwrap().file, None);
    }

    #[test]
    fn icon_files_are_kept_for_the_same_src() {
        let icon = |src: &str, file: Option<&str>| ManifestIcon {
            src: src.into(),
            size: None,
            file: file.map(Into::into),
        };
        let cached = AppManifest {
            icon: Some(icon("a", Some("any-1.png"))),
            maskable: Some(icon("m", Some("maskable-2.png"))),
            ..Default::default()
        };
        let fresh = AppManifest {
            icon: Some(icon("a", None)),
            maskable: Some(icon("m2", None)),
            ..Default::default()
        }
        .keeping_files_of(Some(&cached));
        assert_eq!(fresh.icon.unwrap().file.as_deref(), Some("any-1.png"));
        assert_eq!(fresh.maskable.unwrap().file, None);
    }

    #[test]
    fn finds_the_manifest_link() {
        for (html, want) in [
            (r#"<link rel="manifest" href="/m.json">"#, Some("/m.json")),
            (
                r#"<LINK REL='icon manifest' HREF='m.json?a=1&amp;b=2'>"#,
                Some("m.json?a=1&b=2"),
            ),
            (r#"<link href=/m.json rel=manifest />"#, Some("/m.json")),
            (r#"<link rel=manifest/ href=m>"#, None),
            (
                r#"<link rel="stylesheet" href="s.css"><link rel="manifest" href="x&#47;y">"#,
                Some("x/y"),
            ),
            (
                r#"<linker rel="manifest" href="no"><link rel="manifest" href="yes">"#,
                Some("yes"),
            ),
            (
                r#"<link rel="manifest" href="first"><link rel="manifest" href="second">"#,
                Some("first"),
            ),
            (r#"<link rel="manifest" href="  ">"#, None),
            (r#"<link rel="manifesto" href="m">"#, None),
            ("<link rel=\"manifest\" href=\"m\"", None),
            ("<p>no links</p>", None),
        ] {
            assert_eq!(find_manifest_link(html).as_deref(), want, "{html}");
        }
        assert_eq!(
            decode_entities("a&b&#x41;&#9999999;&bogus;"),
            "a&bA&#9999999;&bogus;"
        );
    }
}
