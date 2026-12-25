# Writing Style

All Kithara text and comments use compact ASD-STE100: Markdown docs, OpenSpec
artifacts, PR descriptions, skills, release text, `///`, `//!`, and `//`
comments. `doc_ste`, `doc_size`, `comment_hygiene`, and `non_english_text`
enforce this in `just lint style`.

## Rules

- One idea per sentence; <= 25 words descriptive, <= 20 words per step (`1. `).
- <= 6 sentences per paragraph. Use active voice and imperative steps.
- Simple present tense; condition first ("If the check fails, fix the code.").
- <= 3 nouns per cluster outside identifiers and Technical Names.
- Plain ASCII punctuation only (`-`, `->`, `...`, `>=`, `+/-`).
- No contractions, Latin abbreviations, or filler. Use the RFC 2119 and
  RFC 8174 binary subset (`MUST / MUST NOT`, `can`, `cannot`), never
  `should`, `may`, or `might`.
- Use tables and bullets over dense prose. Link owners instead of restating.

## IEEE 830 Contracts And Specs

- **Unambiguous**: state one exact meaning per sentence.
- **Testable**: define a measurable pass or fail check.
- **Complete**: state inputs, outputs, limits, and error paths.
- **Consistent**: use one term for each concept across files.
- **Necessary**: omit filler, history, and speculative scope.
- **Traceable**: link the canonical owner, issue, or contract test.
- Replace vague qualifiers (`fast`, `clean`, `properly`, `gracefully`,
  `appropriate`, `robust`, `seamless`) with exact bounds, types, or failure
  modes.
- Separate normative requirements from rationale and implementation notes.

## Normative Keywords (RFC 2119 And RFC 8174)

- Use ALL-CAPS `MUST / MUST NOT` per RFC 8174 for hard requirements and
  prohibitions, or lowercase `must` and `must not` in prose.
- Use `can` and `cannot` for factual capability or permission.
- Do not write `should`, `may`, `might`, or `SHOULD / MAY` in files that
  `doc_ste` checks. `doc_ste` matches banned hedging words case-insensitively
  (`(?i)`).
- When a rule has a valid exception, write the exact condition with `must`
  ("If X, must Y; otherwise must Z.").
- External normative specs (`kithara-specs` OpenSpec and skills) use RFC 2119
  and RFC 8174 ALL-CAPS `MUST / MUST NOT`. They allow `SHOULD / MAY` only with
  explicit exception conditions or bounds, while `zvuk/kithara` uses only the
  strict binary subset.

## Text Optimization

- Default to zero comments over code narration; use clear identifiers.
- Omit comments on `#[test]` and `#[kithara::test]` functions and trivial
  private helpers.
- Keep `pub` item `///` docs to 1-3 lines covering contract, invariants, and
  errors.
- Keep inline `//` comments strictly for machine markup (`SAFETY:`,
  `ast-grep-ignore:`, `xtask-lint-ignore:`).
- State each fact once in its canonical owner and link to it.
- Run a deletion pass before saving: cut every word or sentence whose removal
  loses no required contract fact.
- Run `just lint fix <paths>` before commit to strip excess prose comments
  automatically.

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
- In Rust files, `doc_ste` checks `///`, `//!`, and `//` comments for
  non-ASCII punctuation and banned terms.
- `doc_ste` rejects glued backticks adjacent to letters, digits, `->`, or `=>`,
  except `s`, `d`, and `es` suffixes.
- `just lint style --check doc_size` enforces `.config/style/thresholds.toml`
  byte budgets.
- `non_english_text` rejects Cyrillic in tracked text (`.ron`, `.txt` too).
- `comment_hygiene` caps Rust doc blocks at 12 prose lines;
  `comment_hygiene --fix` and `just lint fix <paths>` strip excess inline prose
  comments.
- Wrap unapproved example words in backticks when documenting this rule.
