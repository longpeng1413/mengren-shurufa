package app.qingjian.inputmethod.candidates

import app.qingjian.inputmethod.core.strip.StripImage

/** 候选条的位图从哪来：服务转给 Rust 渲染器按当前视口 [scrollX]..[scrollX]+[visibleWidth] 裁剪光栅化；[highlighted] 为负不高亮。 */
fun interface StripSource {
    fun render(highlighted: Int, dark: Boolean, visibleWidth: Int, scrollX: Int): StripImage?
}
