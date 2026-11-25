# ferrocrawl design

This is a condensed form of `PROMPT.md` §3, the source of truth for architecture.

## Layers

`fc-core` holds domain types, errors, config structs and the `Clock` seam. It does no I/O.
`fc-wire` translates Firecrawl wire DTOs into those domain types. The service crates depend
only on the layers below them, and the binary `ferrocrawl` composes everything (CLI, `serve`,
`mcp`, `doctor`, config loading).

## Dependency diagram

`cargo xtask deps` enforces this diagram (the source is `xtask/src/deps.rs`). Any edge not
listed fails CI. Every crate may also dev-depend on `fc-testkit` and (for tests only) `fc-wire`.

```text
fc-core          ← (nothing)
fc-wire          ← fc-core
fc-pii           ← fc-core
fc-policy        ← fc-core
fc-extract       ← fc-core
fc-adblock       ← fc-core
fc-store         ← fc-core
fc-testkit       ← fc-core
fc-docparse      ← fc-core, fc-extract
fc-net           ← fc-core, fc-policy
fc-egress        ← fc-core, fc-policy, fc-net
fc-media         ← fc-core, fc-net
fc-llm           ← fc-core, fc-net
fc-browser       ← fc-core, fc-policy, fc-adblock, fc-extract
fc-search        ← fc-core, fc-net, fc-policy, fc-extract
fc-crawl         ← fc-core, fc-policy, fc-net, fc-extract, fc-store
fc-index         ← fc-core, fc-net, fc-docparse
fc-tools         ← fc-core, fc-net
fc-jobs          ← fc-core, fc-net, fc-store
fc-scrape        ← fc-core, fc-policy, fc-net, fc-extract, fc-docparse, fc-pii, fc-browser,
                   fc-adblock, fc-media, fc-llm, fc-store
fc-interact      ← fc-core, fc-policy, fc-browser, fc-llm, fc-store
fc-agent         ← fc-core, fc-llm, fc-store, fc-jobs
fc-monitor       ← fc-core, fc-llm, fc-store, fc-jobs
fc-mcp           ← fc-core, fc-wire
fc-service       ← fc-core
ferrocrawl-menubar (bin) ← fc-core, fc-service
fc-server        ← all service crates
ferrocrawl (bin) ← everything
```

**Orchestration across crates goes through traits defined in `fc-core`, never through crate
internals.** The orchestrators are `fc-scrape`, `fc-crawl`, `fc-agent` and `fc-monitor`.

- The traits are `Engine`, `SearchProvider`, `LlmClient`, `JobStore`, `Sandbox` and
  `Clock`, added as their milestones land.
- An orchestrator needing a peer capability depends on the trait. For example, `fc-agent`
  scrapes through a scrape-service trait, not by depending on `fc-scrape`.
- This keeps the graph acyclic.

## Contract tooling

- **Pins:** `spec/pins.toml` pins upstream files at an immutable firecrawl-docs commit.
  `cargo xtask fetch-spec` downloads them into `spec/raw/` and verifies their SHA-256
  (ADR 0002).
- **Validation:** `fc-testkit::assert_conforms` validates responses against the pinned
  OpenAPI schemas, through an OpenAPI 3.0 → JSON Schema shim that fails closed.
- **Parity:** `cargo xtask parity` derives `docs/PARITY.md`. A status counts only when its
  `parity.toml` entry names an existing test.
- **Captured clients:** `tests/compat/capture.sh` records the pinned SDKs' requests into
  `fixtures/wire/`, and those requests must parse.

## Schema-aware merging (`fc-llm`, M11)

The code is
`crates/fc-llm/src/merge.rs` (merging), `schema.rs` (`$ref` policy, relaxation, navigation) and
`extract.rs` (the pipeline that feeds it). Each policy below names the test that pins it.

### Why merging exists

