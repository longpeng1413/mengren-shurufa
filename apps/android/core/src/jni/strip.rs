//! 候选条位图的出口：先 `renderStrip` 画最新一帧、拿到尺寸与点击区域，壳备好够大的直接缓冲区再 `copyStrip` 拷像素。

use std::cell::RefCell;
use std::sync::{Arc, Weak};

use ::jni::JNIEnv;
use ::jni::objects::{JByteBuffer, JObject, JString};
use ::jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jfloat, jint, jlong, jstring};

use super::HANDLES;
use crate::frame::Frame;
use crate::handle::Handle;
use crate::strip::StripPainter;

thread_local! {
    // Taffy 的场景包含线程内使用的指针；只在线程之间交接帧与像素。
    static PAINTER: RefCell<Option<CachedPainter>> = const { RefCell::new(None) };
}

struct CachedPainter {
    token: jlong,

    painter: StripPainter,

    frame: Option<Weak<Frame>>,

    appearance: Option<(String, f32)>,
}

impl CachedPainter {
    fn sync(&mut self, handle: &Handle) {
        let appearance_changed = self.appearance != handle.strip_appearance;
        if appearance_changed && let Some((theme, size)) = &handle.strip_appearance {
            self.painter.set_appearance(theme, *size);
            self.appearance.clone_from(&handle.strip_appearance);
        }
        if let Some(frame) = &handle.frame {
            let current = Arc::downgrade(frame);
            if appearance_changed
                || self
                    .frame
                    .as_ref()
                    .is_none_or(|previous| !previous.ptr_eq(&current))
            {
                self.painter.show(frame);
                self.frame = Some(current);
            }
        }
    }
}

pub(super) fn clear_painter(token: jlong) {
    PAINTER
        .try_with(|cache| {
            if let Ok(mut cache) = cache.try_borrow_mut()
                && cache.as_ref().is_some_and(|painter| painter.token == token)
            {
                *cache = None;
            }
        })
        .ok();
}

/// 画最新一帧候选条的视口切片，返回 [`crate::StripMeta`] 的 JSON；
/// `highlighted` 为负不高亮，`visible_width` 是视口像素宽，`scroll_x` 是当前横向滚动像素偏移。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_renderStrip<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    highlighted: jint,
    scale: jfloat,
    dark: jboolean,
    visible_width: jint,
    scroll_x: jint,
    padding: jfloat,
) -> jstring {
    crate::jni::jni_guard(|| {
        HANDLES
            .with(handle, |state| {
                let painted = PAINTER
                    .try_with(|cache| {
                        let mut cache = cache.try_borrow_mut().ok()?;
                        if cache.as_ref().is_none_or(|cached| cached.token != handle) {
                            let painter = StripPainter::new()
                                .inspect_err(|_| {
                                    tracing::error!("Could not initialize the candidate strip")
                                })
                                .ok()?;
                            *cache = Some(CachedPainter {
                                token: handle,
                                painter,
                                frame: None,
                                appearance: None,
                            });
                        }
                        let cached = cache.as_mut()?;
                        cached.sync(state);
                        let meta = cached
                            .painter
                            .paint_viewport(
                                usize::try_from(highlighted).ok(),
                                scale,
                                dark == JNI_TRUE,
                                padding,
                                scroll_x,
                                visible_width,
                            )
                            .inspect_err(|_| {
                                tracing::error!("Could not render the candidate strip")
                            })
                            .ok()?;
                        state.strip_pixels = cached.painter.take_pixels();
                        Some(meta)
                    })
                    .ok()
                    .flatten()?;
                let left_edge = scroll_x.max(0) as f32;
                let right_edge = left_edge + visible_width.max(0) as f32;
                let visible: Vec<_> = painted
                    .hits
                    .iter()
                    .filter(|hit| hit.x >= left_edge && hit.x + hit.width <= right_edge)
                    .collect();
                state.session.note_displayed(&visible);
                env.new_string(serde_json::to_string(&painted).ok()?)
                    .ok()
                    .map(JString::into_raw)
            })
            .flatten()
            .unwrap_or_default()
    })
}

/// 把上次 `renderStrip` 画的像素拷进壳的直接缓冲区（预乘 RGBA，`Bitmap.copyPixelsFromBuffer` 直接吃）。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_copyStrip<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    buffer: JByteBuffer<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        HANDLES
            .with(handle, |handle| {
                let (Ok(address), Ok(capacity)) = (
                    env.get_direct_buffer_address(&buffer),
                    env.get_direct_buffer_capacity(&buffer),
                ) else {
                    return JNI_FALSE;
                };
                let data = &handle.strip_pixels;
                if address.is_null() || data.is_empty() || data.len() > capacity {
                    return JNI_FALSE;
                }
                // SAFETY: JVM 给出有效地址与容量；调用方在拷贝期间独占目标缓冲区。
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), address, data.len()) };
                JNI_TRUE
            })
            .unwrap_or_default()
    })
}
