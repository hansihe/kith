//! Terminal QR codes for add links.

use std::fmt;

use anyhow::Context;
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

/// The terminal a QR code is printed on, so its modules come out the right
/// way round: a scanner wants dark modules on a light background, and
/// [`render_qr`] can only draw blocks in the text colour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QrStyle {
    /// Light text on a dark background (the common case): dark modules are
    /// drawn as spaces and light ones as blocks.
    #[default]
    Dark,
    /// Dark text on a light background: dark modules are drawn as blocks.
    Light,
}

/// Renders `link` as a QR code of Unicode half blocks (two modules per
/// character cell), with a quiet zone, for printing to a terminal of the
/// given style. Fails for a link too long for a QR code (a full link with
/// very many addresses).
pub fn render_qr(link: &impl fmt::Display, style: QrStyle) -> anyhow::Result<String> {
    let code = QrCode::new(link.to_string()).context("the link doesn't fit in a QR code")?;
    let (dark, light) = match style {
        QrStyle::Dark => (Dense1x2::Light, Dense1x2::Dark),
        QrStyle::Light => (Dense1x2::Dark, Dense1x2::Light),
    };
    Ok(code
        .render::<Dense1x2>()
        .dark_color(dark)
        .light_color(light)
        .quiet_zone(true)
        .build())
}

#[cfg(test)]
mod tests {
    use iroh::{EndpointAddr, SecretKey};
    use kith_proto::{AddLink, InviteToken};

    use super::*;

    #[test]
    fn renders_both_styles() {
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr("192.0.2.1:4433".parse().unwrap());
        let link = AddLink::new(addr, Some(InviteToken::generate()));
        let dark = render_qr(&link, QrStyle::Dark).unwrap();
        let lines: Vec<_> = dark.lines().collect();
        assert!(lines.len() > 10);
        assert!(
            lines
                .iter()
                .all(|l| l.chars().count() == lines[0].chars().count())
        );
        // The quiet zone is light: blocks on a dark terminal, spaces on a
        // light one.
        assert!(lines[0].chars().all(|c| c == '█'), "{:?}", lines[0]);
        let light = render_qr(&link, QrStyle::Light).unwrap();
        assert!(light.lines().next().unwrap().chars().all(|c| c == ' '));
        assert_eq!(light.lines().count(), lines.len());
    }
}
