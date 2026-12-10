# Fonts and emoji atlas

`NotoSans.ttf` and `NotoEmoji.ttf` are the variable Noto Sans and monochrome
Noto Emoji fonts from the [Google Fonts repository](https://github.com/google/fonts).
Their respective OFL licenses are in `OFL-NotoSans.txt` and `OFL-NotoEmoji.txt`.
Both are embedded in the binary, including for offline and standalone releases.

`emoji-atlas.png` contains black-and-white glyphs from Noto Emoji. Each column
is one emoji and each row is one printer-dot size, in the order defined in
`src/blocks/emoji_text.rs`. The 64 × 64 cells share the same baseline. They can
be edited individually for thermal printing, without changing the font fallback.
To regenerate the initial atlas from the bundled font:

```sh
cargo test make_emoji_atlas -- --ignored
```

Regeneration overwrites any manual adjustments. It requires a rebuild afterwards
because the atlas is embedded at compile time.
