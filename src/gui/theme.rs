//! Logo-aligned lavender-neutral UI palette, following the operating system's color scheme.
use gpui_kit::{
    component::{Theme, ThemeMode},
    px, rgb, rgba, App, Context, Hsla, Subscription, Window, WindowAppearance,
};

#[derive(Clone, Copy)]
pub struct Palette {
    pub background: Hsla,
    pub surface: Hsla,
    pub raised: Hsla,
    pub control: Hsla,
    pub hover: Hsla,
    pub foreground: Hsla,
    pub secondary: Hsla,
    pub muted: Hsla,
    pub border: Hsla,
    pub strong_border: Hsla,
    pub accent: Hsla,
    pub on_accent: Hsla,
    pub soft_accent: Hsla,
    pub danger: Hsla,
    pub warning: Hsla,
    pub plot_label: Hsla,
    pub plot_axis: Hsla,
    pub overlay: Hsla,
}
fn colors(dark: bool) -> Palette {
    let (
        background,
        surface,
        raised,
        control,
        hover,
        foreground,
        secondary,
        muted,
        border,
        strong_border,
        accent,
        on_accent,
        soft_accent,
        danger,
        warning,
        plot_label,
        plot_axis,
        overlay,
    ) = if dark {
        (
            0x16131c, 0x201b29, 0x292234, 0x342c42, 0x423854, 0xf2edf9, 0xb9aecb, 0x9487a8,
            0x3f3550, 0x57496e, 0xb575ee, 0x161020, 0xc996f6, 0xff7a9e, 0xffd27d, 0xc2b7d4,
            0x63557a, 0x0e0a1499,
        )
    } else {
        (
            0xf7f4fb, 0xffffff, 0xf1ecf8, 0xe7dff2, 0xdacfe9, 0x251b33, 0x5d4f73, 0x7c6e94,
            0xd4c8e4, 0xb6a4cf, 0x874ec4, 0xffffff, 0x713aa8, 0xc92a6a, 0x935f11, 0x5d4f73,
            0xc4b5d8, 0x16102066,
        )
    };
    Palette {
        background: rgb(background).into(),
        surface: rgb(surface).into(),
        raised: rgb(raised).into(),
        control: rgb(control).into(),
        hover: rgb(hover).into(),
        foreground: rgb(foreground).into(),
        secondary: rgb(secondary).into(),
        muted: rgb(muted).into(),
        border: rgb(border).into(),
        strong_border: rgb(strong_border).into(),
        accent: rgb(accent).into(),
        on_accent: rgb(on_accent).into(),
        soft_accent: rgb(soft_accent).into(),
        danger: rgb(danger).into(),
        warning: rgb(warning).into(),
        plot_label: rgb(plot_label).into(),
        plot_axis: rgb(plot_axis).into(),
        overlay: rgba(overlay).into(),
    }
}
pub fn palette(cx: &App) -> Palette {
    colors(Theme::global(cx).is_dark())
}

pub fn init(cx: &mut App) {
    apply_appearance(cx.window_appearance(), cx);
}

pub fn apply_appearance(appearance: WindowAppearance, cx: &mut App) {
    let dark = matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    );
    let mode = if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    // A mode change loads Kit's defaults. Apply our palette afterward through
    // Theme::update so styled tokens and the Base projection change together.
    if Theme::global(cx).mode != mode {
        Theme::change(mode, None, cx);
    }
    let p = colors(dark);
    Theme::update(cx, |theme| {
        theme.font_size = px(13.);
        let c = &mut theme.colors;
        c.background = p.background;
        c.foreground = p.foreground;
        c.popover = p.surface;
        c.popover_foreground = p.foreground;
        c.button = p.control;
        c.button_hover = p.hover;
        c.button_active = p.strong_border;
        c.button_foreground = p.foreground;
        c.primary = p.accent;
        c.primary_hover = p.soft_accent;
        c.primary_active = p.soft_accent;
        c.primary_foreground = p.on_accent;
        c.secondary = p.control;
        c.secondary_hover = p.hover;
        c.secondary_active = p.strong_border;
        c.secondary_foreground = p.foreground;
        c.button_secondary = p.control;
        c.button_secondary_hover = p.hover;
        c.button_secondary_active = p.strong_border;
        c.button_secondary_foreground = p.foreground;
        c.accent = p.hover;
        c.accent_foreground = p.foreground;
        c.border = p.border;
        c.input = p.border;
        c.ring = p.accent;
        c.caret = p.accent;
        c.description_list_label = p.raised;
        c.description_list_label_foreground = p.secondary;
        c.muted = p.raised;
        c.muted_foreground = p.muted;
        c.list = p.surface;
        c.list_even = p.raised;
        c.list_head = p.raised;
        c.list_hover = p.hover;
        c.list_active = p.control;
        c.list_active_border = p.accent;
        c.selection = p.accent.opacity(0.3);
        c.sidebar = p.background;
        c.sidebar_foreground = p.foreground;
        c.sidebar_border = p.border;
        c.sidebar_accent = p.hover;
        c.sidebar_accent_foreground = p.foreground;
        c.sidebar_primary = p.accent;
        c.sidebar_primary_foreground = p.on_accent;
        c.slider_bar = p.accent;
        c.slider_thumb = p.accent;
        c.progress_bar = p.accent;
        c.switch = p.control;
        c.switch_thumb = p.on_accent;
        c.danger = p.danger;
        c.danger_foreground = p.on_accent;
        c.danger_hover = p.danger;
        c.danger_active = p.danger;
        c.button_danger = p.danger;
        c.button_danger_foreground = p.on_accent;
        c.button_danger_hover = p.danger;
        c.button_danger_active = p.danger;
        c.warning = p.warning;
        c.warning_foreground = p.background;
        c.warning_hover = p.warning;
        c.warning_active = p.warning;
        c.overlay = p.overlay;
        c.window_border = p.border;
        c.title_bar = p.surface;
        c.title_bar_border = p.border;
        c.status_bar = p.surface;
        c.status_bar_border = p.border;
        c.chart_1 = p.accent;
        c.chart_grid = p.plot_axis;
        c.scrollbar = p.background;
        c.scrollbar_thumb = p.strong_border;
        c.scrollbar_thumb_hover = p.plot_axis;
        c.group_box = p.surface;
        c.group_box_foreground = p.foreground;
    });
}

/// The main window lives for the whole application; its appearance notification
/// updates every window, including already-open modal layers and future windows.
pub fn observe<T: 'static>(window: &mut Window, cx: &mut Context<T>) -> Subscription {
    apply_appearance(window.appearance(), cx);
    cx.observe_window_appearance(window, |_, window, cx| {
        apply_appearance(window.appearance(), cx)
    })
}

#[cfg(all(test, feature = "desktop-tests"))]
mod tests;
