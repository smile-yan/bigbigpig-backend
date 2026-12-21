//! Markdown → HTML pipeline.
//!
//! The Go baseline renders with goldmark (GFM + Linkify + Typographer,
//! `html.WithUnsafe()`) and then rewrites the output with
//! `utils/markdown.go::postProcessHTML`. The classes added by that pass are a
//! front-end contract, so comrak's output is normalized to goldmark's spelling
//! and then run through the exact same post-processing.
//!
//! Approved differences from the golden fixtures (semantically identical HTML,
//! see `docs/compatibility-decisions.md`):
//! - comrak writes smart punctuation as UTF-8 (`“”‘’–…`); goldmark writes HTML
//!   entities (`&ldquo;` …). They render identically.
//! - goldmark's Typographer applies an `'twas`/`'em`/`'net` heuristic that turns
//!   an opening single quote before t/e/n/l into a closing quote; comrak uses
//!   the standard CommonMark smart-quote rules. Both are typographic quotes.
//! - comrak self-closes `<br />`, `<hr />` and checkbox inputs; goldmark does
//!   not. These are normalized to goldmark's spelling.
//! - comrak omits `title=""` for `![alt](url "")`; it is preserved with a
//!   sentinel before parsing, so the output is byte-identical.

use std::sync::OnceLock;

use regex::Regex;

/// Render Markdown exactly like `utils.MarkdownToHTML`.
pub fn render(markdown: &str) -> String {
    let markdown = preserve_empty_image_titles(markdown);
    let (markdown, protected_svgs) = preserve_svg_blocks(&markdown);
    let html = render_comrak(&markdown);
    // The sentinel only exists until here; in code spans/raw HTML the
    // surrounding quote entities are already correct, so dropping it restores
    // the original text.
    let html = post_process(&html).replace(empty_title_sentinel(), "");
    restore_svg_blocks(&html, &protected_svgs)
}

struct ProtectedSvg {
    token: String,
    svg: String,
}

/// CommonMark HTML blocks (type 6/7) end at the first blank line. Inline SVG
/// diagrams routinely use blank lines between groups of shapes; once the HTML
/// block ends, the indented shapes that follow are parsed as indented code
/// blocks (`<pre><code>`) or paragraphs (`<p>`). The browser's HTML5 parser
/// ejects `<pre>`/`<p>` from the SVG namespace, so the diagram fails to render.
/// Pull block-level `<svg>...</svg>` spans out before parsing and restore them
/// verbatim afterwards (which also shields them from `post_process` regexes).
fn preserve_svg_blocks(markdown: &str) -> (String, Vec<ProtectedSvg>) {
    use rand::RngExt;

    let mut spans = Vec::new();
    let mut fence: Option<Fence> = None;
    let mut offset = 0;

    for line_with_ending in markdown.split_inclusive('\n') {
        let line = line_with_ending
            .strip_suffix("\r\n")
            .or_else(|| line_with_ending.strip_suffix('\n'))
            .unwrap_or(line_with_ending);

        if let Some(active) = fence {
            if is_closing_fence(line, active) {
                fence = None;
            }
        } else if let Some(opening) = parse_fence_marker(line) {
            fence = Some(opening);
        } else if let Some(lt) = svg_open_on_line(line) {
            let start = offset + lt;
            if let Some(end) = find_svg_end(markdown, start) {
                spans.push((start, end));
            }
        }

        offset += line_with_ending.len();
    }

    if spans.is_empty() {
        return (markdown.to_owned(), Vec::new());
    }

    let mut protected = Vec::with_capacity(spans.len());
    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0;
    for (index, (start, end)) in spans.into_iter().enumerate() {
        // Keep CRLF normalization identical to comrak's raw HTML output.
        let svg = markdown[start..end].replace("\r\n", "\n");
        // Pure alphanumeric token: no `*`/`_` (emphasis), `--`/`...` (smart
        // punctuation), `<`/`&` (HTML/entities) or URL-like text (linkify).
        let token = format!(
            "SMILEYANSVGBLOCK{index}{:016x}END",
            rand::rng().random::<u64>()
        );
        out.push_str(&markdown[cursor..start]);
        out.push_str("\n\n");
        out.push_str(&token);
        out.push_str("\n\n");
        cursor = end;
        protected.push(ProtectedSvg { token, svg });
    }
    out.push_str(&markdown[cursor..]);
    (out, protected)
}

