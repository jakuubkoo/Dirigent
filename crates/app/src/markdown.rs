//! The Markdown preview: `pulldown-cmark` events turned into blocks (read off the UI thread, code blocks colored by
//! the `syntax` crate), drawn as styled text. Links open in the browser, or in the preview for files of the repo;
//! images next to the file are shown.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;

use gpui::{
    AnyElement, FontStyle, FontWeight, HighlightStyle, InteractiveText, SharedString, StrikethroughStyle, StyledText,
    UnderlineStyle, WeakEntity, div, prelude::*, px,
};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::theme::{self, MONO_FONT, radius, space, z};
use crate::workspace::Workspace;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Style {
    bold: bool,
    italic: bool,
    code: bool,
    strike: bool,
}

/// A run of text with its styles and links (byte ranges into `text`).
#[derive(Default, Debug, PartialEq)]
pub struct Inline {
    pub text: String,
    runs: Vec<(Range<usize>, Style)>,
    links: Vec<(Range<usize>, String)>,
}

/// A code line's syntax spans: byte ranges and `syntax::Class` ids.
type LineSpans = Vec<(Range<u32>, u8)>;

#[derive(Debug, PartialEq)]
pub enum Block {
    Heading(u8, Inline),
    Para(Inline),
    /// The lines, and their syntax spans (`syntax::Class` ids) when the fence names a known language.
    Code {
        lines: Vec<String>,
        colors: Option<Vec<LineSpans>>,
    },
    Quote(Vec<Block>),
    /// `start`: the first number of an ordered list. Items: a task's state, and the item's blocks.
    List {
        start: Option<u64>,
        items: Vec<(Option<bool>, Vec<Block>)>,
    },
    Rule,
    Table {
        align: Vec<Alignment>,
        head: Vec<Inline>,
        rows: Vec<Vec<Inline>>,
    },
    /// A paragraph that is only an image; `width` from an HTML `<img width=…>`.
    Image {
        src: String,
        alt: String,
        width: Option<f32>,
    },
}

enum Frame {
    Blocks(Vec<Block>),
    Quote(Vec<Block>),
    List(Option<u64>, Vec<(Option<bool>, Vec<Block>)>),
    Item(Option<bool>, Vec<Block>),
    Table(Vec<Alignment>, Vec<Inline>, Vec<Vec<Inline>>, Vec<Inline>),
}

/// Builds blocks from the parser's events: a stack of open containers and the inline text being collected.
struct Builder {
    stack: Vec<Frame>,
    inline: Option<Inline>,
    style: Style,
    link: Option<(usize, String)>,
    /// Inside an image: its alt text goes here, not into the paragraph.
    image: Option<(String, String)>,
    images: Vec<(String, String, Option<f32>)>,
    code: Option<(Option<String>, String)>,
    heading: Option<u8>,
}

impl Builder {
    fn push(&mut self, b: Block) {
        match self.stack.last_mut() {
            Some(Frame::Blocks(v) | Frame::Quote(v) | Frame::Item(_, v)) => v.push(b),
            // A block straight in a list (shouldn't happen): give it an item.
            Some(Frame::List(_, items)) => items.push((None, vec![b])),
            Some(Frame::Table(..)) | None => {}
        }
    }

