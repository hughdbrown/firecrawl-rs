# ADR 0003: Main-content extraction is a boilerplate heuristic with a readability fallback

- **Status:** accepted (2026-11-20)
- **Context:** PROMPT.md M3 (pipeline steps 4–5), §2.1 `onlyMainContent`

## Context

`onlyMainContent` (default `true`) asks for the page's main content without navigation,
banners, sidebars, ads, cookie notices, share widgets, related links or comments. The pipeline
measures the raw DOM first (metadata, links, images, the client-rendered signal) and only then
selects and cleans, so whatever selection does cannot lose metadata or links.

Two approaches were compared in a spike over the fixture corpus (`fixtures/html/`, 36 pages):

- **(a) Heuristic.** Remove boilerplate, then pick a root:
  - *structural* removal: `nav`, `dialog`, `select`/`datalist`; `header`, `footer` and `aside`
    outside `<main>`/`<article>`; ARIA roles `navigation`, `search`, `dialog`,
    `alertdialog`, plus `banner`, `contentinfo`, `complementary` outside `<main>`/`<article>`;
  - *token* removal: an element whose class or id contains a boilerplate word after splitting
    on `-`, `_` and spaces. *Strong* words apply everywhere (sidebar, cookie, consent, gdpr,
    advert, ad, ads, sponsor, promo, newsletter, subscribe, share, social, related, comment(s),
    breadcrumb(s), popup, modal, overlay, pagination, pager). *Weak* words apply only outside
    `<main>`/`<article>`, where they don't label the article's own header (header, footer,
    menu, nav, navbar, navigation, banner, masthead, topbar, toolbar, widget);
  - *protection:* ancestors of `<main>`/`<article>`/`[role=main]` are never removed; code
    inside `pre`/`code` is never inspected (highlighters emit `hljs-comment`); a token match
    holding more than 60% of the body text is kept (a mislabelled wrapper, not chrome);
  - *root:* the largest surviving `<main>`/`<article>`/`[role=main]` if it holds at least 50% of
    the remaining text, else `<body>`.
- **(b) Readability.** `dom_smoothie` 0.19 (a Readability.js port), default config.

Both outputs then go through the same cleaner (script/style/iframe/svg/... removal, absolute
URLs) and the same Markdown converter.

## Decision

Ship **(a) with (b) as a fallback**: run the heuristic; only when it keeps less than 20% of the
body's visible text, also run readability and use its result if it holds more text than the
heuristic's. Readability drops the article headline (it treats it as a duplicate of `<title>`),
so the fallback restores the page's first `<h1>` when the article doesn't contain it.

When `onlyMainContent` is false, the whole `<body>` is kept (still cleaned). When
`includeTags` is non-empty, only the topmost matches are kept and the heuristic is skipped:
the caller said exactly what they want.

## Measurements

Produced by `cargo run -p fc-extract --example main_content_spike`. *Kept* is the fraction of
`must_contain` strings present in the Markdown; *removed* is the fraction of
`must_not_contain` strings absent.

