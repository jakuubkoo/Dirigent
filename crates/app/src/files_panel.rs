//! The "Files" tab of the right panel (a lazy, virtualized file tree) and the file preview over the terminal, an
//! editor for text files (state in `editor.rs`). Both are cached entities; the workspace owns the tree state and pushes it in. Handlers that call into
//! the workspace are plain closures with a weak handle, never `cx.listener` (the workspace updates these views back).

use std::cell::Cell;
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use git::text::FileText;
use gpui::{
    Bounds, ClickEvent, ClipboardItem, Context, FocusHandle, Focusable, HighlightStyle, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, ScrollEvent, ScrollStrategy, SharedString, StyledText, Task,
    UniformListScrollHandle, WeakEntity, Window, canvas, div, fill, prelude::*, px, size, uniform_list,
};
use ropey::Rope;

use crate::editor::{self, Buffer, DiskChange, Format, Key as EditKey, ReadOnly, Spans};

use crate::file_tree::{Key, Marks, Row};
use crate::scrollbar::{self, scrollbar};
use crate::theme::{self, MONO_FONT, height, radius, space, text_size, z};
use crate::ui::{self, icon, line_counts, tip};
use crate::workspace::Workspace;

const INDENT: f32 = 14.;
/// Rows per PageUp/PageDown. ponytail: fixed; use the list's visible row count if it ever feels off.
const PAGE: usize = 20;

/// Everything the tree shows for the active tab.
#[derive(Clone, Default)]
pub struct TreeData {
    /// None: the tab's repo/cwd isn't resolved yet.
    pub root: Option<PathBuf>,
    pub rows: Arc<Vec<Row>>,
    pub marks: Arc<Marks>,
    /// The active tab's agent: its files get a small mark.
    pub agent: Arc<crate::changes::View>,
    pub selected: Option<PathBuf>,
    /// The file open in the preview.
    pub open: Option<PathBuf>,
    pub show_ignored: bool,
    /// The root's listing isn't there yet.
    pub loading: bool,
}

impl TreeData {
    fn same(&self, o: &Self) -> bool {
        self.root == o.root
            && Arc::ptr_eq(&self.rows, &o.rows)
            && Arc::ptr_eq(&self.marks, &o.marks)
            && Arc::ptr_eq(&self.agent, &o.agent)
            && self.selected == o.selected
            && self.open == o.open
            && self.show_ignored == o.show_ignored
            && self.loading == o.loading
    }
}

pub struct FilesPanel {
    data: TreeData,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
}

impl FilesPanel {
    pub fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        Self {
            data: TreeData::default(),
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            focus: cx.focus_handle(),
            workspace,
        }
    }

    /// Re-renders only if something it shows changed; `reveal` scrolls the selection into view.
    pub fn set(&mut self, data: TreeData, reveal: bool, cx: &mut Context<Self>) {
        if reveal
            && let Some(sel) = &data.selected
            && let Some(ix) = data.rows.iter().position(|r| &r.entry().path == sel)
        {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            cx.notify();
        }
        if !data.same(&self.data) {
            self.data = data;
            cx.notify();
        }
    }

    /// Perf harness.
    pub fn scroll_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item(ix, ScrollStrategy::Top);
        cx.notify();
    }

    fn row(&self, ix: usize, row: &Row) -> gpui::AnyElement {
        let t = theme::get();
        let e = row.entry();
        let d = &self.data;
        let selected = d.selected.as_ref() == Some(&e.path);
        let open = d.open.as_ref() == Some(&e.path);
        let kind = d.marks.files.get(&e.path).copied();
        let color = match kind {
            _ if row.ignored => t.text.faint,
            Some(k) => theme::git_kind(k),
            // A folder holding changes: its name in the modified color too, like VS Code.
            None if e.is_dir && d.marks.dirs.contains(&e.path) => t.git.modified,
            None => t.text.primary,
        };
        // Like VS Code: the icon keeps its file type's color, the name carries the git status.
        let icon_color = if row.ignored {
            t.text.faint
        } else if e.is_dir {
            t.file.folder
        } else {
            ui::file_color(&e.name)
        };
        let (chevron, file_icon) = match (e.is_dir, row.expanded) {
            (true, true) => (Some(icon::CHEVRON_DOWN), icon::FOLDER_OPEN),
            (true, false) => (Some(icon::CHEVRON_RIGHT), icon::FOLDER),
            (false, _) => (None, ui::file_icon(&e.name)),
        };
        let (path, is_dir, ws, focus) = (e.path.clone(), e.is_dir, self.workspace.clone(), self.focus.clone());
        // Indent guides: a hairline under each ancestor's chevron.
        let guides = (0..row.depth).map(|level| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(z(space::MD + INDENT * level as f32 + 6.))
                .border_l_1()
                .border_color(t.border.subtle)
        });
        div()
            .id(("tree-row", ix))
            .relative()
            .w_full()
            .overflow_hidden()
            .h(z(height::list_row()))
            .pl(z(space::MD + INDENT * row.depth as f32))
            .pr(z(scrollbar::WIDTH + 2.)) // room for the scrollbar
            .flex()
            .items_center()
            .gap(z(space::XS))
            .cursor_pointer()
            .text_size(z(text_size::MD))
            .when(selected, |d| d.bg(t.bg.selected_focus))
            .when(!selected && open, |d| d.bg(t.bg.selected))
            .when(!selected && !open, |d| d.hover(|s| s.bg(t.bg.hover)))
            .children(guides)
            .on_click(move |_: &ClickEvent, window, cx| {
                window.focus(&focus, cx);
                let path = path.clone();
                let _ = ws.update(cx, |w, cx| w.tree_click(path, is_dir, window, cx));
            })
            .child(match chevron {
                Some(c) => ui::icon(c, 12., t.text.dim).into_any_element(),
                None => div().flex_none().w(z(12.)).into_any_element(),
            })
            .child(ui::file_glyph(if e.is_dir { "" } else { &e.name }, 14., ui::icon(file_icon, 14., icon_color)))
            .child(div().min_w_0().truncate().text_color(color).child(e.name.clone()))
            // Touched by this session's agent: a small accent ring (git kinds keep the color).
            .when(!e.is_dir && d.agent.touched.contains(&e.path), |el| {
                el.child(div().flex_none().size(z(6.)).rounded_full().border_1().border_color(t.accent))
            })
            // Like VS Code: the status letter at the right edge (U untracked, M, A, D, R, ...); a folder holding
            // changes gets a dot there.
            .when(!row.ignored, |el| match kind {
                Some(k) => el.child(
                    div()
                        .flex_none()
                        .ml_auto()
                        .w(z(12.))
                        .flex()
                        .justify_center()
                        .text_size(z(text_size::XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(status_letter(k)),
                ),
                None if e.is_dir && d.marks.dirs.contains(&e.path) => el.child(
                    div()
                        .flex_none()
                        .ml_auto()
                        .w(z(12.))
                        .flex()
                        .justify_center()
                        .child(div().size(z(5.)).rounded_full().bg(t.git.modified)),
                ),
                None => el,
            })
            .into_any_element()
    }
}

impl Focusable for FilesPanel {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for FilesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::event("files panel render");
        let d = &self.data;
        let t = theme::get();
        let root_name = d
            .root
            .as_ref()
            .map(|r| r.file_name().map_or(r.display().to_string(), |n| n.to_string_lossy().into_owned()));
        let ws = self.workspace.clone();
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::SM))
            .h(z(height::list_row()))
            .px(z(space::LG))
            .text_size(z(text_size::XS))
            .text_color(t.text.muted)
            .child(ui::icon(icon::FOLDER_OPEN, 12., t.text.dim))
            .child(div().flex_1().min_w_0().truncate().child(root_name.unwrap_or_default()))
            .child({
                // Like VS Code's collapse all: any folder open closes them all, none open opens them all.
                let any_open = d.rows.iter().any(|r| r.expanded);
                let ws = ws.clone();
                div()
                    .id("toggle-all-folders")
                    .flex_none()
                    .p(z(space::XXS))
                    .rounded(z(radius::SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    .child(ui::icon(if any_open { icon::CHEVRON_UP } else { icon::CHEVRON_DOWN }, 14., t.text.dim))
                    .tooltip(tip(if any_open { "Collapse all folders" } else { "Expand all folders" }))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = ws.update(cx, |w, cx| w.toggle_tree_all(cx));
                    })
            })
            .child(
                div()
                    .id("toggle-ignored")
                    .flex_none()
                    .p(z(space::XXS))
                    .rounded(z(radius::SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    .child(ui::icon(if d.show_ignored { icon::SHOW } else { icon::HIDE }, 14., t.text.dim))
                    .tooltip(tip(if d.show_ignored {
                        "Ignored files shown: click to hide"
                    } else {
                        "Ignored files hidden: click to show"
                    }))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = ws.update(cx, |w, cx| w.toggle_show_ignored(cx));
                    }),
            );
        let note = |text: &'static str| ui::note(text);
        let body = if d.root.is_none() {
            note("…").into_any_element()
        } else if d.loading {
            note("Loading…").into_any_element()
        } else if d.rows.is_empty() {
            note("Empty directory").into_any_element()
        } else {
            let rows = d.rows.clone();
            let list = uniform_list(
                "tree",
                rows.len(),
                cx.processor(move |p, range: std::ops::Range<usize>, _, _| {
                    range.map(|ix| p.row(ix, &rows[ix])).collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.scroll)
            .size_full();
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(list)
                .child(scrollbar(self.scroll.clone(), self.drag.clone(), cx.entity_id()))
                .into_any_element()
        };
        let ws = self.workspace.clone();
        div()
            .flex()
            .flex_col()
            .size_full()
            // The dock paints the panel background (twice would stack a translucent one).
            .track_focus(&self.focus)
            .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                let ks = &ev.keystroke;
                if ks.modifiers.modified() {
                    return;
                }
                let key = match ks.key.as_str() {
                    "up" => Key::Up,
                    "down" => Key::Down,
                    "left" => Key::Left,
                    "right" => Key::Right,
                    "home" => Key::Home,
                    "end" => Key::End,
                    "pageup" => Key::PageUp(PAGE),
                    "pagedown" => Key::PageDown(PAGE),
                    "enter" => Key::Enter,
                    "escape" => {
                        let _ = ws.update(cx, |w, cx| w.focus_main(window, cx));
                        cx.stop_propagation();
                        return;
                    }
                    _ => return,
                };
                let _ = ws.update(cx, |w, cx| w.tree_key(key, window, cx));
                cx.stop_propagation();
            })
            .child(header)
            .child(body)
    }
}

/// Text read off the UI thread for the preview.
pub enum Content {
    Binary,
    /// A picture (`image_format` knows its extension).
    Image(Arc<gpui::Image>),
    /// Markdown, rendered.
    Markdown(Arc<Vec<crate::markdown::Block>>),
    /// A PDF: its bytes, page count (0: unreadable), the page shown and its picture (None: it failed to render).
    Pdf {
        data: Arc<Vec<u8>>,
        pages: usize,
        page: usize,
        image: Option<Arc<gpui::Image>>,
    },
    /// CSV / TSV: the cells (newlines shown as ↵), each column's width in characters and whether it holds only
    /// numbers (right-aligned), rows cut off.
    Table {
        rows: Arc<Vec<Vec<SharedString>>>,
        widths: Arc<Vec<(usize, bool)>>,
        truncated: bool,
    },
    Lines {
        lines: Arc<Vec<SharedString>>,
        truncated: bool,
    },
}

/// The gutter's change marks as runs for the scrollbar: each run of added or modified lines, and each place
/// lines were deleted, as (start, end) fractions of the file's lines and its mark.
fn ticks(marks: &[u8]) -> Vec<(f32, f32, u8)> {
    use git::text::{MARK_ADDED, MARK_DELETED_ABOVE, MARK_DELETED_BELOW, MARK_MODIFIED};
    let n = marks.len().max(1) as f32;
    let mut out = Vec::new();
    let mut i = 0;
    while i < marks.len() {
        let kind = marks[i] & (MARK_ADDED | MARK_MODIFIED);
        if marks[i] & MARK_DELETED_ABOVE != 0 {
            out.push((i as f32 / n, i as f32 / n, MARK_DELETED_ABOVE));
        }
        if marks[i] & MARK_DELETED_BELOW != 0 {
            out.push(((i + 1) as f32 / n, (i + 1) as f32 / n, MARK_DELETED_ABOVE));
        }
        let mut j = i + 1;
        if kind != 0 {
            while j < marks.len() && marks[j] & (MARK_ADDED | MARK_MODIFIED) == kind {
                j += 1;
            }
            out.push((i as f32 / n, j as f32 / n, kind));
        }
        i = j;
    }
    out
}

/// A file's git status letter in the tree, as VS Code shows it (`?` untracked is U).
fn status_letter(kind: char) -> &'static str {
    match kind {
        '?' => "U",
        'A' => "A",
        'D' => "D",
        'R' => "R",
        'C' => "C",
        'U' => "!",
        _ => "M",
    }
}

