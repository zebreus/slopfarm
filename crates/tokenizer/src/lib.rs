//! How many tokens Claude Opus 5 takes for a text, counted offline: the count of
//! [ctok](https://github.com/sanderland/ctok)'s reconstruction of Claude's tokenizer, as
//! Oh My Pi ported it to Rust and cortexkit-tokens 0.2.0 vendored it (`NOTICE.md`), with
//! only Opus 5's counting kept.
//!
//! The text is normalized and written into a byte stream with markers for word
//! boundaries, case and absorbed spaces (`normalize.rs`), and the stream is tiled with
//! the fewest pieces of the measured vocabulary (`engine.rs`).

mod constants;
mod engine;
mod normalize;

use std::sync::LazyLock;

use engine::Vocabulary;

/// Claude's vocabulary since Opus 4.7, which Opus 5 keeps.
static VOCABULARY: LazyLock<Vocabulary> = LazyLock::new(|| Vocabulary::parse(include_bytes!("../data/ctok_v4_7.bin")));

/// How many tokens Claude Opus 5 takes for `text` as a message's content: without the
/// tokens of the message around it, which also absorbs the whitespace at its end.
pub fn count(text: &str) -> u64 {
    let text = text.trim_end_matches([' ', '\t', '\n', '\r', '\u{0b}', '\u{0c}']);
    let mut tiler = VOCABULARY.tiler();
    normalize::stream(&normalize::nfc(text), |chunk| tiler.push(chunk));
    u64::from(tiler.finish())
}

#[cfg(test)]
mod tests {
    use super::count;

    /// Python ctok 1.0.0's counts for Opus 5, less the 6 tokens of the message frame.
    #[test]
    fn counts_as_ctok() {
        let fixtures: Vec<(String, u64)> = serde_json::from_str(include_str!("fixtures.json")).unwrap();
        assert!(fixtures.len() > 400);
        for (text, want) in fixtures {
            assert_eq!(count(&text), want, "{text:?}");
        }
    }

    /// Text spelled like the markers counts as the text it is: markers are bytes that
    /// normalized text never holds.
    #[test]
    fn marker_lookalikes_count_as_text() {
        for (text, want) in [
            ("a\u{fdd0}b", 5),
            ("\u{fdd4}WORD", 6),
            ("\u{fdd0}\u{fdd1}\u{fdd2}\u{fdd3}\u{fdd4}", 15),
            ("hello \u{fdd0}world\u{fdd1} bye", 13),
            // Private use and C0 controls are stripped, so their neighbours join one word.
            ("a\u{e000}b\u{e004}c", 2),
            ("a\u{01}\u{08}b\u{7f}c", 2),
            // NUL folds to a space.
            ("a\0b", 2),
        ] {
            assert_eq!(count(text), want, "{text:?}");
        }
    }

    /// The stream reaches the tiler in chunks, and a word longer than a chunk is written a
    /// piece at a time; neither may change a count. Each case crosses a flush.
    #[test]
    fn counts_across_flushes() {
        for (name, text, want) in [
            (
                "seams",
                "Über café straße 日本 It's x ÉCOLE 😀 ".repeat(12_000),
                275_999,
            ),
            ("mid-character", "𐐀ḁaa 𐐨ḁaa ḁ𐐨 Ḁ𐐨 ".repeat(14_000), 531_999),
            (
                "seam at a flush",
                format!("{} xḁ y", "b".repeat(128 * 1024 - 8)),
                131_069,
            ),
            ("long literal", format!("{} b", "a".repeat(300_000)), 300_001),
            ("long title ASCII", format!("A{} Bc", "b".repeat(200_000)), 200_004),
            ("long title", format!("Ä{} Öl", "ö".repeat(100_000)), 50_006),
            ("long caps", format!("x {} Y", "ÖÄ".repeat(80_000)), 320_005),
            ("long dotted İ", format!("A{} Ab", "bİ".repeat(70_000)), 140_005),
        ] {
            assert_eq!(count(&text), want, "{name}");
        }
    }

    /// The counts were measured with the tables of Unicode 16.0.
    #[test]
    fn unicode_is_16() {
        assert_eq!(unicode_normalization::UNICODE_VERSION, (16, 0, 0));
        assert_eq!(unicode_properties::UNICODE_VERSION, (16, 0, 0));
    }

    #[test]
    fn the_end_is_free() {
        assert_eq!(count(""), 0);
        assert_eq!(count("hello\n\n\n \t"), count("hello"));
    }
}