fn restore_svg_blocks(html: &str, protected: &[ProtectedSvg]) -> String {
    if protected.is_empty() {
        return html.to_owned();
    }
    let mut out = html.to_owned();
    for item in protected {
        let paragraph = format!(r#"<p class="article-p">{}</p>"#, item.token);
        if out.contains(&paragraph) {
            out = out.replace(&paragraph, &item.svg);
        } else {
            out = out.replace(&item.token, &item.svg);
        }
    }
    out
}

#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    len: usize,
}

fn parse_fence_marker(line: &str) -> Option<Fence> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < 3 && i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    let marker = *bytes.get(i)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == marker {
        i += 1;
    }
    if i - start < 3 || (marker == b'`' && line[i..].contains('`')) {
        return None;
    }
    Some(Fence {
        marker,
        len: i - start,
    })
}

fn is_closing_fence(line: &str, fence: Fence) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < 3 && i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == fence.marker {
        i += 1;
    }
    i - start >= fence.len && line[i..].trim().is_empty()
}

/// Byte offset of `<svg` when it starts a line (allowing up to 3 spaces, just
/// like CommonMark HTML blocks; 4+ spaces is an indented code block).
fn svg_open_on_line(line: &str) -> Option<usize> {
    let lt = line.len() - line.trim_start_matches(' ').len();
    if lt > 3 {
        return None;
    }
    match scan_markup_tag(line, lt) {
        Some((TagKind::Open { .. }, _)) => Some(lt),
        _ => None,
    }
}

fn find_svg_end(markdown: &str, open_start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut cursor = open_start;
    while let Some(lt_rel) = markdown[cursor..].find('<') {
        let lt = cursor + lt_rel;
        let Some((kind, end)) = scan_markup_tag(markdown, lt) else {
            cursor = lt + 1;
            continue;
        };
        match kind {
            TagKind::Open {
                self_closing: false,
            } => depth += 1,
            TagKind::Open { self_closing: true } | TagKind::Other => {}
            TagKind::Close => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(end);
                }
            }
        }
        cursor = end;
    }
    None
}

#[derive(Debug, PartialEq)]
enum TagKind {
    Open { self_closing: bool },
    Close,
    Other,
}

fn scan_markup_tag(src: &str, lt: usize) -> Option<(TagKind, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(lt) != Some(&b'<') {
        return None;
    }
    let rest = &src[lt..];
    if let Some(after) = rest.strip_prefix("<!--") {
        return Some((TagKind::Other, lt + after.find("-->")? + 3));
    }
    if let Some(after) = rest.strip_prefix("<![CDATA[") {
        return Some((TagKind::Other, lt + after.find("]]>")? + 3));
    }
    if let Some(after) = rest.strip_prefix("<?") {
        return Some((TagKind::Other, lt + after.find("?>")? + 2));
    }
    if rest.starts_with("<!") {
        return Some((TagKind::Other, lt + rest.find('>')? + 1));
    }

    let mut i = lt + 1;
    let mut is_close = false;
    if bytes.get(i) == Some(&b'/') {
        is_close = true;
        i += 1;
    }
    while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
        i += 1;
    }
    let name_start = i;
    while bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
    {
        i += 1;
    }
    if name_start == i {
        return None;
    }
    let name = &src[name_start..i];

    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let mut j = i;
            while j > name_start && bytes[j - 1].is_ascii_whitespace() {
                j -= 1;
            }
            let self_closing = !is_close && j > name_start && bytes[j - 1] == b'/';
            let kind = if !name.eq_ignore_ascii_case("svg") {
                TagKind::Other
            } else if is_close {
                TagKind::Close
            } else {
                TagKind::Open { self_closing }
            };
            return Some((kind, i + 1));
        }
        i += 1;
    }
    None
}