A page can be larger than the model's context, and `/v2/extract` takes several URLs. So an
extraction is many model calls, one per chunk of each source, and each call sees only part of
the evidence. Merging turns those partial results into one value that is judged against the
caller's schema **as a whole**.

### Pipeline

1. **Check and compile the schema** (`CompiledSchema::compile`). The `$ref` policy is applied
   here, before any model call.
2. **Chunk** each source under `llm.max_context_tokens` (`chunk_text`). Chunks are contiguous
   slices that reproduce the source exactly; at most `max_chunks` are processed per request,
   and the rest are reported in a warning.
3. **Extract one fragment per chunk** against the **relaxed** schema: the caller's schema with
   `required`, `minItems`, `uniqueItems`, `minProperties`, `minContains` and `dependentRequired`
   removed everywhere. A chunk is allowed to know only part of the answer, so it is never
   pushed to invent the rest. Types, enums, formats and patterns still apply per chunk, and a
   chunk that violates them goes through the repair loop. `null` placeholders are dropped
   wherever the schema does not accept `null`: a model writing `"email": null` means "not
   stated".
4. **Merge** the fragments (`merge_fragments`), in source order: URL order as given by the
   caller, then chunk order.
5. **Validate the merged value** against the caller's full schema.

A fragment is `{value, source: {url, chunk}, confidence}`. The confidence is the number the
model reports alongside its data (`{"data": ..., "confidence": 0..1}`), clamped to `0..=1`;
`0.5` when the model gives none.

Merging itself is pure and deterministic: no model call and no I/O. The same fragments always
produce the same result.

### Policies

**Objects** merge member by member, in first-seen key order. Each member is merged with the
sub-schema found for it (`properties`, then `additionalProperties`; `allOf` members and local
`$ref`s are followed).

**Conflicting scalar values.** When fragments give different values for the same location, the
candidate with the **highest confidence** wins. **Ties are broken by source order**: the
earliest URL, then the earliest chunk. Numbers are compared by value, so `1` and `1.0` agree.
`null` never competes with a real value. A value and a differently shaped value (a string in
one fragment, an object in another) are resolved the same way, as whole values. Every
disagreement is recorded as a `Conflict {path, chosen, rejected}`, where `rejected` holds the
strongest candidate for each other distinct value. With `showSources`, conflicts are written
into `sources` under `x-ferrocrawl-conflicts`.
*Tests:* `conflicting_scalars_prefer_the_highest_confidence`,
`scalar_ties_are_broken_by_source_order`, `conflicts_are_recorded_in_sources`.

**Array item identity.** Arrays are merged as unions, so the question is when two items are the
same item.

- **Declared key.** If the array schema, or its `items` schema, carries `x-ferrocrawl-key` (one
  property name, or a list of names for a composite key), items with equal key values are the
  same record and are merged member by member, with the scalar policy applied inside. Key
  values are compared after normalization (below). An item missing any key property falls back
  to the content hash.
- **Normalized content hash.** Without a declared key, identity is a SHA-256 of the item's
  canonical form: object keys sorted, empty members (`null`, `""`, `[]`, `{}`) dropped, strings
  case-folded with whitespace collapsed, integral floats written as integers. Items that are
  equal in this sense collapse to one, spelled as the highest-confidence fragment wrote it.
  This identity is a **multiset**: if one fragment lists the same value twice, both are kept
  (repeats inside a source are data), but the same value seen once in each of two fragments is
  one item.

Without a key, two *partial* descriptions of the same record (`{name}` in one chunk,
`{name, price}` in another) hash differently and stay separate. Declaring a key is how a caller
asks for records to be assembled across chunks and pages. The built-in `product` and `menu`
schemas declare keys for variants, sections, items and images.
*Tests:* `array_items_with_a_declared_key_merge_into_one_record`,
`composite_keys_identify_items`, `array_items_without_a_key_use_a_normalized_content_hash`,
`repeats_within_one_fragment_are_kept_but_not_multiplied_across_fragments`.

