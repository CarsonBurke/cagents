//! Alpha-faded COSMIC theme interpolation for animated overlays.

use super::*;

pub(super) struct FadedTheme {
    pub(super) source: Theme,
    pub(super) serialized: serde_json::Value,
    pub(super) progress: f32,
    pub(super) theme: Theme,
}

impl FadedTheme {
    pub(super) fn new(source: &Theme) -> Self {
        Self {
            source: source.clone(),
            serialized: serde_json::to_value(source.cosmic())
                .expect("pinned COSMIC theme is serializable"),
            progress: 1.0,
            theme: source.clone(),
        }
    }

    pub(super) fn at(&mut self, progress: f32) -> &Theme {
        if self.progress == progress {
            return &self.theme;
        }
        let source = self.source.cosmic();
        // Only the six surface containers are private in cosmic_theme::Theme.
        // Cache the source serialization, overwrite their colors from typed
        // originals, and deserialize by reference (no per-frame JSON clone).
        // ColorRepr explicitly accepts palette's floating-point RGBA variant;
        // hex serialization would quantize alpha to 8 bits on every frame.
        for (key, container) in [
            ("background", source.background(false)),
            ("primary", source.primary(false)),
            ("secondary", source.secondary(false)),
            ("transparent_background", source.background(true)),
            ("transparent_primary", source.primary(true)),
            ("transparent_secondary", source.secondary(true)),
        ] {
            set_container_colors(&mut self.serialized[key], container, progress);
        }
        let mut cosmic = cosmic::cosmic_theme::Theme::deserialize(&self.serialized)
            .expect("typed RGBA colors preserve the pinned COSMIC theme schema");
        // Public semantic colors can be adjusted directly without serializing,
        // parsing, or rounding their RGB components or original transparency.
        macro_rules! components {
            ($($field:ident),+ $(,)?) => {$(
                cosmic.$field = source.$field.clone();
                for color in component_colors(&mut cosmic.$field) { color.alpha *= progress; }
            )+};
        }
        components!(
            button,
            accent,
            success,
            destructive,
            warning,
            accent_button,
            success_button,
            destructive_button,
            warning_button,
            icon_button,
            link_button,
            list_button,
            text_button
        );
        cosmic.palette = source.palette.clone();
        macro_rules! palette_colors {
            ($($field:ident),+ $(,)?) => {$(cosmic.palette.$field.alpha *= progress;)+};
        }
        palette_colors!(
            bright_red,
            bright_green,
            bright_orange,
            gray_1,
            gray_2,
            neutral_0,
            neutral_1,
            neutral_2,
            neutral_3,
            neutral_4,
            neutral_5,
            neutral_6,
            neutral_7,
            neutral_8,
            neutral_9,
            neutral_10,
            accent_blue,
            accent_indigo,
            accent_purple,
            accent_pink,
            accent_red,
            accent_orange,
            accent_yellow,
            accent_green,
            accent_warm_grey,
            ext_warm_grey,
            ext_orange,
            ext_yellow,
            ext_blue,
            ext_purple,
            ext_pink,
            ext_indigo
        );
        cosmic.shade = source.shade;
        cosmic.shade.alpha *= progress;
        cosmic.accent_text = source.accent_text.map(|mut color| {
            color.alpha *= progress;
            color
        });
        cosmic.control_tint = source.control_tint;
        cosmic.text_tint = source.text_tint;
        self.theme = Theme {
            theme_type: cosmic::theme::ThemeType::Custom(Arc::new(cosmic)),
            ..self.source.clone()
        };
        self.progress = progress;
        &self.theme
    }
}

pub(super) fn component_colors(component: &mut Component) -> [&mut Srgba; 12] {
    [
        &mut component.base,
        &mut component.hover,
        &mut component.pressed,
        &mut component.selected,
        &mut component.selected_text,
        &mut component.focus,
        &mut component.divider,
        &mut component.on,
        &mut component.disabled,
        &mut component.on_disabled,
        &mut component.border,
        &mut component.disabled_border,
    ]
}

pub(super) fn set_container_colors(
    value: &mut serde_json::Value,
    source: &Container,
    progress: f32,
) {
    for (key, color) in [
        ("base", source.base),
        ("divider", source.divider),
        ("on", source.on),
        ("small_widget", source.small_widget),
    ] {
        set_color(&mut value[key], color, progress);
    }
    let component = &source.component;
    for (key, color) in [
        ("base", component.base),
        ("hover", component.hover),
        ("pressed", component.pressed),
        ("selected", component.selected),
        ("selected_text", component.selected_text),
        ("focus", component.focus),
        ("divider", component.divider),
        ("on", component.on),
        ("disabled", component.disabled),
        ("on_disabled", component.on_disabled),
        ("border", component.border),
        ("disabled_border", component.disabled_border),
    ] {
        set_color(&mut value["component"][key], color, progress);
    }
}

pub(super) fn set_color(value: &mut serde_json::Value, source: Srgba, progress: f32) {
    if !value.is_object() {
        // Serialize the typed RGBA alternative once, not the hex-based theme
        // serializer. Subsequent frames replace only its numeric alpha.
        *value = serde_json::to_value(source).expect("palette RGBA is serializable");
    }
    value["alpha"] = (source.alpha * progress).into();
}