/// A line's change marks at the gutter's right edge, like VS Code's: a bar for an added (green) or modified line,
/// a red mark on its top or bottom edge where lines were deleted.
fn change_marks(mark: u8, line_height: Pixels) -> Vec<gpui::Div> {
    use git::text::{MARK_ADDED, MARK_DELETED_ABOVE, MARK_DELETED_BELOW, MARK_MODIFIED};
    let t = theme::get();
    let bar = |color| div().absolute().top_0().bottom_0().right(z(4.)).w(z(3.)).bg(color);
    let wedge = |top: bool| {
        let h = (line_height * 0.3).max(z(3.));
        // Inside the row: a row paints over the one above it.
        div()
            .absolute()
            .right(z(1.))
            .w(z(7.))
            .h(h)
            .bg(t.git.deleted)
            .rounded(z(1.))
            .map(|d| if top { d.top_0() } else { d.bottom_0() })
    };
    let mut v = Vec::new();
    if mark & MARK_ADDED != 0 {
        v.push(bar(t.git.added));
    } else if mark & MARK_MODIFIED != 0 {
        v.push(bar(t.git.modified));
    }
    if mark & MARK_DELETED_ABOVE != 0 {
        v.push(wedge(true));
    }
    if mark & MARK_DELETED_BELOW != 0 {
        v.push(wedge(false));
    }
    v
}

/// Syntax spans per shown line (display byte ranges, `syntax::Class` ids).
pub type LineColors = Arc<Vec<Vec<(std::ops::Range<u32>, u8)>>>;

impl Content {
    /// The content to show, plus the raw text for syntax highlighting.
    pub fn prepare(t: FileText) -> (Self, Option<String>) {
        match t {
            FileText::Binary => (Self::Binary, None),
            FileText::Lines { lines, truncated, raw } => {
                let lines = Arc::new(lines.into_iter().map(SharedString::from).collect());
                (Self::Lines { lines, truncated }, Some(raw))
            }
        }
    }

    /// Highlighted spans of `raw` mapped onto the shown lines (tabs expanded, long lines cut).
    pub fn colors(raw: &str, h: &syntax::Highlighted) -> LineColors {
        Arc::new(
            raw.lines()
                .zip(&h.lines)
                .map(|(line, spans)| {
                    git::text::display_spans(line, spans).into_iter().map(|(r, c)| (r, u8::from(c))).collect()
                })
                .collect(),
        )
    }
}

/// A picture laid out in a scrollable, tinted pane: its size and the scale it's shown at.
pub struct Picture {
    pub area: gpui::Stateful<gpui::Div>,
    /// The picture's own size (None until gpui has decoded it, or when it can't).
    pub natural: Option<(f32, f32)>,
    pub scale: f32,
}

/// Lays out `image` at `zoom` (a factor of its own size), or fitted into the pane (never above 100 %) when None, on a
/// checkerboard. `pane` holds the pane's size from the last paint; a new size notifies `owner` to lay it out again.
#[allow(clippy::too_many_arguments)]
pub fn picture(
    id: &'static str,
    image: Arc<gpui::Image>,
    // Pixels per point: 2 for a picture rendered at twice its size (a PDF page); an SVG is known by its format.
    hidpi: bool,
    pane: &Rc<Cell<gpui::Size<Pixels>>>,
    zoom: Option<f32>,
    owner: gpui::EntityId,
    window: &mut Window,
    cx: &mut gpui::App,
) -> Picture {
    let t = theme::get();
    // gpui rasterizes an SVG at twice its size (sharp up to 200 %): its own size is half the pixels.
    let density = if hidpi || image.format() == gpui::ImageFormat::Svg { gpui::SMOOTH_SVG_SCALE_FACTOR } else { 1. };
    let natural = image.clone().use_render_image(window, cx).map(|r| {
        let s = r.size(0);
        ((s.width.0.max(1) as f32 / density).round(), (s.height.0.max(1) as f32 / density).round())
    });
    let size = pane.get();
    let fit = natural.map_or(1., |(w, h)| {
        if size.width > Pixels::ZERO && size.height > Pixels::ZERO {
            // A margin around a fitted picture, like the diff's padding.
            let room = |p: Pixels| (f32::from(p) - 2. * f32::from(z(space::LG))).max(1.);
            (room(size.width) / w).min(room(size.height) / h).min(1.)
        } else {
            1.
        }
    });
    let scale = zoom.unwrap_or(fit);
    let img = gpui::img(image)
        .size_full()
        .object_fit(gpui::ObjectFit::Contain)
        .with_fallback(|| ui::note("Couldn't show this image").into_any_element());
    let shown = match natural {
        // Not decoded yet (or not decodable): gpui shows the fallback or nothing until it is.
        None => div().size_full().child(img),
        Some((w, h)) => div()
            .flex_none()
            .w(px(w * scale)) // unscaled: the picture's own pixels at its zoom, not UI sizes
            .h(px(h * scale)) // unscaled: as above
            // Behind transparent pixels: a checkerboard of the pane's own tint.
            .bg(gpui::checkerboard(t.bg.hover, f32::from(z(8.))))
            .border_1()
            .border_color(t.border.subtle)
            .child(img),
    };
    let pane = pane.clone();
    let area = div()
        .id(id)
        .relative()
        .flex_1()
        .min_h_0()
        .overflow_scroll()
        .bg(t.bg.panel)
        // `m_auto`, not justify/items center: a picture bigger than the pane must start at its edge, or the overflow
        // on the left and top can't be scrolled to.
        .child(div().min_w_full().min_h_full().flex().p(z(space::LG)).child(shown.m_auto()))
        // The pane's size for "fit": measured at paint, a new size lays the picture out again.
        .child(
            canvas(
                move |bounds, _, cx| {
                    if pane.get() != bounds.size {
                        pane.set(bounds.size);
                        cx.notify(owner);
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        );
    Picture { area, natural, scale }
}

pub fn is_pdf(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// Blocking: page `index` of a PDF as a picture at twice its size (sharp up to 200 %, like an SVG), and the page
/// count. None: not a PDF hayro can read (encrypted, damaged). The page's picture is None when it didn't render.
pub fn render_pdf(data: &Arc<Vec<u8>>, index: usize) -> Option<(usize, Option<Arc<gpui::Image>>)> {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::{PixmapSettings, RenderCache, RenderSettings};
    // A hostile file must not take the app down: hayro is young, a panic in it is a page that doesn't render.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let pdf = hayro::hayro_syntax::Pdf::new(data.clone()).ok()?;
        let pages = pdf.pages();
        let image = pages.get(index).and_then(|page| {
            let (w, h) = page.render_dimensions();
            // Pixmap sides are u16, and a huge page would take gigabytes: at most 8192 px a side and 32 Mpx.
            let scale = 2f32.min(8192. / w.max(h).max(1.)).min((32e6 / (w * h).max(1.)).sqrt());
            let settings = PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: hayro::vello_cpu::color::palette::css::WHITE,
            };
            let pixmap = hayro::render(
                page,
                &RenderCache::new(),
                &InterpreterSettings::default(),
                &RenderSettings::default(),
                &settings,
            );
            let png = pixmap.into_png().ok()?;
            Some(Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, png)))
        });
        Some((pages.len(), image))
    }))
    .ok()
    .flatten()
}

/// Files with a rendered view besides their text, and the header button that switches to it.
#[derive(Clone, Copy, PartialEq)]
pub enum Alt {
    Svg,
    Table,
    Markdown,
}

impl Alt {
    pub fn of(path: &Path) -> Option<Self> {
        if image_format(path) == Some(gpui::ImageFormat::Svg) {
            Some(Self::Svg)
        } else if crate::table::is_table(path) {
            Some(Self::Table)
        } else if crate::markdown::is_markdown(path) {
            Some(Self::Markdown)
        } else {
            None
        }
    }

    /// The button's label when the text shows.
    fn view(self) -> &'static str {
        match self {
            Self::Svg => "Show image",
            Self::Table => "Show table",
            Self::Markdown => "Show preview",
        }
    }
}

/// Columns are at most this many characters wide (longer cells are cut).
pub const MAX_COLUMN_CHARS: usize = 40;

fn table_content(path: &Path, text: &str) -> Content {
    let t = crate::table::parse(text, crate::table::delimiter(path, text));
    let mut widths: Vec<usize> = Vec::new();
    let rows: Vec<Vec<SharedString>> = t
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .map(|(i, cell)| {
                    let cell = cell.trim_end_matches(['\r', '\n']).replace("\r\n", "\n").replace('\n', " ↵ ");
                    if widths.len() <= i {
                        widths.resize(i + 1, 1);
                    }
                    widths[i] = widths[i].max(cell.chars().count().min(MAX_COLUMN_CHARS));
                    SharedString::from(cell)
                })
                .collect()
        })
        .collect();
    // A column of numbers (below the header, empty cells aside) reads better right-aligned.
    let numeric = |i: usize| {
        let mut cells = rows.iter().skip(1).filter_map(|r| r.get(i)).filter(|c| !c.is_empty()).peekable();
        cells.peek().is_some() && cells.all(|c| c.replace(',', ".").parse::<f64>().is_ok())
    };
    let widths = widths.iter().enumerate().map(|(i, &w)| (w, numeric(i))).collect();
    Content::Table { rows: Arc::new(rows), widths: Arc::new(widths), truncated: t.truncated }
}

/// What `table_grid` draws: rows of cells (the first is the header), column widths in characters (and whether
/// the column is numeric: right-aligned).
pub struct Grid {
    pub rows: Arc<Vec<Vec<SharedString>>>,
    pub widths: Arc<Vec<(usize, bool)>>,
    /// A last row saying more exists.
    pub footer: Option<&'static str>,
    /// Cells with exactly this text are drawn faint (the database view's NULL).
    pub dim: Option<&'static str>,
    pub line_height: Pixels,
    pub cell_width: Pixels,
    pub font_size: Pixels,
    /// Horizontal scroll, kept by the owner (`x_of`).
    pub x: Pixels,
    pub scroll: UniformListScrollHandle,
    pub drag: scrollbar::Drag,
    /// The highlighted cell: row (below the header), column.
    pub selected: Option<(usize, usize)>,
    /// The column whose header shows a sort arrow, and whether it's descending.
    pub sort: Option<(usize, bool)>,
}

/// A press on a cell of a `table_grid`: its row (None: the header) and column.
pub type Pick<V> = fn(&mut V, Option<usize>, usize, &mut Window, &mut Context<V>);

/// A read-only table: a sticky header, virtualized rows with zebra stripes, horizontal scroll (Shift+wheel too).
/// `pick`: cells can be clicked.
pub fn table_grid<V: 'static>(
    g: Grid,
    cx: &mut Context<V>,
    x_of: fn(&mut V) -> &mut Pixels,
    pick: Option<Pick<V>>,
) -> gpui::AnyElement {
    let t = theme::get();
    let Grid { rows, widths, footer, dim, line_height: lh, cell_width: cw, font_size, x, scroll, drag, selected, sort } =
        g;
    let me = cx.entity().downgrade();
    let pad = z(space::MD);
    let col_w: Arc<Vec<(Pixels, bool)>> =
        Arc::new(widths.iter().map(|&(n, num)| (cw * n as f32 + pad * 2., num)).collect());
    let total: Pixels = col_w.iter().fold(Pixels::ZERO, |a, c| a + c.0);
    let row_el = {
        let col_w = col_w.clone();
        move |cells: &[SharedString], row: Option<usize>| {
            let header = row.is_none();
            let t = theme::get();
            div().flex().h(lh).ml(-x).pl(pad).children(col_w.iter().enumerate().map(|(i, &(w, num))| {
                let cell = cells.get(i).cloned().unwrap_or_default();
                let faint = !header && dim.is_some_and(|d| cell == d);
                let arrow = sort
                    .filter(|s| header && s.0 == i)
                    .map(|s| if s.1 { icon::CHEVRON_DOWN } else { icon::CHEVRON_UP });
                let me = me.clone();
                div()
                    .flex_none()
                    .w(w)
                    .px(pad)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(num, |d| d.text_right())
                    .border_r_1()
                    .border_color(t.border.subtle)
                    .when(header, |d| d.text_color(t.text.primary).font_weight(gpui::FontWeight::SEMIBOLD))
                    .when(faint, |d| d.text_color(t.text.faint))
                    .when(row.is_some() && selected == row.map(|r| (r, i)), |d| d.bg(t.bg.selected_focus))
                    .when_some(pick, |d, pick| {
                        d.cursor_pointer().hover(|s| s.bg(t.bg.hover)).on_mouse_down(
                            MouseButton::Left,
                            move |_, window, cx| {
                                let _ = me.update(cx, |v, cx| pick(v, row, i, window, cx));
                            },
                        )
                    })
                    .map(|d| match arrow {
                        Some(a) => d.child(
                            div()
                                .flex()
                                .items_center()
                                .when(num, |d| d.justify_end())
                                .gap(z(space::XS))
                                .child(div().min_w_0().text_ellipsis().child(cell))
                                .child(crate::ui::icon(a, 12., t.accent)),
                        ),
                        None => d.child(cell),
                    })
            }))
        }
    };
    let header = row_el(&rows[0], None);
    let body_rows = rows.len() - 1 + footer.is_some() as usize;
    let list = uniform_list("table-rows", body_rows, {
        let (rows, row_el) = (rows.clone(), row_el.clone());
        move |range, _, _| {
            let t = theme::get();
            range
                .map(|ix| match rows.get(ix + 1) {
                    Some(r) => row_el(r, Some(ix))
                        .when(ix % 2 == 1, |d| d.bg(t.bg.hover.opacity(0.35)))
                        .text_color(t.diff.context),
                    None => div().h(lh).px(pad).text_color(t.state.needs_you).child(footer.unwrap_or_default()),
                })
                .collect::<Vec<_>>()
        }
    })
    .track_scroll(&scroll)
    .size_full();
    let max_x = total;
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .font_family(MONO_FONT)
        .font_features(gpui::FontFeatures::disable_ligatures())
        .text_size(font_size)
        .line_height(lh)
        .overflow_hidden()
        .on_scroll(cx.listener(move |v, ev: &ScrollEvent, _, cx| {
            let d = ev.delta.pixel_delta(lh);
            let dx = if d.x == Pixels::ZERO && ev.modifiers.shift { d.y } else { d.x };
            if dx != Pixels::ZERO {
                let x = x_of(v);
                *x = (*x - dx).clamp(Pixels::ZERO, max_x);
                cx.notify();
            }
        }))
        .child(
            div()
                .flex_none()
                .bg(t.bg.elevated)
                .border_b_1()
                .border_color(t.border.strong)
                .overflow_hidden()
                .child(header),
        )
        .child(div().relative().flex_1().min_h_0().overflow_hidden().child(list).child(scrollbar(
            scroll,
            drag,
            cx.entity_id(),
        )))
        .into_any_element()
}

