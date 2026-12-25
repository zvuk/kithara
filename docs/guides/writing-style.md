# Writing Style

Kithara docs, release text, and new Rust doc comments use compact ASD-STE100.
`doc_ste`, `doc_size`, and `non_english_text` enforce this in `just lint style`.

## Rules

- One idea per sentence; <= 25 words descriptive, <= 20 words per step (`1. `).
- <= 6 sentences per paragraph. Use active voice and imperative steps.
- Simple present tense; condition first ("If the check fails, fix the code.").
- <= 3 nouns per cluster outside identifiers and Technical Names.
- Plain ASCII punctuation only (`-`, `->`, `...`, `>=`, `+/-`).
- No contractions, Latin abbreviations, or filler. Use `can` / `must`, not
  `may`, `should`, or `might`.
- Use tables and bullets over dense prose. Link owners instead of restating.

## Replacements

| Unapproved | Use |
| --- | --- |
| `utilize`, `leverage`, `make use of` | use |
| `commence` / `terminate` | start / stop |
| `verify`, `ensure` | check, make sure |
| `obtain`, `acquire` | get |
| `attempt` / `execute`, `perform` | try / run, do |
| `provide` / `facilitate` | give / help |
| `via` | through, with |
| `e.g.` / `i.e.` / `etc.` / `vs.` / `incl.` | for example / that is / list each / compared to / including |
| `therefore`, `thus`, `hence`, `consequently` | so |
| `however`, `nevertheless`, `nonetheless` | but |
| `additionally`, `furthermore`, `moreover`, `in addition` | also |
| `additional` / `multiple` / `numerous` | more, other / more than one / many |
| `sufficient` / `approximately` | enough / about |
| `currently`, `presently` / `previously` | now / before |
| `in order to`, `for the purpose of` | to |
| `prior to` / `subsequent to` | before / after |
| `as well as` / `whether or not` | and / whether |
| `regarding`, `concerning` | about |
| `actually`, `basically`, `simply`, `merely`, `note that` | delete |
| `don't`, `doesn't`, `can't`, `won't`, `it's` | do not, does not, cannot, will not, it is |

## Technical Names

- Workspace: `crate`, `workspace`, `doctest`, `nextest`, `flash`, `ratchet`,
  `baseline`, `xtask`, `just`.
- Domain: `PCM`, `HLS`, `ABR`, `DRM`, `DSP`, `EQ`, `BPM`, `SIMD`, `FFI`,
  `WASM`, `USDT`, `RTSan`, `Miri`, `bufpool`.
- Verbs: `build`, `check`, `format`, `install`, `lint`, `load`, `pin`, `push`,
  `read`, `run`, `scan`, `stage`, `stop`, `test`, `write`.

## Scope And Enforcement

- `doc_ste` checks tracked Markdown, `docs/rules/**/*.mdc`,
  `xtask/src/release/app-readme.txt`, `**/*.rs`, `**/*.swift`, `**/*.kt`, and
  `**/*.kts`.
- In Rust files, `doc_ste` checks both `///`/`//!` doc blocks and inline `//`
  comments for non-ASCII punctuation and banned terms.
- `doc_ste` rejects glued backticks adjacent to letters, digits, `->`, or `=>`,
  except `s`, `d`, and `es` suffixes.
- `just lint style --check doc_size` enforces `.config/style/thresholds.toml`
  byte budgets.
- `non_english_text` rejects Cyrillic in tracked text (`.ron`, `.txt` too).
- `comment_hygiene` caps Rust doc blocks at 12 prose lines.
- Wrap unapproved example words in backticks when documenting this rule.
