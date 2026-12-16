//! 检查量字和绘制复用整形结果，折行改变后仍与冷排版一致。

use std::sync::Arc;

use crate::{Canvas, Color, FontLibrary, TextPainter, WidgetColors, WidgetTheme};

#[test]
fn measure_and_draw_share_glyph_runs() {
    let library = FontLibrary::system("en-US").unwrap();
    let mut text = TextPainter::new(library);
    let theme = WidgetTheme::new(WidgetColors::LIGHT, 1.0);
    let style = theme.text(16.0, 400, Color::rgb(20, 40, 50));
    let label = "Measure and draw";
    let width = text.measure(label, &style).width;
    let measured = Arc::clone(&text.buffer);
    let mut pixels = Canvas::new(200, 120).unwrap();
    assert_eq!(text.draw(&mut pixels, label, &style, 0.0, 0.0), width);
    assert!(Arc::ptr_eq(&text.buffer, &measured));
    let spans = [
        (0..7, Color::rgb(200, 0, 0)),
        (7..label.len(), Color::rgb(0, 0, 200)),
    ];
    let width = text.measure_colored(label, &style, None, &spans).width;
    let measured = Arc::clone(&text.buffer);
    assert_eq!(
        text.draw_colored(&mut pixels, label, &style, (0.0, 24.0), None, &spans),
        width
    );
    assert!(Arc::ptr_eq(&text.buffer, &measured));
    let style = style.wrapped();
    let label = "A deliberately wrapped line with multiple words and another sentence.";
    text.measure_within(label, &style, Some(80.0));
    let warm = text.measure_within(label, &style, Some(120.0));
    let mut cold = TextPainter::new(FontLibrary::system("en-US").unwrap());
    assert_eq!(warm, cold.measure_within(label, &style, Some(120.0)));
}

#[test]
fn max_content_shaping_is_reused_for_definite_widths() {
    let library = FontLibrary::system("en-US").unwrap();
    let mut text = TextPainter::new(library);
    let theme = WidgetTheme::new(WidgetColors::LIGHT, 1.0);
    let style = theme.text(16.0, 400, Color::rgb(20, 40, 50)).wrapped();
    let label = "A deliberately wrapped line with multiple words and another sentence.";
    text.measure_within(label, &style, None);
    assert_eq!(text.shaped_from_scratch, 1);
    let warm = text.measure_within(label, &style, Some(120.0));
    assert_eq!(
        text.shaped_from_scratch, 1,
        "a definite width should reuse the MaxContent shaping buffer"
    );
    assert!(text.shaped.len() >= 3);
    let mut cold = TextPainter::new(FontLibrary::system("en-US").unwrap());
    assert_eq!(warm, cold.measure_within(label, &style, Some(120.0)));
}
