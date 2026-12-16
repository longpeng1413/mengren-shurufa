package app.qingjian.inputmethod.core.strip

import android.graphics.Bitmap
import android.graphics.RectF
import kotlin.math.abs
import org.json.JSONArray
import org.json.JSONObject

/**
 * Rust 渲染器画好的一帧候选条：位图 + 分界 + 可点区域。[candidatesTop] 以上是拼音行，壳钉在视口上；
 * [emoji] 里的候选渲染器画不出彩色 emoji（Android 13 起是 COLRv1），壳在 [wordRect] 上自己画。
 */
class StripImage(
    val bitmap: Bitmap,
    /** 当前小位图候选区域在全局横向内容坐标系中的起始横坐标（像素）。 */
    val windowX: Int,
    /** 全部候选完整排版后的总横向宽度（像素），决定完整滚动范围。 */
    val contentWidth: Int,
    /** 当前窗口位图已完整覆盖的全局内容区间 `[coveredLeft, coveredRight]`。 */
    val coveredLeft: Int,
    val coveredRight: Int,
    val candidatesTop: Int,
    /** 主题底色（ARGB），位图没铺满的地方用它填。 */
    val background: Int,
    val hits: List<StripHit>,
    val emoji: Set<Int>,
    /** 拼音行上各字之间那道缝的 x，第 i 个是第 i 个字之前；没有拼音行时为空。 */
    val preeditEdges: List<Float>,
    val preeditTop: Float,
    val preeditBottom: Float,
) {
    /** 当前滚动位置 [scrollX] 与视口宽 [viewWidth] 是否逼近已渲染窗口边缘，需要平滑换窗。 */
    fun needsWindowRefresh(scrollX: Int, viewWidth: Int): Boolean {
        if (viewWidth <= 0 || contentWidth <= bitmap.width) return false
        val clampedScroll = scrollX.coerceIn(0, (contentWidth - viewWidth).coerceAtLeast(0))
        val spare = (coveredRight - coveredLeft - viewWidth).coerceAtLeast(0)
        val margin = (viewWidth / 4).coerceAtMost(spare / 3).coerceAtMost(240)
        val needLeft = coveredLeft > 0 && clampedScroll < coveredLeft + margin
        val needRight = coveredRight < contentWidth && (clampedScroll + viewWidth) > coveredRight - margin
        return needLeft || needRight
    }
    /** ([x], [y]) 落在拼音行上时光标该在第几个字之后（离哪道缝最近），不在拼音行上为 -1。 */
    fun caretAt(x: Float, y: Float): Int {
        if (preeditEdges.isEmpty() || y < preeditTop || y >= preeditBottom) return -1
        return preeditEdges.indices.minBy { abs(preeditEdges[it] - x) }
    }

    /** 横坐标 [x]（位图像素）落在哪个候选上，没有为 -1；不看纵坐标，按在拼音行上也算正下方那个候选。 */
    fun candidateAt(x: Float): Int =
        hits.firstOrNull { it.sense == null && x >= it.rect.left && x < it.rect.right }?.candidate ?: -1

    /** 第 [index] 个候选的词占的那块：整格去掉下面的译文。 */
    fun wordRect(index: Int): RectF? {
        val cell = hits.firstOrNull { it.candidate == index && it.sense == null }?.rect ?: return null
        val noteTop = hits.filter { it.candidate == index && it.sense != null }.minOfOrNull { it.rect.top }
        return RectF(cell.left, cell.top, cell.right, noteTop ?: cell.bottom)
    }

    companion object {
        fun parse(meta: JSONObject, bitmap: Bitmap): StripImage {
            val hits = meta.getJSONArray("hits")
            val emoji = meta.getJSONArray("emoji")
            val edges = meta.optJSONArray("preedit_edges") ?: JSONArray()
            val windowX = meta.optInt("window_x", 0)
            val contentWidth = meta.optInt("content_width", bitmap.width)
            val coveredLeft = meta.optInt("covered_left", windowX)
            val coveredRight = meta.optInt("covered_right", windowX + bitmap.width)
            return StripImage(
                bitmap = bitmap,
                windowX = windowX,
                contentWidth = contentWidth,
                coveredLeft = coveredLeft,
                coveredRight = coveredRight,
                candidatesTop = meta.getInt("candidates_top"),
                background = meta.getLong("background").toInt(),
                hits = List(hits.length()) { i ->
                    val hit = hits.getJSONObject(i)
                    val x = hit.getDouble("x").toFloat()
                    val y = hit.getDouble("y").toFloat()
                    StripHit(
                        candidate = hit.getInt("candidate"),
                        sense = if (hit.isNull("sense")) null else hit.getInt("sense"),
                        rect = RectF(
                            x, y,
                            x + hit.getDouble("width").toFloat(),
                            y + hit.getDouble("height").toFloat(),
                        ),
                    )
                },
                emoji = List(emoji.length(), emoji::getInt).toSet(),
                preeditEdges = List(edges.length()) { edges.getDouble(it).toFloat() },
                preeditTop = meta.optDouble("preedit_top").toFloat(),
                preeditBottom = meta.optDouble("preedit_bottom").toFloat(),
            )
        }
    }
}