    fn text(&mut self, s: &str) {
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(s);
            return;
        }
        let inl = self.inline.get_or_insert_with(Inline::default);
        let start = inl.text.len();
        inl.text.push_str(s);
        inl.runs.push((start..inl.text.len(), self.style));
    }

    /// Closes the inline text being collected as a paragraph (or heading), or as images when it had only those.
    fn flush(&mut self) {
        let inline = self.inline.take();
        // Web pictures (badges, hosted screenshots) aren't fetched: a stack of their alt texts would only be noise.
        let images: Vec<_> =
            std::mem::take(&mut self.images).into_iter().filter(|(src, ..)| !src.contains("://")).collect();
        match (inline, self.heading.take()) {
            (Some(i), Some(level)) => self.push(Block::Heading(level, i)),
            (Some(i), None) if !i.text.trim().is_empty() => self.push(Block::Para(i)),
            (None, Some(level)) => self.push(Block::Heading(level, Inline::default())),
            _ => {}
        }
        // Pictures go under their paragraph's text.
        for (src, alt, width) in images {
            self.push(Block::Image { src, alt, width });
        }
    }

    fn event(&mut self, ev: Event) {
        if let Some((_, code)) = &mut self.code {
            match ev {
                Event::Text(t) => code.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let (lang, text) = self.code.take().unwrap_or_default();
                    let block = code_block(lang.as_deref(), text.trim_end_matches('\n'));
                    self.push(block);
                }
                _ => {}
            }
            return;
        }
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                let saved = self.style;
                self.style.code = true;
                self.text(&t);
                self.style = saved;
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.text("\n"),
            Event::Html(h) | Event::InlineHtml(h) => self.html(&h),
            Event::Rule => {
                self.flush();
                self.push(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                if let Some(Frame::Item(task, _)) = self.stack.last_mut() {
                    *task = Some(done);
                }
            }
            _ => {}
        }
    }

    /// The HTML READMEs use (centered titles, logos, link rows): headings, paragraphs, images, links, bold and
    /// italic, line breaks. Other tags are dropped, their text kept.
    fn html(&mut self, raw: &str) {
        let mut rest = raw;
        while !rest.is_empty() {
            let Some(lt) = rest.find('<') else {
                self.html_text(rest);
                break;
            };
            self.html_text(&rest[..lt]);
            let Some(gt) = rest[lt..].find('>') else {
                self.html_text(&rest[lt..]);
                break;
            };
            let tag = &rest[lt + 1..lt + gt];
            rest = &rest[lt + gt + 1..];
            if tag.starts_with('!') {
                continue; // a comment (one line) or a doctype
            }
            let close = tag.starts_with('/');
            let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            let attr = |key: &str| {
                let at = tag.find(&format!("{key}=\""))? + key.len() + 2;
                Some(tag[at..at + tag[at..].find('"')?].to_string())
            };
            match (name.to_ascii_lowercase().as_str(), close) {
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                    self.flush();
                    self.heading = name[1..].parse::<u8>().ok().map(|l| l.min(4));
                }
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div", true) | ("p" | "div", false) => self.flush(),
                ("br", _) => self.text("\n"),
                ("b" | "strong", c) => self.style.bold = !c,
                ("i" | "em", c) => self.style.italic = !c,
                ("code", c) => self.style.code = !c,
                ("a", false) => {
                    let at = self.inline.as_ref().map_or(0, |i| i.text.len());
                    self.link = attr("href").map(|h| (at, h));
                }
                ("a", true) => self.end(TagEnd::Link),
                ("img", false) => {
                    if let Some(src) = attr("src") {
                        let width = attr("width").and_then(|w| w.trim_end_matches("px").parse().ok());
                        self.images.push((src, attr("alt").unwrap_or_default(), width));
                    }
                }
                _ => {}
            }
        }
    }

    fn html_text(&mut self, s: &str) {
        let s = s
            .replace("&nbsp;", " ")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&");
        // Whitespace between tags (the source's line breaks) isn't text.
        if s.trim().is_empty() && self.inline.as_ref().is_none_or(|i| i.text.is_empty()) {
            return;
        }
        let s = s.replace('\n', " ");
        // After a <br>, the source's indentation isn't text either.
        let s = if self.inline.as_ref().is_some_and(|i| i.text.ends_with('\n')) { s.trim_start() } else { &s };
        self.text(s);
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.flush(),
            Tag::Heading { level, .. } => {
                self.flush();
                self.heading = Some(match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    _ => 4,
                });
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => l.split([',', ' ']).next().map(str::to_string),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((lang, String::new()));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.stack.push(Frame::Quote(Vec::new()));
            }
            Tag::List(start) => {
                self.flush();
                self.stack.push(Frame::List(start, Vec::new()));
            }
            Tag::Item => {
                self.flush();
                self.stack.push(Frame::Item(None, Vec::new()));
            }
            Tag::Table(align) => {
                self.flush();
                self.stack.push(Frame::Table(align, Vec::new(), Vec::new(), Vec::new()));
            }
            Tag::TableCell => self.inline = Some(Inline::default()),
            Tag::Emphasis => self.style.italic = true,
            Tag::Strong => self.style.bold = true,
            Tag::Strikethrough => self.style.strike = true,
            Tag::Link { dest_url, .. } => {
                let at = self.inline.as_ref().map_or(0, |i| i.text.len());
                self.link = Some((at, dest_url.to_string()));
            }
            Tag::Image { dest_url, .. } => self.image = Some((dest_url.to_string(), String::new())),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => self.flush(),
            TagEnd::BlockQuote(_) => {
                self.flush();
                if let Some(Frame::Quote(v)) = self.stack.pop() {
                    self.push(Block::Quote(v));
                }
            }
            TagEnd::Item => {
                self.flush();
                if let Some(Frame::Item(task, v)) = self.stack.pop()
                    && let Some(Frame::List(_, items)) = self.stack.last_mut()
                {
                    items.push((task, v));
                }
            }
            TagEnd::List(_) => {
                self.flush();
                if let Some(Frame::List(start, items)) = self.stack.pop() {
                    self.push(Block::List { start, items });
                }
            }
            TagEnd::TableCell => {
                let cell = self.inline.take().unwrap_or_default();
                if let Some(Frame::Table(_, _, _, row)) = self.stack.last_mut() {
                    row.push(cell);
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(Frame::Table(_, head, rows, row)) = self.stack.last_mut() {
                    let row = std::mem::take(row);
                    if matches!(tag, TagEnd::TableHead) { *head = row } else { rows.push(row) }
                }
            }
            TagEnd::Table => {
                if let Some(Frame::Table(align, head, rows, _)) = self.stack.pop() {
                    self.push(Block::Table { align, head, rows });
                }
            }
            TagEnd::Emphasis => self.style.italic = false,
            TagEnd::Strong => self.style.bold = false,
            TagEnd::Strikethrough => self.style.strike = false,
            TagEnd::Link => {
                if let Some((at, url)) = self.link.take()
                    && let Some(i) = &mut self.inline
                    && i.text.len() > at
                {
                    i.links.push((at..i.text.len(), url));
                }
            }
            TagEnd::Image => {
                if let Some((src, alt)) = self.image.take() {
                    self.images.push((src, alt, None));
                }
            }
            _ => {}
        }
    }
}

