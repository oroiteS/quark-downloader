//! 飞舞桌面入口。
//!
//! GPUI 界面只负责任务编排和展示。下载核心、扫码协议和命令行入口都继续
//! 复用同一套 Rust 模块，桌面端不会另写一套下载逻辑。

mod account;
mod files;
mod theme;

use account::LoginSnapshot;
use anyhow::{Context as AnyhowContext, Result as AnyResult};
use feiwu::cloud::{self, Cloud, File, Source};
use feiwu::{
    DownloadConfig, DownloadEvent, Downloader,
    qrlogin::{
        AccountInfo, QrLogin, QrState, default_cookie_path, fetch_account_info, fetch_capacity,
        load_cookie, save_cookie,
    },
};
use files::Browser;
use gpui::{
    App, Application, AssetSource, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    Image, ImageFormat, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, PathPromptOptions, Pixels, Point, ShapedLine, SharedString, Style,
    TextRun, UTF16Selection, UnderlineStyle, Window, WindowBounds, WindowOptions, actions, div,
    fill, img, prelude::*, px, relative, rgb, size,
};
use qrcode::QrCode;
use std::{
    borrow::Cow,
    fs,
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use theme::*;
use unicode_segmentation::UnicodeSegmentation;

actions!(
    feiwu_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
    ]
);

const THREAD_CHOICES: [usize; 9] = [1, 2, 4, 8, 16, 32, 64, 128, 256];

struct FeiwuAssets;

impl AssetSource for FeiwuAssets {
    fn load(&self, path: &str) -> AnyResult<Option<Cow<'static, [u8]>>> {
        if path == "icon.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!("../assets/icon.png"))));
        }
        Ok(icon_asset(path).map(Cow::Owned))
    }

    fn list(&self, _path: &str) -> AnyResult<Vec<SharedString>> {
        Ok(vec!["icon.png".into()])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Tasks,
    History,
    Login,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeTab {
    Share,
    Drive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThemeChoice {
    Dark,
    Light,
    System,
}

impl ThemeChoice {
    fn label(self) -> &'static str {
        match self {
            Self::Dark => "深色",
            Self::Light => "浅色",
            Self::System => "跟随系统",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "dark" => Self::Dark,
            "light" => Self::Light,
            _ => Self::System,
        }
    }
}

#[derive(Debug, Clone)]
struct SettingsState {
    theme: ThemeChoice,
    threads: usize,
    output_dir: PathBuf,
}

impl SettingsState {
    fn load(default_dir: PathBuf, default_threads: usize) -> Self {
        let mut settings = Self {
            theme: ThemeChoice::System,
            threads: normalize_threads(default_threads),
            output_dir: default_dir,
        };
        if let Ok(contents) = fs::read_to_string(settings_path()) {
            for line in contents.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                match key {
                    "theme" => settings.theme = ThemeChoice::from_str(value),
                    "threads" => {
                        if let Ok(value) = value.parse::<usize>() {
                            settings.threads = normalize_threads(value);
                        }
                    }
                    "output_dir" if !value.is_empty() => settings.output_dir = value.into(),
                    _ => {}
                }
            }
        }
        settings
    }

    fn save(&self) {
        let path = settings_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let contents = format!(
            "theme={}\nthreads={}\noutput_dir={}\n",
            self.theme.as_str(),
            self.threads,
            self.output_dir.display()
        );
        let _ = fs::write(path, contents);
    }
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    url: String,
    output_dir: String,
    output_file: String,
    threads: usize,
    written: u64,
    total: u64,
    state: String,
    logs: Vec<String>,
}

impl Snapshot {
    fn active(&self) -> bool {
        matches!(self.state.as_str(), "准备下载" | "下载中" | "已暂停")
    }
}

#[derive(Debug, Clone, Default)]
struct HistoryItem {
    path: String,
    status: String,
}

#[derive(Clone, Copy)]
struct InputStyle {
    background: gpui::Rgba,
    border: gpui::Rgba,
    text: gpui::Rgba,
    muted: gpui::Rgba,
    accent: gpui::Rgba,
}

impl InputStyle {
    fn from_palette(palette: &Palette) -> Self {
        Self {
            background: palette.surface,
            border: palette.outline,
            text: palette.text,
            muted: palette.muted,
            accent: palette.accent,
        }
    }
}

struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_x: Pixels,
    is_selecting: bool,
    style: InputStyle,
}

