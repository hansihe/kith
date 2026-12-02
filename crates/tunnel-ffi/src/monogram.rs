//! The icon an app gets when it has none of its own: the first letter of
//! its label (or its leading emoji) on a colour. Decided here, so every
//! shell shows the same; each shell draws it in its own shape and font.
//!
//! The colour is the manifest's theme colour when it has one that isn't
//! almost white or black (which would vanish against a list), else one of
//! [`PALETTE`], picked by the app's endpoint id: stable across renames.

use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

/// Material 700–800 shades, each with at least 4.5:1 contrast for white.
const PALETTE: [u32; 13] = [
    0xffd32f2f, // red
    0xffc2185b, // pink
    0xff8e24aa, // purple
    0xff673ab7, // deep purple
    0xff3f51b5, // indigo
    0xff1976d2, // blue
    0xff0277bd, // light blue
    0xff00838f, // cyan
    0xff00796b, // teal
    0xff2e7d32, // green
    0xffbf360c, // deep orange
    0xff6d4c41, // brown
    0xff546e7a, // blue grey
];

const WHITE: u32 = 0xffffffff;
/// The text colour on light backgrounds.
const DARK: u32 = 0xff202124;
/// Theme colours lighter or darker than these (relative luminance) are
/// passed over: a white or black disc doesn't stand out.
const MAX_LUMINANCE: f64 = 0.8;
const MIN_LUMINANCE: f64 = 0.01;

/// An app's generated icon.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct GeneratedIcon {
    /// What to draw: one grapheme, an uppercased letter or an emoji.
    pub text: String,
    /// Opaque ARGB (`0xffrrggbb`).
    pub background: u32,
    /// Opaque ARGB: white or near-black, whichever reads better.
    pub foreground: u32,
}

/// The generated icon for an app labelled `label`, with endpoint id
/// `endpoint_id` and the manifest's `theme_color`.
pub fn generated_icon(label: &str, endpoint_id: &str, theme_color: Option<u32>) -> GeneratedIcon {
    let background = theme_color
        .filter(|&c| (MIN_LUMINANCE..=MAX_LUMINANCE).contains(&luminance(c)))
        .unwrap_or_else(|| palette_color(endpoint_id));
    let foreground = if contrast(WHITE, background) >= contrast(DARK, background) {
        WHITE
    } else {
        DARK
    };
    GeneratedIcon {
        text: initial(label),
        background,
        foreground,
    }
}

fn palette_color(endpoint_id: &str) -> u32 {
    let hash = Sha256::digest(endpoint_id.as_bytes());
    let n = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]);
    PALETTE[n as usize % PALETTE.len()]
}

/// The first grapheme of `label` after any leading ASCII punctuation,
/// uppercased; `?` if there is none.
fn initial(label: &str) -> String {
    let rest = label.trim_start_matches(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric());
    let Some(first) = rest.graphemes(true).next() else {
        return "?".into();
    };
    let upper = first.to_uppercase();
    // Uppercase only when it stays one letter ("ß" would become "SS").
    if upper.graphemes(true).count() == 1 {
        upper
    } else {
        first.to_owned()
    }
}

/// WCAG relative luminance of an ARGB colour.
fn luminance(argb: u32) -> f64 {
    let channel = |shift: u32| {
        let c = f64::from((argb >> shift) & 0xff) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

/// WCAG contrast ratio between two colours.
fn contrast(a: u32, b: u32) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio";

    #[test]
    fn palette_reads_in_white() {
        for c in PALETTE {
            assert!(contrast(WHITE, c) >= 4.5, "{c:08x}");
            let icon = generated_icon("Notes", ID, Some(c));
            assert_eq!((icon.background, icon.foreground), (c, WHITE));
        }
    }

    #[test]
    fn colours() {
        // Without a theme colour: the palette's, by endpoint id, whatever
        // the label.
        let plain = generated_icon("Notes", ID, None);
        assert!(PALETTE.contains(&plain.background));
        assert_eq!(
            generated_icon("Other", ID, None).background,
            plain.background
        );
        let others: std::collections::HashSet<_> = (0..100)
            .map(|i| generated_icon("Notes", &format!("{ID}{i}"), None).background)
            .collect();
        assert!(others.len() > PALETTE.len() / 2, "{others:?}");

        // A light theme colour gets dark text.
        let yellow = generated_icon("Notes", ID, Some(0xfffbc02d));
        assert_eq!((yellow.background, yellow.foreground), (0xfffbc02d, DARK));

        // White and black themes are passed over.
        for c in [0xffffffff, 0xfff5f5f5, 0xff000000, 0xff121212] {
            assert_eq!(
                generated_icon("Notes", ID, Some(c)).background,
                plain.background,
                "{c:08x}"
            );
        }
    }

    #[test]
    fn initials() {
        for (label, text) in [
            ("notes", "N"),
            ("Grocery list", "G"),
            ("émile", "É"),
            ("ßtraße", "ß"),
            ("記事帳", "記"),
            ("🛒 Groceries", "🛒"),
            ("👩‍👩‍👧 Family", "👩‍👩‍👧"),
            ("🇳🇴 Norway", "🇳🇴"),
            ("(beta) Notes", "B"),
            ("#general", "G"),
            ("3D viewer", "3"),
            ("", "?"),
            ("--", "?"),
        ] {
            assert_eq!(generated_icon(label, ID, None).text, text, "{label}");
        }
    }
}
