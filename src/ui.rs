//! 飞舞桌面入口。
//!
//! GPUI 界面只负责任务编排和展示。下载核心、扫码协议和命令行入口都继续
//! 复用同一套 Rust 模块，桌面端不会另写一套下载逻辑。

use anyhow::{Context as AnyhowContext, Result as AnyResult};
use feiwu::{
    DownloadConfig, DownloadEvent, Downloader,
    qrlogin::{
        AccountInfo, QrLogin, QrState, default_cookie_path, fetch_account_info, fetch_capacity,
        load_cookie, save_cookie,
    },
};
use gpui::{
    App, Application, AssetSource, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    Image, ImageFormat, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, PathPromptOptions, Pixels, Point, ShapedLine, SharedString, Style,
    TextRun, UTF16Selection, UnderlineStyle, Window, WindowBounds, WindowOptions, actions, div,
    fill, img, prelude::*, px, relative, rgb, rgba, size,
};
use qrcode::{Color as QrColor, QrCode};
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
        Ok(None)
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
    logged_in: bool,
    logs: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct LoginSnapshot {
    qr_modules: Vec<bool>,
    qr_size: usize,
    scan_url: String,
    state: String,
    visible: bool,
    busy: bool,
    success: bool,
    account_name: String,
    avatar_url: String,
    used: Option<u64>,
    total_capacity: Option<u64>,
}

#[derive(Debug, Clone, Default)]
struct HistoryItem {
    path: String,
    status: String,
}

#[derive(Debug, Clone, Default)]
struct DriveItem {
    name: String,
    size: u64,
    dir: bool,
}

#[derive(Debug, Clone, Default)]
struct DriveSnapshot {
    busy: bool,
    state: String,
    items: Vec<DriveItem>,
}

struct Palette {
    background: gpui::Rgba,
    sidebar: gpui::Rgba,
    surface: gpui::Rgba,
    surface_alt: gpui::Rgba,
    border: gpui::Rgba,
    text: gpui::Rgba,
    muted: gpui::Rgba,
    accent: gpui::Rgba,
    accent_soft: gpui::Rgba,
    accent_text: gpui::Rgba,
    success: gpui::Rgba,
    danger: gpui::Rgba,
}

impl Palette {
    fn dark() -> Self {
        Self {
            background: rgb(0x403f3f),
            sidebar: rgb(0x343333),
            surface: rgb(0x484646),
            surface_alt: rgb(0x535050),
            border: rgb(0x5f5b5b),
            text: rgb(0xf8f3e5),
            muted: rgb(0xbab4aa),
            accent: rgb(0xd9774b),
            accent_soft: rgba(0xd9774b24),
            accent_text: rgb(0xffffff),
            success: rgb(0x66c39b),
            danger: rgb(0xf28b82),
        }
    }

