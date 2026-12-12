//! Mise en page d'un ticket : langue, largeur du papier, page de code. Chacune peut être imposée au
//! fil courant (`i18n::with_lang`, `raster::with_paper_dots`, `cp858::with_codepage`) ; `Layout` les
//! réunit, pour mettre un ticket en page pour l'imprimante d'une instance jumelée, et pour les
//! transmettre aux fils qui construisent les blocs.

use crate::i18n::Lang;
use crate::{cp858, i18n, raster};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub lang: Lang,
    pub paper_dots: u32,
    pub pc850: bool,
    /// Bandeaux de section en noir sur blanc (`PRINTR_HEADER_STYLE=plain`).
    pub plain_headers: bool,
}

impl Layout {
    /// La mise en page en vigueur sur ce fil.
    pub fn current() -> Self {
        Self {
            lang: i18n::lang(),
            paper_dots: raster::paper_dots(),
            pc850: cp858::is_pc850(),
            plain_headers: crate::doc::plain_headers(),
        }
    }

    /// Exécute `f` avec cette mise en page, sur ce fil seulement.
    pub fn apply<T>(self, f: impl FnOnce() -> T) -> T {
        i18n::with_lang(self.lang, || {
            raster::with_paper_dots(self.paper_dots, || {
                cp858::with_codepage(self.pc850, || crate::doc::with_plain_headers(self.plain_headers, f))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_and_restores() {
        let before = Layout::current();
        let other = Layout { lang: Lang::En, paper_dots: 576, pc850: true, plain_headers: true };
        assert_eq!(other.apply(Layout::current), other);
        assert_eq!(Layout::current(), before);
        // Un autre fil ne la voit pas, sauf à la lui passer.
        other.apply(|| {
            let seen = std::thread::scope(|s| s.spawn(Layout::current).join().unwrap());
            assert_eq!(seen, before);
            let layout = Layout::current();
            let passed = std::thread::scope(|s| s.spawn(move || layout.apply(Layout::current)).join().unwrap());
            assert_eq!(passed, other);
        });
    }
}
