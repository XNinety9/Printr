//! Rendu de texte Unicode en image.
//!
//! Le texte est façonné avec les polices Noto (Sans ou Sans Mono, plus Noto
//! Emoji pour les emoji) puis dessiné en noir et blanc. Les tailles sont
//! calées sur la police mono : son avance vaut 0,6 em, donc une em de 20 px
//! donne une avance de 12 dots, la cellule de la police A de l'imprimante —
//! le texte mono occupe alors exactement le même nombre de colonnes que le
//! texte natif (`doc::Style::columns`).

use std::sync::{Mutex, OnceLock};

use anyhow::{Result, ensure};
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, fontdb};
use image::{GrayImage, Luma};
use serde::Deserialize;
use unicode_properties::UnicodeEmoji;
use unicode_segmentation::UnicodeSegmentation;

use crate::{doc::Align, i18n, raster};

const MAX_TEXT_BYTES: usize = 4096;
const MAX_HEIGHT: u32 = 10000;

/// Taille du texte, en em de police. Les hauteurs suivent la largeur des
/// colonnes mono : `em()` vaut l'avance de cellule divisée par 0,6.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Size {
    Small,
    #[default]
    Normal,
    Large,
    Huge,
}

impl Size {
    /// Taille de police en px d'em : 15 (petite, cellule 9 dots), 20 (normale,
    /// cellule 12 dots), 40 (grande, ×2) ou 60 (énorme, ×3).
    pub fn em(self) -> u32 {
        match self {
            Size::Small => 15,
            Size::Normal => 20,
            Size::Large => 40,
            Size::Huge => 60,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "small" => Some(Size::Small),
            "normal" => Some(Size::Normal),
            "large" => Some(Size::Large),
            "huge" => Some(Size::Huge),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Size;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("\"small\", \"normal\", \"large\", \"huge\", or legacy 1, 2, 3")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Size, E> {
                Size::from_name(v).ok_or_else(|| E::invalid_value(serde::de::Unexpected::Str(v), &self))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Size, E> {
                // Anciens tickets : taille ×1, ×2, ×3 de la police de l'imprimante.
                match v {
                    1 => Ok(Size::Normal),
                    2 => Ok(Size::Large),
                    3 => Ok(Size::Huge),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Unsigned(v), &self)),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Options de rendu, partagées par le bloc texte et par tout bloc
/// qui préfère la police Noto à la police de l'imprimante.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Options {
    /// Police à chasse fixe (colonnes exactes) plutôt que proportionnelle.
    /// Défaut vrai : les anciens tickets, imprimés en police imprimante mono,
    /// gardent ainsi leur mise en page.
    #[serde(default = "yes")]
    pub mono: bool,
    #[serde(default)]
    pub size: Size,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub underline: bool,
    /// Blanc sur noir, sur toute la largeur du papier (contrairement au natif,
    /// qui n'inverse que la largeur du texte).
    #[serde(default)]
    pub reverse: bool,
    #[serde(default)]
    pub align: Align,
}

fn yes() -> bool {
    true
}

impl Default for Options {
    fn default() -> Self {
        Self { mono: true, size: Size::Normal, bold: false, underline: false, reverse: false, align: Align::Left }
    }
}

struct Renderer {
    fonts: FontSystem,
    cache: SwashCache,
}

impl Renderer {
    fn new() -> Self {
        let mut db = fontdb::Database::new();
        db.load_font_data(include_bytes!("../../assets/fonts/NotoSansMono.ttf").to_vec());
        db.load_font_data(include_bytes!("../../assets/fonts/NotoSans.ttf").to_vec());
        db.load_font_data(include_bytes!("../../assets/fonts/NotoEmoji.ttf").to_vec());
        db.set_sans_serif_family("Noto Sans");
        Self { fonts: FontSystem::new_with_locale_and_db("fr-FR".into(), db), cache: SwashCache::new() }
    }
}

fn renderer() -> &'static Mutex<Renderer> {
    static RENDERER: OnceLock<Mutex<Renderer>> = OnceLock::new();
    RENDERER.get_or_init(|| Mutex::new(Renderer::new()))
}

fn is_emoji(grapheme: &str) -> bool {
    if grapheme.contains('\u{fe0e}') {
        return false;
    }
    let Some(first) = grapheme.chars().next() else { return false };
    // Les chiffres, # et * sont des composants emoji mais restent du texte seuls.
    first.is_emoji_char() && (!first.is_ascii() || grapheme.contains('\u{20e3}') || grapheme.contains('\u{fe0f}'))
}

fn put_black(image: &mut GrayImage, x: i32, y: i32) {
    if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height() {
        image.put_pixel(x as u32, y as u32, Luma([0]));
    }
}

/// Facteur de suréchantillonnage : le texte est rastérisé à ×4 puis réduit par
/// moyenne avant le seuil noir/blanc.
const SCALE: u32 = 4;
/// Seuil de couverture moyenne (0-255) au-delà duquel un point est noir :
/// plus bas = plus gras, plus haut = plus fin.
const THRESHOLD: u32 = 128;

/// Rend le texte en image b/n sur toute la largeur du papier, ou None s'il est vide.
pub fn render(text: &str, options: &Options) -> Result<Option<GrayImage>> {
    ensure!(text.len() <= MAX_TEXT_BYTES, "{}", i18n::t("texte trop long", "text is too long"));
    if text.is_empty() {
        return Ok(None);
    }

    let em = options.size.em() * SCALE;
    let mut renderer = renderer().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Renderer { fonts, cache } = &mut *renderer;
    if cache.image_cache.len() > 4096 {
        cache.image_cache.clear();
    }
    let line_height = (em as f32 * 1.5).ceil();
    let mut buffer = Buffer::new(fonts, Metrics::new(em as f32, line_height));
    buffer.set_size(Some((raster::paper_dots() * SCALE) as f32), None);

    let weight = if options.bold { Weight(700) } else { Weight(400) };
    let body = Family::Name(if options.mono { "Noto Sans Mono" } else { "Noto Sans" });
    let normal = Attrs::new().family(body).weight(weight);
    let emoji = Attrs::new().family(Family::Name("Noto Emoji")).weight(weight);
    // VS16 est facultatif : Noto Emoji est déjà en présentation emoji, et le sélecteur
    // ne doit pas changer le rendu (VS15, présentation texte, reste du côté du texte).
    let spans = text.graphemes(true).map(|g| {
        let g = g.strip_suffix('\u{fe0f}').unwrap_or(g);
        if is_emoji(g) { (g, emoji.clone()) } else { (g, normal.clone()) }
    });
    let alignment = match options.align {
        Align::Left => cosmic_text::Align::Left,
        Align::Center => cosmic_text::Align::Center,
        Align::Right => cosmic_text::Align::Right,
    };
    buffer.set_rich_text(spans, &normal, Shaping::Advanced, Some(alignment));
    buffer.shape_until_scroll(fonts, false);

    let height = buffer.layout_runs().map(|run| (run.line_top + run.line_height).ceil() as u32).max().unwrap_or(0);
    let width = raster::paper_dots() * SCALE;
    ensure!(height / SCALE <= MAX_HEIGHT, "{}", i18n::t("texte trop long à imprimer", "text is too long to print"));
    if height == 0 {
        return Ok(None);
    }
    // Couverture grise à ×4 : on accumule l'alpha sans seuil, la décision
    // noir/blanc est prise après réduction, éclairée par 16 sous-échantillons.
    let mut coverage = GrayImage::from_pixel(width, height, Luma([0]));
    let mut lines = Vec::new();
    for run in buffer.layout_runs() {
        let band = (run.line_top / SCALE as f32).round() as u32
            ..((run.line_top + run.line_height) / SCALE as f32).ceil() as u32;
        let mut ink: Option<(i32, i32)> = None;
        for glyph in run.glyphs {
            let physical = glyph.physical((0., 0.), 1.);
            let x = physical.x;
            let y = run.line_y as i32 + physical.y;
            cache.with_pixels(fonts, physical.cache_key, Color::rgb(0, 0, 0), |dx, dy, color| {
                if color.a() >= 128 {
                    let px = x + dx;
                    let range = ink.get_or_insert((px, px));
                    range.0 = range.0.min(px);
                    range.1 = range.1.max(px);
                    if let Some(p) = coverage.get_pixel_mut_checked(px.max(0) as u32, (y + dy).max(0) as u32) {
                        p.0[0] = p.0[0].max(color.a());
                    }
                }
            });
        }
        let Some((min_x, max_x)) = ink else { continue };
        lines.push((min_x, max_x, band, run.line_y));
    }

    // Réduction S×S par moyenne, puis seuil : règle majoritaire des 16 sous-pixels.
    let dots = raster::paper_dots();
    let height = (height / SCALE).max(1);
    let mut image = GrayImage::from_pixel(dots, height, Luma([255]));
    for y in 0..height {
        for x in 0..dots {
            let mut sum = 0u32;
            let mut count = 0u32;
            for sy in 0..SCALE {
                for sx in 0..SCALE {
                    if let Some(p) = coverage.get_pixel_checked(x * SCALE + sx, y * SCALE + sy) {
                        sum += p.0[0] as u32;
                        count += 1;
                    }
                }
            }
            if sum >= THRESHOLD * count {
                image.put_pixel(x, y, Luma([0]));
            }
        }
    }
    for (min_x, max_x, band, baseline) in lines {
        let min_x = min_x.div_euclid(SCALE as i32).max(0);
        let max_x = max_x.div_euclid(SCALE as i32).min(dots as i32 - 1);
        // Souligné : métriques des polices Noto (table post), sous la ligne de base.
        if options.underline {
            let y = baseline as f32 / SCALE as f32 + (em / SCALE) as f32 * 0.1;
            let thickness = ((em / SCALE) as f32 * 0.05).ceil().max(1.) as i32;
            for dy in 0..thickness {
                for x in min_x..=max_x {
                    put_black(&mut image, x, y as i32 + dy);
                }
            }
        }
        // Inversé : bande pleine largeur du papier, contrairement au natif.
        if options.reverse {
            for y in band.start..band.end.min(height) {
                for x in 0..dots {
                    let pixel = image.get_pixel_mut(x, y);
                    pixel.0[0] = 255 - pixel.0[0];
                }
            }
        }
    }
    Ok(Some(image))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_at(text: &str, options: &Options) -> GrayImage {
        render(text, options).unwrap().unwrap()
    }

    fn count(img: &GrayImage) -> usize {
        img.pixels().filter(|p| p.0[0] == 0).count()
    }

    fn bounds_x(img: &GrayImage) -> (u32, u32) {
        let mut xs = img.enumerate_pixels().filter_map(|(x, _, p)| (p.0[0] == 0).then_some(x));
        let first = xs.next().expect("image vide");
        xs.fold((first, first), |(min, max), x| (min.min(x), max.max(x)))
    }

    #[test]
    fn sizes_wrap_and_alignment() {
        for size in [Size::Small, Size::Normal, Size::Large, Size::Huge] {
            let options = Options { size, ..Options::default() };
            let img = render_at("Été 😊 et 🦊", &options);
            assert_eq!(img.width(), raster::paper_dots());
            assert!(img.pixels().all(|p| p.0[0] == 0 || p.0[0] == 255));
            assert!(img.pixels().any(|p| p.0[0] == 0));
            assert!(img.height() >= size.em() as u32);
        }
        let left = render_at("Salut 😊", &Options::default());
        let center = render_at("Salut 😊", &Options { align: Align::Center, ..Options::default() });
        let right = render_at("Salut 😊", &Options { align: Align::Right, ..Options::default() });
        assert!(bounds_x(&left).0 < bounds_x(&center).0 && bounds_x(&center).0 < bounds_x(&right).0);
        let wrapped = render_at(&"Bonjour 😊 ".repeat(20), &Options::default());
        assert!(wrapped.height() > left.height());
        let lines = render_at("Bonjour\n\n😊", &Options::default());
        assert!(lines.height() >= left.height() * 3);
    }

    /// En mono normale, l'avance vaut 12 dots : 42 caractères tiennent sur la
    /// ligne (la police A native aussi), le 43e passe à la ligne.
    #[test]
    fn mono_columns_match_the_printer_font() {
        let columns = raster::paper_dots() as usize / 12;
        let one = render_at(&"M".repeat(columns), &Options::default());
        let two = render_at(&"M".repeat(columns + 1), &Options::default());
        let line_height = (20.0_f32 * 1.5).ceil() as u32;
        assert_eq!(one.height(), line_height);
        assert_eq!(two.height(), 2 * line_height);
    }

    #[test]
    fn styles_change_the_render() {
        let plain = render_at("Salut", &Options::default());
        let bold = render_at("Salut", &Options { bold: true, ..Options::default() });
        assert_ne!(plain, bold, "le gras doit modifier le rendu");
        assert_eq!(plain, render_at("Salut", &Options::default()), "le cache respecte les options");
        let underlined = render_at("Salut", &Options { underline: true, ..Options::default() });
        assert!(count(&underlined) > count(&plain));
        let reversed = render_at("Salut", &Options { reverse: true, ..Options::default() });
        assert_eq!(count(&reversed), raster::paper_dots() as usize * reversed.height() as usize - count(&plain));
        let proportional = render_at("Salut illogique", &Options { mono: false, ..Options::default() });
        let monospaced = render_at("Salut illogique", &Options { mono: true, ..Options::default() });
        assert_ne!(proportional, monospaced);
    }

    #[test]
    fn emoji_variants_and_fallback() {
        let one = render_at("😀", &Options::default());
        assert!(count(&one) > 20);
        let two = render_at("😀 😀", &Options::default());
        // La police rasterise à la position subpixel : les occurrences ne sont pas
        // des copies bit-à-bit, mais chacune doit être dessinée.
        assert!(count(&two) > count(&one) * 3 / 2);
        assert_eq!(render_at("❤", &Options::default()), render_at("❤️", &Options::default()));
        for symbol in ["⚠", "♥", "☎", "⚙", "😀", "🔥", "📦", "🚚", "✅"] {
            assert!(count(&render_at(symbol, &Options::default())) > 20, "{symbol}");
            assert_eq!(
                render_at(symbol, &Options::default()),
                render_at(&format!("{symbol}\u{fe0f}"), &Options::default()),
                "{symbol} avec sélecteur de variante"
            );
        }
        for size in [Size::Small, Size::Large] {
            assert!(count(&render_at("🦊", &Options { size, ..Options::default() })) > 20);
        }
        assert!(count(&render_at("👍🏽", &Options::default())) > 20);
        assert!(count(&render_at("👨‍👩‍👧", &Options::default())) > 20);
        assert!(!is_emoji("1"));
        assert!(is_emoji("1️⃣"));
        assert!(!is_emoji("✓"));
        assert!(!is_emoji("★"));
    }

    #[test]
    fn parses_new_and_legacy_sizes() {
        assert_eq!(serde_json::from_str::<Size>("\"small\"").unwrap(), Size::Small);
        assert_eq!(serde_json::from_str::<Size>("\"huge\"").unwrap(), Size::Huge);
        assert_eq!(serde_json::from_str::<Size>("1").unwrap(), Size::Normal);
        assert_eq!(serde_json::from_str::<Size>("2").unwrap(), Size::Large);
        assert_eq!(serde_json::from_str::<Size>("3").unwrap(), Size::Huge);
        assert!(serde_json::from_str::<Size>("4").is_err());
        assert!(serde_json::from_str::<Size>("\"giant\"").is_err());
    }

    #[test]
    fn ticket_builds_a_preview_image() {
        let ticket: crate::blocks::Ticket = serde_json::from_str(
            r#"{"blocks":[{"type":"text","text":"Salut 😊","mono":true,"size":"large","bold":true,"align":"center"}]}"#,
        )
        .unwrap();
        let (doc, reports) = ticket.build(&crate::blocks::Ctx::web(false).for_preview(), &mut crate::blocks::Silent);
        assert!(reports[0].error.is_none());
        let preview = doc.to_json();
        assert_eq!(preview["ops"][0]["t"], "image");
        let src = preview["ops"][0]["src"].as_str().unwrap().strip_prefix("data:image/png;base64,").unwrap();
        use base64::Engine;
        let png = base64::engine::general_purpose::STANDARD.decode(src).unwrap();
        let preview_image = image::load_from_memory(&png).unwrap().to_luma8();
        let crate::doc::Op::Image(printed_image) = &doc.ops[0] else { panic!("image attendue") };
        assert_eq!(&preview_image, printed_image);
    }

    /// Ancien schéma : `size` numérique et champ `small`, mono implicite. Le
    /// rendu d'un ancien ticket doit être identique à son équivalent nouveau.
    #[test]
    fn legacy_tickets_keep_their_size_and_mono() {
        let ticket: crate::blocks::Ticket =
            serde_json::from_str(r#"{"blocks":[{"type":"text","text":"Salut","small":true,"bold":true}]}"#).unwrap();
        let crate::blocks::Block::Text { size, mono, bold, small, .. } = &ticket.blocks[0] else {
            panic!("bloc texte attendu");
        };
        assert_eq!((*size, *mono, *bold, *small), (Size::Normal, true, true, true));

        let ticket: crate::blocks::Ticket =
            serde_json::from_str(r#"{"blocks":[{"type":"text","text":"Salut","size":3,"align":"right"}]}"#).unwrap();
        let crate::blocks::Block::Text { size, mono, small, align, .. } = &ticket.blocks[0] else {
            panic!("bloc texte attendu");
        };
        assert_eq!((*size, *mono, *small, *align), (Size::Huge, true, false, Align::Right));

        let ticket: crate::blocks::Ticket =
            serde_json::from_str(r#"{"blocks":[{"type":"text","text":"Salut","mono":false}]}"#).unwrap();
        let crate::blocks::Block::Text { mono, .. } = &ticket.blocks[0] else { panic!("bloc texte attendu") };
        assert!(!*mono);

        for (legacy, modern) in [(r#""small":true"#, r#""size":"small""#), (r#""size":2"#, r#""size":"large""#)] {
            let build = |fields: &str| {
                let ticket: crate::blocks::Ticket =
                    serde_json::from_str(&format!(r#"{{"blocks":[{{"type":"text","text":"Salut",{fields}}}]}}"#))
                        .unwrap();
                let (doc, reports) =
                    ticket.build(&crate::blocks::Ctx::web(false).for_preview(), &mut crate::blocks::Silent);
                assert!(reports[0].error.is_none());
                doc.ops
                    .into_iter()
                    .map(|op| match op {
                        crate::doc::Op::Image(image) => image,
                        _ => panic!("image attendue"),
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(build(legacy), build(modern), "{legacy} doit rendre comme son équivalent");
        }
    }

    #[test]
    fn rejects_excessive_or_invalid_input() {
        assert!(render("", &Options::default()).unwrap().is_none());
        assert!(render(&"a".repeat(MAX_TEXT_BYTES + 1), &Options::default()).is_err());
        assert!(render(&"\n".repeat(1000), &Options { size: Size::Huge, ..Options::default() }).is_err());
    }
}
