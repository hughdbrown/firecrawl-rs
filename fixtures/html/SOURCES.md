# HTML fixture sources

Every page in this directory was written by hand for ferrocrawl. No content was copied from
the web: the people, organizations, products, places and quotations are invented, and any
resemblance to real ones is accidental. The minified-looking script in `spa-shell.html` is
generated filler, not third-party code.

**License:** the same as the repository (MIT OR Apache-2.0).

## Layout

- `NAME.html` is the page as it would be fetched. Most are UTF-8. Three are stored in their
  declared legacy encoding, with the real encoded bytes:
  - `windows-1252.html`: `<meta charset="windows-1252">`;
  - `shift-jis.html`: `<meta charset="Shift_JIS">`;
  - `latin1-http-equiv.html`: `<meta http-equiv="Content-Type" content="...; charset=ISO-8859-1">`.
- `NAME.expect.toml` holds the semantic expectations that `crates/fc-extract/tests/corpus.rs`
  checks (with `onlyMainContent = true`):
  - `url`: the page URL to resolve against;
  - `must_contain`: strings that must survive in the Markdown;
  - `must_not_contain`: boilerplate that must be gone;
  - optional `title`, `language`, `links_include` and `client_rendered`.

The > 1 MB page is generated at test time (`large_page` in `corpus.rs`), not committed.

## Coverage

| Fixture | Exercises |
|---|---|
| `article-only` | main content in `<article>` with no `<main>`, column chrome around it |
| `base-href` | `<base href>` resolution of links, images and canonical |
| `blockquotes` | nested blockquotes |
| `blog-article` | blog post with site header/nav, article header/footer, sidebar, share links |
| `changelog` | many `h2` sections, lists, inline code, `<hr>` |
| `definition-list` | `<dl>` and a span-based "definition-ish" layout |
| `div-only` | a page built only from `<div>`s with id/class chrome |
| `docs-code` | docs page, fenced code in Rust (`language-rust`) and Python (`lang-python`) |
| `embeds` | `iframe`, `svg`, `canvas`, `object`, `embed` removal |
| `empty` | an empty `<body>` |
| `escaping` | `*`, `_`, `<`, `>`, `\|`, brackets, backticks, line-start `#` and `-` |
| `faq-details` | `<details>` / `<summary>` |
| `forms` | forms, hidden inputs, a search form in the header |
| `forum-thread` | posts labelled `comment`: the heuristic fails, readability fallback wins |
| `headings` | `h1`–`h6`, inline markup in headings |
| `images-srcset` | `srcset`, `<picture>`, `data:` URIs, lazy `data-src`, `og:image` |
| `js-mailto-links` | `javascript:`, `mailto:`, `tel:`, `data:` links |
| `latin1-http-equiv` | ISO-8859-1 declared via `http-equiv` |
| `layout-table` | 1990s table layout with a nested data table |
| `listing-page` | index of several `<article>` teasers (no single main article) |
| `malformed` | unclosed and misnested tags, an unclosed `<a>` swallowing the page |
| `nested-lists` | three levels of `ul`/`ol`, `<ol start>` |
| `news-boilerplate` | cookie banner, ads, nav, share, related links, comments, newsletter, paywall modal |
| `noscript-enable-js` | `<noscript>` "enable JavaScript" on an app shell |
| `press-release` | ARIA `banner`/`main`/`contentinfo` roles, `og:locale:alternate`, canonical |
| `product-page` | e-commerce product with gallery, price, spec table, dropdowns, related products |
| `recipe-landing` | cookie dialog, ad container, recipe comments, JSON-LD |
| `relative-links` | `./`, `../`, `/`, `//`, query strings, fragments, duplicates |
| `rtl-arabic` | Arabic, `dir="rtl"` |
| `rtl-hebrew` | Hebrew, `dir="rtl"`, mixed-direction text |
| `shift-jis` | Shift_JIS bytes, Japanese |
| `spa-shell` | empty `#root`, large inline script bundle |
| `ssr-app` | server-rendered `#__next` with `__NEXT_DATA__` (must *not* look client-rendered) |
| `tutorial-shell` | `language-shell`/`language-bash` blocks, plain `<pre>` |
| `wiki-tables` | tables with caption, header row and `colspan`; a headerless table |
| `windows-1252` | windows-1252 bytes: curly quotes, guillemets, euro sign, NBSP |
