//! HTML → Markdown conversion for Graph mail bodies (plan step 15).
//!
//! Outlook mail arrives as HTML: nested tables, `<div>` soup, inline
//! styles, `<o:p>` junk, quoted-reply blocks. The SDK contract allows
//! only `Plain`/`Markdown` across the plugin boundary, so the plugin
//! converts here — no web markup ever reaches the host.
//!
//! This is a small purpose-built converter (a token scanner plus a
//! formatting state machine), not a general HTML engine:
//!
//! - `p`, `div`, headings, lists (`ul`/`ol`/`li`), `blockquote`,
//!   `pre`/`code`, `br`, `hr`, `a`, `b`/`strong`, `i`/`em`,
//!   `del`/`s`, `img`, and `table` rows-as-text are understood;
//! - `script`/`style`/`head` content is dropped entirely;
//! - unknown/Outlook-junk tags are transparent containers;
//! - entities are decoded (`&amp;`, `&nbsp;`, numeric, and the common
//!   named set);
//! - whitespace collapses per HTML semantics, except inside `pre`.
//!
//! The bar is "renders readably in the app's Markdown view", and it is
//! *total*: any input produces some Markdown, never an error.

/// Convert an HTML mail body to Markdown.
pub fn html_to_markdown(html: &str) -> String {
    let mut conv = Converter::default();
    conv.run(html);
    conv.finish()
}

const VOID_TAGS: &[&str] = &[
    "br", "hr", "img", "input", "meta", "link", "area", "base", "col",
];
const SKIP_TAGS: &[&str] = &["script", "style", "head", "title", "o:font", "textarea"];

#[derive(Default)]
struct Converter {
    out: String,
    /// Inside `script`/`style`/…: text is dropped.
    skip_depth: usize,
    /// hrefs of open `<a>` tags (close pops).
    links: Vec<String>,
    bold: usize,
    italic: usize,
    strike: usize,
    code: usize,
    /// (ordered?, position) per open list level.
    lists: Vec<(bool, usize)>,
    pre_depth: usize,
    blockquote_depth: usize,
    /// We are at the start of an output line (for `> ` prefixes).
    at_line_start: bool,
    /// Table cell accumulation for the current row.
    row: Vec<String>,
}

impl Converter {
    fn run(&mut self, html: &str) {
        let mut rest = html;
        while let Some(index) = rest.find('<') {
            self.text(&rest[..index]);
            rest = &rest[index..];
            if rest.starts_with("<!--") {
                match rest.find("-->") {
                    Some(end) => {
                        rest = &rest[end + 3..];
                        continue;
                    }
                    // Unterminated comment: drop the rest (lenient).
                    None => return,
                }
            }
            // Find the tag end, ignoring '>' inside quoted attributes.
            let mut close = None;
            let mut quote: Option<char> = None;
            for (i, ch) in rest.char_indices().skip(1) {
                match quote {
                    Some(q) if ch == q => quote = None,
                    Some(_) => {}
                    None => match ch {
                        '"' | '\'' => quote = Some(ch),
                        '>' => {
                            close = Some(i);
                            break;
                        }
                        _ => {}
                    },
                }
            }
            let Some(end) = close else {
                // Unterminated tag: drop the fragment (lenient).
                return;
            };
            let tag = &rest[1..end];
            rest = &rest[end + 1..];
            if tag.starts_with('!') {
                continue; // doctype
            }
            if let Some(name) = tag.strip_prefix('/') {
                self.close_tag(&normalize(name));
            } else {
                let (name, self_closing) = match tag.strip_suffix('/') {
                    Some(name) => (name, true),
                    None => (tag, false),
                };
                let name = normalize_first_word(name);
                self.open_tag(
                    &name,
                    tag,
                    self_closing || VOID_TAGS.contains(&name.as_str()),
                );
            }
        }
        self.text(rest);
    }

    fn finish(mut self) -> String {
        while matches!(self.out.chars().last(), Some('\n') | Some(' ')) {
            self.out.pop();
        }
        self.out.trim().to_owned()
    }

