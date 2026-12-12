//! Ticket sous forme de données, envoyé à une instance jumelée (docs/design/pairing.md).
//!
//! L'expéditeur met le ticket en page pour l'imprimante d'en face (largeur, page de code, langue) et
//! en envoie les opérations ; le destinataire les vérifie (`Doc::from_wire`) puis les imprime comme un
//! ticket local. Rien n'y est exécuté : pas de bloc, pas d'URL.

use anyhow::Result;
use image::GrayImage;
use serde::{Deserialize, Serialize};

use crate::doc::{Align, Doc, Op, Style, is_black};
use crate::{cp858, raster};

/// Limites d'un ticket reçu : au-delà, il est refusé (`invalid`).
pub mod limits {
    /// Opérations par ticket.
    pub const OPS: usize = 4000;
    /// Caractères d'une ligne reçue, avant toute mise en page.
    pub const LINE_CHARS: usize = 256;
    /// Hauteur d'une image, en points.
    pub const IMAGE_HEIGHT: u32 = 4000;
    /// Hauteur cumulée des images, en points.
    pub const IMAGES_HEIGHT: u32 = 12_000;
    /// Longueur estimée du ticket (`height_dots`), environ deux mètres.
    pub const TICKET_DOTS: u32 = 15_000;
    /// Données d'un QR code, en octets.
    pub const QR_BYTES: usize = 1024;
    /// PNG d'une image, en octets (avant base64).
    pub const PNG_BYTES: usize = 512 * 1024;
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum WireOp {
    Line(WireLine),
    Image(WireImage),
    Qr { data: String, size: u8 },
    Feed(u8),
    Cut(bool),
}

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_one(n: &u8) -> bool {
    *n == 1
}
fn one() -> u8 {
    1
}
fn is_left(a: &Align) -> bool {
    *a == Align::Left
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct WireLine {
    text: String,
    #[serde(default, skip_serializing_if = "is_false")]
    bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    underline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    reverse: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    small: bool,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    size: u8,
    #[serde(default, skip_serializing_if = "is_left")]
    align: Align,
    #[serde(default, skip_serializing_if = "is_false")]
    flip: bool,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct WireImage {
    width: u32,
    height: u32,
    /// PNG noir et blanc (1 bit par point), en base64.
    png: String,
}

fn png_1bit(img: &GrayImage) -> Result<Vec<u8>> {
    let (w, h) = img.dimensions();
    let stride = w.div_ceil(8) as usize;
    let mut bits = vec![0u8; stride * h as usize];
    for (x, y, p) in img.enumerate_pixels() {
        // En niveaux de gris 1 bit, 1 est le blanc.
        if !is_black(p.0[0]) {
            bits[y as usize * stride + x as usize / 8] |= 0x80 >> (x % 8);
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::One);
    encoder.set_compression(png::Compression::High);
    encoder.write_header()?.write_image_data(&bits)?;
    Ok(out)
}

/// Décode un PNG reçu, en vérifiant ses dimensions annoncées avant d'allouer quoi que ce soit.
fn decode_png(bytes: &[u8], width: u32, height: u32) -> Result<GrayImage> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut lim = image::Limits::default();
    lim.max_image_width = Some(width);
    lim.max_image_height = Some(height);
    lim.max_alloc = Some(u64::from(width) * u64::from(height) * 4 + 1024 * 1024);
    reader.limits(lim);
    let img = reader.decode()?.into_luma8();
    anyhow::ensure!(
        img.dimensions() == (width, height),
        "{}",
        tr!("taille d'image incohérente", "image size does not match")
    );
    // Noir ou blanc seulement, comme à l'impression.
    Ok(GrayImage::from_fn(width, height, |x, y| {
        image::Luma([if is_black(img.get_pixel(x, y).0[0]) { 0 } else { 255 }])
    }))
}

impl Doc {
    /// Opérations du ticket, telles qu'envoyées à une instance jumelée. À appeler dans la mise en page
    /// du destinataire (`raster::with_paper_dots`, `cp858::with_codepage`, `i18n::with_lang`).
    pub fn to_wire(&self) -> Result<serde_json::Value> {
        use base64::Engine;
        let ops = self
            .ops
            .iter()
            .map(|op| {
                Ok(match op {
                    Op::Line { text, style } => WireOp::Line(WireLine {
                        text: text.clone(),
                        bold: style.bold,
                        underline: style.underline,
                        reverse: style.reverse,
                        small: style.small,
                        size: style.size,
                        align: style.align,
                        flip: style.upside_down,
                    }),
                    Op::Image(img) => WireOp::Image(WireImage {
                        width: img.width(),
                        height: img.height(),
                        png: base64::engine::general_purpose::STANDARD.encode(png_1bit(img)?),
                    }),
                    Op::Qr { data, size } => WireOp::Qr { data: data.clone(), size: *size },
                    Op::Feed(n) => WireOp::Feed(*n),
                    Op::Cut => WireOp::Cut(true),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(serde_json::to_value(ops)?)
    }

    /// Ticket reçu d'une instance jumelée, vérifié pour cette imprimante (`paper_dots` points de
    /// large). Toute limite dépassée le fait refuser ; le texte est normalisé pour la page de code
    /// locale (caractères de contrôle retirés) et tronqué à la largeur de sa ligne.
    pub fn from_wire(value: &serde_json::Value, paper_dots: u32) -> Result<Doc> {
        use anyhow::ensure;
        use base64::Engine;
        let ops: Vec<WireOp> = serde_json::from_value(value.clone())?;
        ensure!(
            ops.len() <= limits::OPS,
            "{}",
            tr!("trop d'opérations ({n})", "too many operations ({n})", n = ops.len())
        );
        raster::with_paper_dots(paper_dots, || {
            let mut doc = Doc::new();
            let mut images_height = 0u32;
            for op in ops {
                match op {
                    WireOp::Line(line) => {
                        ensure!(
                            line.text.chars().count() <= limits::LINE_CHARS,
                            "{}",
                            tr!("ligne trop longue", "line too long")
                        );
                        ensure!(
                            (1..=8).contains(&line.size),
                            "{}",
                            tr!("taille de texte hors limites", "text size out of range")
                        );
                        let style = Style {
                            bold: line.bold,
                            underline: line.underline,
                            reverse: line.reverse,
                            small: line.small,
                            size: line.size,
                            align: line.align,
                            upside_down: line.flip,
                        };
                        let text = cp858::normalize(&line.text).replace('\n', " ");
                        doc.ops.push(Op::Line { text: text.chars().take(style.columns()).collect(), style });
                    }
                    WireOp::Image(image) => {
                        ensure!(
                            image.width > 0 && image.width <= raster::paper_dots(),
                            "{}",
                            tr!("image trop large", "image too wide")
                        );
                        ensure!(
                            image.height > 0 && image.height <= limits::IMAGE_HEIGHT,
                            "{}",
                            tr!("image trop haute", "image too tall")
                        );
                        images_height += image.height;
                        ensure!(
                            images_height <= limits::IMAGES_HEIGHT,
                            "{}",
                            tr!("images trop hautes", "images too tall")
                        );
                        ensure!(
                            image.png.len() <= limits::PNG_BYTES * 4 / 3 + 4,
                            "{}",
                            tr!("image trop lourde", "image too large")
                        );
                        let bytes = base64::engine::general_purpose::STANDARD.decode(image.png.as_bytes())?;
                        doc.ops.push(Op::Image(decode_png(&bytes, image.width, image.height)?));
                    }
                    WireOp::Qr { data, size } => {
                        ensure!(
                            !data.is_empty() && data.len() <= limits::QR_BYTES,
                            "{}",
                            tr!("QR code trop long", "QR code data too long")
                        );
                        ensure!(
                            (1..=16).contains(&size),
                            "{}",
                            tr!("taille de QR code hors limites", "QR code size out of range")
                        );
                        doc.ops.push(Op::Qr { data, size });
                    }
                    WireOp::Feed(n) => {
                        doc.feed(n);
                    }
                    WireOp::Cut(_) => {
                        doc.cut();
                    }
                }
            }
            ensure!(doc.height_dots() <= limits::TICKET_DOTS, "{}", tr!("ticket trop long", "ticket too long"));
            Ok(doc)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un ticket qui utilise toutes les opérations, dont une image en niveaux de gris.
    fn sample() -> Doc {
        let mut doc = Doc::new();
        doc.header("Bonjour")
            .text("Un petit mot pour toi, avec des accents : éàç, et 5 €.", Style::default())
            .line("Gras centré", Style::default().bold().center())
            .line("petit", Style::default().small().underline())
            .line("2x", Style::default().size(2).reverse())
            .text("à l'envers", Style::default().upside_down())
            .image(GrayImage::from_fn(300, 40, |x, y| image::Luma([((x * 3 + y * 5) % 256) as u8])))
            .qr("https://xninety9.github.io/Printr/", 6)
            .feed(2)
            .cut()
            .line("après la coupe", Style::default());
        doc
    }

    fn wire_round_trip(doc: &Doc) -> Doc {
        let wire = doc.to_wire().unwrap();
        // Comme à l'envoi : passé en texte, puis relu.
        let text = serde_json::to_string(&wire).unwrap();
        Doc::from_wire(&serde_json::from_str(&text).unwrap(), raster::paper_dots()).unwrap()
    }

    #[test]
    fn wire_round_trip_prints_the_same_bytes() {
        let doc = sample();
        let back = wire_round_trip(&doc);
        assert_eq!(crate::output::render(&doc, true).unwrap(), crate::output::render(&back, true).unwrap());
        assert_eq!(doc.preview(true), back.preview(true));
    }

    #[test]
    fn wire_is_compact() {
        let wire = Doc::new().line("x", Style::default()).feed(1).cut().to_wire().unwrap();
        assert_eq!(wire, serde_json::json!([{ "line": { "text": "x" } }, { "feed": 1 }, { "cut": true }]));
    }

    #[test]
    fn wire_for_a_wider_printer() {
        // Mis en page pour 576 points : 48 colonnes, que l'imprimante de 576 points accepte.
        let wire = raster::with_paper_dots(576, || {
            let mut doc = Doc::new();
            doc.rule('-');
            doc.to_wire().unwrap()
        });
        let wide = Doc::from_wire(&wire, 576).unwrap();
        assert!(matches!(&wide.ops[0], Op::Line { text, .. } if text.len() == 48));
        // Reçu par une imprimante de 512 points : la ligne est ramenée à ses 42 colonnes.
        let narrow = Doc::from_wire(&wire, 512).unwrap();
        assert!(matches!(&narrow.ops[0], Op::Line { text, .. } if text.len() == 42));
        assert_eq!(raster::paper_dots(), 512);
    }

    fn refused(wire: serde_json::Value) -> String {
        Doc::from_wire(&wire, 512).err().map(|e| e.to_string()).unwrap_or_default()
    }

    #[test]
    fn wire_strips_printer_commands() {
        // ESC @ (réinitialisation) et GS V (coupe) glissés dans le texte n'atteignent pas l'imprimante.
        let doc =
            Doc::from_wire(&serde_json::json!([{ "line": { "text": "a\u{1b}@b\u{1d}V\u{0}c\nd" } }]), 512).unwrap();
        assert!(matches!(&doc.ops[0], Op::Line { text, .. } if text == "a@bVc d"));
    }

    #[test]
    fn wire_refuses_what_exceeds_the_limits() {
        assert!(!refused(serde_json::json!([{ "line": { "text": "x".repeat(257) } }])).is_empty());
        assert!(!refused(serde_json::json!([{ "line": { "text": "x", "size": 9 } }])).is_empty());
        assert!(!refused(serde_json::json!([{ "line": { "text": "x", "size": 0 } }])).is_empty());
        assert!(!refused(serde_json::json!([{ "qr": { "data": "x".repeat(1025), "size": 6 } }])).is_empty());
        assert!(!refused(serde_json::json!([{ "qr": { "data": "x", "size": 17 } }])).is_empty());
        assert!(!refused(serde_json::json!(vec![serde_json::json!({ "feed": 1 }); limits::OPS + 1])).is_empty());
        assert!(!refused(serde_json::json!(vec![serde_json::json!({ "feed": 255 }); 10])).is_empty(), "too long");
        // Opération inconnue, champ inconnu : refusés plutôt qu'ignorés.
        assert!(!refused(serde_json::json!([{ "beep": 3 }])).is_empty());
        assert!(!refused(serde_json::json!([{ "line": { "text": "x", "color": "red" } }])).is_empty());
    }

    #[test]
    fn wire_checks_images() {
        let image = |w: u32, h: u32| {
            let png = png_1bit(&GrayImage::from_pixel(w, h, image::Luma([0]))).unwrap();
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(png)
        };
        let ok = serde_json::json!([{ "image": { "width": 512, "height": 10, "png": image(512, 10) } }]);
        assert!(Doc::from_wire(&ok, 512).is_ok());
        // Plus large que le papier, plus haute que la limite.
        let wide = serde_json::json!([{ "image": { "width": 576, "height": 10, "png": image(576, 10) } }]);
        assert!(Doc::from_wire(&wide, 512).is_err());
        assert!(Doc::from_wire(&wide, 576).is_ok());
        let tall = serde_json::json!([{ "image": { "width": 8, "height": 4001, "png": image(8, 4001) } }]);
        assert!(Doc::from_wire(&tall, 512).is_err());
        // Dimensions annoncées qui ne sont pas celles du PNG : la petite taille annoncée sert de
        // limite au décodage, une image plus grande n'est même pas décodée.
        let lie = serde_json::json!([{ "image": { "width": 10, "height": 10, "png": image(512, 400) } }]);
        assert!(Doc::from_wire(&lie, 512).is_err());
        let lie = serde_json::json!([{ "image": { "width": 512, "height": 400, "png": image(10, 10) } }]);
        assert!(Doc::from_wire(&lie, 512).is_err());
        // Pas un PNG.
        let junk = serde_json::json!([{ "image": { "width": 10, "height": 10, "png": "AAAA" } }]);
        assert!(Doc::from_wire(&junk, 512).is_err());
    }

    #[test]
    fn photo_stays_small_on_the_wire() {
        let photo = raster::prepare(
            &image::DynamicImage::ImageLuma8(GrayImage::from_fn(512, 400, |x, y| {
                image::Luma([((x as f32 / 40.0).sin() * 60.0 + (y as f32 / 30.0).cos() * 60.0 + 128.0) as u8])
            })),
            raster::Dither::FloydSteinberg,
        );
        let mut doc = Doc::new();
        doc.image(photo);
        let size = serde_json::to_string(&doc.to_wire().unwrap()).unwrap().len();
        assert!(size < 60_000, "{size} bytes");
    }
}