    fn light() -> Self {
        Self {
            background: rgb(0xf8f3e5),
            sidebar: rgb(0xeee7d8),
            surface: rgb(0xffffff),
            surface_alt: rgb(0xf1eadc),
            border: rgb(0xd9cfbd),
            text: rgb(0x403f3f),
            muted: rgb(0x81786d),
            accent: rgb(0xc45e36),
            accent_soft: rgba(0xc45e3622),
            accent_text: rgb(0xffffff),
            success: rgb(0x2e8b67),
            danger: rgb(0xb7443a),
        }
    }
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
            background: palette.surface_alt,
            border: palette.border,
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
            is_selecting: false,
            style: InputStyle {
                background: rgb(0x535050),
                border: rgb(0x5f5b5b),
                text: rgb(0xf8f3e5),
                muted: rgb(0xbab4aa),
                accent: rgb(0xd9774b),
            },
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
            self.replace_text_in_range(None, &text.replace('\n', " "), window, cx);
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
        line.closest_index_for_x(position.x - bounds.left())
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
                bounds.left() + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            gpui::point(
                bounds.left() + last_layout.x_for_index(range.end),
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
        let utf8_index = last_layout.index_for_x(point.x - line_point.x)?;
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
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        gpui::point(bounds.left() + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    input.style.accent,
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        gpui::point(
                            bounds.left() + line.x_for_index(selected_range.start),
                            bounds.top(),
                        ),
                        gpui::point(
                            bounds.left() + line.x_for_index(selected_range.end),
                            bounds.bottom(),
                        ),
                    ),
                    rgba(0xd9774b55),
                )),
                None,
            )
        };
        TextElementState {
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
        line.paint(bounds.origin, window.line_height(), window, cx)
            .unwrap();
        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }
        self.input.update(cx, |input, _| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = self.style;
        div()
            .w_full()
            .h(px(46.))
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
            .line_height(px(22.))
            .text_size(px(15.))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

struct DownloaderView {
    snapshot: Arc<Mutex<Snapshot>>,
    login: Arc<Mutex<LoginSnapshot>>,
    history: Arc<Mutex<Vec<HistoryItem>>>,
    drive: Arc<Mutex<DriveSnapshot>>,
    settings: SettingsState,
    page: Page,
    user_menu_open: bool,
    thread_menu_open: bool,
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
        drive: Arc<Mutex<DriveSnapshot>>,
        pause_flag: Arc<AtomicBool>,
        settings: SettingsState,
        url_input: Entity<TextInput>,
    ) -> Self {
        Self {
            snapshot,
            login,
            history,
            drive,
            output_dir: settings.output_dir.display().to_string(),
            settings,
            page: Page::Home,
            user_menu_open: false,
            thread_menu_open: false,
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

    fn select_drive_tab(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.home_tab = HomeTab::Drive;
        if !self.drive.lock().unwrap().busy {
            let cookie = load_cookie(&default_cookie_path()).ok().flatten();
            if let Some(cookie) = cookie {
                spawn_drive_refresh(Arc::clone(&self.drive), cookie);
            }
        }
        cx.notify();
    }

    fn refresh_drive(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let cookie = load_cookie(&default_cookie_path()).ok().flatten();
        if let Some(cookie) = cookie {
            spawn_drive_refresh(Arc::clone(&self.drive), cookie);
        } else {
            let mut drive = self.drive.lock().unwrap();
            drive.state = "请先登录夸克".into();
        }
        cx.notify();
    }

    fn open_settings(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Settings;
        self.user_menu_open = false;
        cx.notify();
    }

    fn logout(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let _ = fs::remove_file(default_cookie_path());
        let _ = fs::remove_file(account_profile_path());
        self.snapshot.lock().unwrap().logged_in = false;
        let mut login = self.login.lock().unwrap();
        login.success = false;
        login.account_name.clear();
        login.avatar_url.clear();
        login.used = None;
        login.total_capacity = None;
        let mut drive = self.drive.lock().unwrap();
        drive.items.clear();
        drive.state.clear();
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

    fn start_login(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mut login = self.login.lock().unwrap();
        if login.busy {
            return;
        }
        login.visible = true;
        login.busy = true;
        login.success = false;
        login.qr_modules.clear();
        login.qr_size = 0;
        login.scan_url.clear();
        login.state = "正在获取二维码…".into();
        let state = Arc::clone(&self.login);
        let drive = Arc::clone(&self.drive);
        drop(login);
        spawn_qr_login(state, drive);
        cx.notify();
    }

    fn close_login(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.login.lock().unwrap().visible = false;
        cx.notify();
    }

    fn start_download(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let url = self.url_input.read(cx).content_string().trim().to_owned();
        if url.is_empty() {
            self.snapshot.lock().unwrap().state = "请输入夸克链接".into();
            cx.notify();
            return;
        }
        if self.output_dir.trim().is_empty() {
            self.snapshot.lock().unwrap().state = "请选择下载文件夹".into();
            cx.notify();
            return;
        }
        let output_dir = PathBuf::from(self.output_dir.trim());
        let output_file = output_dir.join(filename_from_url(&url));
        let threads = self.settings.threads;
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            if matches!(snapshot.state.as_str(), "准备下载" | "下载中" | "已暂停") {
                return;
            }
            snapshot.url = url.clone();
            snapshot.output_dir = output_dir.display().to_string();
            snapshot.output_file = output_file.display().to_string();
            snapshot.threads = threads;
            snapshot.written = 0;
            snapshot.total = 0;
            snapshot.state = "准备下载".into();
            snapshot
                .logs
                .push(format!("准备下载：{}", filename_from_url(&url)));
        }
        self.pause_flag.store(false, Ordering::Relaxed);
        spawn_download(
            Arc::clone(&self.snapshot),
            Arc::clone(&self.history),
            Arc::clone(&self.pause_flag),
            url,
            output_file,
            threads,
        );
        self.page = Page::Tasks;
        cx.notify();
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
        let mut history = self.history.lock().unwrap();
        history.retain(|item| item.status != "已完成");
        save_history(&history);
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
        open_path(&self.settings.output_dir);
        self.snapshot.lock().unwrap().logs.push(format!(
            "打开下载目录：{}",
            self.settings.output_dir.display()
        ));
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

    fn thread_1(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(1, cx);
    }
    fn thread_2(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(2, cx);
    }
    fn thread_4(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(4, cx);
    }
    fn thread_8(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(8, cx);
    }
    fn thread_16(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(16, cx);
    }
    fn thread_32(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(32, cx);
    }
    fn thread_64(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(64, cx);
    }
    fn thread_128(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(128, cx);
    }
    fn thread_256(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_threads(256, cx);
    }
}

impl Render for DownloaderView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.lock().unwrap().clone();
        let login = self.login.lock().unwrap().clone();
        let history = self.history.lock().unwrap().clone();
        let drive = self.drive.lock().unwrap().clone();
        let dark = match self.settings.theme {
            ThemeChoice::Dark => true,
            ThemeChoice::Light => false,
            ThemeChoice::System => system_is_dark(),
        };
        let palette = if dark {
            Palette::dark()
        } else {
            Palette::light()
        };
        let input_style = InputStyle::from_palette(&palette);
        self.url_input
            .update(cx, |input, _| input.set_style(input_style));
        let logged_in = snapshot.logged_in || login.success;
        let account_name = if !login.account_name.is_empty() {
            login.account_name.clone()
        } else if logged_in {
            "夸克用户".to_owned()
        } else {
            "未登录".to_owned()
        };
        let storage = match (login.used, login.total_capacity) {
            (Some(used), Some(total)) => {
                format!("{} / {}", format_bytes(used), format_bytes(total))
            }
            _ if logged_in => "容量读取中".to_owned(),
            _ => "登录后显示容量".to_owned(),
        };
        let login_modal: gpui::Div = if login.visible {
            render_login_modal(&login, &palette, cx)
        } else {
            div()
        };
        let user_menu: gpui::Div = if self.user_menu_open {
            render_user_menu(&account_name, &palette, cx)
        } else {
            div()
        };
        let page_content = match self.page {
            Page::Home => self.render_home(
                &snapshot,
                &login,
                &drive,
                &account_name,
                &storage,
                &palette,
                cx,
            ),
            Page::Tasks => self.render_tasks(&snapshot, &palette, cx),
            Page::History => self.render_history(&history, &palette),
            Page::Settings => self.render_settings(&palette, cx),
        };
        let active_page = self.page;
        let avatar_source = normalize_avatar_url(&login.avatar_url);

        div()
            .size_full()
            .flex()
            .font_family("SF Pro Text")
            .bg(palette.background)
            .text_color(palette.text)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(236.))
                    .h_full()
                    .p(px(20.))
                    .gap_4()
                    .bg(palette.sidebar)
                    .border_r_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .px(px(4.))
                            .child(
                                div()
                                    .w(px(34.))
                                    .h(px(34.))
                                    .rounded_lg()
                                    .overflow_hidden()
                                    .shadow_sm()
                                    .child(img(app_icon()).size(px(34.))),
                            )
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("飞舞"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .px(px(4.))
                            .child("夸克下载"),
                    )
                    .child(div().h(px(1.)).w_full().bg(palette.border))
                    .child(
                        div()
                            .id("nav-home")
                            .flex()
                            .items_center()
                            .gap_3()
                            .h(px(44.))
                            .px(px(10.))
                            .rounded_lg()
                            .bg(if active_page == Page::Home {
                                palette.accent_soft
                            } else {
                                palette.sidebar
                            })
                            .text_color(if active_page == Page::Home {
                                palette.text
                            } else {
                                palette.muted
                            })
                            .hover(|style| style.bg(palette.accent_soft).cursor_pointer())
                            .on_click(cx.listener(Self::show_home))
                            .child(
                                div()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .bg(if active_page == Page::Home {
                                        palette.accent
                                    } else {
                                        palette.surface_alt
                                    })
                                    .text_color(if active_page == Page::Home {
                                        palette.accent_text
                                    } else {
                                        palette.muted
                                    })
                                    .child("⌂"),
                            )
                            .child("下载"),
                    )
                    .child(
                        div()
                            .id("nav-tasks")
                            .flex()
                            .items_center()
                            .gap_3()
                            .h(px(44.))
                            .px(px(10.))
                            .rounded_lg()
                            .bg(if active_page == Page::Tasks {
                                palette.accent_soft
                            } else {
                                palette.sidebar
                            })
                            .text_color(if active_page == Page::Tasks {
                                palette.text
                            } else {
                                palette.muted
                            })
                            .hover(|style| style.bg(palette.accent_soft).cursor_pointer())
                            .on_click(cx.listener(Self::show_tasks))
                            .child(
                                div()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .bg(if active_page == Page::Tasks {
                                        palette.accent
                                    } else {
                                        palette.surface_alt
                                    })
                                    .text_color(if active_page == Page::Tasks {
                                        palette.accent_text
                                    } else {
                                        palette.muted
                                    })
                                    .child("↓"),
                            )
                            .child("任务"),
                    )
                    .child(
                        div()
                            .id("nav-history")
                            .flex()
                            .items_center()
                            .gap_3()
                            .h(px(44.))
                            .px(px(10.))
                            .rounded_lg()
                            .bg(if active_page == Page::History {
                                palette.accent_soft
                            } else {
                                palette.sidebar
                            })
                            .text_color(if active_page == Page::History {
                                palette.text
                            } else {
                                palette.muted
                            })
                            .hover(|style| style.bg(palette.accent_soft).cursor_pointer())
                            .on_click(cx.listener(Self::show_history))
                            .child(
                                div()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .bg(if active_page == Page::History {
                                        palette.accent
                                    } else {
                                        palette.surface_alt
                                    })
                                    .text_color(if active_page == Page::History {
                                        palette.accent_text
                                    } else {
                                        palette.muted
                                    })
                                    .child("◷"),
                            )
                            .child("下载记录"),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("user-card")
                            .flex()
                            .items_center()
                            .gap_3()
                            .p(px(10.))
                            .rounded_xl()
                            .bg(palette.surface)
                            .border_1()
                            .border_color(palette.border)
                            .shadow_sm()
                            .hover(|style| style.bg(palette.surface_alt).cursor_pointer())
                            .on_click(cx.listener(Self::toggle_user_menu))
                            .child(
                                div()
                                    .w(px(34.))
                                    .h(px(34.))
                                    .rounded_full()
                                    .overflow_hidden()
                                    .child(avatar_image(avatar_source.as_deref(), 34.)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .flex_1()
                                    .child(div().text_sm().child(account_name))
                                    .child(
                                        div().text_xs().text_color(palette.muted).child(storage),
                                    ),
                            )
                            .child(div().text_sm().text_color(palette.muted).child("⌄")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .id("main-scroll")
                    .overflow_scroll()
                    .child(page_content),
            )
            .child(user_menu)
            .child(login_modal)
    }
}

impl DownloaderView {
    fn render_home(
        &mut self,
        snapshot: &Snapshot,
        login: &LoginSnapshot,
        drive: &DriveSnapshot,
        account_name: &str,
        storage: &str,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let share_active = self.home_tab == HomeTab::Share;
        let logged_in = snapshot.logged_in || login.success;
        let drive_body = if !logged_in {
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .h(px(220.))
                .text_color(palette.muted)
                .child(div().text_2xl().child("⌂"))
                .child("登录后查看夸克网盘文件")
                .child(
                    button("drive-login", "扫码登录", palette)
                        .bg(palette.accent)
                        .text_color(palette.accent_text)
                        .on_click(cx.listener(Self::start_login)),
                )
        } else if drive.busy {
            div()
                .h(px(220.))
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(palette.muted)
                .child("正在读取网盘文件…")
        } else if drive.items.is_empty() {
            div()
                .h(px(220.))
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(palette.muted)
                .child(if drive.state.is_empty() {
                    "暂无文件".to_owned()
                } else {
                    drive.state.clone()
                })
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(drive.items.iter().map(|item| {
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px(px(12.))
                        .py(px(10.))
                        .rounded_md()
                        .hover(|style| style.bg(palette.surface_alt))
                        .child(
                            div()
                                .w(px(28.))
                                .h(px(28.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_md()
                                .bg(palette.accent_soft)
                                .text_color(palette.accent)
                                .child(if item.dir { "□" } else { "▣" }),
                        )
                        .child(div().flex_1().text_sm().child(item.name.clone()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.muted)
                                .child(if item.dir {
                                    "文件夹".to_owned()
                                } else {
                                    format_bytes(item.size)
                                }),
                        )
                }))
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(44.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("下载"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted)
                            .child("解析分享链接，或打开你的夸克网盘。"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p(px(4.))
                    .w(px(232.))
                    .rounded_lg()
                    .bg(palette.surface_alt)
                    .child(
                        div()
                            .id("home-share-tab")
                            .flex_1()
                            .px(px(14.))
                            .py(px(9.))
                            .rounded_md()
                            .bg(if share_active {
                                palette.surface
                            } else {
                                palette.surface_alt
                            })
                            .text_color(if share_active {
                                palette.text
                            } else {
                                palette.muted
                            })
                            .hover(|style| style.bg(palette.surface).cursor_pointer())
                            .on_click(cx.listener(Self::select_share_tab))
                            .child("分享链接"),
                    )
                    .child(
                        div()
                            .id("home-drive-tab")
                            .flex_1()
                            .px(px(14.))
                            .py(px(9.))
                            .rounded_md()
                            .bg(if !share_active {
                                palette.surface
                            } else {
                                palette.surface_alt
                            })
                            .text_color(if !share_active {
                                palette.text
                            } else {
                                palette.muted
                            })
                            .hover(|style| style.bg(palette.surface).cursor_pointer())
                            .on_click(cx.listener(Self::select_drive_tab))
                            .child("我的网盘"),
                    ),
            )
            .child(if share_active {
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .p(px(24.))
                    .rounded_lg()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_sm()
                    .child(field_label("分享链接", palette))
                    .child(self.url_input.clone())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().text_color(palette.muted).child(format!(
                                "保存到设置中的下载文件夹 · {} 路并发",
                                self.settings.threads
                            )))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        button("home-login", "扫码登录", palette)
                                            .on_click(cx.listener(Self::start_login)),
                                    )
                                    .child(
                                        button("home-download", "开始下载", palette)
                                            .bg(palette.accent)
                                            .text_color(palette.accent_text)
                                            .on_click(cx.listener(Self::start_download)),
                                    ),
                            ),
                    )
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p(px(24.))
                    .rounded_lg()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_sm()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("我的网盘"),
                            )
                            .child(
                                button("drive-refresh", "刷新", palette)
                                    .on_click(cx.listener(Self::refresh_drive)),
                            ),
                    )
                    .child(drive_body)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .p(px(18.))
                    .rounded_lg()
                    .bg(palette.surface_alt)
                    .border_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .w(px(42.))
                            .h(px(42.))
                            .rounded_full()
                            .overflow_hidden()
                            .child(avatar_image(
                                normalize_avatar_url(&login.avatar_url).as_deref(),
                                42.,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(account_name.to_owned()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(storage.to_owned()),
                            ),
                    )
                    .child(if logged_in {
                        button("home-drive-open", "查看网盘", palette)
                            .on_click(cx.listener(Self::select_drive_tab))
                    } else {
                        button("home-account-login", "登录", palette)
                            .bg(palette.accent)
                            .text_color(palette.accent_text)
                            .on_click(cx.listener(Self::start_login))
                    }),
            )
    }

    fn render_tasks(
        &mut self,
        snapshot: &Snapshot,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let state_color = if snapshot.state.starts_with("错误") {
            palette.danger
        } else if snapshot.state == "已完成" {
            palette.success
        } else if snapshot.state == "已暂停" {
            palette.accent
        } else {
            palette.muted
        };
        let percent = if snapshot.total == 0 {
            0.0
        } else {
            snapshot.written as f64 * 100.0 / snapshot.total as f64
        };
        let progress_width = (percent as f32 * 4.0).min(400.0);
        let active = matches!(snapshot.state.as_str(), "下载中" | "已暂停" | "准备下载");
        let output_file = if snapshot.output_file.is_empty() {
            "尚未开始".to_owned()
        } else {
            snapshot.output_file.clone()
        };
        let logs = if snapshot.logs.is_empty() {
            vec!["等待任务日志".to_owned()]
        } else {
            snapshot.logs.clone()
        };
        let pause_button = if snapshot.state == "已暂停" {
            button("resume-download", "继续全部", palette)
                .on_click(cx.listener(Self::resume_download))
        } else {
            button("pause-download", "暂停全部", palette)
                .on_click(cx.listener(Self::pause_download))
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(44.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("任务"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted)
                            .child("暂停、恢复和查看下载过程。"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(if active {
                        pause_button
                    } else {
                        button("pause-download-disabled", "暂停全部", palette)
                    })
                    .child(
                        button("clear-completed", "清空已完成", palette)
                            .on_click(cx.listener(Self::clear_completed)),
                    )
                    .child(
                        button("task-history", "下载历史", palette)
                            .on_click(cx.listener(Self::show_history)),
                    )
                    .child(
                        button("open-download-dir", "打开下载目录", palette)
                            .on_click(cx.listener(Self::open_download_dir)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .p(px(24.))
                    .rounded_lg()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_sm()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(if snapshot.output_file.is_empty() {
                                        "暂无下载任务"
                                    } else {
                                        "当前任务"
                                    }),
                            )
                            .child(
                                div()
                                    .px(px(10.))
                                    .py(px(5.))
                                    .rounded_full()
                                    .bg(palette.surface_alt)
                                    .text_xs()
                                    .text_color(state_color)
                                    .child(if snapshot.state.is_empty() {
                                        "等待开始".to_owned()
                                    } else {
                                        snapshot.state.clone()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().text_xs().text_color(palette.muted).child("保存位置"))
                            .child(div().text_sm().child(output_file)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_sm()
                                    .text_color(palette.muted)
                                    .child(format!("{percent:.1}%"))
                                    .child(format!(
                                        "{}/{}",
                                        format_bytes(snapshot.written),
                                        format_bytes(snapshot.total)
                                    )),
                            )
                            .child(
                                div()
                                    .h(px(8.))
                                    .w_full()
                                    .rounded_full()
                                    .bg(palette.surface_alt)
                                    .child(
                                        div()
                                            .h_full()
                                            .w(px(progress_width))
                                            .rounded_full()
                                            .bg(palette.accent),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(metric_card(
                                "已写入",
                                format_bytes(snapshot.written),
                                palette,
                            ))
                            .child(metric_card(
                                "文件大小",
                                format_bytes(snapshot.total),
                                palette,
                            ))
                            .child(metric_card(
                                "并发分片",
                                format!("{} 路", snapshot.threads),
                                palette,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child("运行日志"),
                            )
                            .child(div().text_xs().text_color(palette.muted).child("实时更新")),
                    )
                    .child(
                        div()
                            .h(px(176.))
                            .w_full()
                            .id("logs-scroll")
                            .p(px(14.))
                            .rounded_lg()
                            .bg(palette.surface)
                            .border_1()
                            .border_color(palette.border)
                            .overflow_scroll()
                            .font_family("SF Mono")
                            .text_xs()
                            .text_color(palette.muted)
                            .children(logs.into_iter().map(|line| div().py(px(2.)).child(line))),
                    ),
            )
    }

    fn render_history(&self, history: &[HistoryItem], palette: &Palette) -> gpui::Div {
        let records = if history.is_empty() {
            div()
                .p(px(22.))
                .rounded_xl()
                .bg(palette.surface)
                .border_1()
                .border_color(palette.border)
                .text_color(palette.muted)
                .child("暂无下载记录")
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(history.iter().map(|item| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .p(px(16.))
                        .rounded_lg()
                        .bg(palette.surface)
                        .border_1()
                        .border_color(palette.border)
                        .child(div().text_sm().child(item.path.clone()))
                        .child(
                            div()
                                .text_sm()
                                .text_color(if item.status == "已完成" {
                                    palette.success
                                } else {
                                    palette.danger
                                })
                                .child(item.status.clone()),
                        )
                }))
        };
        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(44.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("下载记录"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted)
                            .child("已完成的文件会出现在这里。"),
                    ),
            )
            .child(records)
    }

    fn render_settings(&mut self, palette: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let thread_choices = if self.thread_menu_open {
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(THREAD_CHOICES.iter().map(|value| {
                    let selected = *value == self.settings.threads;
                    let mut choice = div()
                        .id(("thread-choice", *value))
                        .px(px(14.))
                        .py(px(9.))
                        .rounded_md()
                        .border_1()
                        .border_color(if selected {
                            palette.accent
                        } else {
                            palette.border
                        })
                        .bg(if selected {
                            palette.accent
                        } else {
                            palette.surface_alt
                        })
                        .text_color(if selected {
                            palette.accent_text
                        } else {
                            palette.text
                        })
                        .hover(|style| style.bg(palette.accent).cursor_pointer());
                    choice = match value {
                        1 => choice.on_click(cx.listener(Self::thread_1)),
                        2 => choice.on_click(cx.listener(Self::thread_2)),
                        4 => choice.on_click(cx.listener(Self::thread_4)),
                        8 => choice.on_click(cx.listener(Self::thread_8)),
                        16 => choice.on_click(cx.listener(Self::thread_16)),
                        32 => choice.on_click(cx.listener(Self::thread_32)),
                        64 => choice.on_click(cx.listener(Self::thread_64)),
                        128 => choice.on_click(cx.listener(Self::thread_128)),
                        _ => choice.on_click(cx.listener(Self::thread_256)),
                    };
                    choice.child(value.to_string())
                }))
        } else {
            div()
        };
        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(44.))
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
                        div()
                            .id("thread-select")
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(px(12.))
                            .py(px(10.))
                            .rounded_md()
                            .bg(palette.surface_alt)
                            .hover(|style| style.bg(palette.border).cursor_pointer())
                            .on_click(cx.listener(Self::toggle_thread_menu))
                            .child(format!("{} 路", self.settings.threads))
                            .child("⌄"),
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
    div()
        .id(id)
        .flex_1()
        .px(px(14.))
        .py(px(11.))
        .rounded_md()
        .border_1()
        .border_color(if value == selected {
            palette.accent
        } else {
            palette.border
        })
        .bg(if value == selected {
            palette.accent
        } else {
            palette.surface_alt
        })
        .text_color(if value == selected {
            palette.accent_text
        } else {
            palette.text
        })
        .hover(|style| style.bg(palette.accent).cursor_pointer())
        .on_click(listener)
        .child(value.label())
}

fn render_user_menu(
    account_name: &str,
    palette: &Palette,
    cx: &mut Context<DownloaderView>,
) -> gpui::Div {
    div()
        .absolute()
        .size_full()
        .flex()
        .flex_col()
        .justify_end()
        .child(
            div().w(px(292.)).p(px(16.)).child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p(px(10.))
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_xl()
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(account_name.to_owned()),
                    )
                    .child(div().h(px(1.)).w_full().bg(palette.border))
                    .child(
                        div()
                            .id("menu-settings")
                            .px(px(12.))
                            .py(px(10.))
                            .rounded_lg()
                            .hover(|style| style.bg(palette.surface_alt).cursor_pointer())
                            .on_click(cx.listener(DownloaderView::open_settings))
                            .child("设置"),
                    )
                    .child(
                        div()
                            .id("menu-logout")
                            .px(px(12.))
                            .py(px(10.))
                            .rounded_lg()
                            .text_color(palette.danger)
                            .hover(|style| style.bg(palette.surface_alt).cursor_pointer())
                            .on_click(cx.listener(DownloaderView::logout))
                            .child("退出登录"),
                    ),
            ),
        )
        .child(div().h(px(82.)).w(px(292.)))
}

fn render_login_modal(
    login: &LoginSnapshot,
    palette: &Palette,
    cx: &mut Context<DownloaderView>,
) -> gpui::Div {
    let qr_visual = if login.qr_size > 0 && !login.qr_modules.is_empty() {
        render_qr_code(&login.qr_modules, login.qr_size)
    } else {
        div()
            .size(px(300.))
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(palette.muted)
            .child("正在准备二维码…")
    };
    let state_color = if login.success {
        rgb(0x4bbf8b)
    } else if login.state.contains("失败") || login.state.contains("失效") {
        palette.danger
    } else {
        palette.text
    };
    div()
        .absolute()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000066))
        .child(
            div()
                .w(px(520.))
                .p(px(28.))
                .flex()
                .flex_col()
                .gap_5()
                .rounded_xl()
                .bg(palette.surface)
                .border_1()
                .border_color(palette.border)
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_start()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xl()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("扫码登录夸克"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(palette.muted)
                                        .child("使用夸克 App 扫描二维码"),
                                ),
                        )
                        .child(
                            div()
                                .id("close-login")
                                .w(px(28.))
                                .h(px(28.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .text_lg()
                                .text_color(palette.muted)
                                .hover(|style| style.bg(palette.surface_alt).cursor_pointer())
                                .on_click(cx.listener(DownloaderView::close_login))
                                .child("×"),
                        ),
                )
                .child(
                    div()
                        .h(px(350.))
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(px(22.))
                        .rounded_xl()
                        .bg(palette.surface_alt)
                        .child(
                            div()
                                .p(px(24.))
                                .rounded_xl()
                                .bg(rgb(0xffffff))
                                .shadow_md()
                                .child(qr_visual),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().text_color(state_color).child(
                            if login.state.is_empty() {
                                "等待扫码…".to_owned()
                            } else {
                                login.state.clone()
                            },
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.muted)
                                .child("有效期约 5 分钟"),
                        ),
                ),
        )
}

fn render_qr_code(modules: &[bool], width: usize) -> gpui::Div {
    const QUIET_ZONE: usize = 4;
    const MODULE_SIZE: f32 = 5.0;
    let dark_color = rgb(0x161616);
    let light_color = rgb(0xffffff);

    let side = width + QUIET_ZONE * 2;
    let canvas_size = side as f32 * MODULE_SIZE;
    let mut rows = Vec::with_capacity(side);
    for y in 0..side {
        let mut row = div().flex().h(px(MODULE_SIZE));
        for x in 0..side {
            let dark = x >= QUIET_ZONE
                && x < QUIET_ZONE + width
                && y >= QUIET_ZONE
                && y < QUIET_ZONE + width
                && modules[(y - QUIET_ZONE) * width + (x - QUIET_ZONE)];
            row = row.child(div().w(px(MODULE_SIZE)).h(px(MODULE_SIZE)).bg(if dark {
                dark_color
            } else {
                light_color
            }));
        }
        rows.push(row);
    }
    div()
        .size(px(canvas_size))
        .flex()
        .flex_col()
        .bg(light_color)
        .children(rows)
}

fn field_label(title: &str, palette: &Palette) -> impl IntoElement {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(palette.muted)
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

fn normalize_avatar_url(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else if value.starts_with("//") {
        Some(format!("https:{value}"))
    } else if let Some(value) = value.strip_prefix("http://") {
        Some(format!("https://{value}"))
    } else {
        Some(value.to_owned())
    }
}

fn avatar_image(source: Option<&str>, size: f32) -> impl IntoElement {
    let mut image = match source {
        Some(source) => img(source.to_owned()),
        None => img(app_icon()),
    };
    image = image.with_loading(move || img(app_icon()).size(px(size)).into_any_element());
    image = image.with_fallback(move || img(app_icon()).size(px(size)).into_any_element());
    image.size(px(size))
}

fn button(id: &'static str, label: &str, palette: &Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px(px(16.))
        .py(px(11.))
        .rounded_md()
        .bg(palette.surface_alt)
        .text_color(palette.text)
        .text_sm()
        .font_weight(gpui::FontWeight::MEDIUM)
        .border_1()
        .border_color(palette.border)
        .shadow_sm()
        .hover(|style| style.bg(palette.accent).cursor_pointer())
        .child(label.to_owned())
}

fn metric_card(title: &str, value: String, palette: &Palette) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .p(px(12.))
        .rounded_md()
        .bg(palette.surface_alt)
        .child(
            div()
                .text_xs()
                .text_color(palette.muted)
                .child(title.to_owned()),
        )
        .child(div().text_sm().child(value))
}

fn spawn_download(
    snapshot: Arc<Mutex<Snapshot>>,
    history: Arc<Mutex<Vec<HistoryItem>>>,
    pause_flag: Arc<AtomicBool>,
    url: String,
    output: PathBuf,
    threads: usize,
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
            let cookie = load_cookie(&default_cookie_path())
                .ok()
                .flatten()
                .or_else(|| std::env::var("FEIWU_COOKIE").ok());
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
            if let Err(error) = result {
                let mut snapshot = snapshot.lock().unwrap();
                snapshot.state = format!("错误：{error}");
                snapshot.logs.push(format!("下载失败：{error}"));
            }
            task.await.ok();
        });
    });
}