    /// Open tag handling. `raw` is the full tag text for attributes.
    fn open_tag(&mut self, name: &str, raw: &str, self_closing: bool) {
        if SKIP_TAGS.contains(&name) {
            self.skip_depth += 1;
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        match name {
            "a" => {
                let href = attr(raw, "href");
                let marker = pending_link_marker(&href);
                self.links.push(marker);
                self.out.push('[');
            }
            "b" | "strong" => {
                self.bold += 1;
                self.out.push_str("**");
            }
            "i" | "em" => {
                self.italic += 1;
                self.out.push('*');
            }
            "s" | "del" | "strike" => {
                self.strike += 1;
                self.out.push_str("~~");
            }
            "code" if self.pre_depth == 0 => {
                self.code += 1;
                self.out.push('`');
            }
            "br" => {
                self.newline();
            }
            "hr" => {
                self.block_boundary();
                self.out.push_str("---");
                self.block_boundary();
            }
            "p" | "div" | "section" | "article" | "table" | "tbody" | "thead" | "html" | "body" => {
                self.block_boundary();
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block_boundary();
                let level = name.as_bytes()[1] - b'0';
                for _ in 0..level {
                    self.out.push('#');
                }
                self.out.push(' ');
            }
            "ul" | "ol" => {
                // A list starts its own block; keep prior levels.
                if !self.at_start_of_list() {
                    self.newline();
                }
                self.lists.push((name == "ol", 0));
            }
            "li" => {
                self.newline();
                self.indent();
                match self.lists.last_mut() {
                    Some((true, position)) => {
                        *position += 1;
                        self.out.push_str(&format!("{position}. "));
                    }
                    _ => self.out.push_str("- "),
                }
            }
            "blockquote" => {
                self.blockquote_depth += 1;
                self.block_boundary();
            }
            "pre" => {
                self.pre_depth += 1;
                self.block_boundary();
                self.out.push_str("```\n");
                self.at_line_start = true;
            }
            "tr" => {
                self.block_boundary();
                self.row.clear();
            }
            "td" | "th" => {
                self.row.push(String::new());
            }
            "img" => {
                let alt = attr(raw, "alt").unwrap_or_default();
                if let Some(src) = attr(raw, "src").filter(|s| !s.is_empty()) {
                    self.out
                        .push_str(&format!("![{}]({})", alt_or(&alt, "image"), src));
                    self.pending_line_end();
                }
            }
            _ => {} // transparent container (span, font, o:p, …)
        }
        let _ = self_closing;
    }

    fn close_tag(&mut self, name: &str) {
        if SKIP_TAGS.contains(&name) {
            self.skip_depth = self.skip_depth.saturating_sub(1);
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        match name {
            "a" => {
                if let Some(href) = self.links.pop() {
                    self.out.push_str("](");
                    self.out.push_str(&href);
                    self.out.push(')');
                }
            }
            "b" | "strong" if self.bold > 0 => {
                self.bold -= 1;
                self.out.push_str("**");
            }
            "i" | "em" if self.italic > 0 => {
                self.italic -= 1;
                self.out.push('*');
            }
            "s" | "del" | "strike" if self.strike > 0 => {
                self.strike -= 1;
                self.out.push_str("~~");
            }
            "code" if self.code > 0 && self.pre_depth == 0 => {
                self.code -= 1;
                self.out.push('`');
            }
            "p" | "div" | "section" | "article" | "table" | "tbody" | "thead" | "html" | "body" => {
                self.block_boundary();
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block_boundary();
            }
            "ul" | "ol" => {
                self.lists.pop();
                self.block_boundary();
            }
            "li" => {
                self.pending_line_end();
            }
            "blockquote" if self.blockquote_depth > 0 => {
                self.blockquote_depth -= 1;
                self.block_boundary();
            }
            "pre" if self.pre_depth > 0 => {
                self.pre_depth -= 1;
                self.ensure_line_nl();
                self.out.push_str("```");
                self.block_boundary();
            }
            "tr" => {
                let row = std::mem::take(&mut self.row);
                if !row.is_empty() {
                    let line = row
                        .iter()
                        .map(|cell| cell.trim())
                        .filter(|cell| !cell.is_empty())
                        .collect::<Vec<_>>()
                        .join(" | ");
                    if !line.is_empty() {
                        self.out.push_str(&line);
                        self.pending_line_end();
                    }
                }
            }
            "td" | "th" => {}
            _ => {}
        }
    }

    // -- text ---------------------------------------------------------

    fn text(&mut self, text: &str) {
        if self.skip_depth > 0 || text.is_empty() {
            return;
        }
        if self.pre_depth > 0 {
            self.out.push_str(&decode_entities(text));
            self.at_line_start = text.ends_with('\n');
            return;
        }
        let decoded = decode_entities(text);
        let normalized: String = decoded
            .chars()
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .collect();
        // Collapse runs to single spaces, but keep edge spaces — they
        // are significant between inline elements ("ship <b>it</b>").
        let squeezed = squash_runs(&normalized);
        if squeezed.is_empty() {
            return;
        }
        // Inside a table row: accumulate into the current cell; the
        // row is joined on </tr>.
        if let Some(cell) = self.row.last_mut() {
            cell.push_str(&squeezed);
            return;
        }
        let trimmed_start = if self.at_output_line_start() {
            squeezed.trim_start()
        } else {
            &squeezed
        };
        if trimmed_start.is_empty() {
            return;
        }
        self.write_inline(trimmed_start);
    }

    fn at_output_line_start(&self) -> bool {
        self.out.is_empty() || self.out.ends_with('\n')
    }

    /// Write inline text, honoring line-start prefixes.
    fn write_inline(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.at_line_start && self.blockquote_depth > 0 {
            for _ in 0..self.blockquote_depth {
                self.out.push_str("> ");
            }
        }
        self.out.push_str(text);
        self.at_line_start = false;
    }

    // -- structure ----------------------------------------------------

    fn at_start_of_list(&self) -> bool {
        self.out.is_empty() || self.out.ends_with('\n')
    }

    fn newline(&mut self) {
        self.trim_trailing_space();
        if !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.at_line_start = true;
    }

    fn ensure_line_nl(&mut self) {
        self.trim_trailing_space();
        if !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.at_line_start = true;
    }

    fn block_boundary(&mut self) {
        self.trim_trailing_space();
        if self.out.is_empty() {
            self.at_line_start = true;
            return;
        }
        if !self.out.ends_with("\n\n") {
            if self.out.ends_with('\n') {
                self.out.push('\n');
            } else {
                self.out.push_str("\n\n");
            }
        }
        self.at_line_start = true;
    }

    fn pending_line_end(&mut self) {
        self.trim_trailing_space();
        if !self.out.ends_with('\n') && !self.out.is_empty() {
            self.out.push('\n');
        }
        self.at_line_start = true;
    }

    fn indent(&mut self) {
        for _ in 0..self.lists.len().saturating_sub(1) {
            self.out.push_str("  ");
        }
    }

    fn trim_trailing_space(&mut self) {
        while self.out.ends_with(' ') {
            self.out.pop();
        }
    }
}

// -- free helpers ------------------------------------------------------

fn normalize(name: &str) -> String {
    normalize_first_word(name)
}

fn normalize_first_word(tag: &str) -> String {
    tag.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Collapse consecutive spaces into one. Unlike a trim, single spaces
/// at the edges are kept — they are significant between inline tags.
fn squash_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch == ' ' {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

fn alt_or(alt: &str, fallback: &str) -> String {
    if alt.is_empty() {
        fallback.to_owned()
    } else {
        alt.to_owned()
    }
}

fn pending_link_marker(href: &Option<String>) -> String {
    href.clone().unwrap_or_default()
}

/// Extract an attribute value from raw tag text (`href=`, `src=`,
/// `alt=`, quoted or bare).
fn attr(raw: &str, name: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let needle = format!("{name}=");
    let start = lower.find(&needle)? + needle.len();
    let bytes = raw.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    match bytes[start] {
        b'"' => {
            let end = raw[start + 1..].find('"')? + start + 1;
            Some(raw[start + 1..end].to_owned())
        }
        b'\'' => {
            let end = raw[start + 1..].find('\'')? + start + 1;
            Some(raw[start + 1..end].to_owned())
        }
        _ => {
            let rest = &raw[start..];
            let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
            Some(rest[..end].to_owned())
        }
    }
}

/// Decode the common named entities plus numeric ones. Only text
/// content passes through here — attribute plumbing decodes too.
pub(crate) fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let (entity, after) = match rest.find(';') {
            Some(end) => (&rest[..=end], &rest[end + 1..]),
            None => {
                out.push('&');
                rest = &rest[1..];
                continue;
            }
        };
        let decoded = match entity {
            "&amp;" => Some('&'),
            "&lt;" => Some('<'),
            "&gt;" => Some('>'),
            "&quot;" => Some('"'),
            "&apos;" => Some('\''),
            "&#39;" => Some('\''),
            "&nbsp;" => Some(' '),
            "&mdash;" => Some('—'),
            "&ndash;" => Some('–'),
            "&hellip;" => Some('…'),
            "&rsquo;" => Some('’'),
            "&lsquo;" => Some('‘'),
            "&ldquo;" => Some('“'),
            "&rdquo;" => Some('”'),
            other => numeric_entity(other),
        };
        match decoded {
            Some(ch) => out.push(ch),
            None => out.push_str(entity),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn numeric_entity(entity: &str) -> Option<char> {
    let body = entity
        .strip_prefix("&#")
        .and_then(|b| b.strip_suffix(';'))?;
    if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        char::from_u32(u32::from_str_radix(hex, 16).ok()?)
    } else {
        char::from_u32(body.parse().ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(html: &str) -> String {
        html_to_markdown(html)
    }

    #[test]
    fn plain_paragraph_text_round_trips() {
        assert_eq!(convert("<p>hello world</p>"), "hello world");
        assert_eq!(convert("plain text, no tags"), "plain text, no tags");
    }

    #[test]
    fn entities_decode() {
        assert_eq!(
            convert("<p>fish &amp; chips &lt;3 &#128077;</p>"),
            "fish & chips <3 👍"
        );
        assert_eq!(convert("&nbsp;a&nbsp;b"), "a b");
    }

    #[test]
    fn inline_formatting_maps_to_markdown() {
        assert_eq!(
            convert("<p>ship <b>it</b> <i>now</i> <code>x</code> <s>old</s></p>"),
            "ship **it** *now* `x` ~~old~~"
        );
    }

    #[test]
    fn links_become_reference_style() {
        assert_eq!(
            convert(r#"<p>see <a href="https://acme.io/doc">the doc</a></p>"#),
            "see [the doc](https://acme.io/doc)"
        );
    }

    #[test]
    fn headings_and_lists() {
        let md = convert(
            "<h2>Agenda</h2><ul><li>one</li><li>two</li></ul>\
             <ol><li>first</li><li>second</li></ol>",
        );
        assert!(md.contains("## Agenda"));
        assert!(md.contains("- one"));
        assert!(md.contains("- two"));
        assert!(md.contains("1. first"));
        assert!(md.contains("2. second"));
    }

    #[test]
    fn nested_lists_indent() {
        let md = convert("<ul><li>a<ul><li>b</li></ul></li><li>c</li></ul>");
        assert!(md.contains("- a"));
        assert!(md.contains("  - b"));
        assert!(md.lines().any(|l| l.trim_end() == "- c"));
    }

    #[test]
    fn blockquotes_get_prefixes() {
        let md = convert("<p>hi</p><blockquote><p>quoted</p></blockquote>");
        assert!(md.contains("hi"));
        assert!(md.lines().any(|l| l.trim() == "> quoted"), "got: {md}");
    }

    #[test]
    fn pre_blocks_are_fenced_and_preserved() {
        let md = convert("<pre>\nfn  main() {\n    let x = 1;\n}\n</pre>");
        assert!(md.starts_with("```"));
        assert!(md.ends_with("```"));
        assert!(md.contains("    let x = 1;"), "whitespace kept: {md:?}");
    }

    #[test]
    fn script_and_style_are_dropped() {
        let md = convert(
            "<html><head><style>.x{color:red}</style><title>t</title></head>\
             <body><p>visible</p><script>alert(1)</script></body></html>",
        );
        assert_eq!(md, "visible");
    }

    #[test]
    fn outlook_junk_is_transparent() {
        let md =
            convert("<div><o:p></o:p><span style=\"color:red\">deploy <b>done</b></span></div>");
        assert_eq!(md, "deploy **done**");
    }

    #[test]
    fn tables_render_as_rows_of_text() {
        let md = convert(
            "<table><tr><td>When</td><td>Where</td></tr>\
             <tr><td>9:00</td><td>Room 4</td></tr></table>",
        );
        assert!(md.contains("When | Where"), "got: {md}");
        assert!(md.contains("9:00 | Room 4"), "got: {md}");
    }

    #[test]
    fn br_stays_a_line_break() {
        let md = convert("line one<br>line two");
        assert!(md.lines().count() >= 2);
        assert!(md.contains("line one"));
        assert!(md.contains("line two"));
    }

    #[test]
    fn images_keep_alt_text() {
        let md = convert(r#"<p><img src="cid:chart.png" alt="Q4 chart"></p>"#);
        assert!(md.contains("![Q4 chart](cid:chart.png)"), "got: {md}");
    }

    #[test]
    fn empty_and_total_garbage_do_not_panic() {
        assert_eq!(convert(""), "");
        assert!(!convert("<<<>><p").contains('<'), "no markup leaks");
        assert!(convert("<p>unclosed").contains("unclosed"));
        assert!(convert("</b></i>text").contains("text"));
    }

    #[test]
    fn malformed_tags_do_not_swallow_output() {
        // An unquoted attribute containing '>'.
        let md = convert(r#"<div data-x="a>b">kept</div>"#);
        assert!(md.contains("kept"), "got: {md}");
    }

    #[test]
    fn representative_outlook_reply() {
        let html = concat!(
            r#"<div style="font-family:Calibri;"><p>Team,</p>"#,
            "<p>The <b>vendor audit</b> is done &mdash; see the table below.</p>",
            "<table><tr><td>Findings</td><td>7</td></tr></table>",
            "<p>Thanks,<br>Dana</p></div>",
        );
        let md = convert(html);
        assert!(md.contains("Team,"), "{md}");
        assert!(md.contains("**vendor audit** is done — see"), "{md}");
        assert!(md.contains("Findings | 7"), "{md}");
        assert!(md.contains("Thanks,"), "{md}");
        assert!(md.contains("Dana"), "{md}");
    }
}