/// "512 B", "14.2 KB", "3.1 MB".
pub fn fmt_bytes(n: usize) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f32 / 1024.),
        _ => format!("{:.1} MB", n as f32 / 1_048_576.),
    }
}

/// The format of a file the preview shows as a picture, from its extension.
pub fn image_format(path: &Path) -> Option<gpui::ImageFormat> {
    use gpui::ImageFormat as F;
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => F::Png,
        "jpg" | "jpeg" => F::Jpeg,
        "gif" => F::Gif,
        "webp" => F::Webp,
        "svg" => F::Svg,
        "bmp" => F::Bmp,
        "ico" => F::Ico,
        "tif" | "tiff" => F::Tiff,
        _ => return None,
    })
}

/// Bigger images aren't decoded: "too large".
pub const MAX_IMAGE_BYTES: u64 = 64 << 20;

/// Image zoom steps (Ctrl+= / Ctrl+- / Ctrl+wheel) and their limits, as a factor of the image's own size.
const ZOOM_STEP: f32 = 1.25;
const ZOOM_MIN: f32 = 0.05;
const ZOOM_MAX: f32 = 32.;

/// What a file holds, read off the UI thread.
pub enum Loaded {
    /// Editable text, and the hash of the bytes it came from.
    Edit { rope: Rope, format: Format, hash: u64 },
    /// Shown read-only (`why`), with the raw text for syntax colors.
    View { content: Content, raw: Option<String>, why: ReadOnly },
}

impl Loaded {
    /// Blocking: run off the UI thread. `source`: a file with a rendered view (`Alt`) as its text.
    pub fn read(path: &Path, source: bool) -> std::io::Result<Self> {
        if let Some(format) = image_format(path).filter(|f| !(source && *f == gpui::ImageFormat::Svg)) {
            let mut bytes = Vec::new();
            std::fs::File::open(path)?.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_IMAGE_BYTES {
                return Ok(Self::View { content: Content::Binary, raw: None, why: ReadOnly::TooLarge });
            }
            let content = Content::Image(Arc::new(gpui::Image::from_bytes(format, bytes)));
            return Ok(Self::View { content, raw: None, why: ReadOnly::Image });
        }
        if is_pdf(path) {
            let mut data = Vec::new();
            std::fs::File::open(path)?.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut data)?;
            if data.len() as u64 > MAX_IMAGE_BYTES {
                return Ok(Self::View { content: Content::Binary, raw: None, why: ReadOnly::TooLarge });
            }
            let data = Arc::new(data);
            let (pages, image) = render_pdf(&data, 0).unwrap_or((0, None));
            return Ok(Self::View {
                content: Content::Pdf { data, pages, page: 0, image },
                raw: None,
                why: ReadOnly::Pdf,
            });
        }
        let bytes = git::text::read_capped(path)?;
        if !source && crate::table::is_table(path) && !bytes[..bytes.len().min(8192)].contains(&0) {
            let cut = bytes.len() > git::text::MAX_FILE_BYTES;
            let text = String::from_utf8_lossy(&bytes[..bytes.len().min(git::text::MAX_FILE_BYTES)]);
            let mut content = table_content(path, &text);
            if let Content::Table { truncated, .. } = &mut content {
                *truncated |= cut;
            }
            return Ok(Self::View { content, raw: None, why: ReadOnly::Table });
        }
        if !source && crate::markdown::is_markdown(path) && !bytes[..bytes.len().min(8192)].contains(&0) {
            let text = String::from_utf8_lossy(&bytes[..bytes.len().min(git::text::MAX_FILE_BYTES)]);
            let blocks = crate::markdown::parse(&text);
            return Ok(Self::View { content: Content::Markdown(Arc::new(blocks)), raw: None, why: ReadOnly::Preview });
        }
        Ok(match editor::load(&bytes) {
            Ok((rope, format)) => Self::Edit { hash: editor::hash(&bytes), rope, format },
            Err(why) => {
                let (content, raw) = Content::prepare(git::text::file_text(bytes));
                Self::View { content, raw, why }
            }
        })
    }
}

/// Above the text when the file and my edits disagree.
enum Banner {
    /// Changed on disk while I have unsaved edits: that version, to reload on request.
    Changed {
        rope: Rope,
        format: Format,
        hash: u64,
    },
    /// Ctrl+S found the file changed since it was loaded.
    SaveConflict,
    Failed(SharedString),
    /// Information only (a silent reload); goes away by itself.
    Notice(SharedString),
}

/// How long a `Banner::Notice` stays.
const NOTICE: std::time::Duration = std::time::Duration::from_secs(4);

/// The editing state of an editable file.
struct Editor {
    buf: Buffer,
    format: Format,
    /// Hash of the bytes we loaded or last saved: a different hash on disk means someone else wrote the file.
    base: u64,
    lang: Option<syntax::Lang>,
    /// Raw-line spans; shifted on each edit, replaced when a re-highlight of the current version lands.
    colors: Vec<Spans>,
    /// A highlight is running (at most one; the newest text runs after it).
    coloring: bool,
    cancel: Arc<AtomicUsize>,
    banner: Option<Banner>,
    /// "Show diff": the file on disk vs my text, shown instead of the text.
    compare: Option<Arc<Vec<(char, SharedString)>>>,
    /// Horizontal scroll of the text (the gutter stays); never past the widest line.
    hscroll: Pixels,
    /// The widest line in display columns, for the buffer version it was counted for.
    widest: Cell<(u64, usize)>,
    /// The horizontal scrollbar's drag.
    hdrag: scrollbar::Drag,
    /// Change marks per line against the file at HEAD (`git::text::MARK_*`), like VS Code's gutter; empty when
    /// the file has no git changes. Recomputed off the UI thread after edits.
    git_marks: Arc<Vec<u8>>,
    /// A mark run is going (at most one; the newest text runs after it).
    marking: bool,
    /// The same marks as runs along the scrollbar: (start, end) as fractions of the lines, and the mark.
    git_ticks: Arc<Vec<(f32, f32, u8)>>,
    /// The buffer version being saved, and the id of a save on the host.
    saving: Option<(u64, u64)>,
    notice_gen: u64,
    _notice: Task<()>,
    _watch: Option<git::FileWatcher>,
    _wake: Task<()>,
}

/// Where a host's file is (`remote::Save`), and its text there as last heard, for "Show diff".
pub struct HostFile {
    pub tab: u64,
    root: String,
    /// None since my last save: whatever is read next is news.
    theirs: Option<String>,
    /// The session is in another directory by now: its files there are others.
    pub moved: bool,
}

impl HostFile {
    /// None when the file can't be edited (`FileText::version`).
    pub fn new(f: &crate::remote::FileText) -> Option<(Self, Rope, Format, u64)> {
        let (version, text) = (f.version?, f.text.as_ref()?);
        let (rope, format) = editor::load(text.as_bytes()).ok()?;
        Some((
            Self { tab: f.tab, root: f.root.clone(), theirs: Some(text.clone()), moved: false },
            rope,
            format,
            version,
        ))
    }
}

/// The file preview over the terminal, one per file tab; text files up to `editor::MAX_BYTES` are edited right
/// here. Esc goes back to the terminal, Ctrl+W closes the tab (each asking first while there are unsaved edits).
pub struct FileView {
    /// A host's file (`host`): its path there, under the session's directory.
    pub path: PathBuf,
    /// Remote mode: the file is on the connected host, read and saved over the connection.
    pub host: Option<HostFile>,
    /// The repo it's in: its status entry enables "Show diff" (and re-reads a read-only file on refreshes).
    pub repo: Option<PathBuf>,
    /// The tree root the header shows the path relative to.
    base: Option<PathBuf>,
    change: Option<git::FileChange>,
    /// The file's text at HEAD (empty for a new file) for the gutter's change marks, and the status entry it was
    /// read for (read again when that changes: an edit saved, a commit).
    git_base: Option<(git::FileChange, Arc<str>)>,
    /// Read-only files.
    content: Option<Content>,
    read_only: Option<ReadOnly>,
    editor: Option<Editor>,
    /// Read-only files: arrives after the content (or never: unknown language, too big, too slow).
    colors: Option<LineColors>,
    failed: bool,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    /// The rendered Markdown's scroll (a plain scrolling element, not a list), for its scrollbar.
    md_scroll: gpui::ScrollHandle,
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
    line_height: Pixels,
    cell_width: Pixels,
    /// One px under the terminal's font size (Settings → Terminal).
    font_size: Pixels,
    /// A line to show once the content has arrived (opened from a `path:line` link).
    go_to: Option<usize>,
    /// A search hit: its 0-based line and the matched text, marked in that line.
    mark: Option<(usize, SharedString)>,
    /// The word completion popup (editor only): its words, the chosen one, where the typed part starts.
    completion: Option<Completion>,
    /// A file with a rendered view (`Alt`) shown as its text instead.
    pub source: bool,
    /// Image zoom as a factor of the image's own size; None fits it into the pane (never above 100 %).
    zoom: Option<f32>,
    /// The image pane's size at the last paint, and the scale the image was shown at (for zoom steps from "fit").
    pane: Rc<Cell<gpui::Size<Pixels>>>,
    shown: Cell<f32>,
    /// The table view's horizontal scroll.
    table_x: Pixels,
    /// The PDF page being rendered (`pdf_page`), and its number: a newer request wins.
    pdf_gen: u64,
    _pdf: Task<()>,
}

struct Completion {
    items: Vec<Choice>,
    sel: usize,
    start: usize,
    /// From a language server: its whole list for this word start, filtered again as more is typed.
    all: Option<Arc<Vec<crate::lsp::Item>>>,
}

#[derive(Clone)]
struct Choice {
    label: String,
    insert: String,
    kind: &'static str,
    doc: Option<String>,
    item: Option<crate::lsp::Item>,
}

impl Choice {
    fn word(w: String) -> Self {
        Choice { label: w.clone(), insert: w, kind: "", doc: None, item: None }
    }
}

/// Most items the popup shows at once (Up/Down scroll through the rest).
const POPUP_ROWS: usize = 10;
/// Most items kept from a server's list after filtering.
const MAX_CHOICES: usize = 200;

impl FileView {
    /// Its session moved to another window.
    pub fn set_workspace(&mut self, workspace: WeakEntity<Workspace>) {
        self.workspace = workspace;
    }