fn spawn_qr_login(state: Arc<Mutex<LoginSnapshot>>, drive: Arc<Mutex<DriveSnapshot>>) {
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let mut login = match QrLogin::start().await {
                Ok(login) => login,
                Err(error) => {
                    let mut state = state.lock().unwrap();
                    state.busy = false;
                    state.state = format!("获取二维码失败：{error}");
                    return;
                }
            };
            let (qr_modules, qr_size) = match build_qr_modules(login.scan_url()) {
                Ok(matrix) => matrix,
                Err(error) => {
                    let mut state = state.lock().unwrap();
                    state.busy = false;
                    state.state = format!("生成二维码失败：{error}");
                    return;
                }
            };
            {
                let mut state = state.lock().unwrap();
                state.qr_modules = qr_modules;
                state.qr_size = qr_size;
                state.scan_url = login.scan_url().to_owned();
                state.state = "请使用夸克手机客户端扫码".into();
            }
            loop {
                QrLogin::wait_poll_interval().await;
                let poll = match login.poll().await {
                    Ok(poll) => poll,
                    Err(error) => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = format!("轮询登录状态失败：{error}");
                        break;
                    }
                };
                match poll.state {
                    QrState::Waiting => state.lock().unwrap().state = "等待扫码…".into(),
                    QrState::Scanned => {
                        state.lock().unwrap().state = "已扫描，请在手机上确认登录…".into()
                    }
                    QrState::GotTicket => {
                        let Some(ticket) = poll.ticket else {
                            let mut state = state.lock().unwrap();
                            state.busy = false;
                            state.state = "登录失败：服务端没有返回票据".into();
                            break;
                        };
                        state.lock().unwrap().state = "正在换取登录 Cookie…".into();
                        match login.exchange_cookie_with_info(&ticket).await {
                            Ok((cookie, account)) => {
                                if let Err(error) = save_cookie(&default_cookie_path(), &cookie) {
                                    let mut state = state.lock().unwrap();
                                    state.busy = false;
                                    state.state = format!("保存 Cookie 失败：{error}");
                                    break;
                                }
                                let capacity = fetch_capacity(&cookie).await.ok();
                                let mut state = state.lock().unwrap();
                                apply_account(&mut state, account, capacity);
                                save_account_profile(&state);
                                state.busy = false;
                                state.success = true;
                                state.state = "登录成功".into();
                                spawn_drive_refresh(Arc::clone(&drive), cookie);
                                break;
                            }
                            Err(error) => {
                                let mut state = state.lock().unwrap();
                                state.busy = false;
                                state.state = format!("换取 Cookie 失败：{error}");
                                break;
                            }
                        }
                    }
                    QrState::Invalid => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = "二维码已失效，请重新扫码".into();
                        break;
                    }
                    QrState::Expired => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = "二维码已过期，请重新扫码".into();
                        break;
                    }
                    QrState::Timeout => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = "扫码登录超时，请重新扫码".into();
                        break;
                    }
                }
            }
        });
    });
}