| fixture | heuristic kept | heuristic removed | readability kept | readability removed | combined kept | combined removed |
|---|---|---|---|---|---|---|
| article-only | 4/4 | 4/4 | 3/4 | 1/4 | 4/4 | 4/4 |
| base-href | 5/5 | 0/0 | 5/5 | 0/0 | 5/5 | 0/0 |
| blockquotes | 5/5 | 2/2 | 1/5 | 2/2 | 5/5 | 2/2 |
| blog-article | 6/6 | 7/7 | 5/6 | 7/7 | 6/6 | 7/7 |
| changelog | 9/9 | 1/1 | 8/9 | 1/1 | 9/9 | 1/1 |
| definition-list | 6/6 | 1/1 | 5/6 | 1/1 | 6/6 | 1/1 |
| div-only | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 |
| docs-code | 7/7 | 4/4 | 3/7 | 4/4 | 7/7 | 4/4 |
| embeds | 3/3 | 7/7 | 3/3 | 7/7 | 3/3 | 7/7 |
| empty | 0/0 | 0/0 | 0/0 | 0/0 | 0/0 | 0/0 |
| escaping | 7/7 | 0/0 | 7/7 | 0/0 | 7/7 | 0/0 |
| faq-details | 5/5 | 3/3 | 5/5 | 3/3 | 5/5 | 3/3 |
| forms | 5/5 | 3/3 | 4/5 | 3/3 | 5/5 | 3/3 |
| forum-thread | 1/4 | 0/2 | 3/4 | 2/2 | 4/4 | 2/2 |
| headings | 7/7 | 0/0 | 7/7 | 0/0 | 7/7 | 0/0 |
| images-srcset | 5/5 | 2/2 | 4/5 | 2/2 | 5/5 | 2/2 |
| js-mailto-links | 5/5 | 3/3 | 4/5 | 3/3 | 5/5 | 3/3 |
| latin1-http-equiv | 3/3 | 0/0 | 2/3 | 0/0 | 3/3 | 0/0 |
| layout-table | 4/4 | 2/2 | 4/4 | 0/2 | 4/4 | 2/2 |
| listing-page | 4/4 | 2/2 | 4/4 | 2/2 | 4/4 | 2/2 |
| malformed | 5/5 | 0/0 | 5/5 | 0/0 | 5/5 | 0/0 |
| nested-lists | 4/4 | 0/0 | 3/4 | 0/0 | 4/4 | 0/0 |
| news-boilerplate | 5/5 | 15/15 | 4/5 | 12/15 | 5/5 | 15/15 |
| noscript-enable-js | 0/0 | 2/2 | 0/0 | 2/2 | 0/0 | 2/2 |
| press-release | 5/5 | 2/2 | 4/5 | 1/2 | 5/5 | 2/2 |
| product-page | 8/8 | 6/6 | 5/8 | 6/6 | 8/8 | 6/6 |
| recipe-landing | 7/7 | 5/5 | 6/7 | 4/5 | 7/7 | 5/5 |
| relative-links | 5/5 | 0/0 | 5/5 | 0/0 | 5/5 | 0/0 |
| rtl-arabic | 3/3 | 2/2 | 2/3 | 2/2 | 3/3 | 2/2 |
| rtl-hebrew | 3/3 | 1/1 | 2/3 | 1/1 | 3/3 | 1/1 |
| shift-jis | 3/3 | 2/2 | 2/3 | 2/2 | 3/3 | 2/2 |
| spa-shell | 0/0 | 3/3 | 0/0 | 3/3 | 0/0 | 3/3 |
| ssr-app | 5/5 | 3/3 | 4/5 | 2/3 | 5/5 | 3/3 |
| tutorial-shell | 5/5 | 1/1 | 2/5 | 1/1 | 5/5 | 1/1 |
| wiki-tables | 9/9 | 3/3 | 8/9 | 2/3 | 9/9 | 3/3 |
| windows-1252 | 4/4 | 2/2 | 4/4 | 2/2 | 4/4 | 2/2 |
| **total** | **165/168 (98.2%)** | **91/93 (97.8%)** | **136/168 (81.0%)** | **81/93 (87.1%)** | **168/168 (100.0%)** | **93/93 (100.0%)** |

What readability loses, by cause:

- **The headline.** Readability removes the `<h1>` that repeats the title (every `# Title`
  assertion fails).
- **Code-block languages.** It strips classes, so `language-rust` is gone before the Markdown
  converter sees it (`docs-code`, `tutorial-shell`).
- **Structure.** It flattens the outer level of a nested blockquote (`blockquotes`).
- **Boilerplate it keeps.** In-article ads and "Related stories" (`news-boilerplate`), the
  navigation cell of a layout table (`layout-table`) and the `role="contentinfo"` footer
  (`press-release`).

What the heuristic loses: pages whose real content carries a boilerplate class. On
`forum-thread`, every post is `class="comment"`. Readability scores those posts as content
(its "maybe a candidate" rule accepts `comment-body`), which is exactly the case the fallback
covers.

**Caveat:** the corpus was written by the same engineer who wrote the heuristic. A 100% score
says that the heuristic handles the patterns we thought to write down, not that it generalizes.
The numbers support the *relative* decision: readability's losses are systematic (headline,
code languages) and would recur on real pages. The thresholds (60% token protection, 50%
container share, 20% fallback trigger) are judgment calls, not fitted values. They should be
revisited when the M4 fixture server and real-page parity runs exist. New failure cases belong
in `fixtures/html/` with expectations, so the table above stays reproducible.

## Alternatives considered

- **Readability only.** It's simpler and well known, but loses 19% of required content on
  this corpus, mostly for structural reasons we can't configure away. We could preserve
  classes and re-insert the headline, but readability would still keep in-article ads and
  related-link blocks.
- **Readability first, heuristic as fallback.** It inherits readability's systematic losses on
  every page, in exchange for a gain only on unusual pages.
- **Firecrawl's selector list verbatim** (remove `header`, `footer`, `nav`, `aside`, `.sidebar`,
  `.ad`, `.social`, ... everywhere, protect `#main`). This is close to (a), but removing
  `header`/`footer` inside articles drops headlines and bylines. Exact class matching misses
  `cookie-banner`, `ad-slot` and `share-buttons`, which (a) catches by word-splitting.
- **A text-density scorer of our own** (Boilerpipe/jusText style). It's more general, but
  harder to predict and explain. We'll reconsider it if real-page parity runs show the token
  lists don't scale.
