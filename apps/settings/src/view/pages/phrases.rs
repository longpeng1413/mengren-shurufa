//! 「自定义短语」页：最前是新增与导入导出，下面每条一行（开关、输入码、权重、内容的开头、编辑）；macOS 另有「也用系统的文本替换」。
//! 新增、编辑在对话框里改，保存时整张表校验。

use bamboo_slip::taffy::{
    AlignItems, Dimension, FlexDirection, JustifyContent, LengthPercentage, LengthPercentageAuto,
    NodeId, Rect, Size, Style,
};
use bamboo_slip::{
    Button, Checkbox, RenderError, Segmented, SettingRow, TextField, Ui, Visual, dialog, group,
    paragraph, section_title,
};

use crate::i18n::{tr, tr_args};
use crate::message::{FieldId, Message};
use crate::phrase_editor::PhraseKind;
use crate::support::Feature;
use crate::view::Page;
use crate::view::parts::actions::with_notice;
use crate::view::parts::controls::toggle_info;

/// 内容在列表里最多显示几个字。
const PREVIEW: usize = 24;

/// 对话框宽度（点）。
const DIALOG_WIDTH: f32 = 460.0;

pub fn phrases(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let config = &page.settings.config;
    let mut out = Vec::new();

    // 新增与导入导出排在最前：短语多了不用滚到底才找得到
    let mut rows = Vec::new();
    let add =
        Button::new(tr("phrases.add")).build(ui, theme, "add-phrase", Message::OpenPhrase(None))?;
    rows.push(with_notice(
        ui,
        page,
        SettingRow::new(tr("phrases.new_phrase"))
            .info(tr("phrases.new_phrase_info"))
            .control(add),
        "phrases",
    )?);
    let import = Button::new(tr("phrases.import")).build(
        ui,
        theme,
        "import-phrases",
        Message::ImportPhrases,
    )?;
    let export = Button::new(tr("phrases.export")).build(
        ui,
        theme,
        "export-phrases",
        Message::ExportPhrases,
    )?;
    let buttons = ui.scene().node(
        Style {
            flex_direction: FlexDirection::Row,
            gap: page.gap(8.0),
            ..Style::default()
        },
        Visual::Group,
        &[import, export],
    )?;
    rows.push(with_notice(
        ui,
        page,
        SettingRow::new(tr("phrases.transfer"))
            .info(tr("phrases.transfer_info"))
            .control(buttons),
        "phrases-transfer",
    )?);
    for (index, phrase) in config.custom_phrases.iter().enumerate() {
        rows.push(phrase_row(ui, page, index, phrase)?);
    }
    out.push(section_title(ui, theme, tr("phrases.section_phrases"))?);
    out.push(group(ui, theme, &rows)?);

    if Feature::SystemTextReplacements.here() {
        let replacements = toggle_info(
            ui,
            page,
            tr("phrases.system_replacements"),
            Some(tr("phrases.system_replacements_info")),
            ("general", "system_text_replacements"),
            config.general.system_text_replacements,
            false,
        )?;
        out.push(section_title(ui, theme, tr("phrases.section_system"))?);
        out.push(group(ui, theme, &[replacements])?);
    }

    if page.settings.phrase.is_some() {
        editor(ui, page)?;
    }
    Ok(out)
}

fn phrase_row(
    ui: &mut Ui<Message>,
    page: &Page,
    index: usize,
    phrase: &qingjian_core::CustomPhrase,
) -> Result<NodeId, RenderError> {
    let theme = &page.theme;
    let code_label = if phrase.code.is_empty() {
        tr("phrases.voice_only_badge")
    } else {
        phrase.code.as_str()
    };
    let toggle = Checkbox::new(phrase.enabled, code_label).build(
        ui,
        theme,
        ("phrase-on", index),
        Message::TogglePhrase(index),
    )?;
    let weight = small(
        ui,
        page,
        &tr_args("phrases.weight_value", &[("weight", &phrase.weight)]),
    )?;
    let leading = ui.scene().node(
        Style {
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: page.gap(12.0),
            flex_shrink: 0.0,
            ..Style::default()
        },
        Visual::Group,
        &[toggle, weight],
    )?;
    let preview = small(ui, page, &preview(&phrase.text))?;
    let edit = Button::new(tr("phrases.edit")).build(
        ui,
        theme,
        ("phrase-edit", index),
        Message::OpenPhrase(Some(index)),
    )?;
    let trailing = ui.scene().node(
        Style {
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: page.gap(12.0),
            ..Style::default()
        },
        Visual::Group,
        &[preview, edit],
    )?;
    let space = LengthPercentage::length(page.px(10.0));
    ui.scene().node(
        Style {
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            gap: page.gap(16.0),
            min_size: Size {
                width: LengthPercentageAuto::auto(),
                height: LengthPercentageAuto::length(page.px(theme.control_height + 20.0)),
            },
            padding: Rect {
                top: space,
                bottom: space,
                left: LengthPercentage::length(0.0),
                right: LengthPercentage::length(0.0),
            },
            ..Style::default()
        },
        Visual::Group,
        &[leading, trailing],
    )
}

