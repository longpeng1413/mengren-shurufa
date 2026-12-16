//! 候选视口裁剪及物理像素覆盖回归。

use super::candidate;
use crate::frame::FrameCandidate;
use crate::strip::{StripPainter, rows};

#[test]
fn viewport_virtualization_caps_60_candidates_under_2048px_cuts_area_over_75pct_and_aligns_hits() {
    use crate::frame::Frame;
    use qingjian_render::{FontLibrary, Layout, Renderer, Theme};

    let candidates: Vec<FrameCandidate> = (0..60)
        .map(|i| {
            candidate(
                &format!("候选词条{}", i + 1),
                &[(Some("n."), &format!("translation_{}", i + 1), i % 3 == 0)],
            )
        })
        .collect();
    let frame = Frame {
        commit: String::new(),
        replace: 0,
        preedit: "hou'xuan'ci'tiao".to_owned(),
        preedit_cursor: 16,
        notice: String::new(),
        pinyin_choices: Vec::new(),
        candidates,
        expression: false,
    };

    let scale = 3.0f32;
    let padding = 8.0f32;
    let visible_width = 1080i32;

    // 对照组：测量未裁剪时 60 个候选的全量渲染宽度与命中区域作为基准真值。
    let mut ref_renderer = Renderer::new(FontLibrary::system("zh-CN").unwrap());
    let theme = Theme::light()
        .with_animations(false)
        .with_strip_padding(padding);
    let full_rows = rows(&frame.candidates, 1.0, |text, size| {
        ref_renderer.measure_points(text, size)
    });
    let full_render_frame = qingjian_render::Frame {
        preedit: Some(qingjian_render::Preedit::plain(
            &frame.preedit,
            frame.preedit_cursor,
        )),
        rows: full_rows,
        highlighted: Some(0),
        footer: None,
        previous_page: false,
        next_page: false,
        sentence: None,
        status: None,
        mode: qingjian_render::Mode::default(),
        columns: 0,
        column_ems: Vec::new(),
    };
    let full_measured = ref_renderer
        .measure(&full_render_frame, Layout::Strip, &theme, scale)
        .unwrap();

    let mut painter = StripPainter::new().unwrap();
    painter.show(&frame);

    // 1. 首窗口（scroll_x = 0）
    let head = painter
        .paint_viewport(Some(0), scale, false, padding, 0, visible_width)
        .unwrap();
    assert_eq!(head.content_width, full_measured.content_width);
    assert!(
        head.width < 2048,
        "head bitmap width must be < 2048px, got {}",
        head.width
    );
    assert_eq!(head.window_x, 0);

    let full_area = u64::from(full_measured.content_width) * u64::from(head.height);
    let virtual_area = u64::from(head.width) * u64::from(head.height);
    let reduction = 1.0 - (virtual_area as f64 / full_area as f64);
    println!(
        "Android 60-candidate strip benchmark: full={}x{} ({} B) -> virtual={}x{} ({} B), reduction={:.2}%",
        full_measured.content_width,
        head.height,
        full_area * 4,
        head.width,
        head.height,
        virtual_area * 4,
        reduction * 100.0
    );
    assert!(
        reduction >= 0.75,
        "expected >= 75% area reduction, got {:.2}% (full={}px, virtual={}px)",
        reduction * 100.0,
        full_measured.content_width,
        head.width
    );

    // 2. 中部滚动窗口（scroll_x = content_width / 2）
    let mid_scroll = (head.content_width as i32) / 2;
    let mid = painter
        .paint_viewport(Some(0), scale, false, padding, mid_scroll, visible_width)
        .unwrap();
    assert!(
        mid.width < 2048,
        "mid bitmap width must be < 2048px, got {}",
        mid.width
    );
    assert!(mid.window_x > 0);
    assert!(mid.covered_left <= mid_scroll);
    assert!(mid.covered_right >= mid_scroll + visible_width);

    // 3. 尾部滚动窗口（滚到最右端）
    let tail_scroll = (head.content_width as i32 - visible_width).max(0);
    let tail = painter
        .paint_viewport(Some(59), scale, false, padding, tail_scroll, visible_width)
        .unwrap();
    assert!(
        tail.width < 2048,
        "tail bitmap width must be < 2048px, got {}",
        tail.width
    );
    assert_eq!(tail.covered_right, head.content_width as i32);
    assert!(
        tail.hits
            .iter()
            .any(|h| h.candidate == 59 && h.sense.is_none()),
        "tail window must contain the last candidate #59"
    );

    // 4. 校验首/中/尾三个窗口的候选命中全局横坐标与全量参考排版的精确对齐（误差 <= 1.0px）
    for window in [&head, &mid, &tail] {
        for hit in window.hits.iter().filter(|h| h.sense.is_none()) {
            let expected = full_measured
                .hits
                .iter()
                .find(|r| r.target == qingjian_render::HitTarget::Candidate(hit.candidate))
                .expect("reference hit exists");
            assert!(
                (hit.x - expected.x).abs() <= 1.0,
                "candidate {} x mismatch: virtual={} vs full={}",
                hit.candidate,
                hit.x,
                expected.x
            );
            assert!(
                (hit.width - expected.width).abs() <= 1.0,
                "candidate {} width mismatch: virtual={} vs full={}",
                hit.candidate,
                hit.width,
                expected.width
            );
        }
    }
}

#[test]
fn long_preedit_keeps_candidates_and_capped_cells_report_real_coverage() {
    use crate::frame::Frame;
    let mut painter = StripPainter::new().expect("system fonts");
    let mut frame = Frame {
        commit: String::new(),
        replace: 0,
        preedit: "汉😀a".repeat(800),
        preedit_cursor: 2400,
        notice: String::new(),
        pinyin_choices: Vec::new(),
        candidates: (0..30)
            .map(|i| candidate(&format!("候选{i}"), &[]))
            .collect(),
        expression: false,
    };
    painter.show(&frame);
    let meta = painter
        .paint_viewport(None, 1.0, false, 8.0, 0, 360)
        .expect("short viewport");
    assert!(meta.hits.len() > 1 && meta.preedit_edges.len() < 100 && meta.width <= 2047);
    frame.preedit.clear();
    frame.preedit_cursor = 0;
    frame.candidates = vec![candidate(&"长".repeat(400), &[])];
    painter.show(&frame);
    let wide = painter
        .paint_viewport(None, 12.0, false, 8.0, 0, 360)
        .expect("capped viewport");
    assert!(wide.content_width > 2047);
    assert_eq!(wide.covered_right, wide.window_x + wide.width as i32);
    assert_eq!(
        painter.take_pixels().len(),
        (wide.width * wide.height * 4) as usize
    );
}