/// A fence's language name, as the `syntax` crate knows it.
fn fence_lang(name: &str) -> Option<syntax::Lang> {
    let ext = match name.to_ascii_lowercase().as_str() {
        "rust" => "rs",
        "python" | "py3" => "py",
        "javascript" | "node" => "js",
        "typescript" => "ts",
        "shell" | "console" | "sh" | "zsh" | "bash" => "sh",
        "c++" => "cpp",
        "gdscript" | "godot" => "gd",
        "yml" => "yaml",
        "markdown" => "md",
        other => return syntax::detect(Path::new(&format!("x.{other}"))),
    };
    syntax::detect(Path::new(&format!("x.{ext}")))
}

fn code_block(lang: Option<&str>, text: &str) -> Block {
    let lines: Vec<String> = text.lines().map(|l| l.replace('\t', "    ")).collect();
    let colors = lang
        .and_then(fence_lang)
        .and_then(|l| syntax::highlight(l, text, &AtomicUsize::new(0)).ok())
        // Tabs became 4 spaces above: only lines without tabs keep their spans.
        .map(|h| {
            text.lines()
                .zip(h.lines)
                .map(|(raw, spans)| {
                    if raw.contains('\t') { Vec::new() } else { spans.into_iter().map(|(r, c)| (r, c as u8)).collect() }
                })
                .collect()
        });
    Block::Code { lines, colors }
}

