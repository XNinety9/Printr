//! Texte Unicode rendu en image.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use anyhow::{Result, ensure};
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, fontdb};
use image::{GrayImage, Luma};
use unicode_properties::UnicodeEmoji;
use unicode_segmentation::UnicodeSegmentation;

use crate::{doc::Align, i18n, raster};

const SIZES: [u32; 5] = [20, 24, 28, 32, 40];
const ATLAS_EMOJIS: [&str; 16] =
    ["😀", "😂", "😊", "❤️", "👍", "🎉", "🎂", "⭐", "⚠", "♥", "☎", "⚙", "🔥", "📦", "🚚", "✅"];
const TILE: u32 = 64;
const ORIGIN_X: i32 = 8;
const BASELINE: i32 = 56;
const MARGIN: i32 = 8;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_HEIGHT: u32 = 10000;

pub fn default_size() -> u32 {
    28
}

struct Renderer {
    fonts: FontSystem,
    cache: SwashCache,
}

impl Renderer {
    fn new() -> Self {
        let mut db = fontdb::Database::new();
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

fn atlas() -> &'static GrayImage {
    static ATLAS: OnceLock<GrayImage> = OnceLock::new();
    ATLAS.get_or_init(|| {
        image::load_from_memory(include_bytes!("../../assets/fonts/emoji-atlas.png"))
            .expect("atlas emoji intégré invalide")
            .to_luma8()
    })
}

fn emoji_index(grapheme: &str) -> Option<usize> {
    // VS16 est facultatif pour les symboles pré-calculés ; VS15 demande du texte.
    let grapheme = grapheme.strip_suffix('\u{fe0f}').unwrap_or(grapheme);
    ATLAS_EMOJIS.iter().position(|emoji| emoji.strip_suffix('\u{fe0f}').unwrap_or(emoji) == grapheme)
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

/// `size` est la taille de la police en points d'imprimante, et non en points typographiques.
pub fn render(text: &str, size: u32, align: Align) -> Result<Option<GrayImage>> {
    ensure!(SIZES.contains(&size), "{}", i18n::t("taille de texte invalide", "invalid text size"));
    render_with_options(text, size, 400, align, true)
}

/// Rendu de comparaison : la police est redessinée à la graisse demandée, sans atlas 400.
pub fn render_test(text: &str, size: u32, weight: u16) -> Result<Option<GrayImage>> {
    ensure!((8..=96).contains(&size), "{}", i18n::t("taille attendue entre 8 et 96", "size must be between 8 and 96"));
    ensure!(
        (300..=700).contains(&weight),
        "{}",
        i18n::t("graisse attendue entre 300 et 700", "weight must be between 300 and 700")
    );
    render_with_options(text, size, weight, Align::Left, false)
}

fn render_with_options(text: &str, size: u32, weight: u16, align: Align, use_atlas: bool) -> Result<Option<GrayImage>> {
    ensure!(text.len() <= MAX_TEXT_BYTES, "{}", i18n::t("texte trop long", "text is too long"));
    if text.is_empty() {
        return Ok(None);
    }

    let mut renderer = renderer().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Renderer { fonts, cache } = &mut *renderer;
    if cache.image_cache.len() > 4096 {
        cache.image_cache.clear();
    }
    let line_height = (size as f32 * 1.5).ceil();
    let mut buffer = Buffer::new(fonts, Metrics::new(size as f32, line_height));
    let width = raster::paper_dots();
    buffer.set_size(Some((width as i32 - MARGIN * 2) as f32), None);

    let normal = Attrs::new().family(Family::Name("Noto Sans")).weight(Weight(weight));
    let emoji = Attrs::new().family(Family::Name("Noto Emoji")).weight(Weight(weight));
    // Une métadonnée distincte par occurrence permet de remplacer toute une séquence
    // (y compris son éventuel sélecteur de variante) par une seule image pré-calculée.
    let mut sprites = Vec::new();
    let spans = text.graphemes(true).map(|g| {
        if let Some(index) = emoji_index(g) {
            let attrs = emoji.clone();
            if use_atlas {
                sprites.push(index);
                (g, attrs.metadata(sprites.len()))
            } else {
                (g, attrs)
            }
        } else if is_emoji(g) {
            (g, emoji.clone())
        } else {
            (g, normal.clone())
        }
    });
    let alignment = match align {
        Align::Left => cosmic_text::Align::Left,
        Align::Center => cosmic_text::Align::Center,
        Align::Right => cosmic_text::Align::Right,
    };
    buffer.set_rich_text(spans, &normal, Shaping::Advanced, Some(alignment));
    buffer.shape_until_scroll(fonts, false);

    let height = buffer.layout_runs().map(|run| (run.line_top + run.line_height).ceil() as u32).max().unwrap_or(0);
    ensure!(height <= MAX_HEIGHT, "{}", i18n::t("texte trop long à imprimer", "text is too long to print"));
    if height == 0 {
        return Ok(None);
    }
    let mut image = GrayImage::from_pixel(width, height, Luma([255]));
    let size_index = SIZES.iter().position(|s| *s == size);
    let mut drawn = HashSet::new();
    for run in buffer.layout_runs() {
        for glyph in run.glyphs {
            let physical = glyph.physical((0., 0.), 1.);
            let x = MARGIN + physical.x;
            let y = run.line_y as i32 + physical.y;
            if glyph.metadata > 0 {
                if drawn.insert(glyph.metadata) {
                    let tile_x = sprites[glyph.metadata - 1] as u32 * TILE;
                    let tile_y = size_index.expect("taille de l'atlas vérifiée") as u32 * TILE;
                    for sy in 0..TILE {
                        for sx in 0..TILE {
                            if atlas().get_pixel(tile_x + sx, tile_y + sy).0[0] == 0 {
                                put_black(&mut image, x + sx as i32 - ORIGIN_X, y + sy as i32 - BASELINE);
                            }
                        }
                    }
                }
            } else {
                cache.with_pixels(fonts, physical.cache_key, Color::rgb(0, 0, 0), |dx, dy, color| {
                    if color.a() >= 128 {
                        put_black(&mut image, x + dx, y + dy);
                    }
                });
            }
        }
    }
    Ok(Some(image))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(img: &GrayImage) -> (u32, u32) {
        let mut xs = img.enumerate_pixels().filter_map(|(x, _, p)| (p.0[0] == 0).then_some(x));
        let first = xs.next().expect("image vide");
        xs.fold((first, first), |(min, max), x| (min.min(x), max.max(x)))
    }

    #[test]
    fn sizes_wrap_and_alignment() {
        for size in SIZES {
            let img = render("Été 😊 et 🦊", size, Align::Left).unwrap().unwrap();
            assert_eq!(img.width(), raster::paper_dots());
            assert!(img.pixels().all(|p| p.0[0] == 0 || p.0[0] == 255));
            assert!(img.pixels().any(|p| p.0[0] == 0));
        }
        let left = render("Salut 😊", 28, Align::Left).unwrap().unwrap();
        let center = render("Salut 😊", 28, Align::Center).unwrap().unwrap();
        let right = render("Salut 😊", 28, Align::Right).unwrap().unwrap();
        assert!(bounds(&left).0 < bounds(&center).0 && bounds(&center).0 < bounds(&right).0);
        let wrapped = render(&"Bonjour 😊 ".repeat(20), 28, Align::Left).unwrap().unwrap();
        assert!(wrapped.height() > left.height());
        let lines = render("Bonjour\n\n😊", 28, Align::Left).unwrap().unwrap();
        assert!(lines.height() >= left.height() * 3);
    }

    #[test]
    fn precomputed_emoji_repeat_and_fallback() {
        let count = |img: &GrayImage| img.pixels().filter(|p| p.0[0] == 0).count();
        assert_eq!(atlas().dimensions(), (TILE * ATLAS_EMOJIS.len() as u32, TILE * SIZES.len() as u32));
        for row in 0..SIZES.len() as u32 {
            for col in 0..ATLAS_EMOJIS.len() as u32 {
                let tile = image::imageops::crop_imm(atlas(), col * TILE, row * TILE, TILE, TILE).to_image();
                assert!(count(&tile) > 0);
                let image = render(ATLAS_EMOJIS[col as usize], SIZES[row as usize], Align::Left).unwrap().unwrap();
                assert_eq!(
                    count(&image),
                    count(&tile),
                    "{} at {} dots",
                    ATLAS_EMOJIS[col as usize],
                    SIZES[row as usize]
                );
            }
        }
        let one = render("😀", 28, Align::Left).unwrap().unwrap();
        let two = render("😀 😀", 28, Align::Left).unwrap().unwrap();
        assert!(count(&one) > 20);
        let tile = image::imageops::crop_imm(atlas(), 0, 2 * TILE, TILE, TILE).to_image();
        assert_eq!(count(&one), count(&tile));
        assert_eq!(count(&two), 2 * count(&one));
        assert_eq!(render("❤", 28, Align::Left).unwrap(), render("❤️", 28, Align::Left).unwrap());
        for symbol in ["⚠", "♥", "☎", "⚙", "😀", "🔥", "📦", "🚚", "✅"] {
            assert!(emoji_index(symbol).is_some(), "{symbol}");
            assert_eq!(emoji_index(symbol), emoji_index(&format!("{symbol}\u{fe0f}")));
            assert_eq!(
                render(symbol, 28, Align::Left).unwrap(),
                render(&format!("{symbol}\u{fe0f}"), 28, Align::Left).unwrap(),
                "{symbol} avec sélecteur de variante"
            );
        }
        assert!(emoji_index("✓").is_none());
        assert!(emoji_index("★").is_none());
        assert_ne!(emoji_index("♥"), emoji_index("❤️"));
        assert!(emoji_index("👍🏽").is_none());
        assert!(count(&render("🦊", 28, Align::Left).unwrap().unwrap()) > 20);
        assert!(count(&render("👨‍👩‍👧", 28, Align::Left).unwrap().unwrap()) > 20);
        assert!(!is_emoji("1"));
        assert!(is_emoji("1️⃣"));
    }

    #[test]
    fn rejects_excessive_or_invalid_input() {
        assert!(render("", 28, Align::Left).unwrap().is_none());
        assert!(render("hello", 21, Align::Left).is_err());
        assert!(render(&"a".repeat(MAX_TEXT_BYTES + 1), 28, Align::Left).is_err());
        assert!(render(&"\n".repeat(1000), 40, Align::Left).is_err());
    }

    #[test]
    fn comparison_uses_the_requested_size_and_variable_font_weight() {
        for text in ["😀", "Bonjour"] {
            let light = render_test(text, 32, 300).unwrap().unwrap();
            let bold = render_test(text, 32, 700).unwrap().unwrap();
            assert_ne!(light, bold, "la graisse doit modifier {text}");
            assert_eq!(light, render_test(text, 32, 300).unwrap().unwrap(), "le cache respecte la graisse");
        }
        let small = render_test("Texte ⚠ ⭐", 19, 450).unwrap().unwrap();
        let large = render_test("Texte ⚠ ⭐", 39, 450).unwrap().unwrap();
        assert!(large.height() > small.height());
        assert!(render_test("x", 7, 400).is_err());
        assert!(render_test("x", 97, 400).is_err());
        assert!(render_test("x", 28, 299).is_err());
        assert!(render_test("x", 28, 701).is_err());
    }

    #[test]
    fn ticket_builds_a_preview_image() {
        let ticket: crate::blocks::Ticket =
            serde_json::from_str(r#"{"blocks":[{"type":"emoji_text","text":"Salut 😊","size":32,"align":"center"}]}"#)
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

    // Régénération volontaire de la planche : cargo test make_emoji_atlas -- --ignored
    // Les cases peuvent ensuite être retouchées individuellement pour l'impression thermique.
    #[test]
    #[ignore]
    fn make_emoji_atlas() {
        let Renderer { mut fonts, mut cache } = Renderer::new();
        let mut atlas = GrayImage::from_pixel(TILE * ATLAS_EMOJIS.len() as u32, TILE * SIZES.len() as u32, Luma([255]));
        for (row, size) in SIZES.iter().enumerate() {
            for (column, text) in ATLAS_EMOJIS.iter().enumerate() {
                let attrs = Attrs::new().family(Family::Name("Noto Emoji"));
                let mut buffer = Buffer::new(&mut fonts, Metrics::new(*size as f32, *size as f32 * 1.5));
                buffer.set_size(Some(TILE as f32), None);
                buffer.set_text(text, &attrs, Shaping::Advanced, None);
                buffer.shape_until_scroll(&mut fonts, false);
                for run in buffer.layout_runs() {
                    for glyph in run.glyphs {
                        assert_ne!(glyph.glyph_id, 0, "glyphe absent : {text}");
                        let p = glyph.physical((0., 0.), 1.);
                        cache.with_pixels(&mut fonts, p.cache_key, Color::rgb(0, 0, 0), |x, y, color| {
                            if color.a() >= 128 {
                                let x = column as i32 * TILE as i32 + ORIGIN_X + p.x + x;
                                let y = row as i32 * TILE as i32 + BASELINE + p.y + y;
                                assert!(x >= column as i32 * TILE as i32 && x < (column as i32 + 1) * TILE as i32);
                                assert!(y >= row as i32 * TILE as i32 && y < (row as i32 + 1) * TILE as i32);
                                put_black(&mut atlas, x, y);
                            }
                        });
                    }
                }
            }
        }
        atlas.save("assets/fonts/emoji-atlas.png").unwrap();
    }
}