**Missing required properties.** After merging, the value is walked against the schema, and
every `required` property that is absent produces a warning naming its JSON pointer and marks
the result `partial`. Nothing is filled in: no defaults, no empty strings, no re-prompt asking
the model to "complete" the object. The result is returned as extracted.
*Tests:* `missing_required_properties_give_a_partial_result_and_a_warning`,
`missing_required_fields_are_reported_not_invented` (through the pipeline).

**Global constraints** are properties of the whole result, so they are applied to the merged
array and never to a chunk:

- `uniqueItems: true`: items with the same identity are collapsed, including repeats inside one
  fragment.
- `maxItems`: items beyond the limit are dropped in source order, with a warning.
- `minItems`: if the merged array is still too short, the result is `partial` with a warning.
  It is never padded.

*Tests:* `min_items_applies_to_the_merged_array`, `unique_items_applies_to_the_merged_array`,
`max_items_trims_the_merged_array_with_a_warning`.

**Provenance.** For every array item (a record) and every scalar, the merger records the JSON
pointer in the merged result and every `{url, chunk}` that contributed to it, in source order.
With `showSources`, `sources` maps each pointer to the list of contributing URLs.
*Tests:* `provenance_records_url_and_chunk_per_record`,
`chunks_and_urls_are_merged_with_provenance` (through the pipeline).

**Final validation.** The merged value is validated against the caller's original schema, with
every constraint restored. Per-chunk validity does not imply merged validity: two chunks can
each satisfy a `not`/`oneOf`/`dependentRequired` rule that their union breaks. A failure sets
`valid = false` and `partial = true`, lists the violations (instance values masked, so they are
safe to log under zero data retention) and adds a warning. The value is still returned.
*Test:* `the_final_merged_result_is_validated_against_the_schema`.

**`$ref`.** A schema may reference only local targets (`#`, `#/pointer`, `#anchor`) and
documents on an operator allowlist (`RefPolicy::allow`), which are supplied in memory at
startup. Nothing is ever fetched. This is enforced twice: a keyword-aware scan rejects any other
`$ref`/`$dynamicRef`/`$recursiveRef` before compilation, and the validator is built with a
retriever that can serve only allowlisted documents, which also stops references the scan does
not look at (a custom `$schema`, for example). Schemas are capped at 256 KiB and 64 levels of
nesting. Local pointer references are followed when merging, so keys and constraints declared
under `$defs` take effect.
*Tests:* `local_refs_guide_the_merge_and_remote_refs_are_refused`,
`remote_refs_are_rejected_before_compilation`, `allowlisted_refs_resolve_from_memory`,
`the_retriever_refuses_what_the_scan_cannot_see`,
`a_schema_ref_to_a_remote_url_is_never_fetched` (a wiremock server that must receive no request).

### What the caller receives

`Extraction { data, valid, partial, warnings, sources, conflicts, provenance, usage }`.

- `valid`: `data` validates against the full schema (always true without a schema).
- `partial`: something asked for is missing (a required property, `minItems`), the value is
  invalid, or part of the content was not examined (chunk budget, or a chunk whose output
  stayed unusable after the allowed repairs).
- `warnings`: human-readable, joined into the wire `warning` field.

### Limits of this design

- **Confidence is per fragment**, not per field, and it is the model's own estimate. It orders
  disagreeing sources; it is not a probability.
- **Schema navigation is deliberately shallow.** `properties`, `items`, `additionalProperties`,
  `allOf` and local pointer `$ref`s are followed. Sub-schemas reachable only through
  `anyOf`/`oneOf`/`if`, `prefixItems`, `$anchor` or an allowlisted document are treated as
  unknown: such values still merge, structurally, with content-hash identity, and final
  validation still applies in full.
- **The chunk budget is filled in source order**, so with many large sources the later ones may
  go unexamined; the warning says how many parts were left out.
- **The shape of `sources` is ferrocrawl's own.** The pinned contract says only that `sources`
  exists when `showSources` is set.