impl TextInput {
    fn new(
        initial: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        focus_handle: FocusHandle,
    ) -> Self {
        let content: SharedString = initial.into();
        let cursor = content.len();
        Self {
            focus_handle,
            content,
            placeholder: placeholder.into(),
            selected_range: cursor..cursor,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll_x: px(0.),
            is_selecting: false,
            style: InputStyle::from_palette(&Palette::dark()),
        }
    }

    fn content_string(&self) -> String {
        self.content.to_string()
    }

    fn set_content(&mut self, content: impl Into<SharedString>) {
        self.content = content.into();
        let cursor = self.content.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    fn set_style(&mut self, style: InputStyle) {
        self.style = style;
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace(['\n', '\r'], " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left() + self.scroll_x)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range = None;
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if new_text.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(range.start..range.start + new_text.len());
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .map(|new_range| new_range.start + range.start..new_range.end + range.start)
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            gpui::point(
                bounds.left() - self.scroll_x + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            gpui::point(
                bounds.left() - self.scroll_x + last_layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(line_point.x + self.scroll_x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct TextElementState {
    scroll_x: Pixels,
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl gpui::Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = TextElementState;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();
        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), input.style.muted)
        } else {
            (content, input.style.text)
        };
        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color.into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);
        let cursor_pos = line.x_for_index(cursor);
        // 长链接只在输入框内部横向滚动，光标、选区和鼠标命中共用偏移。
        let visible = (bounds.size.width - px(2.)).max(px(0.));
        let scroll_x = if input.focus_handle.is_focused(window) {
            input
                .scroll_x
                .min(cursor_pos)
                .max(cursor_pos - visible)
                .min((line.width - visible).max(px(0.)))
        } else {
            px(0.)
        };
        let left = bounds.left() - scroll_x;
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        gpui::point(left + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    input.style.accent,
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        gpui::point(left + line.x_for_index(selected_range.start), bounds.top()),
                        gpui::point(left + line.x_for_index(selected_range.end), bounds.bottom()),
                    ),
                    gpui::Hsla::from(input.style.accent).opacity(0.34),
                )),
                None,
            )
        };
        TextElementState {
            scroll_x,
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let line = prepaint.line.take().unwrap();
        line.paint(
            gpui::point(bounds.left() - prepaint.scroll_x, bounds.top()),
            window.line_height(),
            window,
            cx,
        )
        .unwrap();
        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }
        self.input.update(cx, |input, _| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_x = prepaint.scroll_x;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = self.style;
        div()
            .w_full()
            .h(px(40.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .key_context("feiwu-input")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .px(px(13.))
            .rounded_lg()
            .bg(style.background)
            .border_1()
            .border_color(style.border)
            .focus(|s| s.border_color(style.accent))
            .line_height(px(22.))
            .text_size(px(15.))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

struct DownloaderView {
    snapshot: Arc<Mutex<Snapshot>>,
    login: Arc<Mutex<LoginSnapshot>>,
    history: Arc<Mutex<Vec<HistoryItem>>>,
    drive: Arc<Mutex<Browser>>,
    share: Arc<Mutex<Browser>>,
    revision: u64,
    code_input: Entity<TextInput>,
    settings: SettingsState,
    page: Page,
    user_menu_open: bool,
    thread_menu_open: bool,
    confirm_clear: bool,
    home_tab: HomeTab,
    pause_flag: Arc<AtomicBool>,
    output_dir: String,
    url_input: Entity<TextInput>,
}

impl DownloaderView {
    fn new(
        snapshot: Arc<Mutex<Snapshot>>,
        login: Arc<Mutex<LoginSnapshot>>,
        history: Arc<Mutex<Vec<HistoryItem>>>,
        code_input: Entity<TextInput>,
        pause_flag: Arc<AtomicBool>,
        settings: SettingsState,
        url_input: Entity<TextInput>,
    ) -> Self {
        Self {
            snapshot,
            login,
            history,
            drive: Default::default(),
            share: Default::default(),
            revision: 0,
            code_input,
            output_dir: settings.output_dir.display().to_string(),
            settings,
            page: Page::Home,
            user_menu_open: false,
            thread_menu_open: false,
            confirm_clear: false,
            home_tab: HomeTab::Share,
            pause_flag,
            url_input,
        }
    }

    fn show_tasks(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Tasks;
        self.user_menu_open = false;
        cx.notify();
    }

    fn show_home(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Home;
        self.user_menu_open = false;
        cx.notify();
    }

    fn show_history(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::History;
        self.user_menu_open = false;
        cx.notify();
    }

    fn toggle_user_menu(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.user_menu_open = !self.user_menu_open;
        cx.notify();
    }

    fn select_share_tab(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.home_tab = HomeTab::Share;
        cx.notify();
    }

    fn open_settings(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Settings;
        self.user_menu_open = false;
        cx.notify();
    }

    fn choose_output_dir(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择下载文件夹".into()),
        });
        cx.spawn(async move |view, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = view.update(cx, |view, cx| {
                        view.output_dir = path.display().to_string();
                        view.settings.output_dir = path;
                        view.settings.save();
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn pause_download(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.snapshot.lock().unwrap().state == "下载中" {
            self.pause_flag.store(true, Ordering::Relaxed);
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.state = "已暂停".into();
            snapshot.logs.push("下载已暂停".into());
        }
        cx.notify();
    }

    fn resume_download(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.snapshot.lock().unwrap().state == "已暂停" {
            self.pause_flag.store(false, Ordering::Relaxed);
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.state = "下载中".into();
            snapshot.logs.push("下载已继续".into());
        }
        cx.notify();
    }

    fn clear_completed(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.confirm_clear = false;
        let mut history = self.history.lock().unwrap();
        history.retain(|item| item.status != "已完成");
        save_history(&history);
        drop(history);
        let mut snapshot = self.snapshot.lock().unwrap();
        if snapshot.state == "已完成" {
            snapshot.output_file.clear();
            snapshot.url.clear();
            snapshot.written = 0;
            snapshot.total = 0;
            snapshot.state.clear();
        }
        snapshot.logs.push("已清空完成记录".into());
        cx.notify();
    }

    fn open_download_dir(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mut snapshot = self.snapshot.lock().unwrap();
        let dir = if snapshot.output_file.is_empty() {
            self.settings.output_dir.clone()
        } else {
            PathBuf::from(&snapshot.output_dir)
        };
        open_path(&dir);
        snapshot
            .logs
            .push(format!("打开下载目录：{}", dir.display()));
        cx.notify();
    }

    fn set_theme_dark(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = ThemeChoice::Dark;
        self.settings.save();
        cx.notify();
    }

    fn set_theme_light(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = ThemeChoice::Light;
        self.settings.save();
        cx.notify();
    }

    fn set_theme_system(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = ThemeChoice::System;
        self.settings.save();
        cx.notify();
    }

    fn select_threads(&mut self, value: usize, cx: &mut Context<Self>) {
        self.settings.threads = value;
        self.settings.save();
        self.thread_menu_open = false;
        cx.notify();
    }

    fn toggle_thread_menu(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.thread_menu_open = !self.thread_menu_open;
        cx.notify();
    }
}

impl Render for DownloaderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.lock().unwrap().clone();
        let login = self.login.lock().unwrap().clone();
        if login.revision != self.revision {
            self.revision = login.revision;
            self.drive = Default::default();
            self.share = Default::default();
            if self.home_tab == HomeTab::Drive {
                self.load_drive();
            }
        }
        let dark = match self.settings.theme {
            ThemeChoice::Dark => true,
            ThemeChoice::Light => false,
            ThemeChoice::System => matches!(
                window.appearance(),
                gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
            ),
        };
        let palette = if dark {
            Palette::dark()
        } else {
            Palette::light()
        };
        let p = &palette;
        for field in [&self.url_input, &self.code_input] {
            field.update(cx, |input, _| input.set_style(InputStyle::from_palette(p)));
        }
        if self.page != Page::Tasks {
            self.confirm_clear = false;
        }
        let page_content = match self.page {
            Page::Home => self.render_home(&login, &snapshot, p, cx),
            Page::Tasks => self.render_tasks(&snapshot, p, cx),
            Page::History => self.render_history(&self.history.lock().unwrap(), p),
            Page::Login => self.render_login(&login, p, cx),
            Page::Settings => self.render_settings(p, cx),
        };
        let nav = |page: Page, id: &'static str, glyph: &'static str, title: &'static str| {
            let selected = self.page == page;
            let color = if selected { p.accent } else { p.text };
            control(id, p)
                .h(px(44.))
                .gap_3()
                .text_color(color)
                .when(selected, |s| {
                    s.bg(p.accent_soft).font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .child(icon(glyph, if selected { p.accent } else { p.muted }, 20.))
                .child(title)
        };
        let sidebar = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(240.))
            .h_full()
            .px(px(12.))
            .py(px(14.))
            .gap_1()
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .p(px(12.))
                    .mb(px(16.))
                    .child(img(app_icon()).size(px(38.)).rounded_lg())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("飞舞"),
                            )
                            .child(div().text_xs().text_color(p.muted).child("夸克网盘下载器")),
                    ),
            )
            .child(
                nav(Page::Home, "nav-home", "download", "下载")
                    .on_click(cx.listener(Self::show_home)),
            )
            .child(
                nav(Page::Tasks, "nav-tasks", "tasks", "任务")
                    .on_click(cx.listener(Self::show_tasks)),
            )
            .child(
                nav(Page::History, "nav-history", "history", "下载记录")
                    .on_click(cx.listener(Self::show_history)),
            )
            .child(
                nav(Page::Login, "nav-login", "user", "登录")
                    .on_click(cx.listener(Self::show_login)),
            )
            .child(div().flex_1())
            .child(div().h(px(1.)).w_full().bg(p.border))
            .child(login.card(p, cx));
        div()
            .size_full()
            .flex()
            .bg(p.background)
            .text_color(p.text)
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "tab" => {
                        if event.keystroke.modifiers.shift {
                            window.focus_prev();
                        } else {
                            window.focus_next();
                        }
                        cx.stop_propagation();
                    }
                    "escape" => {
                        view.user_menu_open = false;
                        view.thread_menu_open = false;
                        view.confirm_clear = false;
                        cx.notify();
                    }
                    "enter"
                        if view.page == Page::Home
                            && view.home_tab == HomeTab::Share
                            && [&view.url_input, &view.code_input]
                                .iter()
                                .any(|field| field.read(cx).focus_handle.is_focused(window)) =>
                    {
                        view.parse_share(window, cx)
                    }
                    _ => {}
                }
            }))
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .id(("main-scroll", self.page as usize))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(1100.))
                            .mx_auto()
                            .when(self.page == Page::Home, |el| el.h_full())
                            .child(page_content),
                    ),
            )
            .when(self.user_menu_open, |el| {
                el.child(render_user_menu(&login, p, cx))
            })
    }
}