/// 新增 / 编辑的对话框。
fn editor(ui: &mut Ui<Message>, page: &Page) -> Result<(), RenderError> {
    let theme = &page.theme;
    let Some(editor) = &page.settings.phrase else {
        return Ok(());
    };
    let fields = &page.settings.fields;
    let (Some(code), Some(weight), Some(text), Some(wrong), Some(right)) = (
        fields.get(&FieldId::PhraseCode),
        fields.get(&FieldId::PhraseWeight),
        fields.get(&FieldId::PhraseText),
        fields.get(&FieldId::PhraseWrong),
        fields.get(&FieldId::PhraseRight),
    ) else {
        return Ok(());
    };
    let title = ui.scene().node(
        Style::default(),
        Visual::Text {
            text: if editor.index.is_some() {
                tr("phrases.edit_phrase")
            } else {
                tr("phrases.new_phrase")
            }
            .to_owned(),
            style: theme.text(theme.font.size + 2.0, 600, theme.colors.text),
        },
        &[],
    )?;
    let modes = [tr("phrases.mode_normal"), tr("phrases.mode_replace")];
    let mode_index = usize::from(editor.kind == PhraseKind::VoiceReplace);
    let mode = Segmented::new(&modes, mode_index).build(ui, theme, "phrase-kind", |idx| {
        Message::SetPhraseKind(if idx == 1 {
            PhraseKind::VoiceReplace
        } else {
            PhraseKind::Normal
        })
    })?;
    let mut children = vec![title, mode];
    if editor.kind == PhraseKind::VoiceReplace {
        let wrong_field = TextField::new(wrong)
            .placeholder(tr("phrases.wrong_word_placeholder"))
            .width(260.0)
            .build(
                ui,
                theme,
                "phrase-wrong",
                |edit| Message::Edit(FieldId::PhraseWrong, edit),
                None,
                Some(Message::ClosePhrase),
            )?;
        let wrong_row = SettingRow::new(tr("phrases.wrong_word"))
            .control(wrong_field)
            .build(ui, theme)?;
        let right_field = TextField::new(right)
            .placeholder(tr("phrases.right_word_placeholder"))
            .width(260.0)
            .build(
                ui,
                theme,
                "phrase-right",
                |edit| Message::Edit(FieldId::PhraseRight, edit),
                None,
                Some(Message::ClosePhrase),
            )?;
        let right_row = SettingRow::new(tr("phrases.right_word"))
            .control(right_field)
            .build(ui, theme)?;
        let hint = paragraph(ui, theme, tr("phrases.replace_hint"), None)?;
        children.extend([wrong_row, right_row, hint]);
    } else {
        let code = TextField::new(code)
            .placeholder(tr("phrases.code_placeholder_optional"))
            .width(220.0)
            .build(
                ui,
                theme,
                "phrase-code",
                |edit| Message::Edit(FieldId::PhraseCode, edit),
                None,
                Some(Message::ClosePhrase),
            )?;
        let code = SettingRow::new(tr("phrases.code"))
            .control(code)
            .build(ui, theme)?;
        let weight = TextField::new(weight)
            .placeholder("1–999")
            .width(80.0)
            .build(
                ui,
                theme,
                "phrase-weight",
                |edit| Message::Edit(FieldId::PhraseWeight, edit),
                None,
                Some(Message::ClosePhrase),
            )?;
        let weight = SettingRow::new(tr("phrases.weight"))
            .info(tr("phrases.weight_info"))
            .control(weight)
            .build(ui, theme)?;
        let content = TextField::new(text)
            .placeholder(tr("phrases.text_placeholder_time"))
            .width(DIALOG_WIDTH - 40.0)
            .rows(4)
            .max_rows(12)
            .build(
                ui,
                theme,
                "phrase-text",
                |edit| Message::Edit(FieldId::PhraseText, edit),
                None,
                Some(Message::ClosePhrase),
            )?;
        children.extend([code, weight, content]);
    }
    if let Some(error) = &editor.error {
        children.push(paragraph(ui, theme, error, None)?);
    }
    let mut buttons = Vec::new();
    if editor.index.is_some() {
        let delete = Button::new(if editor.confirm_delete {
            tr("phrases.delete_confirm")
        } else {
            tr("phrases.delete")
        })
        .build(ui, theme, "phrase-delete", Message::DeletePhrase)?;
        buttons.push(delete);
    }
    let spacer = ui.scene().node(
        Style {
            flex_grow: 1.0,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::auto(),
            },
            ..Style::default()
        },
        Visual::Group,
        &[],
    )?;
    buttons.push(spacer);
    buttons.push(Button::new(tr("phrases.cancel")).build(
        ui,
        theme,
        "phrase-cancel",
        Message::ClosePhrase,
    )?);
    buttons.push(Button::new(tr("phrases.save")).primary().build(
        ui,
        theme,
        "phrase-save",
        Message::SavePhrase,
    )?);
    children.push(ui.scene().node(
        Style {
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: page.gap(8.0),
            margin: Rect {
                top: LengthPercentageAuto::length(page.px(4.0)),
                ..Rect::zero()
            },
            ..Style::default()
        },
        Visual::Group,
        &buttons,
    )?);
    dialog(ui, theme, "phrase-dialog", DIALOG_WIDTH, &children)
}

fn small(ui: &mut Ui<Message>, page: &Page, text: &str) -> Result<NodeId, RenderError> {
    let theme = &page.theme;
    ui.scene().node(
        Style::default(),
        Visual::Text {
            text: text.to_owned(),
            style: theme.text(theme.small, 400, theme.colors.secondary),
        },
        &[],
    )
}

/// 列表里的内容：只取第一行，太长截断。
fn preview(text: &str) -> String {
    let first = text.lines().next().unwrap_or_default();
    let more = text.contains('\n') || first.chars().count() > PREVIEW;
    let mut shown: String = first.chars().take(PREVIEW).collect();
    if more {
        shown.push('…');
    }
    shown
}