/// Blocking (code blocks are highlighted): run off the UI thread.
pub fn parse(text: &str) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut b = Builder {
        stack: vec![Frame::Blocks(Vec::new())],
        inline: None,
        style: Style::default(),
        link: None,
        image: None,
        images: Vec::new(),
        code: None,
        heading: None,
    };
    for ev in Parser::new_ext(text, opts) {
        b.event(ev);
    }
    b.flush();
    // Close what a truncated file left open.
    while b.stack.len() > 1 {
        b.end(match b.stack.last() {
            Some(Frame::Quote(_)) => TagEnd::BlockQuote(None),
            Some(Frame::List(..)) => TagEnd::List(false),
            Some(Frame::Item(..)) => TagEnd::Item,
            _ => TagEnd::Table,
        });
    }
    match b.stack.pop() {
        Some(Frame::Blocks(v)) => v,
        _ => Vec::new(),
    }
}

/// `.md` / `.markdown` files open as the preview.
pub fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// Where a link or image points: a web address, or a file next to the document (`dir`).
enum Target {
    Web(String),
    File(PathBuf),
}

fn target(dir: &Path, dest: &str) -> Option<Target> {
    if dest.starts_with("http://") || dest.starts_with("https://") || dest.starts_with("mailto:") {
        return Some(Target::Web(dest.to_string()));
    }
    if dest.starts_with('#') || dest.contains("://") {
        return None;
    }
    let path = dest.split('#').next()?.trim();
    (!path.is_empty()).then(|| Target::File(dir.join(path.replace("%20", " "))))
}

/// Context for drawing: the document's folder (relative links and images), the workspace (opening files), and an id
/// counter for the clickable texts.
pub struct Draw {
    pub dir: PathBuf,
    pub ws: WeakEntity<Workspace>,
    pub font_size: gpui::Pixels,
    ids: usize,
}

impl Draw {
    pub fn new(dir: PathBuf, ws: WeakEntity<Workspace>, font_size: gpui::Pixels) -> Self {
        Self { dir, ws, font_size, ids: 0 }
    }

    fn inline(&mut self, i: &Inline) -> AnyElement {
        let t = theme::get();
        let mut highlights = Vec::new();
        for (r, s) in &i.runs {
            if *s == Style::default() {
                continue;
            }
            highlights.push((
                r.clone(),
                HighlightStyle {
                    font_weight: s.bold.then_some(FontWeight::BOLD),
                    font_style: s.italic.then_some(FontStyle::Italic),
                    background_color: s.code.then(|| t.bg.input.into()),
                    color: s.code.then(|| t.syntax.string.into()),
                    strikethrough: s.strike.then(|| StrikethroughStyle { thickness: px(1.), color: None }),
                    ..Default::default()
                },
            ));
        }
        for (r, _) in &i.links {
            highlights.push((
                r.clone(),
                HighlightStyle {
                    color: Some(t.accent.into()),
                    underline: Some(UnderlineStyle { thickness: px(1.), color: Some(t.accent.into()), wavy: false }),
                    ..Default::default()
                },
            ));
        }
        // gpui wants highlights sorted and not overlapping: split them on every boundary, merging the styles.
        let text = StyledText::new(i.text.clone()).with_highlights(merge(highlights));
        if i.links.is_empty() {
            return text.into_any_element();
        }
        self.ids += 1;
        let ranges = i.links.iter().map(|(r, _)| r.clone()).collect();
        let targets: Vec<Option<Target>> = i.links.iter().map(|(_, url)| target(&self.dir, url)).collect();
        let ws = self.ws.clone();
        InteractiveText::new(("md-link", self.ids), text)
            .on_click(ranges, move |ix, window, cx| match &targets[ix] {
                Some(Target::Web(url)) => cx.open_url(url),
                Some(Target::File(path)) => {
                    let path = path.clone();
                    let _ = ws.update(cx, |w, cx| w.open_file(path, false, window, cx));
                }
                None => {}
            })
            .into_any_element()
    }

    pub fn blocks(&mut self, blocks: &[Block]) -> Vec<AnyElement> {
        blocks.iter().map(|b| self.block(b)).collect()
    }