    pub fn new(
        path: PathBuf,
        repo: Option<PathBuf>,
        base: Option<PathBuf>,
        m: &crate::terminal_element::Metrics,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            path,
            host: None,
            repo,
            base,
            change: None,
            git_base: None,
            content: None,
            read_only: None,
            editor: None,
            colors: None,
            failed: false,
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            md_scroll: gpui::ScrollHandle::new(),
            focus: cx.focus_handle(),
            workspace,
            line_height: m.line_height,
            cell_width: m.cell_width,
            font_size: m.font_size - z(1.),
            go_to: None,
            mark: None,
            completion: None,
            source: false,
            zoom: None,
            pane: Default::default(),
            shown: Cell::new(1.),
            table_x: Pixels::ZERO,
            pdf_gen: 0,
            _pdf: Task::ready(()),
        }
    }

    /// Edits a host's file (`HostFile::new` says whether it can be).
    pub fn of_host(
        f: &crate::remote::FileText,
        (host, rope, format, version): (HostFile, Rope, Format, u64),
        m: &crate::terminal_element::Metrics,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut v = Self::new(PathBuf::from(&f.rel), None, None, m, workspace, cx);
        v.host = Some(host);
        v.source = true; // no rendered views: the text is all there is here
        v.open_editor(rope, format, version, None, cx);
        v
    }

    /// The host's file read again: as the watcher's news of a local one.
    pub fn host_read(&mut self, f: crate::remote::FileText, cx: &mut Context<Self>) {
        let Some(h) = &mut self.host else { return };
        h.moved = f.root != h.root;
        if h.moved {
            return; // another file
        }
        // Gone there: my text stays, Ctrl+S writes it again.
        let Some(text) = f.text else { return };
        let heard = h.theirs.replace(text.clone()).as_ref() == Some(&text);
        let loaded = editor::load(text.as_bytes());
        let (hash, loaded) = match f.version {
            Some(v) => (v, loaded),
            None => (editor::hash(text.as_bytes()), Err(loaded.err().unwrap_or(ReadOnly::NotUtf8))),
        };
        if self.editor.is_none() {
            // It couldn't be edited the last time.
            return match loaded {
                Ok((rope, format)) => self.open_editor(rope, format, hash, None, cx),
                Err(why) => {
                    let content = Content::prepare(git::text::file_text(text.into_bytes())).0;
                    self.set_content(Some(content), Some(why), None, cx)
                }
            };
        }
        // Read on every change in the repo: a version my edits were told of already isn't news (its banner stays as
        // it is, or away).
        if !(heard && self.dirty()) {
            self.on_disk(text.into_bytes(), hash, loaded, cx);
        }
    }

    /// The host's answer to a save.
    pub fn host_saved(&mut self, s: crate::remote::Saved, cx: &mut Context<Self>) {
        let Some((version, _)) = self.editor.as_ref().and_then(|e| e.saving).filter(|(_, id)| *id == s.id) else {
            return; // to one given up meanwhile
        };
        let res = match (s.version, &s.theirs) {
            (Some(v), _) => Ok(Some(v)),
            (None, Some(_)) => Ok(None),
            _ => Err(s.error.unwrap_or_default()),
        };
        if let Some(h) = self.host.as_mut().filter(|_| res.is_ok()) {
            h.theirs = s.theirs;
        }
        self.saved(res, version, cx);
    }

    /// The connection broke: a save on its way gets no answer.
    pub fn host_lost(&mut self, cx: &mut Context<Self>) {
        if let Some((version, _)) = self.editor.as_ref().and_then(|e| e.saving) {
            self.saved(Err("the connection was lost. Save again once it's back.".into()), version, cx);
        }
    }

    /// A Search panel hit: shows 1-based `line` and marks `text` in it.
    pub fn go_to_match(&mut self, line: usize, text: String, cx: &mut Context<Self>) {
        self.mark = Some((line.saturating_sub(1), text.into()));
        self.go_to_line(line, cx);
        cx.notify();
    }

    /// Shows 1-based `line` near the top (a few lines of context above it), now or once the content has loaded.
    /// In the editor the cursor goes there too.
    pub fn go_to_line(&mut self, line: usize, cx: &mut Context<Self>) {
        // A line means the text: a rendered view (Markdown, table, SVG) switches to its source first.
        if !self.source && Alt::of(&self.path).is_some() {
            self.go_to = Some(line);
            self.toggle_source(cx);
            return;
        }
        if let Some(e) = &mut self.editor {
            let l = line.saturating_sub(1);
            let at = e.buf.pos(l, 0);
            e.buf.click(at, false);
            // A search hit on that line: select it.
            if let Some((ml, m)) = self.mark.take().filter(|(ml, _)| *ml == l)
                && let Some(col) = e.buf.line(ml).find(m.as_ref())
            {
                e.buf.select(e.buf.pos(ml, col), e.buf.pos(ml, col + m.len()));
            }
            self.scroll_to(line.saturating_sub(4), cx);
        } else if self.content.is_some() {
            self.scroll_to(line.saturating_sub(4), cx);
        } else {
            self.go_to = Some(line);
        }
    }

    pub fn set_metrics(&mut self, m: &crate::terminal_element::Metrics, cx: &mut Context<Self>) {
        (self.line_height, self.cell_width, self.font_size) = (m.line_height, m.cell_width, m.font_size - z(1.));
        cx.notify();
    }

    pub fn editable(&self) -> bool {
        self.editor.is_some()
    }

    /// Ctrl+= / Ctrl+- (`dir`), Ctrl+0 (None) on a shown image: zooms it and returns true; false when no image shows.
    pub fn zoom_image(&mut self, dir: Option<i32>, cx: &mut Context<Self>) -> bool {
        if !matches!(self.content, Some(Content::Image(_) | Content::Pdf { image: Some(_), .. }))
            || self.editor.is_some()
        {
            return false;
        }
        self.zoom = dir.map(|d| {
            let at = self.zoom.unwrap_or(self.shown.get());
            (at * ZOOM_STEP.powi(d.signum())).clamp(ZOOM_MIN, ZOOM_MAX)
        });
        cx.notify();
        true
    }

    /// Shows page `to` (0-based) of the PDF shown; out of range does nothing. Rendered off the UI thread; a later
    /// call wins.
    pub fn pdf_page(&mut self, to: usize, cx: &mut Context<Self>) {
        let Some(Content::Pdf { data, pages, .. }) = &self.content else { return };
        if to >= *pages || self.editor.is_some() {
            return;
        }
        let data = data.clone();
        self.pdf_gen += 1;
        let generation = self.pdf_gen;
        self._pdf = cx.spawn(async move |this, cx| {
            let d = data.clone();
            let rendered = cx.background_executor().spawn(async move { render_pdf(&d, to) }).await;
            let _ = this.update(cx, |v, cx| {
                if v.pdf_gen != generation {
                    return;
                }
                if let Some(Content::Pdf { data: now, page, image, .. }) = &mut v.content
                    && Arc::ptr_eq(now, &data)
                {
                    if let Some(old) = image.take() {
                        old.remove_asset(cx);
                    }
                    *page = to;
                    *image = rendered.and_then(|(_, i)| i);
                    cx.notify();
                }
            });
        });
    }

    /// Switch between the rendered view and the text (an editor), unless the text has unsaved edits.
    fn toggle_source(&mut self, cx: &mut Context<Self>) {
        if self.dirty() {
            return;
        }
        self.source = !self.source;
        self.editor = None;
        self.content = None;
        self.colors = None;
        // After this update: the workspace reads this view while loading.
        let ws = self.workspace.clone();
        cx.defer(move |cx| {
            let _ = ws.update(cx, |w, cx| w.load_overlay(cx));
        });
        cx.notify();
    }

    /// Unsaved edits.
    pub fn dirty(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.buf.dirty())
    }

    /// What a new view of the same file is made from: its path, repo and tree root.
    pub fn origin(&self) -> (PathBuf, Option<PathBuf>, Option<PathBuf>) {
        (self.path.clone(), self.repo.clone(), self.base.clone())
    }

    /// The user chose to discard the edits (the view is about to close).
    pub fn forget_edits(&mut self) {
        if let Some(e) = &mut self.editor {
            e.buf.mark_saved();
        }
    }

    /// The git status entry of an open editor's file (its content is watched separately).
    pub fn set_change(&mut self, change: Option<git::FileChange>, cx: &mut Context<Self>) {
        if change != self.change {
            self.change = change;
            self.load_git_base(cx);
            cx.notify();
        }
    }

    /// Reads the file's text at HEAD off the UI thread for the gutter's change marks (the editor only, local files
    /// in a repo); no git changes: no marks.
    fn load_git_base(&mut self, cx: &mut Context<Self>) {
        if self.editor.is_none() || self.host.is_some() {
            return;
        }
        let (Some(root), Some(change)) = (self.repo.clone(), self.change.clone()) else {
            self.git_base = None;
            if let Some(e) = &mut self.editor
                && !e.git_marks.is_empty()
            {
                e.git_marks = Arc::default();
                e.git_ticks = Arc::default();
                cx.notify();
            }
            return;
        };
        if self.git_base.as_ref().is_some_and(|(c, _)| *c == change) {
            return self.mark_changes(cx);
        }
        cx.spawn(async move |this, cx| {
            let c = change.clone();
            let base = cx
                .background_executor()
                .spawn(async move {
                    match c.kind {
                        // Not in HEAD: every line is new.
                        '?' | 'A' => Some(String::new()),
                        _ => git::head_text_in(&root, c.orig.as_deref().unwrap_or(&c.path), syntax::MAX_BYTES),
                    }
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.change.as_ref() != Some(&change) {
                    return; // a newer status is loading its own
                }
                v.git_base = base.map(|b| (change, b.into()));
                v.mark_changes(cx);
            });
        })
        .detach();
    }

    /// Recomputes the gutter's change marks off the UI thread: one run at a time, the newest text after it.
    fn mark_changes(&mut self, cx: &mut Context<Self>) {
        let base = self.git_base.as_ref().map(|(_, b)| b.clone());
        let Some(e) = &mut self.editor else { return };
        let Some(base) = base else {
            if !e.git_marks.is_empty() {
                e.git_marks = Arc::default();
                e.git_ticks = Arc::default();
                cx.notify();
            }
            return;
        };
        if e.marking {
            return; // the running one sees the version changed and runs again
        }
        e.marking = true;
        let (rope, version) = (e.buf.rope.clone(), e.buf.version());
        cx.spawn(async move |this, cx| {
            let marks =
                cx.background_executor().spawn(async move { git::text::line_marks(&base, &rope.to_string()) }).await;
            let _ = this.update(cx, |v, cx| {
                let Some(e) = &mut v.editor else { return };
                e.marking = false;
                if e.buf.version() != version {
                    return v.mark_changes(cx);
                }
                if *e.git_marks != marks {
                    e.git_ticks = Arc::new(ticks(&marks));
                    e.git_marks = Arc::new(marks);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Read-only content (binary, too large, …), or None: the read failed.
    pub fn set_content(
        &mut self,
        content: Option<Content>,
        why: Option<ReadOnly>,
        change: Option<git::FileChange>,
        cx: &mut Context<Self>,
    ) {
        self.read_only = why;
        match content {
            Some(c) => {
                let same = match (&self.content, &c) {
                    (Some(Content::Binary), Content::Binary) => true,
                    (Some(Content::Image(a)), Content::Image(b)) => a.id() == b.id(),
                    (Some(Content::Table { rows: a, .. }), Content::Table { rows: b, .. }) => a == b,
                    (Some(Content::Markdown(a)), Content::Markdown(b)) => a == b,
                    (Some(Content::Pdf { data: a, .. }), Content::Pdf { data: b, .. }) => a == b,
                    (Some(Content::Lines { lines: a, truncated: ta }), Content::Lines { lines: b, truncated: tb }) => {
                        a == b && ta == tb
                    }
                    _ => false,
                };
                if same && change == self.change && !self.failed {
                    return;
                }
                // Free the old picture's decoded frames (gpui keeps them until asked).
                if let Some(Content::Image(old) | Content::Pdf { image: Some(old), .. }) = self.content.take() {
                    old.remove_asset(cx);
                }
                self.content = Some(c);
                self.colors = None;
                self.failed = false;
            }
            None => self.failed = true,
        }
        self.change = change;
        if let Some(line) = self.go_to.take().filter(|_| self.content.is_some()) {
            self.scroll.scroll_to_item(line.saturating_sub(4), ScrollStrategy::Top);
        }
        cx.notify();
    }

    /// An editable file arrived: start editing it, watching it on disk and coloring it.
    pub fn open_editor(
        &mut self,
        rope: Rope,
        format: Format,
        hash: u64,
        change: Option<git::FileChange>,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = async_channel::bounded::<()>(1);
        let watch = self.host.is_none().then(|| {
            git::FileWatcher::start(&self.path, move || {
                let _ = tx.try_send(()); // a pending wakeup already covers this one
            })
            .inspect_err(|e| eprintln!("dirigent: watching {} failed: {e}", self.path.display()))
            .ok()
        });
        let wake = cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                if this.update(cx, |v, cx| v.disk_touched(cx)).is_err() {
                    break;
                }
            }
        });
        self.editor = Some(Editor {
            buf: Buffer::new(rope),
            format,
            base: hash,
            lang: syntax::detect(&self.path),
            colors: Vec::new(),
            coloring: false,
            cancel: Default::default(),
            banner: None,
            compare: None,
            hscroll: Pixels::ZERO,
            widest: Cell::new((u64::MAX, 0)),
            hdrag: Default::default(),
            git_marks: Arc::default(),
            marking: false,
            git_ticks: Arc::default(),
            saving: None,
            notice_gen: 0,
            _notice: Task::ready(()),
            _watch: watch.flatten(),
            _wake: wake,
        });
        self.content = None;
        self.read_only = None;
        self.change = change;
        if let Some(line) = self.go_to.take() {
            self.go_to_line(line, cx);
        }
        self.recolor(cx);
        self.load_git_base(cx);
        cx.notify();
    }

    /// Re-highlights the whole text off the UI thread: one run at a time, the newest version after it; a result for
    /// an older version is dropped (the shifted spans stay meanwhile). Notifies only when the colors differ.
    fn recolor(&mut self, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        let Some(lang) = e.lang.filter(|_| !crate::diff_syntax::syntax_off()) else { return };
        if e.coloring {
            return; // the running one sees the version changed and runs again
        }
        e.coloring = true;
        let (rope, version, cancel) = (e.buf.rope.clone(), e.buf.version(), e.cancel.clone());
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let colors = cx
                .background_executor()
                .spawn(async move {
                    let text = rope.to_string();
                    let h = syntax::highlight(lang, &text, &cancel).ok()?;
                    Some(
                        h.lines
                            .into_iter()
                            .map(|l| l.into_iter().map(|(r, c)| (r, u8::from(c))).collect())
                            .collect::<Vec<Spans>>(),
                    )
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                let Some(e) = &mut v.editor else { return };
                e.coloring = false;
                crate::perf::event_with(|| format!("editor recolor {:.1} ms", started.elapsed().as_secs_f64() * 1e3));
                if e.buf.version() != version {
                    return v.recolor(cx);
                }
                if let Some(c) = colors
                    && c != e.colors
                {
                    e.colors = c;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The watcher saw the file touched: read it off the UI thread and compare.
    fn disk_touched(&mut self, cx: &mut Context<Self>) {
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let bytes = cx.background_executor().spawn(async move { git::text::read_capped(&path).ok() }).await;
            // Gone (deleted, mid-rename): keep my text; Ctrl+S writes it again.
            let Some(bytes) = bytes else { return };
            let (hash, loaded) = (editor::hash(&bytes), editor::load(&bytes));
            let _ = this.update(cx, |v, cx| v.on_disk(bytes, hash, loaded, cx));
        })
        .detach();
    }

    fn on_disk(&mut self, bytes: Vec<u8>, hash: u64, loaded: Result<(Rope, Format), ReadOnly>, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        if hash != e.base && editor::save_bytes(&e.buf.rope, e.format) == bytes {
            // Someone wrote exactly my text: it's saved now.
            e.base = hash;
            e.buf.mark_saved();
            e.banner = None;
            return cx.notify();
        }
        match editor::on_disk_change(e.buf.dirty(), hash, e.base) {
            DiskChange::Ignore => {}
            DiskChange::Reload => match loaded {
                Ok((rope, format)) => {
                    e.buf.reload(rope);
                    (e.format, e.base, e.compare) = (format, hash, None);
                    e.buf.take_edits();
                    crate::perf::event("editor reloaded from disk");
                    self.notice("Reloaded: file changed on disk", cx);
                    self.recolor(cx);
                    self.mark_changes(cx);
                    cx.notify();
                }
                Err(why) => {
                    // Not editable any more (binary now, too large): show it read-only.
                    self.editor = None;
                    self.set_content(
                        Some(Content::prepare(git::text::file_text(bytes)).0),
                        Some(why),
                        self.change.clone(),
                        cx,
                    );
                }
            },
            DiskChange::Banner => {
                e.banner = Some(match loaded {
                    Ok((rope, format)) => Banner::Changed { rope, format, hash },
                    Err(why) => Banner::Failed(
                        format!("Changed on disk, and the new version can't be edited ({}).", why.label()).into(),
                    ),
                });
                cx.notify();
            }
        }
    }

    /// A short notice in the banner row, gone after `NOTICE` (unless something replaced it meanwhile).
    fn notice(&mut self, text: &'static str, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        e.banner = Some(Banner::Notice(text.into()));
        e.notice_gen += 1;
        let generation = e.notice_gen;
        e._notice = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE).await;
            let _ = this.update(cx, |v, cx| {
                if let Some(e) = &mut v.editor
                    && e.notice_gen == generation
                    && matches!(e.banner, Some(Banner::Notice(_)))
                {
                    e.banner = None;
                    cx.notify();
                }
            });
        });
    }

    /// Banner: take the disk version, dropping my edits (undo doesn't bring them back: see `Buffer::reload`).
    fn reload_from_banner(&mut self, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        let Some(Banner::Changed { rope, format, hash }) = e.banner.take() else { return };
        e.buf.reload(rope);
        (e.format, e.base, e.compare) = (format, hash, None);
        e.buf.take_edits();
        self.recolor(cx);
        self.mark_changes(cx);
        cx.notify();
    }

    /// Ctrl+S (`force`: the banner's Overwrite). Off the UI thread: re-check the disk, then write in place.
    fn save(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        if e.saving.is_some() {
            return;
        }
        let bytes = editor::save_bytes(&e.buf.rope, e.format);
        let (path, base, version) = (self.path.clone(), e.base, e.buf.version());
        static SAVES: AtomicU64 = AtomicU64::new(1);
        let id = SAVES.fetch_add(1, Ordering::Relaxed);
        e.saving = Some((version, id));
        if let Some(h) = &self.host {
            let q = crate::remote::Save {
                id,
                tab: h.tab,
                rel: path.to_string_lossy().into_owned(),
                root: h.root.clone(),
                text: String::from_utf8(bytes).expect("a rope is UTF-8"),
                base,
                force,
            };
            // `host_saved` has the answer.
            if !self.workspace.update(cx, |w, _| w.remote_save(q)).unwrap_or(false) {
                self.saved(Err("not connected to the host".into()), version, cx);
            }
            return;
        }
        cx.spawn(async move |this, cx| {
            let res =
                cx.background_executor().spawn(async move { editor::write_checked(&path, &bytes, base, force) }).await;
            let _ = this.update(cx, |v, cx| v.saved(res, version, cx));
        })
        .detach();
    }

    /// A save of buffer `version` is over: the hash written, None (a conflict), or why it failed.
    fn saved(&mut self, res: Result<Option<u64>, String>, version: u64, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        e.saving = None;
        match res {
            Ok(Some(hash)) => {
                e.base = hash;
                e.buf.mark_saved_at(version);
                e.banner = None;
                e.compare = None;
                crate::perf::event("editor saved");
            }
            Ok(None) => e.banner = Some(Banner::SaveConflict),
            Err(err) => e.banner = Some(Banner::Failed(format!("Couldn't save: {err}").into())),
        }
        cx.notify();
    }

    /// "Show diff": the file on disk vs my text, computed off the UI thread.
    fn show_compare(&mut self, cx: &mut Context<Self>) {
        let Some(e) = &self.editor else { return };
        let (path, mine) = (self.path.clone(), e.buf.rope.clone());
        let theirs = self.host.as_ref().map(|h| h.theirs.clone().unwrap_or_default());
        cx.spawn(async move |this, cx| {
            let rows = cx
                .background_executor()
                .spawn(async move {
                    let disk = match theirs {
                        Some(t) => Some(t.into_bytes()),
                        None => git::text::read_capped(&path).ok(),
                    };
                    let disk = disk.and_then(|b| editor::load(&b).ok());
                    let disk = disk.map(|(r, _)| r.to_string()).unwrap_or_default();
                    git::text::line_diff(&disk, &mine.to_string())
                        .into_iter()
                        .map(|(k, l)| (k, SharedString::from(git::text::display_line(&l, 0))))
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                if let Some(e) = &mut v.editor {
                    e.compare = Some(Arc::new(rows));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Rows that fit the view (PageUp/PageDown).
    fn page_rows(&self) -> usize {
        let h = self.scroll.0.borrow().last_item_size.map_or(Pixels::ZERO, |s| s.item.height);
        ((h / self.line_height) as usize).saturating_sub(1).max(1)
    }

    /// The preview font's advance (monospace): the terminal's cell scaled to the 1 px smaller size.
    fn char_width(&self) -> Pixels {
        self.cell_width * (f32::from(self.font_size) / f32::from(self.font_size + z(1.)))
    }

    fn gutter_width(&self, lines: usize) -> Pixels {
        self.cell_width * lines.to_string().len().max(3) as f32 + z(space::XL)
    }

    /// The editor's text area width: the list's, less the gutter and the vertical scrollbar's room.
    fn text_width(&self) -> Pixels {
        let lines = self.editor.as_ref().map_or(0, |e| e.buf.len_lines());
        let list = self.scroll.0.borrow().last_item_size.map_or(Pixels::ZERO, |s| s.item.width);
        list - self.gutter_width(lines) - z(scrollbar::WIDTH)
    }

    /// How far the text scrolls horizontally: the widest line past the text area (and a little room after it), 0
    /// when every line fits.
    fn hscroll_max(&self) -> Pixels {
        let Some(e) = &self.editor else { return Pixels::ZERO };
        let (version, cached) = e.widest.get();
        let widest = if version == e.buf.version() {
            cached
        } else {
            let w = e.buf.widest_display();
            e.widest.set((e.buf.version(), w));
            w
        };
        let width = self.text_width();
        if width <= Pixels::ZERO {
            return Pixels::ZERO;
        }
        (self.char_width() * (widest + 2) as f32 - width).max(Pixels::ZERO)
    }

    /// Scrolls so the cursor is visible (vertically next frame via the list, horizontally now).
    fn reveal_cursor(&mut self) {
        let cw = self.char_width();
        let width = self.text_width();
        let Some(e) = &mut self.editor else { return };
        let line = e.buf.line_col(e.buf.cursor()).0;
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
        let x = cw * e.buf.cursor_disp_col() as f32;
        let margin = cw * 4.;
        if x < e.hscroll + margin {
            e.hscroll = (x - margin).max(Pixels::ZERO);
        } else if width > margin * 2. && x > e.hscroll + width - margin {
            e.hscroll = x - width + margin;
        }
    }

    /// A key in the editor; false when it isn't the editor's (Esc, app shortcuts, a read-only file).
    fn editor_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let page = self.page_rows();
        let Some(e) = &mut self.editor else { return false };
        let m = &ks.modifiers;
        if e.compare.is_some() || m.platform || m.function {
            return false;
        }
        let v0 = e.buf.version();
        let plain = !m.control && !m.shift && !m.alt;
        // The open popup takes Up/Down/Tab/Enter (Esc: the view's key handler).
        if let Some(c) = &mut self.completion {
            match ks.key.as_str() {
                "up" | "down" if plain => {
                    let n = c.items.len();
                    c.sel = if ks.key == "up" { (c.sel + n - 1) % n } else { (c.sel + 1) % n };
                    self.want_doc(cx);
                    cx.notify();
                    return true;
                }
                "tab" | "enter" if plain => {
                    let c = self.completion.take().expect("open");
                    let cursor = e.buf.cursor();
                    e.buf.select(c.start, cursor);
                    e.buf.insert(&c.items[c.sel].insert, false);
                    return self.after_edit(v0, cx);
                }
                _ => {}
            }
        }
        let force = ks.key == "space" && m.control && !m.shift && !m.alt;
        let ctrl = crate::keys::primary(m) && crate::keys::ctrl(ks);
        match (ks.key.as_str(), ctrl) {
            _ if force => {}
            ("s", true) if !m.shift && !m.alt => {
                self.save(false, cx);
                return true;
            }
            ("v", true) if !m.shift && !m.alt => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    e.buf.paste(&text);
                }
            }
            _ => match e.buf.key(&ks.key, crate::keys::text(ks).as_deref(), ctrl, m.shift, page) {
                EditKey::Ignored => return false,
                EditKey::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                EditKey::Changed | EditKey::Moved => {}
            },
        }
        // Typing a word character or `.` (or Backspace while it's open) refreshes the popup; anything else closes
        // it.
        let typed = !m.control && ks.key_char.as_deref().is_some_and(|s| s.chars().all(crate::complete::is_word));
        let dot = !m.control && ks.key_char.as_deref() == Some(".");
        let back = ks.key == "backspace" && self.completion.is_some();
        if force || typed || dot || back {
            self.complete(force, dot, cx);
        } else {
            self.completion = None;
        }
        self.after_edit(v0, cx)
    }

    /// The popup for the word before the cursor. A Godot script asks Godot's language server (members after `.`,
    /// everything in scope), its list then filtered here while typing; other files, or Godot not running: words of
    /// this file (from three letters, or any with Ctrl+Space).
    fn complete(&mut self, force: bool, dot: bool, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_ref().filter(|e| e.buf.selection().is_empty()) else {
            self.completion = None;
            return;
        };
        let cursor = e.buf.cursor();
        let (start, prefix) = crate::complete::prefix(&e.buf.rope, cursor);
        if self.host.is_none() && crate::lsp::godot_root(&self.path).is_some() {
            // Same word as the server's list: filter it, no new request.
            if let Some(all) = self.completion.as_ref().filter(|c| c.start == start && !dot).and_then(|c| c.all.clone())
            {
                self.completion = server_choices(all, start, &prefix);
                self.want_doc(cx);
                return;
            }
            if dot || force || !prefix.is_empty() {
                self.completion = None;
                self.ask_server(start, dot, force, cx);
                return;
            }
        }
        self.completion = self.word_choices(force);
    }

    fn word_choices(&self, force: bool) -> Option<Completion> {
        let e = self.editor.as_ref()?;
        let cursor = e.buf.cursor();
        let (start, prefix) = crate::complete::prefix(&e.buf.rope, cursor);
        if prefix.chars().count() < crate::complete::MIN_PREFIX && !force {
            return None;
        }
        let items: Vec<Choice> =
            crate::complete::candidates(&e.buf.rope, &prefix, cursor).into_iter().map(Choice::word).collect();
        (!items.is_empty()).then_some(Completion { items, sel: 0, start, all: None })
    }

    /// Godot's completion off the UI thread; shown if the cursor is still in the same word, else dropped. No
    /// server (the editor isn't running): this file's words.
    fn ask_server(&mut self, start: usize, dot: bool, force: bool, cx: &mut Context<Self>) {
        let Some(e) = &self.editor else { return };
        let (path, text) = (self.path.clone(), e.buf.rope.to_string());
        let (line, col) = e.buf.line_col(e.buf.cursor());
        cx.spawn(async move |this, cx| {
            let got = cx
                .background_executor()
                .spawn(async move { crate::lsp::godot(&path)?.complete(&path, &text, line, col, dot) })
                .await;
            let _ = this.update(cx, |v, cx| {
                let Some(e) = &v.editor else { return };
                let (now, prefix) = crate::complete::prefix(&e.buf.rope, e.buf.cursor());
                if now != start || !e.buf.selection().is_empty() {
                    return; // moved on meanwhile
                }
                v.completion = match got {
                    Some(items) => server_choices(Arc::new(items), start, &prefix),
                    None => v.word_choices(force),
                };
                v.want_doc(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The selected server item's documentation, fetched once (shown beside the list).
    fn want_doc(&mut self, cx: &mut Context<Self>) {
        let Some(c) = &self.completion else { return };
        let Some(item) = c.items.get(c.sel).filter(|ch| ch.doc.is_none()).and_then(|ch| ch.item.clone()) else {
            return;
        };
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let want = item.clone();
            let doc = cx.background_executor().spawn(async move { crate::lsp::godot(&path)?.resolve(&want) }).await;
            let _ = this.update(cx, |v, cx| {
                if let Some(ch) =
                    v.completion.as_mut().and_then(|c| c.items.iter_mut().find(|ch| ch.item.as_ref() == Some(&item)))
                {
                    ch.doc = Some(doc.unwrap_or_default());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Accepts popup item `i` (a click).
    fn accept(&mut self, i: usize, cx: &mut Context<Self>) {
        let (Some(c), Some(e)) = (self.completion.take(), &mut self.editor) else { return };
        let v0 = e.buf.version();
        let cursor = e.buf.cursor();
        e.buf.select(c.start, cursor);
        e.buf.insert(&c.items[i].insert, false);
        self.after_edit(v0, cx);
    }

    /// After a key: recolors what changed, keeps the cursor in view.
    fn after_edit(&mut self, v0: u64, cx: &mut Context<Self>) -> bool {
        crate::perf::key_pressed();
        let Some(e) = &mut self.editor else { return true };
        if e.buf.version() != v0 {
            for edit in e.buf.take_edits() {
                editor::shift_spans(&mut e.colors, &edit);
            }
            self.recolor(cx);
            self.mark_changes(cx);
        }
        self.reveal_cursor();
        cx.notify();
        true
    }

    /// Perf harness: types `ch` through the editor's key path.
    pub fn perf_type(&mut self, ch: char, cx: &mut Context<Self>) {
        match ch {
            '\n' => self.perf_key("enter", false, cx),
            c => self.perf_key(&c.to_string(), false, cx),
        }
    }

    /// Harness: a key by gpui name (one char without Ctrl types it).
    pub fn perf_key(&mut self, key: &str, ctrl: bool, cx: &mut Context<Self>) {
        let key_char = (!ctrl && key.chars().count() == 1).then(|| key.to_string());
        let modifiers = gpui::Modifiers { control: ctrl, ..Default::default() };
        self.editor_key(&gpui::Keystroke { key: key.into(), key_char, modifiers }, cx);
    }

    /// Harness: the editor's text, dirty flag and banner kind.
    pub fn perf_state(&self) -> Option<(String, bool, &'static str)> {
        let e = self.editor.as_ref()?;
        let banner = match &e.banner {
            None => "none",
            Some(Banner::Changed { .. }) => "changed",
            Some(Banner::SaveConflict) => "conflict",
            Some(Banner::Failed(_)) => "failed",
            Some(Banner::Notice(_)) => "notice",
        };
        Some((e.buf.rope.to_string(), e.buf.dirty(), banner))
    }

    /// Harness: why the open file is read-only.
    pub fn perf_read_only(&self) -> Option<ReadOnly> {
        self.read_only
    }

    /// Harness: the conflict banner's Overwrite.
    pub fn perf_overwrite(&mut self, cx: &mut Context<Self>) {
        self.save(true, cx);
    }

    /// Mouse on a text row: place the cursor / select (double click a word, triple click the line).
    fn row_mouse(&mut self, line: usize, raw_col: usize, clicks: usize, extend: bool, cx: &mut Context<Self>) {
        self.completion = None;
        let Some(e) = &mut self.editor else { return };
        let at = e.buf.pos(line, raw_col);
        let before = (e.buf.cursor(), e.buf.selection());
        match clicks {
            2 => e.buf.select_word(at),
            3.. => e.buf.select_line(at),
            _ => e.buf.click(at, extend),
        }
        if (e.buf.cursor(), e.buf.selection()) != before {
            cx.notify();
        }
    }

    /// One editor row: gutter, text with syntax colors and the selection, the caret, mouse handling.
    fn edit_row(&self, ix: usize, gutter: Pixels, focused: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let lh = self.line_height;
        let Some(e) = &self.editor else { return div().into_any_element() };
        let raw = e.buf.line(ix);
        let disp = git::text::display_line(&raw, 0);
        // Syntax colors, then the selection's background split over them (gpui wants sorted, disjoint ranges).
        let syn: Vec<(Range<usize>, gpui::Hsla)> = e
            .colors
            .get(ix)
            .map(|s| {
                git::text::display_spans(&raw, s)
                    .into_iter()
                    .filter_map(|(r, c)| Some((r.start as usize..r.end as usize, t.syntax.color(c)?.into())))
                    .collect()
            })
            .unwrap_or_default();
        let sel = e.buf.selection();
        let start = e.buf.rope.line_to_char(ix);
        let content_end = start + raw.chars().count();
        let sel = (!sel.is_empty() && sel.start <= content_end && sel.end > start).then(|| {
            let a = if sel.start <= start { 0 } else { editor::to_display(&raw, e.buf.line_col(sel.start).1) };
            // Past the line's end: its newline, shown as one selected cell.
            let b = if sel.end > content_end {
                disp.len() + 1
            } else {
                editor::to_display(&raw, e.buf.line_col(sel.end).1)
            };
            a..b
        });
        let highlights = merge_runs(&syn, sel, t.bg.selected_focus.into(), disp.len() + 1);
        let text = StyledText::new(format!("{disp} ")).with_highlights(highlights);
        let layout = text.layout().clone();
        let (cur_line, cur_col) = e.buf.line_col(e.buf.cursor());
        let caret = (focused && cur_line == ix).then(|| editor::to_display(&raw, cur_col));
        let raw: Arc<str> = raw.into();
        let hit = {
            let (layout, raw) = (layout.clone(), raw.clone());
            move |pos: gpui::Point<Pixels>| {
                let i = match layout.index_for_position(pos) {
                    Ok(i) | Err(i) => i,
                };
                editor::from_display(&raw, i)
            }
        };
        let hit2 = hit.clone();
        let accent = t.accent;
        div()
            .h(lh)
            .flex()
            .w_full()
            .overflow_hidden()
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(gutter)
                    .pr(z(space::LG))
                    .flex()
                    .justify_end()
                    .text_color(if caret.is_some() { t.text.muted } else { t.diff.gutter })
                    .child((ix + 1).to_string())
                    .children(change_marks(e.git_marks.get(ix).copied().unwrap_or(0), lh)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                            window.focus(&v.focus, cx);
                            v.row_mouse(ix, hit(ev.position), ev.click_count, ev.modifiers.shift, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(move |v, ev: &MouseMoveEvent, _, cx| {
                        if ev.pressed_button == Some(MouseButton::Left) {
                            v.row_mouse(ix, hit2(ev.position), 1, true, cx);
                        }
                    }))
                    .child(
                        div()
                            .relative()
                            .ml(-e.hscroll)
                            .whitespace_nowrap()
                            .text_color(t.diff.context)
                            .child(text)
                            .children(caret.map(|col| {
                                canvas(
                                    |_, _, _| {},
                                    move |_, _, window, _| {
                                        if let Some(p) = layout.position_for_index(col) {
                                            window.paint_quad(fill(Bounds::new(p, size(z(1.5), lh)), accent));
                                        }
                                        crate::perf::key_painted();
                                    },
                                )
                                .absolute()
                                .size_full()
                            })),
                    ),
            )
            .into_any_element()
    }
}

/// Syntax color runs plus a selection background, as sorted, disjoint highlight ranges over `0..len`.
fn merge_runs(
    syn: &[(Range<usize>, gpui::Hsla)],
    sel: Option<Range<usize>>,
    sel_bg: gpui::Hsla,
    len: usize,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let style = |color: Option<gpui::Hsla>, selected: bool| HighlightStyle {
        color,
        background_color: selected.then_some(sel_bg),
        ..Default::default()
    };
    let Some(sel) = sel.filter(|s| !s.is_empty()) else {
        return syn.iter().map(|(r, c)| (r.clone(), style(Some(*c), false))).collect();
    };
    let mut cuts: Vec<usize> = vec![0, len, sel.start, sel.end];
    cuts.extend(syn.iter().flat_map(|(r, _)| [r.start, r.end]));
    cuts.retain(|&c| c <= len);
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let color = syn.iter().find(|(r, _)| r.start <= a && b <= r.end).map(|(_, c)| *c);
        let selected = sel.start <= a && b <= sel.end;
        if color.is_some() || selected {
            out.push((a..b, style(color, selected)));
        }
    }
    out
}

impl FileView {
    /// Perf harness: loaded rows, whether colors arrived, and jump to a row.
    pub fn loaded_rows(&self) -> usize {
        match (&self.editor, &self.content) {
            (Some(e), _) => e.buf.len_lines(),
            (_, Some(Content::Lines { lines, .. })) => lines.len(),
            _ => 0,
        }
    }

    pub fn colored(&self) -> bool {
        match &self.editor {
            Some(e) => !e.colors.is_empty(),
            None => self.colors.is_some(),
        }
    }

    pub fn scroll_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item(ix, ScrollStrategy::Top);
        cx.notify();
    }

    pub fn set_colors(&mut self, colors: LineColors, cx: &mut Context<Self>) {
        self.colors = Some(colors);
        cx.notify();
    }

    /// Screenshot harness: jump to the last row once loaded; returns whether it could.
    pub fn scroll_to_end(&mut self, cx: &mut Context<Self>) -> bool {
        let n = match (&self.editor, &self.content) {
            (Some(e), _) => e.buf.len_lines(),
            (_, Some(Content::Lines { lines, truncated })) => lines.len() + *truncated as usize,
            _ => return false,
        };
        self.scroll.scroll_to_item(n, ScrollStrategy::Bottom);
        cx.notify();
        true
    }
}

impl Drop for FileView {
    fn drop(&mut self) {
        if let Some(e) = &self.editor {
            e.cancel.store(1, Ordering::Relaxed); // a running highlight stops
        }
    }
}

impl Focusable for FileView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `path` relative to `base` for display.
fn rel(path: &Path, base: Option<&Path>) -> String {
    base.and_then(|b| path.strip_prefix(b).ok()).unwrap_or(path).display().to_string()
}

/// A small header/banner button.
fn chip(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    let t = theme::get();
    div()
        .id(id)
        .flex_none()
        .px(z(space::MD))
        .py(z(space::XXS))
        .rounded(z(radius::SM))
        .cursor_pointer()
        .bg(t.bg.selected)
        .hover(|s| s.bg(t.bg.hover))
        .text_size(z(text_size::XS))
        .text_color(t.text.primary)
        .child(label)
}

impl FileView {
    fn banner(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let t = theme::get();
        let e = self.editor.as_ref()?;
        let (text, buttons): (SharedString, Vec<gpui::AnyElement>) = match e.banner.as_ref()? {
            Banner::Changed { .. } => (
                "Changed on disk. You have unsaved edits.".into(),
                vec![
                    chip("reload", "Reload (lose mine)")
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.reload_from_banner(cx)))
                        .into_any_element(),
                    chip("keep", "Keep mine")
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                            if let Some(e) = &mut v.editor {
                                e.banner = None;
                                cx.notify();
                            }
                        }))
                        .into_any_element(),
                ],
            ),
            Banner::SaveConflict => (
                "Not saved: the file changed on disk since you opened it.".into(),
                vec![
                    chip("overwrite", "Overwrite")
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.save(true, cx)))
                        .into_any_element(),
                    chip("cancel", "Cancel")
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                            if let Some(e) = &mut v.editor {
                                e.banner = None;
                                cx.notify();
                            }
                        }))
                        .into_any_element(),
                ],
            ),
            Banner::Failed(msg) | Banner::Notice(msg) => (msg.clone(), Vec::new()),
        };
        let notice = matches!(e.banner, Some(Banner::Notice(_)));
        let diff = matches!(e.banner, Some(Banner::Changed { .. } | Banner::SaveConflict)).then(|| {
            chip("disk-diff", if e.compare.is_some() { "Back to editor" } else { "Show diff" })
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    let open = v.editor.as_ref().is_some_and(|e| e.compare.is_some());
                    if open {
                        if let Some(e) = &mut v.editor {
                            e.compare = None;
                        }
                        cx.notify();
                    } else {
                        v.show_compare(cx);
                    }
                }))
                .into_any_element()
        });
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(z(space::MD))
                .px(z(space::LG))
                .py(z(space::SM))
                .bg(t.bg.elevated)
                .border_b_1()
                .border_color(t.border.subtle)
                .text_size(z(text_size::SM))
                .text_color(t.text.primary)
                .child(if notice {
                    ui::icon(icon::REFRESH, 14., t.text.muted)
                } else {
                    ui::icon(icon::WARNING, 14., t.state.needs_you)
                })
                .child(div().flex_1().min_w_0().truncate().child(text))
                .children(buttons)
                .children(diff)
                .into_any_element(),
        )
    }

    /// "Show diff": unified rows of the file on disk (-) vs my text (+).
    fn compare_list(&self, rows: Arc<Vec<(char, SharedString)>>) -> gpui::AnyElement {
        let lh = self.line_height;
        if rows.is_empty() {
            return ui::note("No differences").into_any_element();
        }
        uniform_list("disk-diff", rows.len(), move |range, _, _| {
            let t = theme::get();
            range
                .map(|ix| {
                    let (kind, text) = &rows[ix];
                    let (bg, fg) = match kind {
                        '-' => (Some(t.diff.del_bg), t.diff.del_fg),
                        '+' => (Some(t.diff.add_bg), t.diff.add_fg),
                        '⋯' => (None, t.diff.hunk),
                        _ => (None, t.diff.context),
                    };
                    div()
                        .h(lh)
                        .px(z(space::LG))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .when_some(bg, |d, bg| d.bg(bg))
                        .text_color(fg)
                        .child(format!("{kind} {text}"))
                })
                .collect::<Vec<_>>()
        })
        .font_family(MONO_FONT)
        .font_features(gpui::FontFeatures::disable_ligatures())
        .text_size(self.font_size)
        .line_height(lh)
        .size_full()
        .into_any_element()
    }
}

