//! Golden tests: exact expected Markdown for the constructs the converter must get right.

#![expect(clippy::unwrap_used, reason = "test helpers fail loudly on bad input")]

use fc_extract::{ExtractOptions, clean_html, to_markdown};
use url::Url;

fn whole_page(html: &str) -> String {
    let url = Url::parse("https://golden.ferrocrawl.test/docs/page.html").unwrap();
    let opts = ExtractOptions {
        only_main_content: false,
        ..ExtractOptions::default()
    };
    to_markdown(&clean_html(html, &url, &opts).unwrap())
}

#[test]
fn gfm_table_with_header_row_and_colspan() {
    let html = "<table>\
        <thead><tr><th>Name</th><th>Kind</th><th>Since</th></tr></thead>\
        <tbody>\
        <tr><td>alpha</td><td><code>u8</code></td><td>1.0</td></tr>\
        <tr><td>beta</td><td colspan=\"2\">removed</td></tr>\
        <tr><th>gamma</th><td>a | b</td><td>2.1</td></tr>\
        </tbody></table>";
    assert_eq!(
        whole_page(html),
        "| Name  | Kind    | Since |\n\
         | ----- | ------- | ----- |\n\
         | alpha | `u8`    | 1.0   |\n\
         | beta  | removed |       |\n\
         | gamma | a \\| b  | 2.1   |"
    );
}

#[test]
fn fenced_code_with_language() {
    let html = "<p>Example:</p>\
        <pre><code class=\"language-rust\">fn add(a: u32, b: u32) -&gt; u32 {\n    a + b\n}\n</code></pre>\
        <pre class=\"lang-python\"><code>print(&quot;```&quot;)</code></pre>\
        <pre><code>no language</code></pre>";
    assert_eq!(
        whole_page(html),
        "Example:\n\n\
         ```rust\nfn add(a: u32, b: u32) -> u32 {\n    a + b\n}\n```\n\n\
         ````python\nprint(\"```\")\n````\n\n\
         ```\nno language\n```"
    );
}

#[test]
fn nested_lists() {
    let html = "<ul><li>fruit<ul><li>apple</li><li>pear<ol><li>conference</li><li>comice</li></ol></li></ul></li>\
        <li>veg</li></ul><ol><li>first</li><li>second<ul><li>detail</li></ul></li></ol>";
    assert_eq!(
        whole_page(html),
        "- fruit\n  - apple\n  - pear\n    1. conference\n    2. comice\n- veg\n\n\
         1. first\n2. second\n   - detail"
    );
}

#[test]
fn escaping_of_special_characters() {
    let html = "<p>2 * 3 = 6, snake_case, a &lt;b&gt; c, x | y, [brackets], `tick`</p>\
        <p># not a heading</p><p>1. not a list</p><p>Code: <code>*_&lt;|&gt;_*</code></p>";
    assert_eq!(
        whole_page(html),
        "2 \\* 3 = 6, snake\\_case, a \\<b> c, x | y, \\[brackets\\], \\`tick\\`\n\n\
         \\# not a heading\n\n\
         1\\. not a list\n\n\
         Code: `*_<|>_*`"
    );
}

#[test]
fn links_and_images_are_absolute() {
    let html = "<head><base href=\"/assets/\"></head><body>\
        <p><a href=\"guide.html\">Guide</a>, <a href=\"/root\">root</a>, \
        <a href=\"https://other.test/x?y=1\">other</a>, <a href=\"#frag\">frag</a>.</p>\
        <p><img src=\"logo.png\" alt=\"Logo\"> <img src=\"../up.png\" alt=\"Up\" title=\"Up one\"></p></body>";
    assert_eq!(
        whole_page(html),
        "[Guide](https://golden.ferrocrawl.test/assets/guide.html), \
         [root](https://golden.ferrocrawl.test/root), [other](https://other.test/x?y=1), \
         [frag](https://golden.ferrocrawl.test/assets/#frag).\n\n\
         ![Logo](https://golden.ferrocrawl.test/assets/logo.png) \
         ![Up](https://golden.ferrocrawl.test/up.png \"Up one\")"
    );
}

#[test]
fn unicode_and_rtl_text() {
    let html = "<h1>مرحبا بالعالم</h1>\
        <p dir=\"rtl\">שלום, עולם! (גרסה 2)</p>\
        <p>Ελληνικά, 日本語, emoji \u{1f980}, combining e\u{301}, nbsp:a\u{a0}b</p>\
        <ul><li>قائمة</li><li>רשימה</li></ul>";
    assert_eq!(
        whole_page(html),
        "# مرحبا بالعالم\n\n\
         שלום, עולם! (גרסה 2)\n\n\
         Ελληνικά, 日本語, emoji \u{1f980}, combining e\u{301}, nbsp:a\u{a0}b\n\n\
         - قائمة\n- רשימה"
    );
}