impl DownloaderView {
    fn render_tasks(&self, snapshot: &Snapshot, p: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let failed = snapshot.state.starts_with("错误");
        let color = if failed {
            p.danger
        } else if snapshot.state == "已完成" {
            p.success
        } else if snapshot.state == "已暂停" {
            p.accent
        } else {
            p.text
        };
        let progress = if snapshot.total == 0 {
            0.
        } else {
            (snapshot.written as f32 / snapshot.total as f32).clamp(0., 1.)
        };
        let mut commands = div().flex().flex_wrap().items_center().gap_2();
        if snapshot.state == "已暂停" {
            commands = commands.child(
                primary("resume-download", "继续下载", p)
                    .on_click(cx.listener(Self::resume_download)),
            );
        } else if snapshot.state == "下载中" {
            commands = commands.child(
                button("pause-download", "暂停下载", p).on_click(cx.listener(Self::pause_download)),
            );
        }
        commands = commands
            .child(
                button("open-download-dir", "打开下载文件夹", p)
                    .on_click(cx.listener(Self::open_download_dir)),
            )
            .child(button("task-history", "下载记录", p).on_click(cx.listener(Self::show_history)));
        if !self.history.lock().unwrap().is_empty() {
            commands =
                if self.confirm_clear {
                    commands
                        .child(button("cancel-clear", "取消", p).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.confirm_clear = false;
                                cx.notify();
                            },
                        )))
                        .child(
                            button("confirm-clear", "确认清空记录", p)
                                .text_color(p.danger)
                                .on_click(cx.listener(Self::clear_completed)),
                        )
                } else {
                    commands.child(button("clear-completed", "清空已完成", p).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.confirm_clear = true;
                            cx.notify();
                        }),
                    ))
                };
        }
        let content = if snapshot.output_file.is_empty() {
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .h(px(260.))
                .child(icon("download", p.muted, 42.))
                .child("暂无下载任务")
                .child(primary("task-home", "选择文件", p).on_click(cx.listener(Self::show_home)))
        } else {
            let path = Path::new(&snapshot.output_file);
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            div()
                .flex()
                .flex_col()
                .gap_3()
                .py(px(16.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(icon("file", p.muted, 24.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_lg()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(filename),
                        )
                        .child(div().text_sm().text_color(color).child(if failed {
                            "下载失败".into()
                        } else {
                            snapshot.state.clone()
                        })),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(7.))
                        .bg(p.surface_alt)
                        .rounded_full()
                        .child(
                            div()
                                .h_full()
                                .w(relative(progress))
                                .rounded_full()
                                .bg(p.accent),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .text_sm()
                        .text_color(p.muted)
                        .child(if snapshot.total == 0 {
                            if failed {
                                "文件大小未知"
                            } else {
                                "正在确认文件大小"
                            }
                            .to_owned()
                        } else {
                            format!(
                                "{} / {}",
                                format_bytes(snapshot.written),
                                format_bytes(snapshot.total)
                            )
                        })
                        .child(format!("{:.1}%", progress * 100.)),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(p.muted)
                        .truncate()
                        .child(format!("保存到  {}", snapshot.output_dir)),
                )
                .when(failed, |el| {
                    el.child(
                        div()
                            .text_sm()
                            .text_color(p.danger)
                            .child(snapshot.state.clone()),
                    )
                })
        };
        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(32.))
            .child(heading("任务"))
            .child(commands)
            .when(self.confirm_clear, |el| {
                el.child(
                    div()
                        .text_color(p.muted)
                        .text_sm()
                        .child("清空后，已下载的文件仍会保留在电脑上。"),
                )
            })
            .child(content)
            .when(!snapshot.logs.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .text_sm()
                                .child("运行日志")
                                .child(
                                    div()
                                        .text_color(p.muted)
                                        .text_xs()
                                        .child(format!("并发数  {}", snapshot.threads)),
                                ),
                        )
                        .child(
                            div()
                                .h(px(176.))
                                .w_full()
                                .id("logs-scroll")
                                .p(px(14.))
                                .rounded_lg()
                                .bg(p.surface)
                                .border_1()
                                .border_color(p.border)
                                .overflow_scroll()
                                .text_xs()
                                .text_color(p.muted)
                                .children(
                                    snapshot
                                        .logs
                                        .iter()
                                        .map(|line| div().py(px(2.)).child(line.clone())),
                                ),
                        ),
                )
            })
    }

    fn render_history(&self, history: &[HistoryItem], p: &Palette) -> gpui::Div {
        let page = div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(32.))
            .child(heading("下载记录"));
        if history.is_empty() {
            return page.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .h(px(260.))
                    .child(icon("history", p.muted, 42.))
                    .child("暂无下载记录")
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.muted)
                            .child("下载完成后，文件会显示在这里。"),
                    ),
            );
        }
        page.child(div().flex().flex_col().children(history.iter().map(|item| {
            let path = Path::new(&item.path);
            div()
                .flex()
                .items_center()
                .gap_3()
                .py(px(14.))
                .border_b_1()
                .border_color(p.border)
                .child(icon("file", p.muted, 20.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .gap_1()
                        .child(
                            div().truncate().text_sm().child(
                                path.file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.muted)
                                .child(item.path.clone()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(if item.status == "已完成" {
                            p.success
                        } else {
                            p.danger
                        })
                        .child(item.status.clone()),
                )
        })))
    }

    fn render_settings(&mut self, palette: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let thread_choices = if self.thread_menu_open {
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(THREAD_CHOICES.iter().map(|value| {
                    let selected = *value == self.settings.threads;
                    let value = *value;
                    let choice = control(("thread-choice", value), palette)
                        .when(selected, |el| {
                            el.bg(palette.accent_soft).text_color(palette.accent)
                        })
                        .on_click(
                            cx.listener(move |view, _, _, cx| view.select_threads(value, cx)),
                        );
                    choice.child(value.to_string())
                }))
        } else {
            div()
        };
        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(32.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("设置"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted)
                            .child("调整外观和下载习惯，设置会自动保存。"),
                    ),
            )
            .child(
                settings_section("外观", palette).child(div().flex().gap_2().children([
                    theme_choice(
                        ThemeChoice::Dark,
                        self.settings.theme,
                        palette,
                        Box::new(cx.listener(Self::set_theme_dark)),
                    ),
                    theme_choice(
                        ThemeChoice::Light,
                        self.settings.theme,
                        palette,
                        Box::new(cx.listener(Self::set_theme_light)),
                    ),
                    theme_choice(
                        ThemeChoice::System,
                        self.settings.theme,
                        palette,
                        Box::new(cx.listener(Self::set_theme_system)),
                    ),
                ])),
            )
            .child(
                settings_section("下载文件夹", palette).child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .px(px(12.))
                                .py(px(10.))
                                .rounded_md()
                                .bg(palette.surface_alt)
                                .text_sm()
                                .min_w(px(0.))
                                .truncate()
                                .child(self.output_dir.clone()),
                        )
                        .child(
                            button("settings-output-dir", "选择文件夹", palette)
                                .on_click(cx.listener(Self::choose_output_dir)),
                        ),
                ),
            )
            .child(
                settings_section("并发数", palette)
                    .child(
                        control("thread-select", palette)
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(px(12.))
                            .py(px(10.))
                            .rounded_md()
                            .bg(palette.surface_alt)
                            .on_click(cx.listener(Self::toggle_thread_menu))
                            .child(format!("{} 路", self.settings.threads))
                            .child(icon("menu", palette.muted, 16.)),
                    )
                    .child(thread_choices),
            )
    }
}