impl Render for FileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::editor_render();
        let t = theme::get();
        let ws = self.workspace.clone();
        let show_diff = self.change.clone().zip(self.repo.clone()).map(|(change, root)| {
            let ws = ws.clone();
            div()
                .id("show-diff")
                .flex_none()
                .flex()
                .items_center()
                .gap(z(space::XS))
                .px(z(space::MD))
                .py(z(space::XXS))
                .rounded(z(radius::SM))
                .cursor_pointer()
                .bg(t.bg.selected)
                .hover(|s| s.bg(t.bg.hover))
                .text_size(z(text_size::XS))
                .child(ui::icon(icon::CHANGES, 12., t.accent))
                .child("Show diff")
                .on_click(move |_: &ClickEvent, window, cx| {
                    let (root, change) = (root.clone(), change.clone());
                    let _ = ws.update(cx, |w, cx| w.toggle_diff(root, change, window, cx));
                })
        });
        let name = self.path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let icon_color = ui::file_color(&name);
        let dirty = self.dirty();
        crate::perf::event_with(|| {
            let banner = self.editor.as_ref().and_then(|e| e.banner.as_ref()).is_some();
            format!("file view render: dirty {dirty}, banner {banner}")
        });
        let hint = match &self.editor {
            Some(e) if e.compare.is_some() => "Esc back to the editor",
            Some(_) => crate::keys::sub("Ctrl+S save · Ctrl+W close tab · Esc terminal"),
            None => crate::keys::sub("Ctrl+W close tab · Esc terminal"),
        };
        let header = ui::overlay_header()
            .child(ui::file_glyph(&name, 14., ui::icon(ui::file_icon(&name), 14., icon_color)))
            .child(div().min_w_0().truncate().text_color(t.text.primary).child(rel(&self.path, self.base.as_deref())))
            // Unsaved edits: a dot after the name.
            .when(dirty, |d| d.child(div().flex_none().size(z(7.)).rounded_full().bg(t.text.primary)))
            .children(
                self.change.as_ref().map(|c| div().flex_none().text_size(z(text_size::XS)).child(line_counts(c.lines))),
            )
            .children(self.read_only.map(|r| ui::pill(r.label())))
            .children(self.source_toggle(cx))
            .children(show_diff)
            .child(ui::hint(hint));
        // Lines got shorter (or the pane wider): the text is never scrolled past its widest line.
        let hmax = self.hscroll_max();
        if let Some(e) = &mut self.editor
            && e.hscroll > hmax
        {
            e.hscroll = hmax;
        }
        let body = if let Some(e) = &self.editor {
            if let Some(rows) = e.compare.clone() {
                div().relative().flex_1().min_h_0().child(self.compare_list(rows)).into_any_element()
            } else {
                let lh = self.line_height;
                let gutter = self.gutter_width(e.buf.len_lines());
                let hscroll = e.hscroll;
                let focused = self.focus.is_focused(window);
                let list = uniform_list(
                    "file-lines",
                    e.buf.len_lines(),
                    cx.processor(move |v, range: Range<usize>, _, cx| {
                        range.map(|ix| v.edit_row(ix, gutter, focused, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .font_family(MONO_FONT)
                .font_features(gpui::FontFeatures::disable_ligatures())
                .text_size(self.font_size)
                .line_height(lh);
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // Horizontal wheel (or Shift+wheel) scrolls the text, only as far as the widest line; the
                    // gutter stays.
                    .on_scroll(cx.listener(move |v, ev: &ScrollEvent, _, cx| {
                        let d = ev.delta.pixel_delta(lh);
                        let dx = if d.x == Pixels::ZERO && ev.modifiers.shift { d.y } else { d.x };
                        let max = v.hscroll_max();
                        if dx != Pixels::ZERO
                            && let Some(e) = &mut v.editor
                        {
                            let to = (e.hscroll - dx).clamp(Pixels::ZERO, max);
                            if to != e.hscroll {
                                e.hscroll = to;
                                cx.notify();
                            }
                        }
                    }))
                    .child(list.size_full())
                    .child(scrollbar::scrollbar_marked(self.scroll.clone(), self.drag.clone(), cx.entity_id(), {
                        // Git changes along the scrollbar, in the gutter marks' colors.
                        let g = &t.git;
                        let color = |m: u8| match m {
                            git::text::MARK_ADDED => g.added,
                            git::text::MARK_MODIFIED => g.modified,
                            _ => g.deleted,
                        };
                        Arc::new(e.git_ticks.iter().map(|&(a, b, m)| (a, b, color(m))).collect())
                    }))
                    .children((hmax > Pixels::ZERO).then(|| {
                        let me = cx.entity().downgrade();
                        let set = std::rc::Rc::new(move |x: Pixels, cx: &mut gpui::App| {
                            let _ = me.update(cx, |v, cx| {
                                if let Some(e) = &mut v.editor
                                    && e.hscroll != x
                                {
                                    e.hscroll = x;
                                    cx.notify();
                                }
                            });
                        });
                        scrollbar::hscrollbar(hscroll, hmax, gutter, e.hdrag.clone(), set)
                    }))
                    .children(self.completion_popup(gutter, focused, cx))
                    .into_any_element()
            }
        } else {
            self.read_only_body(window, cx)
        };
        let banner = self.banner(cx);
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg.base)
            .track_focus(&self.focus)
            // A plain closure, not `cx.listener`: Esc calls into the workspace, which reads this view.
            .on_key_down({
                let (ws, me, host) = (self.workspace.clone(), cx.entity().downgrade(), self.host.is_some());
                move |ev: &KeyDownEvent, window, cx| {
                    let ks = &ev.keystroke;
                    let popup = ks.key == "escape"
                        && me
                            .update(cx, |v, cx| {
                                cx.notify();
                                v.completion.take().is_some()
                            })
                            .unwrap_or(false);
                    if popup {
                        cx.stop_propagation();
                    } else if ks.key == "escape" && !ks.modifiers.modified() {
                        let compare = me.update(cx, |v, cx| {
                            let e = v.editor.as_mut().filter(|e| e.compare.is_some())?;
                            e.compare = None;
                            cx.notify();
                            Some(())
                        });
                        if !matches!(compare, Ok(Some(()))) {
                            let _ = ws.update(cx, |w, cx| match host {
                                true => w.remote_open(None, None, window, cx),
                                false => w.close_overlay(window, cx),
                            });
                        }
                        cx.stop_propagation();
                    } else if ks.key == "w"
                        && crate::keys::primary(&ks.modifiers)
                        && !ks.modifiers.shift
                        && !ks.modifiers.alt
                        && !(ks.modifiers.control && ks.modifiers.platform)
                    {
                        // Its file tab (Ctrl+Shift+W stays the session's).
                        let id = me.entity_id();
                        let _ = ws.update(cx, |w, cx| match host {
                            true => w.remote_open(None, None, window, cx),
                            false => w.close_file(id, window, cx),
                        });
                        cx.stop_propagation();
                    } else if matches!(ks.key.as_str(), "pageup" | "pagedown")
                        && !ks.modifiers.modified()
                        && me
                            .update(cx, |v, cx| {
                                let Some(Content::Pdf { page, .. }) = &v.content else { return false };
                                let to = if ks.key == "pageup" { page.wrapping_sub(1) } else { page + 1 };
                                v.pdf_page(to, cx);
                                true
                            })
                            .unwrap_or(false)
                    {
                        // A PDF: the previous / next page.
                        cx.stop_propagation();
                    } else if me.update(cx, |v, cx| v.editor_key(ks, cx)).unwrap_or(false) {
                        cx.stop_propagation();
                    }
                }
            })
            .child(header)
            .children(banner)
            .child(body)
    }
}

/// A server's list filtered by the typed `prefix` (None when nothing matches).
fn server_choices(all: Arc<Vec<crate::lsp::Item>>, start: usize, prefix: &str) -> Option<Completion> {
    let items: Vec<Choice> = crate::lsp::filter(&all, prefix)
        .into_iter()
        .take(MAX_CHOICES)
        .map(|i| {
            let it = &all[i];
            Choice {
                label: it.label.clone(),
                insert: it.insert.clone(),
                kind: it.kind,
                doc: None,
                item: Some(it.clone()),
            }
        })
        .collect();
    (!items.is_empty()).then_some(Completion { items, sel: 0, start, all: Some(all) })
}

impl FileView {
    /// The completion popup under the typed word (focused editor only).
    fn completion_popup(&self, gutter: Pixels, focused: bool, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let (c, e) = (self.completion.as_ref()?, self.editor.as_ref()?);
        if !focused {
            return None;
        }
        let t = theme::get();
        let (line, col) = e.buf.line_col(c.start);
        let disp = editor::to_display(&e.buf.line(line), col);
        let top = self.scroll.0.borrow().base_handle.offset().y;
        let x = gutter + self.char_width() * disp as f32 - e.hscroll;
        let y = self.line_height * (line + 1) as f32 + top;
        // A window of rows that keeps the selection in view.
        let first = c.sel.saturating_sub(POPUP_ROWS - 1).min(c.items.len().saturating_sub(POPUP_ROWS));
        let doc = c.items.get(c.sel).and_then(|ch| ch.doc.clone()).filter(|d| !d.is_empty());
        let more = c.items.len() > POPUP_ROWS;
        let list = div()
            .flex_none()
            .min_w(z(200.))
            .max_w(z(420.))
            .py(z(space::XXS))
            .flex()
            .flex_col()
            .rounded(z(radius::MD))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.strong)
            .shadow_md()
            .children(c.items.iter().enumerate().skip(first).take(POPUP_ROWS).map(|(i, ch)| {
                div()
                    .id(("completion", i))
                    .flex()
                    .gap(z(space::SM))
                    .px(z(space::SM))
                    .cursor_pointer()
                    .text_color(if i == c.sel { t.text.primary } else { t.text.muted })
                    .when(i == c.sel, |d| d.bg(t.bg.selected_focus))
                    .hover(|s| s.bg(t.bg.hover))
                    .child(div().flex_1().min_w_0().truncate().child(ch.label.clone()))
                    .when(!ch.kind.is_empty(), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .font_family(theme::UI_FONT)
                                .text_size(z(text_size::XS))
                                .text_color(t.text.dim)
                                .child(ch.kind),
                        )
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            v.accept(i, cx);
                        }),
                    )
            }))
            .child(
                div()
                    .px(z(space::SM))
                    .pt(z(space::XXS))
                    .font_family(theme::UI_FONT)
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child(if more {
                        format!("{} of {} · Tab / Enter · Esc", c.sel + 1, c.items.len())
                    } else {
                        "Tab / Enter · Esc".to_string()
                    }),
            );
        Some(
            div()
                .absolute()
                .left(x - z(space::SM))
                .top(y)
                .flex()
                .items_start()
                .gap(z(space::XS))
                .font_family(MONO_FONT)
                .text_size(self.font_size)
                .child(list)
                .children(doc.map(|d| {
                    div()
                        .flex_none()
                        .w(z(420.))
                        .max_h(self.line_height * POPUP_ROWS as f32)
                        .overflow_hidden()
                        .p(z(space::SM))
                        .rounded(z(radius::MD))
                        .bg(t.bg.elevated)
                        .border_1()
                        .border_color(t.border.strong)
                        .shadow_md()
                        .font_family(theme::UI_FONT)
                        .text_size(z(text_size::SM))
                        .text_color(t.text.muted)
                        .children(d.lines().map(|l| div().child(l.trim_start_matches('\t').to_string())))
                })),
        )
    }

    /// The header button of a file with a rendered view (SVG, CSV): its text instead, and back.
    fn source_toggle(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let alt = Alt::of(&self.path).filter(|_| self.host.is_none())?;
        let t = theme::get();
        let dirty = self.dirty();
        Some(
            div()
                .id("svg-source")
                .flex_none()
                .px(z(space::MD))
                .py(z(space::XXS))
                .rounded(z(radius::SM))
                .bg(t.bg.selected)
                .text_size(z(text_size::XS))
                .when(!dirty, |d| d.cursor_pointer().hover(|s| s.bg(t.bg.hover)))
                .when(dirty, |d| d.opacity(0.5).cursor(gpui::CursorStyle::OperationNotAllowed))
                .when(dirty, |d| d.tooltip(tip("Save or undo your edits first")))
                .child(if self.source { alt.view() } else { "Show source" })
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.toggle_source(cx))),
        )
    }

    /// Markdown, rendered: a readable column, scrolled as a whole.
    fn markdown_body(&self, blocks: Arc<Vec<crate::markdown::Block>>, view: gpui::EntityId) -> gpui::AnyElement {
        let t = theme::get();
        let dir = self.path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut draw = crate::markdown::Draw::new(dir, self.workspace.clone(), self.font_size);
        let body =
            div().id("markdown").size_full().overflow_y_scroll().track_scroll(&self.md_scroll).bg(t.bg.base).child(
                div()
                    .max_w(z(860.))
                    .mx_auto()
                    .px(z(32.))
                    .py(z(24.))
                    .flex()
                    .flex_col()
                    .gap(z(space::LG))
                    .text_size(z(14.))
                    .line_height(gpui::relative(1.6))
                    .text_color(t.text.muted)
                    .children(draw.blocks(&blocks)),
            );
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(body)
            .child(scrollbar::scrollbar_for(self.md_scroll.clone(), self.drag.clone(), view))
            .into_any_element()
    }

    /// CSV / TSV as a table: the first row as a sticky header, columns as wide as their longest cell (capped), the
    /// wheel scrolls rows, Shift+wheel (or a horizontal wheel) columns.
    fn table_body(
        &self,
        rows: Arc<Vec<Vec<SharedString>>>,
        widths: Arc<Vec<(usize, bool)>>,
        truncated: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let grid = Grid {
            rows,
            widths,
            footer: truncated.then_some("… table truncated (too large to show; Show source has the rest)"),
            dim: None,
            line_height: self.line_height,
            cell_width: self.cell_width,
            font_size: self.font_size,
            x: self.table_x,
            scroll: self.scroll.clone(),
            drag: self.drag.clone(),
            selected: None,
            sort: None,
        };
        table_grid(grid, cx, |v| &mut v.table_x, None)
    }

    /// A picture on a tinted pane, fitted (never above 100 %) or zoomed and scrollable, with a zoom bar under it.
    /// A picture with its zoom bar; `pdf`: a PDF's page, page count and file size (page buttons instead of the size
    /// in pixels).
    fn image_body(
        &self,
        image: Arc<gpui::Image>,
        pdf: Option<(usize, usize, usize)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let bytes = pdf.map_or(image.bytes().len(), |(_, _, b)| b);
        let Picture { area, natural, scale } =
            picture("image-pane", image, pdf.is_some(), &self.pane, self.zoom, cx.entity_id(), window, cx);
        self.shown.set(scale);
        let area = area
            .cursor_pointer()
            // Click: actual size; again: fit.
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                v.zoom = if v.zoom.is_some() { None } else { Some(1.) };
                cx.notify();
            }))
            // Ctrl+wheel zooms; the plain wheel scrolls a zoomed picture.
            .on_scroll(cx.listener(|v, ev: &ScrollEvent, _, cx| {
                if !(ev.modifiers.control || ev.modifiers.platform) {
                    return;
                }
                let dy = f32::from(ev.delta.pixel_delta(z(16.)).y);
                if dy != 0. {
                    v.zoom_image(Some(if dy > 0. { 1 } else { -1 }), cx);
                    cx.stop_propagation();
                }
            }));
        let pct = (scale * 100.).round() as u32;
        let tool = |id: &'static str, path: &'static str, tip_text: &'static str, enabled: bool| {
            div()
                .id(id)
                .flex_none()
                .p(z(space::XXS))
                .rounded(z(radius::SM))
                .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(t.bg.hover)))
                .when(!enabled, |d| d.opacity(0.4).cursor(gpui::CursorStyle::OperationNotAllowed))
                .tooltip(tip(tip_text))
                .child(ui::icon(path, 14., t.text.muted))
        };
        let bar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::LG))
            .px(z(space::LG))
            .py(z(space::XS))
            .border_t_1()
            .border_color(t.border.subtle)
            .bg(t.bg.base)
            .text_size(z(text_size::XS))
            .text_color(t.text.dim)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::XXS))
                    .child(
                        tool("zoom-out", icon::ZOOM_OUT, crate::keys::sub("Zoom out (Ctrl+-)"), scale > ZOOM_MIN)
                            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                                v.zoom_image(Some(-1), cx);
                            })),
                    )
                    .child(
                        tool("zoom-fit", icon::RESTART, crate::keys::sub("Fit to view (Ctrl+0)"), self.zoom.is_some())
                            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                                v.zoom_image(None, cx);
                            })),
                    )
                    .child(
                        tool("zoom-in", icon::ZOOM_IN, crate::keys::sub("Zoom in (Ctrl+=)"), scale < ZOOM_MAX)
                            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                                v.zoom_image(Some(1), cx);
                            })),
                    )
                    .child(
                        div()
                            .id("zoom-actual")
                            .ml(z(space::XXS))
                            .px(z(space::XS))
                            .rounded(z(radius::SM))
                            .when(pct != 100, |d| d.cursor_pointer().hover(|s| s.bg(t.bg.hover)))
                            .tooltip(tip("Actual size"))
                            .child(format!("{pct} %"))
                            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                                v.zoom = Some(1.);
                                cx.notify();
                            })),
                    ),
            )
            .when_some(pdf, |bar, (page, pages, _)| {
                bar.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(z(space::XXS))
                        .child(tool("pdf-prev", icon::CHEVRON_LEFT, "Previous page (PgUp)", page > 0).on_click(
                            cx.listener(move |v, _: &ClickEvent, _, cx| v.pdf_page(page.wrapping_sub(1), cx)),
                        ))
                        .child(div().child(format!("Page {} / {pages}", page + 1)))
                        .child(
                            tool("pdf-next", icon::CHEVRON_RIGHT, "Next page (PgDn)", page + 1 < pages)
                                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.pdf_page(page + 1, cx))),
                        ),
                )
            })
            .when(pdf.is_none(), |bar| bar.children(natural.map(|(w, h)| div().child(format!("{w} × {h}")))))
            .child(div().child(fmt_bytes(bytes)));
        div().flex().flex_col().flex_1().min_h_0().child(area).child(bar).into_any_element()
    }

    fn read_only_body(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        match (&self.content, self.failed) {
            (_, true) => ui::note("Couldn't read the file").text_color(t.state.error).into_any_element(),
            (None, _) => ui::note("Loading…").into_any_element(),
            (Some(Content::Image(image)), _) => self.image_body(image.clone(), None, window, cx),
            (Some(Content::Pdf { pages: 0, .. }), _) => {
                ui::note("Couldn't read this PDF (encrypted or damaged)").into_any_element()
            }
            (Some(Content::Pdf { data, pages, page, image }), _) => match image {
                Some(image) => self.image_body(image.clone(), Some((*page, *pages, data.len())), window, cx),
                None => ui::note(format!("Couldn't render page {} of this PDF", page + 1)).into_any_element(),
            },
            (Some(Content::Markdown(blocks)), _) => self.markdown_body(blocks.clone(), cx.entity_id()),
            (Some(Content::Table { rows, .. }), _) if rows.is_empty() => ui::note("Empty file").into_any_element(),
            (Some(Content::Table { rows, widths, truncated }), _) => {
                self.table_body(rows.clone(), widths.clone(), *truncated, cx)
            }
            (Some(Content::Binary), _) => ui::note("Binary file").into_any_element(),
            (Some(Content::Lines { lines, .. }), _) if lines.is_empty() => ui::note("Empty file").into_any_element(),
            (Some(Content::Lines { lines, truncated }), _) => {
                let (lines, lh, truncated) = (lines.clone(), self.line_height, *truncated);
                let colors = self.colors.clone();
                let mark = self.mark.clone();
                let gutter = self.gutter_width(lines.len());
                let count = lines.len() + truncated as usize;
                let list = uniform_list("file-lines", count, move |range, _, _| {
                    let t = theme::get();
                    range
                        .map(|ix| {
                            let row = div().h(lh).flex().whitespace_nowrap().overflow_hidden();
                            let Some(text) = lines.get(ix) else {
                                return row
                                    .pl(z(space::LG))
                                    .text_color(t.state.needs_you)
                                    .child("… file truncated (too large to show)");
                            };
                            row.child(
                                div()
                                    .flex_none()
                                    .w(gutter)
                                    .pr(z(space::LG))
                                    .flex()
                                    .justify_end()
                                    .text_color(t.diff.gutter)
                                    .child((ix + 1).to_string()),
                            )
                            .child(div().pr(z(14.)).text_color(t.diff.context).child({
                                // The marked search hit: the match on a highlight (syntax colors left out on that line).
                                let marked = mark
                                    .as_ref()
                                    .filter(|(l, _)| *l == ix)
                                    .and_then(|(_, m)| text.find(m.as_ref()).map(|s| s..s + m.len()));
                                match colors
                                    .as_ref()
                                    .and_then(|c| c.get(ix))
                                    .filter(|s| !s.is_empty() && marked.is_none())
                                {
                                    Some(spans) => StyledText::new(text.clone())
                                        .with_highlights(spans.iter().filter_map(|(r, c)| {
                                            let color = t.syntax.color(*c)?;
                                            Some((
                                                r.start as usize..r.end as usize,
                                                HighlightStyle { color: Some(color.into()), ..Default::default() },
                                            ))
                                        }))
                                        .into_any_element(),
                                    None => match marked {
                                        Some(r) => StyledText::new(text.clone())
                                            .with_highlights([(
                                                r,
                                                HighlightStyle {
                                                    background_color: Some(t.search_match.into()),
                                                    color: Some(t.text.primary.into()),
                                                    ..Default::default()
                                                },
                                            )])
                                            .into_any_element(),
                                        None => text.clone().into_any_element(),
                                    },
                                }
                            }))
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(&self.scroll)
                .font_family(MONO_FONT)
                .font_features(gpui::FontFeatures::disable_ligatures())
                .text_size(self.font_size)
                .line_height(lh);
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list.size_full())
                    .child(scrollbar(self.scroll.clone(), self.drag.clone(), cx.entity_id()))
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn git_ticks_are_runs_along_the_file() {
        use git::text::{MARK_ADDED as A, MARK_DELETED_ABOVE as D, MARK_DELETED_BELOW as B, MARK_MODIFIED as M};
        assert_eq!(super::ticks(&[0, 0, 0, 0]), vec![]);
        assert_eq!(
            super::ticks(&[A, A, 0, M, D, 0, 0, B]),
            vec![(0., 0.25, A), (0.375, 0.5, M), (0.5, 0.5, D), (1., 1., D)]
        );
    }

    use super::*;

    #[test]
    fn pdf_garbage_is_none() {
        assert!(is_pdf(Path::new("a/Spec.PDF")) && !is_pdf(Path::new("a.txt")));
        assert!(render_pdf(&Arc::new(b"%PDF-1.7\ngarbage".to_vec()), 0).is_none());
        assert!(render_pdf(&Arc::new(Vec::new()), 0).is_none());
    }

    #[test]
    fn images_by_extension_and_sizes() {
        assert_eq!(image_format(Path::new("a/Logo.PNG")), Some(gpui::ImageFormat::Png));
        assert_eq!(image_format(Path::new("x.jpeg")), Some(gpui::ImageFormat::Jpeg));
        assert_eq!(image_format(Path::new("icon.svg")), Some(gpui::ImageFormat::Svg));
        assert_eq!(image_format(Path::new("main.rs")), None);
        assert_eq!(image_format(Path::new("png")), None);
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(3 << 20), "3.0 MB");
    }
}
