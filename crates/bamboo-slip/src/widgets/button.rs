//! 按钮：次按钮是带边框的浅底，主按钮是强调色底；悬停、按下换底色并渐变。

use std::hash::Hash;

use taffy::{NodeId, Style};

use super::WidgetTheme;
use super::parts::{DISABLED_OPACITY, focus_ring, label, over, padding, row, size, solid};
use crate::animation::Easing;
use crate::color::Color;
use crate::error::RenderError;
use crate::ui::{Interact, Ui};

#[derive(Debug, Clone, Copy)]
pub struct Button<'a> {
    label: &'a str,

    primary: bool,

    disabled: bool,
}

impl<'a> Button<'a> {
    pub fn new(label: &'a str) -> Self {
        Self {
            label,
            primary: false,
            disabled: false,
        }
    }

    /// 主按钮：一屏里最该点的那个。
    pub fn primary(self) -> Self {
        Self {
            primary: true,
            ..self
        }
    }

    pub fn disabled(self, disabled: bool) -> Self {
        Self { disabled, ..self }
    }

    pub fn build<M: Clone + 'static>(
        self,
        ui: &mut Ui<M>,
        theme: &WidgetTheme,
        local: impl Hash,
        on_click: M,
    ) -> Result<NodeId, RenderError> {
        let key = ui.key(local);
        let state = ui.state(key);
        let colors = &theme.colors;
        let active = !self.disabled;
        let (fills, text, border) = if self.primary {
            (
                [
                    colors.accent,
                    over(colors.accent, Color::gray(255, 30)),
                    over(colors.accent, Color::gray(0, 40)),
                ],
                colors.on_accent,
                None,
            )
        } else {
            (
                [
                    colors.button,
                    over(colors.button, colors.hover),
                    over(colors.button, colors.pressed),
                ],
                colors.text,
                Some((theme.px(1.0), colors.line)),
            )
        };
        let variant = if active && state.pressed {
            2
        } else {
            usize::from(active && state.hovered)
        };
        let fill = fills[variant];
        let radius = theme.px(theme.radius);
        let text = label(ui, theme, self.label, theme.font.size, 500, text)?;
        let mut children = vec![text];
        if state.focus_ring {
            children.push(focus_ring(ui, theme, radius)?);
        }
        let node = ui.scene().node(
            Style {
                padding: padding(theme, 0.0, 14.0),
                size: size(None, Some(theme.px(theme.control_height))),
                flex_shrink: 0.0,
                ..row(theme, 0.0)
            },
            solid(Some(fill), border, radius),
            &children,
        )?;
        ui.fade(node, key, theme.hover, Easing::Ease);
        if self.disabled {
            ui.scene().set_opacity(node, DISABLED_OPACITY);
        }
        ui.interact(
            node,
            key,
            Interact::new()
                .on_click(on_click)
                .focusable()
                .disabled(self.disabled)
                .paint_hover(if active { fills } else { [fills[0]; 3] }),
        );
        Ok(node)
    }
}
