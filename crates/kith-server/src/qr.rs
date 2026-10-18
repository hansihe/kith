//! Terminal QR codes for add links.

use kith_proto::AddLink;
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

/// Renders `link` as a QR code of Unicode half blocks (two modules per
/// character cell), with a quiet zone, for printing to a terminal.
///
/// Dark modules are drawn as spaces and light ones as blocks in the text
/// colour, so the code comes out right on a terminal with light text on a
/// dark background (the common case).
pub fn render_qr(link: &AddLink) -> String {
    let code = QrCode::new(link.to_string()).expect("an add link fits in a QR code");
    code.render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build()
}

#[cfg(test)]
mod tests {
    use iroh::{EndpointAddr, SecretKey};
    use kith_proto::InviteToken;

    use super::*;

    #[test]
    fn renders() {
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr("192.0.2.1:4433".parse().unwrap());
        let qr = render_qr(&AddLink::new(addr, Some(InviteToken::generate())));
        let lines: Vec<_> = qr.lines().collect();
        assert!(lines.len() > 10);
        assert!(
            lines
                .iter()
                .all(|l| l.chars().count() == lines[0].chars().count())
        );
    }
}
