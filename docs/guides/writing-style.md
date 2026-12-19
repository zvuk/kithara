# Writing Style

All Kithara-owned docs, release text, and new Rust doc comments use compact
ASD-STE100 (Simplified Technical English). `doc_ste`, `doc_size`, and
`non_english_text` enforce these rules in `just lint style`.

## Rules

- Write one idea in each sentence.
- Keep descriptive sentences to 25 words or fewer.
- Keep procedural steps (`1. `) to 20 words or fewer.
- Keep paragraphs to 6 sentences or fewer.
- Use active voice and name the actor. Use imperative mood for steps.
- Use simple present tense for behavior.
- Put the condition first: "If the check fails, fix the code."
- Limit noun clusters to 3 nouns outside identifiers and Technical Names.
- Write plain ASCII punctuation only: `-`, `->`, `...`, `>=`, `+/-`.
- Do not write contractions, Latin abbreviations, or filler phrases.
- Use `can` for ability and `must` for obligation. Do not write `may`, `should`, or `might`.
- Use tables and bullet lists instead of dense paragraphs.
- Link to the canonical owner instead of restating rules.

## Replacements

| Unapproved | Use |
| --- | --- |
| `utilize`, `leverage`, `make use of` | use |
| `commence` | start |
| `terminate` | stop |
| `verify`, `ensure` | check, make sure |
| `obtain`, `acquire` | get |
| `attempt` | try |
| `execute`, `perform` | run, do |
| `provide` | give |
| `facilitate` | help |
| `via` | through, with |
| `e.g.` | for example |
| `i.e.` | that is |
| `etc.` | list each item |
| `vs.` | compared to |
| `incl.` | including |
| `therefore`, `thus`, `hence`, `consequently` | so |
| `however`, `nevertheless`, `nonetheless` | but |
| `additionally`, `furthermore`, `moreover`, `in addition` | also |
| `additional` | more, other |
| `multiple` | more than one |
| `numerous` | many |
| `sufficient` | enough |
| `approximately` | about |
| `currently`, `presently` | now (or delete) |
| `previously` | before |
| `in order to`, `for the purpose of` | to |
| `prior to` | before |
| `subsequent to` | after |
| `as well as` | and |
| `whether or not` | whether |
| `regarding`, `concerning` | about |
| `actually`, `basically`, `simply`, `merely`, `note that` | delete |
| `don't`, `doesn't`, `can't`, `won't`, `it's` | do not, does not, cannot, will not, it is |

## Technical Names

Use one term per concept across Kithara docs:

- Workspace terms: `crate`, `workspace`, `doctest`, `nextest`, `flash`, `ratchet`, `baseline`, `xtask`, `just`.
- Domain terms: `PCM`, `HLS`, `ABR`, `DRM`, `DSP`, `EQ`, `BPM`, `SIMD`, `FFI`, `WASM`, `USDT`, `RTSan`, `Miri`, `bufpool`.
- Approved verbs for Kithara workflows: `build`, `check`, `format`, `install`, `lint`, `load`, `pin`, `push`, `read`, `run`, `scan`, `stage`, `stop`, `test`, `write`.

## Scope And Enforcement

- `just lint style --check doc_ste` checks tracked Markdown, `docs/rules/**/*.mdc`, and `xtask/src/release/app-readme.txt`.
- `just lint style --check doc_size` enforces byte budgets from `.config/style/thresholds.toml`.
- `just lint style --check non_english_text` rejects Cyrillic in tracked text, including `.ron` and `.txt` assets.
- `just lint style --check comment_hygiene` caps Rust doc blocks at 12 prose lines.
- Apply these rules when you write or edit Rust `///` doc comments.
- Wrap unapproved example words in backticks when you document the rule itself.
