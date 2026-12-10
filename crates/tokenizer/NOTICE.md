# Third-party code and data

This crate is cut down from [cortexkit-tokens](https://github.com/cortexkit/commons) 0.2.0,
whose code is MIT. It copied its Claude tokenizer from
[Oh My Pi](https://github.com/can1357/oh-my-pi)'s `crates/pi-natives/src/utok/claude/` at
commit `0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0` (MIT, `LICENSE-oh-my-pi`). Its other
tokenizers and their vocabularies, some under Apache-2.0, are not part of this crate.

- `src/constants.rs`, `src/normalize.rs` and `src/engine.rs` are that code with only the
  counting of Claude Opus 5 kept. slopfarm changed it:
  - It takes UTF-8 only and counts no other Claude generation: no quote folding, no ⟨caps⟩,
    no ⟨bow⟩ at the end of the frame and no newline ladder.
  - It calls `unicode-normalization` and `unicode-properties` directly, pinned to Unicode 16.0
    as cortexkit-tokens pins them.
  - NFC composes only the stretches of a text that may change, and a text that nothing folds
    is borrowed.
  - The automaton is a full table of the next state, and each state holds the lengths of the
    pieces that end there as bits.
  - The stream is tiled in segments that end with ⟨eow⟩, and each thread remembers what short
    segments cost.
- `data/ctok_v4_7.bin` is the vocabulary that Oh My Pi packed from Sander Land's ctok v1.0.0
  measurements (<https://github.com/sanderland/ctok> at
  `df3b59b5e645289a5eadc8e24036b99d39c333c4`, MIT, `LICENSE-ctok`), as cortexkit-tokens ships
  it in `data/ctok_v4_7.bin.zst`, decompressed.
- `src/fixtures.json` holds Python ctok 1.0.0's counts for Opus 5 from Oh My Pi's
  `testdata/fixtures.json`, less the 6 tokens of the message frame.