/// comrak's AST cannot distinguish `![alt](url)` from `![alt](url "")`; it
/// omits the `title` attribute in both cases. goldmark keeps `title=""`, and
/// the Go post-processing then does **not** turn such an image into a
/// `<figure>`. Add a sentinel title in the source so comrak emits an
/// attribute; the sentinel is removed after post-processing.
fn preserve_empty_image_titles(markdown: &str) -> String {
    static RE_EMPTY_TITLE: OnceLock<Regex> = OnceLock::new();
    let re = RE_EMPTY_TITLE
        .get_or_init(|| Regex::new(r#"(!\[[^\]]*\]\([^()\s]+)\s+(?:""|'')\)"#).expect("regex"));
    let sentinel = empty_title_sentinel();

    re.replace_all(markdown, |captures: &regex::Captures| {
        format!("{} \"{sentinel}\")", &captures[1])
    })
    .into_owned()
}

fn empty_title_sentinel() -> &'static str {
    static SENTINEL: OnceLock<String> = OnceLock::new();
    SENTINEL.get_or_init(|| {
        use rand::RngExt;
        format!(
            "__smileyan_empty_image_title_{:016x}__",
            rand::rng().random::<u64>()
        )
    })
}

fn render_comrak(markdown: &str) -> String {
    let mut options = comrak::Options::default();
    options.extension.table = true;
    options.extension.strikethrough = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    // Chinese prose puts `**` right next to CJK punctuation and characters
    // (e.g. `。**下一句`), which CommonMark's flanking rules leave literal.
    options.extension.cjk_friendly_emphasis = true;
    // goldmark's Typographer extension.
    options.parse.smart = true;
    // goldmark's `html.WithUnsafe()`: raw HTML and SVG pass through.
    options.render.r#unsafe = true;
    // Not enabled in the Go pipeline: footnotes, wikilinks, math, tagfilter,
    // figure captions.
    comrak::markdown_to_html(markdown, &options)
}

/// Turn comrak's self-closing tags into goldmark's spelling. This runs before
/// `post_process`, whose regexes expect `<hr>`, `<input ...>` and `<img ...>`.
fn normalize_tags(html: &str) -> String {
    let mut html = html
        .replace("<br />", "<br>")
        .replace("<hr />", "<hr>")
        .replace(
            r#"<input type="checkbox" disabled="" />"#,
            r#"<input disabled="" type="checkbox">"#,
        )
        .replace(
            r#"<input type="checkbox" checked="" disabled="" />"#,
            r#"<input checked="" disabled="" type="checkbox">"#,
        );

    // Images that carry a title are not rewritten to <figure> by the Go
    // post-processing, so goldmark's non-self-closing spelling must be kept.
    static RE_IMG_TITLE: OnceLock<Regex> = OnceLock::new();
    let re_img_title =
        RE_IMG_TITLE.get_or_init(|| Regex::new(r#"<img([^>]*? title="[^"]*") />"#).expect("regex"));
    html = re_img_title.replace_all(&html, "<img$1>").into_owned();

    html
}

/// Port of `utils/markdown.go::postProcessHTML`, step order included.
fn post_process(html: &str) -> String {
    let html = normalize_tags(html);
    let html = replace_code_block(&html);

    static RE_IMG: OnceLock<Regex> = OnceLock::new();
    let re_img = RE_IMG.get_or_init(|| {
        Regex::new(r#"<img\s+src="([^"]+)"\s+alt="([^"]+)"\s*/?>"#).expect("regex")
    });
    let mut html = re_img
        .replace_all(
            &html,
            r#"<figure class="article-figure"><img class="article-image" src="$1" alt="$2"><figcaption class="article-figcaption">$2</figcaption></figure>"#,
        )
        .into_owned();

    for (from, to) in [
        ("<h1>", r#"<h1 class="article-h1">"#),
        ("<h2>", r#"<h2 class="article-h2">"#),
        ("<h3>", r#"<h3 class="article-h3">"#),
        ("<h4>", r#"<h4 class="article-h4">"#),
        ("<h5>", r#"<h5 class="article-h5">"#),
        ("<h6>", r#"<h6 class="article-h6">"#),
        ("<p>", r#"<p class="article-p">"#),
        ("<blockquote>", r#"<blockquote class="article-blockquote">"#),
        ("<ul>", r#"<ul class="article-list">"#),
        ("<ol>", r#"<ol class="article-list">"#),
        ("<li>", r#"<li class="article-list-item">"#),
        (
            "<a ",
            r#"<a class="article-link" target="_blank" rel="noopener noreferrer" "#,
        ),
    ] {
        html = html.replace(from, to);
    }

    html = remove_table_inline_styles(&html);

    for (from, to) in [
        ("<table>", r#"<table class="article-table">"#),
        ("<thead>", r#"<thead class="article-thead">"#),
        ("<tbody>", r#"<tbody class="article-tbody">"#),
        ("<tr>", r#"<tr class="article-tr">"#),
        ("<th>", r#"<th class="article-th">"#),
        ("<td>", r#"<td class="article-td">"#),
        ("<hr>", r#"<hr class="article-hr" />"#),
        ("<strong>", r#"<strong class="article-strong">"#),
        ("<em>", r#"<em class="article-em">"#),
    ] {
        html = html.replace(from, to);
    }

    html
}

fn replace_code_block(html: &str) -> String {
    static RE_LANG: OnceLock<Regex> = OnceLock::new();
    static RE_PLAIN: OnceLock<Regex> = OnceLock::new();

    let re_lang = RE_LANG.get_or_init(|| {
        Regex::new(r#"(?s)<pre><code class="language-([^"]+)">([\s\S]*?)</code></pre>"#)
            .expect("regex")
    });
    let html = re_lang.replace_all(
        html,
        r#"<pre class="language-$1 line-numbers"><code>$2</code></pre>"#,
    );
    let re_plain = RE_PLAIN
        .get_or_init(|| Regex::new(r#"(?s)<pre><code>([\s\S]*?)</code></pre>"#).expect("regex"));
    re_plain
        .replace_all(&html, r#"<pre class="line-numbers"><code>$1</code></pre>"#)
        .into_owned()
}

fn remove_table_inline_styles(html: &str) -> String {
    static RE_CLEAN: OnceLock<Regex> = OnceLock::new();
    static RE_TABLE_ATTR: OnceLock<Regex> = OnceLock::new();
    static RE_TABLE: OnceLock<Regex> = OnceLock::new();
    static RE_HEAD: OnceLock<Regex> = OnceLock::new();

    let re_clean = RE_CLEAN.get_or_init(|| {
        Regex::new(
            r#"<(thead|tbody|tr|th|td)(?:\s+(?:style|class| colspan| rowspan|[a-z-]+)="[^"]*")*>"#,
        )
        .expect("regex")
    });
    let html = re_clean.replace_all(html, "<$1>");
    let re_table_attr = RE_TABLE_ATTR.get_or_init(|| {
        Regex::new(r#"<table(?:\s+(?:style|class|[a-z-]+)="[^"]*")*>"#).expect("regex")
    });
    let html = re_table_attr.replace_all(&html, "<table>");

    let re_table =
        RE_TABLE.get_or_init(|| Regex::new(r#"(?s)<table[^>]*>(.*?)</table>"#).expect("regex"));
    let html = re_table
        .replace_all(&html, |captures: &regex::Captures| {
            let re_head = RE_HEAD.get_or_init(|| {
                Regex::new(
                    r#"(?s)(<tbody[^>]*>)\s*(<tr[^>]*>.*?<th[^>]*>.*?</th>.*?</tr>)\s*(.*?</tbody>)"#,
                )
                .expect("regex")
            });
            let result = re_head
                .replace_all(
                    &captures[0],
                    r#"<table class="article-table"><thead class="article-thead">$2</thead><tbody class="article-tbody">$3"#,
                )
                .into_owned();

            result
                .replace("<thead>", r#"<thead class="article-thead">"#)
                .replace("<tbody>", r#"<tbody class="article-tbody">"#)
                .replace("<tr>", r#"<tr class="article-tr">"#)
                .replace("<th>", r#"<th class="article-th">"#)
                .replace("<td>", r#"<td class="article-td">"#)
        })
        .into_owned();

    html.replace("<table>", r#"<table class="article-table">"#)
}

/// Port of `getExcerpt`, with Q6 fixed: the cut is rounded down to a UTF-8
/// character boundary instead of producing an invalid byte sequence.
///
/// The limit is still expressed in bytes, so ASCII excerpts are byte-identical
/// to Go and Chinese excerpts keep the same visual length.
pub fn excerpt(content: &str, max_bytes: usize) -> String {
    let mut text = content
        .replace(['#', '*', '_', '`'], "")
        .replace('\n', " ")
        .replace("  ", " ");

    if text.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("...");
    }

    text
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn fixture(path: &str) -> String {
        let full = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/markdown")
            .join(path);
        std::fs::read_to_string(&full)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", full.display()))
    }

    /// Approved differences from the frozen Go output (see module docs).
    ///
    /// Smart punctuation is compared after mapping both quote directions to
    /// ASCII quotes: goldmark's `'twas` heuristic makes the opening nested
    /// single quote a right quote, while comrak follows CommonMark. The
    /// direction-independent behavior is covered by
    /// `smart_punctuation_replaces_ascii_sequences`.
    fn canonical(html: &str) -> String {
        let mut html = html.to_string();
        for (entity, character) in [
            ("&ldquo;", "“"),
            ("&rdquo;", "”"),
            ("&lsquo;", "‘"),
            ("&rsquo;", "’"),
            ("&ndash;", "–"),
            ("&mdash;", "—"),
            ("&hellip;", "…"),
        ] {
            html = html.replace(entity, character);
        }
        html.replace(['“', '”'], "\"").replace(['‘', '’'], "'")
    }

    fn describe_difference(expected: &str, actual: &str) -> String {
        let expected_bytes = expected.as_bytes();
        let actual_bytes = actual.as_bytes();
        let position = expected_bytes
            .iter()
            .zip(actual_bytes)
            .position(|(left, right)| left != right)
            .unwrap_or_else(|| expected_bytes.len().min(actual_bytes.len()));

        let start = position.saturating_sub(80);
        let end = |value: &[u8]| (position + 80).min(value.len());
        let expected_slice = String::from_utf8_lossy(&expected_bytes[start..end(expected_bytes)]);
        let actual_slice = String::from_utf8_lossy(&actual_bytes[start..end(actual_bytes)]);

        format!(
            "first difference at byte {position}\n--- expected ---\n{expected_slice}\n--- actual ---\n{actual_slice}"
        )
    }

    #[test]
    fn golden_corpus_matches_go_baseline() {
        let manifest: serde_json::Value =
            serde_json::from_str(&fixture("manifest.json")).expect("valid manifest");
        let cases = manifest["cases"].as_array().expect("cases array");

        for case in cases {
            let name = case["name"].as_str().expect("case name");
            let corpus = fixture(case["corpus"].as_str().expect("corpus path"));
            let expected = canonical(&fixture(case["golden"].as_str().expect("golden path")));
            let actual = canonical(&render(&corpus));

            assert!(
                expected == actual,
                "Markdown golden mismatch for {name}: {}",
                describe_difference(&expected, &actual)
            );
        }
    }

    #[test]
    fn excerpt_equals_go_for_ascii() {
        let content = "a".repeat(250);
        assert_eq!(excerpt(&content, 200), format!("{}...", "a".repeat(200)));
    }

    #[test]
    fn excerpt_does_not_split_utf8() {
        // 100 × 3-byte runes: Go cuts at byte 200, splitting a rune. Rust
        // rounds down to byte 198 so the JSON never contains U+FFFD.
        let content = "长".repeat(100);
        let result = excerpt(&content, 200);
        assert_eq!(result, format!("{}...", "长".repeat(66)));
        assert!(!result.contains('\u{FFFD}'));
    }

    #[test]
    fn excerpt_strips_go_markdown_syntax() {
        assert_eq!(excerpt("# title\n\n**bold**", 200), " title bold");
        assert_eq!(excerpt("a   b", 200), "a  b", "Go only replaces `  ` once");
    }

    #[test]
    fn smart_punctuation_replaces_ascii_sequences() {
        let html = render(
            "\"Double quotes\" and 'single quotes'.\n\n\
             It's a test -- with an en dash and ... ellipsis.\n",
        );
        assert!(html.contains("“Double quotes”"), "{html}");
        assert!(html.contains("‘single quotes’"), "{html}");
        assert!(
            html.contains("It’s a test – with an en dash and … ellipsis."),
            "{html}"
        );
    }

    #[test]
    fn empty_image_title_is_kept_and_not_figured() {
        assert_eq!(
            render(r#"![alt](https://example.com/a.png "")"#),
            "<p class=\"article-p\"><img src=\"https://example.com/a.png\" alt=\"alt\" title=\"\"></p>\n"
        );
    }

    #[test]
    fn empty_title_inside_code_is_not_corrupted() {
        let html = render("```\n![alt](https://example.com/a.png \"\")\n```\n");
        assert!(
            html.contains(r#"![alt](https://example.com/a.png &quot;&quot;)"#),
            "{html}"
        );
    }

    #[test]
    fn empty_markdown_is_empty_html() {
        assert_eq!(render(""), "");
    }

    #[test]
    fn cjk_friendly_emphasis_renders_bold_around_chinese_punctuation() {
        let html = render(
            "但如果你打算听《红楼梦》，前五回恰恰是最值得先弄懂的部分。**它不是普通的开篇铺垫，而是一张提前画好的故事地图。**贾宝玉和林黛玉为什么一见如故。\n\n\
             这里顺便分清两个设定：**神瑛侍者是贾宝玉的前身，而补天剩下的石头变成了通灵宝玉。**所以宝黛初见时觉得彼此眼熟。\n\n\
             他说**“重点在这里”**，以及~~**删除线。**~~紧跟下文。",
        );
        assert!(
            html.contains("<strong class=\"article-strong\">它不是普通的开篇铺垫，而是一张提前画好的故事地图。</strong>贾宝玉"),
            "{html}"
        );
        assert!(
            html.contains("<strong class=\"article-strong\">神瑛侍者是贾宝玉的前身，而补天剩下的石头变成了通灵宝玉。</strong>所以"),
            "{html}"
        );
        assert!(
            html.contains("他说<strong class=\"article-strong\">“重点在这里”</strong>，"),
            "{html}"
        );
        assert!(
            html.contains("<del><strong class=\"article-strong\">删除线。</strong></del>紧跟下文"),
            "{html}"
        );
    }

    #[test]
    fn cjk_friendly_emphasis_ignores_code_spans_and_fenced_blocks() {
        let html = render("行内 `**不是粗体。**代码` 和\n\n```\n**代码块。**不变\n```\n");
        assert!(html.contains("<code>**不是粗体。**代码</code>"), "{html}");
        assert!(html.contains("**代码块。**不变"), "{html}");
    }

    #[test]
    fn svg_with_blank_lines_and_indented_shapes_renders_intact() {
        let svg = concat!(
            "<svg viewBox=\"0 0 100 100\" width=\"100%\" xmlns=\"http://www.w3.org/2000/svg\">\n",
            "  <defs>\n",
            "    <marker id=\"arrow\" viewBox=\"0 0 10 10\"><path d=\"M0 0L10 5L0 10z\"/></marker>\n",
            "  </defs>\n",
            "\n",
            "  <!-- 注释里的文字不影响解析 -->\n",
            "  <g font-size=\"12\">\n",
            "    <rect x=\"1\" y=\"1\" width=\"20\" height=\"10\" marker-end=\"url(#arrow)\"/>\n",
            "\n",
            "    <rect x=\"1\" y=\"20\" width=\"20\" height=\"10\"/>\n",
            "    <text x=\"30\" y=\"28\">第二行节点</text>\n",
            "\n",
            "    <svg x=\"60\" y=\"1\" width=\"20\" height=\"20\"><circle cx=\"10\" cy=\"10\" r=\"5\"/></svg>\n",
            "  </g>\n",
            "</svg>",
        );
        let markdown = format!("## 学习路线\n\n{svg}\n\n下一节正文。\n");
        let html = render(&markdown);

        assert!(html.contains(svg), "{html}");
        let start = html.find("<svg").expect("svg present");
        let end = html.find("</svg>").expect("svg closed") + "</svg>".len();
        let rendered_svg = &html[start..end];
        assert!(!rendered_svg.contains("<pre"), "{html}");
        assert!(!rendered_svg.contains("<p>"), "{html}");
        assert!(!rendered_svg.contains("<p "), "{html}");
        assert!(
            html.contains("<h2 class=\"article-h2\">学习路线</h2>"),
            "{html}"
        );
        assert!(
            html.contains("<p class=\"article-p\">下一节正文。</p>"),
            "{html}"
        );
    }

    #[test]
    fn svg_block_preserves_raw_text_from_smart_punctuation_and_post_process() {
        let svg =
            "<svg width=\"100\" height=\"30\"><text x=\"1\" y=\"20\">a -- b ... \"c\"</text></svg>";
        let html = render(&format!("{svg}\n"));
        assert_eq!(html, format!("{svg}\n"));
    }

    #[test]
    fn svg_comment_with_closing_tag_does_not_end_block_early() {
        let svg = "<svg width=\"10\" height=\"10\">\n<!-- </svg> -->\n\n  <rect width=\"5\" height=\"5\"/>\n</svg>";
        let html = render(&format!("{svg}\n"));
        assert_eq!(html, format!("{svg}\n"));
    }

    #[test]
    fn svg_inside_fenced_or_indented_code_blocks_is_not_extracted() {
        let fenced = "```html\n<svg width=\"10\">\n\n    <rect width=\"5\"/>\n</svg>\n```\n";
        let html = render(fenced);
        assert!(html.contains("&lt;svg width=&quot;10&quot;&gt;"), "{html}");
        assert!(
            html.contains("<pre class=\"language-html line-numbers\">"),
            "{html}"
        );

        let indented = "示例：\n\n    <svg width=\"10\">\n      <rect width=\"5\"/>\n    </svg>\n";
        let html = render(indented);
        assert!(html.contains("&lt;svg width=&quot;10&quot;&gt;"), "{html}");
        assert!(html.contains("<pre class=\"line-numbers\">"), "{html}");
    }

    #[test]
    fn unclosed_svg_is_left_untouched() {
        let markdown = "<svg width=\"10\">\n\n正文段落。\n";
        let html = render(markdown);
        assert!(
            html.contains("<p class=\"article-p\">正文段落。</p>"),
            "{html}"
        );
    }

    #[test]
    fn single_line_and_inline_svgs_render_normally() {
        let single = "<svg width=\"10\" height=\"10\"><circle cx=\"5\" cy=\"5\" r=\"4\"/></svg>";
        assert_eq!(render(single), format!("{single}\n"));

        let inline = render(
            "图标 <svg width=\"10\" height=\"10\"><circle cx=\"5\" cy=\"5\" r=\"4\"/></svg> 结束",
        );
        assert_eq!(
            inline,
            "<p class=\"article-p\">图标 <svg width=\"10\" height=\"10\"><circle cx=\"5\" cy=\"5\" r=\"4\"/></svg> 结束</p>\n"
        );
    }
}