fn settings_section(title: &str, palette: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p(px(20.))
        .rounded_xl()
        .bg(palette.surface)
        .border_1()
        .border_color(palette.border)
        .shadow_sm()
        .child(div().text_lg().child(title.to_owned()))
}

fn theme_choice(
    value: ThemeChoice,
    selected: ThemeChoice,
    palette: &Palette,
    listener: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>,
) -> gpui::Stateful<gpui::Div> {
    let id = match value {
        ThemeChoice::Dark => "theme-dark",
        ThemeChoice::Light => "theme-light",
        ThemeChoice::System => "theme-system",
    };
    button(id, value.label(), palette)
        .flex_1()
        .when(value == selected, |el| {
            el.bg(palette.accent_soft)
                .text_color(palette.accent)
                .border_color(palette.accent)
        })
        .on_click(listener)
}

fn render_user_menu(
    login: &LoginSnapshot,
    p: &Palette,
    cx: &mut Context<DownloaderView>,
) -> gpui::Div {
    div()
        .absolute()
        .left(px(12.))
        .bottom(px(104.))
        .w(px(216.))
        .child(
            div()
                .id("user-menu")
                .occlude()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .p(px(8.))
                .rounded_lg()
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .shadow_lg()
                .on_mouse_down_out(cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    let on_card = event.position.x >= px(12.)
                        && event.position.x <= px(228.)
                        && event.position.y >= window.viewport_size().height - px(96.);
                    if !on_card {
                        view.user_menu_open = false;
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .p(px(12.))
                        .text_sm()
                        .truncate()
                        .child(login.name().to_owned()),
                )
                .child(div().h(px(1.)).w_full().bg(p.border))
                .child(
                    control("menu-settings", p)
                        .child("设置")
                        .on_click(cx.listener(DownloaderView::open_settings)),
                )
                .when(login.cookie.is_some(), |menu| {
                    menu.child(
                        control("menu-logout", p)
                            .text_color(p.danger)
                            .child("退出登录")
                            .on_click(cx.listener(DownloaderView::logout)),
                    )
                }),
        )
}

fn field_label(title: &str, palette: &Palette) -> impl IntoElement {
    div()
        .text_sm()
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(palette.text)
        .child(title.to_owned())
}

fn app_icon() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/icon.png").to_vec(),
        ))
    })
    .clone()
}

