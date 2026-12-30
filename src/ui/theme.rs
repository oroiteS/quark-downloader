// Hallmark · shape: app screen · genre: modern-minimal · theme: brand · redesign: full · v2.0.0
// Sidebar navigation, shared file list, account usage. Native GPUI system font and fixed controls.
// Pre-emit critique: P4 H4 E3 S4 R4 V4. Replace repeated actions with file-level controls.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub background: gpui::Rgba,
    pub sidebar: gpui::Rgba,
    pub surface: gpui::Rgba,
    pub surface_alt: gpui::Rgba,
    pub border: gpui::Rgba,
    pub outline: gpui::Rgba,
    pub text: gpui::Rgba,
    pub muted: gpui::Rgba,
    pub accent: gpui::Rgba,
    pub accent_soft: gpui::Rgba,
    pub accent_text: gpui::Rgba,
    pub success: gpui::Rgba,
    pub danger: gpui::Rgba,
}

impl Palette {
    pub fn dark() -> Self {
        Self {
            background: rgb(0x242426),
            sidebar: rgb(0x1c1c1e),
            surface: rgb(0x2d2d30),
            surface_alt: rgb(0x38383c),
            border: rgb(0x454548),
            outline: rgb(0x858589),
            text: rgb(0xf7f5f2),
            muted: rgb(0xb9b8bc),
            accent: rgb(0xffa578),
            accent_soft: rgb(0x49342e),
            accent_text: rgb(0x301b11),
            success: rgb(0x78d6ac),
            danger: rgb(0xff9890),
        }
    }

    pub fn light() -> Self {
        Self {
            background: rgb(0xfbfaf8),
            sidebar: rgb(0xf2f0ed),
            surface: rgb(0xffffff),
            surface_alt: rgb(0xece9e6),
            border: rgb(0xdedbd7),
            outline: rgb(0x89847e),
            text: rgb(0x272424),
            muted: rgb(0x625e5c),
            accent: rgb(0xab451e),
            accent_soft: rgb(0xf9e4d9),
            accent_text: rgb(0xffffff),
            success: rgb(0x217053),
            danger: rgb(0xad342b),
        }
    }
}

fn control_base(id: impl Into<gpui::ElementId>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .tab_index(0)
        .flex()
        .items_center()
        .flex_shrink_0()
        .h(px(40.))
        .px(px(12.))
        .gap_2()
        .rounded_md()
        .border_1()
        .border_color(gpui::transparent_black())
        .cursor_pointer()
        .text_sm()
}

pub(super) fn control(id: impl Into<gpui::ElementId>, p: &Palette) -> gpui::Stateful<gpui::Div> {
    control_base(id)
        .hover(|s| s.bg(p.surface_alt).text_color(p.text))
        .active(|s| s.bg(p.accent_soft).text_color(p.accent))
        .focus(|s| s.border_color(p.accent))
}

pub(super) fn button(id: &'static str, label: &str, p: &Palette) -> gpui::Stateful<gpui::Div> {
    control(id, p)
        .justify_center()
        .bg(p.surface)
        .border_color(p.border)
        .text_color(p.text)
        .child(label.to_owned())
}

pub(super) fn primary(id: &'static str, label: &str, p: &Palette) -> gpui::Stateful<gpui::Div> {
    control_base(id)
        .justify_center()
        .child(label.to_owned())
        .bg(p.accent)
        .text_color(p.accent_text)
        .border_color(p.accent)
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .hover(|s| s.bg(p.accent).text_color(p.accent_text).opacity(0.9))
        .active(|s| s.opacity(0.8))
        .focus(|s| s.border_color(p.text))
}

pub(super) fn heading(label: &str) -> gpui::Div {
    div()
        .text_2xl()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(label.to_owned())
}

pub(super) fn icon(name: &'static str, color: gpui::Rgba, side: f32) -> impl IntoElement {
    gpui::svg()
        .path(name)
        .size(px(side))
        .flex_shrink_0()
        .text_color(color)
}

// 单色线性图标通过 GPUI AssetSource 着色，避免依赖平台符号字体。
pub(super) fn icon_asset(name: &str) -> Option<Vec<u8>> {
    let path = match name {
        "download" => "M12 3v12m-5-5 5 5 5-5M3 15v5h18v-5",
        "tasks" => "m3 6 2 2 4-4m3 2h9M3 13l2 2 4-4m3 2h9M3 20h6m3 0h9",
        "history" => "M3 5v5h5M3.5 10a9 9 0 1 1 1 7M12 7v5l3 2",
        "user" => "M16 8a4 4 0 1 1-8 0 4 4 0 0 1 8 0M4 21v-1a8 6 0 0 1 16 0v1",
        "folder" => "M3 19V5h7l2 2h9v12z",
        "file" => "M6 3h8l5 5v13H6zM14 3v6h5M9 13h7m-7 4h5",
        "sort-up" => "M12 20V4m-6 6 6-6 6 6",
        "sort-down" => "M12 4v16m-6-6 6 6 6-6",
        "link" => "M10 14l4-4m-6 1-3 3a4 4 0 0 0 5 6l4-4m2-3 3-3a4 4 0 0 0-5-6l-4 4",
        "drive" => "M6 18a4 4 0 0 1 0-8 6 6 0 0 1 12-1 4.5 4.5 0 0 1 0 9z",
        "qr" => "M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h3v3h4m-7 4h3m4 0v-1",
        "menu" => "m8 9 4-4 4 4m-8 6 4 4 4-4",
        "pause" => "M8 5v14M16 5v14",
        "play" => "M7 5l12 7-12 7z",
        "more" => "M5 12h1.5M11.25 12h1.5M17.5 12h1.5",
        _ => return None,
    };
    Some(format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><path stroke="black" fill="none" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" d="{path}"/></svg>"#).into_bytes())
}

pub(super) fn disabled(label: &str, p: &Palette) -> gpui::AnyElement {
    div()
        .flex()
        .items_center()
        .h(px(40.))
        .px(px(12.))
        .rounded_md()
        .bg(p.surface_alt)
        .text_sm()
        .text_color(p.muted)
        .opacity(0.55)
        .cursor(CursorStyle::OperationNotAllowed)
        .child(label.to_owned())
        .into_any_element()
}
