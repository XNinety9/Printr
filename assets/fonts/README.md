# Fonts

`NotoSansMono.ttf`, `NotoSans.ttf` and `NotoEmoji.ttf` are the variable Noto
Sans Mono, Noto Sans and monochrome Noto Emoji fonts from the
[Google Fonts repository](https://github.com/google/fonts).
`NotoSansSymbols.ttf` (variable) and `NotoSansSymbols2.ttf` extend coverage to
non-emoji symbols (arrows, math operators, braille, dominoes…); missing glyphs
fall back to them automatically during rasterization.
Their respective OFL licenses are in `OFL-NotoSansMono.txt`, `OFL-NotoSans.txt`,
`OFL-NotoEmoji.txt`, `OFL-NotoSansSymbols.txt` and `OFL-NotoSansSymbols2.txt`.
`chess-pieces.ttf` is a subset of Noto Sans Symbols 2 used to build
`src/blocks/chess-pieces.png` (see `NOTICE` at the repository root).
All five fonts are embedded in the binary, including for offline and standalone
releases.