enum DownloadSource {
    Direct(String),
    Cloud(Source, File),
}

impl DownloadSource {
    async fn resolve(self, cookie: Option<&str>) -> AnyResult<String> {
        match self {
            Self::Direct(url) => Ok(url),
            Self::Cloud(source, file) => Cloud::new(cookie)?.download_url(&source, &file).await,
        }
    }
}

fn spawn_download(
    snapshot: Arc<Mutex<Snapshot>>,
    history: Arc<Mutex<Vec<HistoryItem>>>,
    pause_flag: Arc<AtomicBool>,
    source: DownloadSource,
    output: PathBuf,
    threads: usize,
    cookie: Option<Arc<str>>,
) {
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let downloader = match Downloader::new() {
                Ok(value) => value,
                Err(error) => {
                    let mut snapshot = snapshot.lock().unwrap();
                    snapshot.state = format!("错误：{error}");
                    snapshot.logs.push(format!("下载失败：{error}"));
                    return;
                }
            };
            let url = match source.resolve(cookie.as_deref()).await {
                Ok(url) => url,
                Err(error) => {
                    let mut snapshot = snapshot.lock().unwrap();
                    snapshot.state = format!("错误：{error}");
                    snapshot.logs.push(format!("下载失败：{error}"));
                    return;
                }
            };
            let cookie = cookie
                .filter(|_| url::Url::parse(&url).is_ok_and(|url| cloud::is_quark(&url)))
                .map(|s| s.to_string());
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let state_for_events = Arc::clone(&snapshot);
            let history_for_events = Arc::clone(&history);
            let task = tokio::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    let mut snapshot = state_for_events.lock().unwrap();
                    match event {
                        DownloadEvent::Progress {
                            written,
                            total,
                            state,
                        } => {
                            snapshot.written = written;
                            snapshot.total = total;
                            snapshot.state = if state == "running" {
                                "下载中".into()
                            } else if state == "paused" {
                                "已暂停".into()
                            } else {
                                state
                            };
                            let state_label = snapshot.state.clone();
                            if snapshot.logs.last().map(String::as_str)
                                != Some(state_label.as_str())
                            {
                                snapshot.logs.push(state_label);
                            }
                        }
                        DownloadEvent::Finished(result) => {
                            snapshot.output_file = result.output.display().to_string();
                            snapshot.total = result.total;
                            snapshot.written = result.total;
                            snapshot.state = "已完成".into();
                            snapshot
                                .logs
                                .push(format!("下载完成：{}", result.output.display()));
                            let mut history = history_for_events.lock().unwrap();
                            history.insert(
                                0,
                                HistoryItem {
                                    path: result.output.display().to_string(),
                                    status: "已完成".into(),
                                },
                            );
                            save_history(&history);
                        }
                    }
                }
            });
            let result = downloader
                .run(
                    DownloadConfig {
                        url,
                        output,
                        threads,
                        cookie,
                        pause: Some(pause_flag),
                    },
                    sender,
                )
                .await;
            task.await.ok();
            if let Err(error) = result {
                let mut snapshot = snapshot.lock().unwrap();
                snapshot.state = format!("错误：{error}");
                snapshot.logs.push(format!("下载失败：{error}"));
            }
        });
    });
}