    fn block(&mut self, b: &Block) -> AnyElement {
        let t = theme::get();
        match b {
            Block::Heading(level, i) => {
                let size = match level {
                    1 => 24.,
                    2 => 20.,
                    3 => 17.,
                    _ => 15.,
                };
                div()
                    .mt(z(space::LG))
                    .text_size(z(size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text.primary)
                    .when(*level <= 2, |d| d.pb(z(space::XS)).border_b_1().border_color(t.border.subtle))
                    .child(self.inline(i))
                    .into_any_element()
            }
            Block::Para(i) => div().child(self.inline(i)).into_any_element(),
            Block::Code { lines, colors } => div()
                .p(z(space::LG))
                .rounded(z(radius::MD))
                .bg(t.bg.panel)
                .border_1()
                .border_color(t.border.subtle)
                .font_family(MONO_FONT)
                .font_features(gpui::FontFeatures::disable_ligatures())
                .text_size(self.font_size)
                .text_color(t.diff.context)
                .overflow_hidden()
                .children(lines.iter().enumerate().map(|(ix, line)| {
                    let spans = colors.as_ref().and_then(|c| c.get(ix));
                    let row = div().whitespace_nowrap().min_h(self.font_size * 1.5);
                    match spans {
                        Some(spans) if !spans.is_empty() => row.child(StyledText::new(line.clone()).with_highlights(
                            spans.iter().filter_map(|(r, c)| {
                                let r = r.start as usize..(r.end as usize).min(line.len());
                                let color = t.syntax.color(*c)?;
                                (r.start < r.end && line.is_char_boundary(r.start) && line.is_char_boundary(r.end))
                                    .then(|| (r, HighlightStyle { color: Some(color.into()), ..Default::default() }))
                            }),
                        )),
                        _ => row.child(SharedString::from(line.clone())),
                    }
                }))
                .into_any_element(),
            Block::Quote(v) => div()
                .pl(z(space::LG))
                .border_l_2()
                .border_color(t.border.strong)
                .text_color(t.text.dim)
                .flex()
                .flex_col()
                .gap(z(space::MD))
                .children(self.blocks(v))
                .into_any_element(),
            Block::List { start, items } => div()
                .flex()
                .flex_col()
                .gap(z(space::XS))
                .children(items.iter().enumerate().map(|(n, (task, blocks))| {
                    let marker: AnyElement = match (task, start) {
                        (Some(done), _) => crate::ui::check_box(*done).mt(z(3.)).into_any_element(),
                        (None, Some(s)) => {
                            div().text_color(t.text.dim).child(format!("{}.", s + n as u64)).into_any_element()
                        }
                        (None, None) => div().text_color(t.text.dim).child("•").into_any_element(),
                    };
                    div()
                        .flex()
                        .gap(z(space::MD))
                        .child(div().flex_none().min_w(z(18.)).flex().justify_end().child(marker))
                        .child(
                            div().flex_1().min_w_0().flex().flex_col().gap(z(space::XS)).children(self.blocks(blocks)),
                        )
                }))
                .into_any_element(),
            Block::Rule => div().h(z(1.)).bg(t.border.strong).into_any_element(),
            Block::Table { align, head, rows } => {
                let cell = |this: &mut Self, i: &Inline, a: Option<&Alignment>, header: bool| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(z(space::MD))
                        .py(z(space::XS))
                        .border_r_1()
                        .border_color(t.border.subtle)
                        .when(matches!(a, Some(Alignment::Right)), |d| d.text_right())
                        .when(matches!(a, Some(Alignment::Center)), |d| d.text_center())
                        .when(header, |d| d.font_weight(FontWeight::SEMIBOLD).text_color(t.text.primary))
                        .child(this.inline(i))
                };
                let head_row = div().flex().bg(t.bg.elevated).children(
                    head.iter().enumerate().map(|(c, i)| cell(self, i, align.get(c), true)).collect::<Vec<_>>(),
                );
                let body: Vec<_> = rows
                    .iter()
                    .map(|r| {
                        div().flex().border_t_1().border_color(t.border.subtle).children(
                            r.iter().enumerate().map(|(c, i)| cell(self, i, align.get(c), false)).collect::<Vec<_>>(),
                        )
                    })
                    .collect();
                div()
                    .rounded(z(radius::MD))
                    .border_1()
                    .border_color(t.border.strong)
                    .overflow_hidden()
                    .child(head_row)
                    .children(body)
                    .into_any_element()
            }
            Block::Image { src, alt, width } => match target(&self.dir, src) {
                Some(Target::File(path)) => div()
                    .child(gpui::img(path).max_w_full().when_some(*width, |i, w| i.w(z(w))).with_fallback({
                        let alt = alt.clone();
                        move || div().text_color(theme::get().text.faint).child(format!("[{alt}]")).into_any_element()
                    }))
                    .into_any_element(),
                // Remote images aren't fetched: the alt text.
                _ => div().text_color(t.text.faint).child(format!("[{alt}]")).into_any_element(),
            },
        }
    }
}