fn build_qr_modules(scan_url: &str) -> AnyResult<(Vec<bool>, usize)> {
    let code = QrCode::new(scan_url.as_bytes()).context("生成二维码矩阵失败")?;
    let width = code.width();
    let modules = code
        .to_colors()
        .into_iter()
        .map(|color| color == QrColor::Dark)
        .collect();
    Ok((modules, width))
}

fn spawn_capacity_refresh(state: Arc<Mutex<LoginSnapshot>>) {
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let cookie = load_cookie(&default_cookie_path())
                .ok()
                .flatten()
                .or_else(|| std::env::var("FEIWU_COOKIE").ok());
            let Some(cookie) = cookie else {
                return;
            };
            let account = fetch_account_info(&cookie).await.ok();
            let capacity = fetch_capacity(&cookie).await.ok();
            let mut state = state.lock().unwrap();
            if let Some(account) = account {
                apply_account(&mut state, account, capacity);
                save_account_profile(&state);
            } else if let Some((total, used)) = capacity {
                state.total_capacity = Some(total);
                state.used = Some(used);
            }
            state.success = true;
        });
    });
}

fn spawn_drive_refresh(state: Arc<Mutex<DriveSnapshot>>, cookie: String) {
    {
        let mut drive = state.lock().unwrap();
        drive.busy = true;
        drive.state = "正在读取网盘文件…".into();
    }
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let result = async {
                let client = reqwest::Client::builder()
                    .user_agent("feiwu-rust/0.2")
                    .build()?;
                let response = client
                    .get("https://drive-pc.quark.cn/1/clouddrive/file/sort?pr=ucpro&fr=pc&uc_param_str=&pdir_fid=0&_page=1&_size=50&_fetch_total=1&_fetch_sub_dirs=0&_sort=file_type:asc,updated_at:desc&_fetch_full_path=0&fetch_all_file=1&fetch_risk_file_name=1")
                    .header(reqwest::header::COOKIE, cookie)
                    .header(reqwest::header::REFERER, "https://pan.quark.cn/")
                    .header(reqwest::header::ORIGIN, "https://pan.quark.cn")
                    .send()
                    .await?;
                let body = response.bytes().await?;
                let value: serde_json::Value = serde_json::from_slice(&body)?;
                let data = value.get("data").unwrap_or(&value);
                let list = data
                    .get("list")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let items = list
                    .into_iter()
                    .filter_map(|item| {
                        let name = item
                            .get("file_name")
                            .or_else(|| item.get("name"))
                            .and_then(serde_json::Value::as_str)?
                            .to_owned();
                        let dir = item
                            .get("dir")
                            .and_then(serde_json::Value::as_bool)
                            .or_else(|| item.get("file_type").and_then(serde_json::Value::as_i64).map(|value| value == 0))
                            .unwrap_or(false);
                        let size = item
                            .get("size")
                            .and_then(|value| value.as_u64().or_else(|| value.as_str().and_then(|value| value.parse().ok())))
                            .unwrap_or(0);
                        Some(DriveItem { name, size, dir })
                    })
                    .collect::<Vec<_>>();
                Ok::<Vec<DriveItem>, anyhow::Error>(items)
            }
            .await;
            let mut drive = state.lock().unwrap();
            drive.busy = false;
            match result {
                Ok(items) => {
                    drive.items = items;
                    drive.state = if drive.items.is_empty() {
                        "网盘根目录为空".into()
                    } else {
                        String::new()
                    };
                }
                Err(error) => {
                    drive.items.clear();
                    drive.state = format!("读取网盘失败：{error}");
                }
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

fn apply_account(state: &mut LoginSnapshot, account: AccountInfo, capacity: Option<(u64, u64)>) {
    state.account_name = account.nickname;
    state.avatar_url = account.avatar_url;
    if let Some((total, used)) = capacity {
        state.total_capacity = Some(total);
        state.used = Some(used);
    }
}

fn account_profile_path() -> PathBuf {
    config_dir().join("account.json")
}

fn save_account_profile(state: &LoginSnapshot) {
    let path = account_profile_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let value = serde_json::json!({
        "nickname": state.account_name,
        "avatar_url": state.avatar_url,
    });
    if let Ok(contents) = serde_json::to_vec(&value) {
        let _ = fs::write(path, contents);
    }
}

fn load_account_profile() -> Option<AccountInfo> {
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
    if name.to_ascii_lowercase().ends_with(".bin") {
        name.truncate(name.len().saturating_sub(4));
        if name.is_empty() {
            name = "夸克下载文件".into();
        }
    }
    if name == "download" || name == "file" || name.len() > 180 {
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

fn system_is_dark() -> bool {
    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim() == "Dark")
            .unwrap_or(false);
    }
    #[cfg(target_os = "windows")]
    {
        return std::env::var("FEIWU_THEME")
            .map(|value| value.eq_ignore_ascii_case("dark"))
            .unwrap_or(false);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var("GTK_THEME")
            .map(|value| value.to_ascii_lowercase().contains("dark"))
            .unwrap_or(false)
    }
}

/// 启动 GPUI 窗口。第二个参数表示默认下载文件夹。
pub fn run(url: Option<String>, output_dir: Option<PathBuf>, threads: usize) {
    let initial_url = url.unwrap_or_default();
    let default_dir = output_dir.unwrap_or_else(default_download_dir);
    let settings = SettingsState::load(default_dir, threads);
    let logged_in = load_cookie(&default_cookie_path())
        .ok()
        .flatten()
        .or_else(|| std::env::var("FEIWU_COOKIE").ok())
        .is_some();
    let initial_output_file = if initial_url.is_empty() {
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
        logged_in,
        state: if initial_url.is_empty() {
            String::new()
        } else {
            "准备下载".into()
        },
        ..Snapshot::default()
    };
    let shared = Arc::new(Mutex::new(initial.clone()));
    let login_shared = Arc::new(Mutex::new(LoginSnapshot::default()));
    if logged_in {
        if let Some(account) = load_account_profile() {
            let mut login = login_shared.lock().unwrap();
            login.account_name = account.nickname;
            login.avatar_url = account.avatar_url;
            login.success = true;
        }
        spawn_capacity_refresh(Arc::clone(&login_shared));
    }
    let history = Arc::new(Mutex::new(load_history()));
    let pause_flag = Arc::new(AtomicBool::new(false));
    let drive = Arc::new(Mutex::new(DriveSnapshot::default()));
    if let Some(cookie) = load_cookie(&default_cookie_path()).ok().flatten() {
        spawn_drive_refresh(Arc::clone(&drive), cookie);
    }
    if !initial_url.is_empty() {
        spawn_download(
            Arc::clone(&shared),
            Arc::clone(&history),
            Arc::clone(&pause_flag),
            initial_url,
            settings.output_dir.join(filename_from_url(&initial.url)),
            settings.threads,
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
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |_, cx| {
                    let url_input = cx.new(|cx| {
                        TextInput::new(
                            initial.url.clone(),
                            "粘贴夸克分享链接或文件直链",
                            cx.focus_handle(),
                        )
                    });
                    let view = cx.new(|_| {
                        DownloaderView::new(
                            Arc::clone(&shared),
                            Arc::clone(&login_shared),
                            Arc::clone(&history),
                            Arc::clone(&drive),
                            Arc::clone(&pause_flag),
                            settings.clone(),
                            url_input,
                        )
                    });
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