fn open_path(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open").arg(path).spawn();
}

fn account_profile_path() -> PathBuf {
    config_dir().join("account.json")
}

fn save_account_profile(state: &AccountInfo) {
    let path = account_profile_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let value = serde_json::json!({
        "nickname": state.nickname,
        "avatar_url": state.avatar_url,
    });
    if let Ok(contents) = serde_json::to_vec(&value) {
        let _ = fs::write(path, contents);
    }
}

fn load_account_profile() -> Option<AccountInfo> {
    if fs::metadata(default_cookie_path()).ok()?.modified().ok()?
        > fs::metadata(account_profile_path()).ok()?.modified().ok()?
    {
        return None;
    }
    let contents = fs::read(account_profile_path()).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&contents).ok()?;
    Some(AccountInfo {
        nickname: value
            .get("nickname")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        avatar_url: value
            .get("avatar_url")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

fn load_history() -> Vec<HistoryItem> {
    fs::read_to_string(history_path())
        .ok()
        .map(|contents| {
            contents
                .lines()
                .filter_map(|line| {
                    let (status, path) = line.split_once('\t')?;
                    Some(HistoryItem {
                        path: path.to_owned(),
                        status: status.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn save_history(history: &[HistoryItem]) {
    let path = history_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let contents = history
        .iter()
        .take(50)
        .map(|item| format!("{}\t{}", item.status, item.path.replace('\n', " ")))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = fs::write(path, contents);
}

fn settings_path() -> PathBuf {
    config_dir().join("settings")
}
fn history_path() -> PathBuf {
    config_dir().join("history")
}
fn config_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".config").join("feiwu"))
        .unwrap_or_else(|| PathBuf::from(".feiwu"))
}
fn default_download_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .unwrap_or_else(|| PathBuf::from("."))
}
fn normalize_threads(value: usize) -> usize {
    THREAD_CHOICES
        .iter()
        .copied()
        .min_by_key(|choice| choice.abs_diff(value))
        .unwrap_or(32)
}

fn filename_from_url(value: &str) -> String {
    let candidate = url::Url::parse(value)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .map(ToOwned::to_owned)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "夸克下载文件".to_owned());
    let mut name = candidate.replace('%', "_");
    name = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    if name == "download"
        || name == "file"
        || name.len() > 180
        || name.trim_matches(['.', ' ']).is_empty()
    {
        "夸克下载文件".into()
    } else {
        name
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 启动 GPUI 窗口。第二个参数表示默认下载文件夹。
pub fn run(url: Option<String>, output_dir: Option<PathBuf>, threads: usize) {
    let initial_url = url.unwrap_or_default();
    let default_dir = output_dir.unwrap_or_else(default_download_dir);
    let settings = SettingsState::load(default_dir, threads);
    let is_share = url::Url::parse(&initial_url)
        .is_ok_and(|url| url.host_str() == Some("pan.quark.cn") && url.path().starts_with("/s/"));
    let auto_download = !initial_url.is_empty() && !is_share;
    let initial_output_file = if !auto_download {
        String::new()
    } else {
        settings
            .output_dir
            .join(filename_from_url(&initial_url))
            .display()
            .to_string()
    };
    let initial = Snapshot {
        url: initial_url.clone(),
        output_dir: settings.output_dir.display().to_string(),
        output_file: initial_output_file,
        threads: settings.threads,
        state: if !auto_download {
            String::new()
        } else {
            "准备下载".into()
        },
        ..Snapshot::default()
    };
    let shared = Arc::new(Mutex::new(initial.clone()));
    let login_shared = LoginSnapshot::restore();
    let history = Arc::new(Mutex::new(load_history()));
    let pause_flag = Arc::new(AtomicBool::new(false));
    if auto_download {
        spawn_download(
            Arc::clone(&shared),
            Arc::clone(&history),
            Arc::clone(&pause_flag),
            DownloadSource::Direct(initial_url),
            settings.output_dir.join(filename_from_url(&initial.url)),
            settings.threads,
            login_shared.lock().unwrap().cookie.clone(),
        );
    }

    Application::new()
        .with_assets(FeiwuAssets)
        .run(move |cx: &mut App| {
            cx.bind_keys([
                KeyBinding::new("backspace", Backspace, Some("feiwu-input")),
                KeyBinding::new("delete", Delete, Some("feiwu-input")),
                KeyBinding::new("left", Left, Some("feiwu-input")),
                KeyBinding::new("right", Right, Some("feiwu-input")),
                KeyBinding::new("shift-left", SelectLeft, Some("feiwu-input")),
                KeyBinding::new("shift-right", SelectRight, Some("feiwu-input")),
                KeyBinding::new("home", Home, Some("feiwu-input")),
                KeyBinding::new("end", End, Some("feiwu-input")),
                KeyBinding::new("cmd-a", SelectAll, Some("feiwu-input")),
                KeyBinding::new("ctrl-a", SelectAll, Some("feiwu-input")),
                KeyBinding::new("cmd-v", Paste, Some("feiwu-input")),
                KeyBinding::new("ctrl-v", Paste, Some("feiwu-input")),
                KeyBinding::new("cmd-c", Copy, Some("feiwu-input")),
                KeyBinding::new("ctrl-c", Copy, Some("feiwu-input")),
                KeyBinding::new("cmd-x", Cut, Some("feiwu-input")),
                KeyBinding::new("ctrl-x", Cut, Some("feiwu-input")),
                KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, Some("feiwu-input")),
            ]);
            let bounds = Bounds::centered(None, size(px(1100.), px(760.)), cx);
            cx.open_window(
                WindowOptions {
                    window_min_size: Some(size(px(860.), px(580.))),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |window, cx| {
                    let url_input = cx.new(|cx| {
                        TextInput::new(
                            initial.url.clone(),
                            "粘贴夸克分享链接或文件直链",
                            cx.focus_handle().tab_stop(true),
                        )
                    });
                    let code_input = cx
                        .new(|cx| TextInput::new("", "如有请填", cx.focus_handle().tab_stop(true)));
                    let view = cx.new(|_| {
                        DownloaderView::new(
                            Arc::clone(&shared),
                            Arc::clone(&login_shared),
                            Arc::clone(&history),
                            code_input,
                            Arc::clone(&pause_flag),
                            settings.clone(),
                            url_input,
                        )
                    });
                    if is_share {
                        view.update(cx, |view, cx| view.parse_share(window, cx));
                    } else if auto_download {
                        view.update(cx, |view, _| view.page = Page::Tasks);
                    }
                    let weak = view.downgrade();
                    cx.spawn(async move |cx| {
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(250))
                                .await;
                            if weak.update(cx, |_, cx| cx.notify()).is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                    view
                },
            )
            .expect("打开飞舞窗口失败");
            cx.activate(true);
        });
}