/// Overlapping highlights → sorted, disjoint ranges with the styles merged (later ones win).
fn merge(mut hl: Vec<(Range<usize>, HighlightStyle)>) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut cuts: Vec<usize> = hl.iter().flat_map(|(r, _)| [r.start, r.end]).collect();
    cuts.sort_unstable();
    cuts.dedup();
    hl.retain(|(r, _)| r.start < r.end);
    cuts.windows(2)
        .filter_map(|w| {
            let r = w[0]..w[1];
            let mut style: Option<HighlightStyle> = None;
            for (h, s) in &hl {
                if h.start <= r.start && r.end <= h.end {
                    style = Some(style.map_or(*s, |acc| acc.highlight(*s)));
                }
            }
            style.map(|s| (r, s))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_from_markdown() {
        let md = "# Title\n\nSome **bold** and [a link](docs/x.md).\n\n- [x] done\n- two\n\n```rust\nfn main() {}\n```\n\n> quoted\n\n| a | b |\n|--:|---|\n| 1 | 2 |\n\n![logo](icon.png)\n\n---\n";
        let b = parse(md);
        assert!(matches!(&b[0], Block::Heading(1, i) if i.text == "Title"));
        let Block::Para(p) = &b[1] else { panic!("{:?}", b[1]) };
        assert_eq!(p.text, "Some bold and a link.");
        assert_eq!(p.links, vec![(14..20, "docs/x.md".to_string())]);
        let Block::List { start: None, items } = &b[2] else { panic!() };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, Some(true));
        assert!(matches!(&items[1].1[0], Block::Para(i) if i.text == "two"));
        let Block::Code { lines, colors } = &b[3] else { panic!() };
        assert_eq!(lines, &vec!["fn main() {}".to_string()]);
        assert!(colors.as_ref().is_some_and(|c| !c[0].is_empty()));
        assert!(matches!(&b[4], Block::Quote(q) if q.len() == 1));
        let Block::Table { align, head, rows } = &b[5] else { panic!() };
        assert_eq!((align[0], head.len(), rows[0][1].text.as_str()), (Alignment::Right, 2, "2"));
        assert_eq!(b[6], Block::Image { src: "icon.png".into(), alt: "logo".into(), width: None });
        assert_eq!(b[7], Block::Rule);
        assert!(is_markdown(Path::new("README.MD")) && !is_markdown(Path::new("a.txt")));
        let html = parse(
            "<p align=\"center\"><img src=\"logo.svg\" alt=\"\" width=\"96\"></p>\n<h1 align=\"center\">Dirigent</h1>\n<p>One &amp; <b>two</b><br>\n<a href=\"#x\">X</a></p>\n",
        );
        assert_eq!(html[0], Block::Image { src: "logo.svg".into(), alt: String::new(), width: Some(96.) });
        assert!(matches!(&html[1], Block::Heading(1, i) if i.text == "Dirigent"));
        let Block::Para(p) = &html[2] else { panic!("{:?}", html[2]) };
        assert_eq!((p.text.as_str(), p.links.len()), ("One & two\nX", 1));
    }
}
