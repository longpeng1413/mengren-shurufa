use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows::Win32::UI::TextServices::{ITfComposition, ITfContext, ITfRange};

use qingjian_ipc::protocol::{Frame, ScreenRect};

use crate::com::candidate_list::CandidateList;
use crate::com::service::SharedClient;

/// `TextService`、编辑会话、组句 sink、轮询定时器之间共享的组句状态（STA 单线程，`Rc` 传递）。
pub(crate) struct Shared {
    /// 当前活动的组句，跨按键存活。
    composition: RefCell<Option<ITfComposition>>,

    /// 最近一次写进文档的组句文字；符号面板翻译组的译文靠轮询送来，对比它才知道要不要补写。
    preedit: RefCell<String>,

    /// Server 上次回的帧非空；决定 `OnTestKeyDown` 要不要吃功能键。
    composing: Cell<bool>,

    /// 这一段最近报给 Server 的候选窗锚点：之后量不到光标时沿用它，不追着鼠标走。组句结束时清掉。
    anchor: Cell<Option<ScreenRect>>,

    /// 这一段的输入框状态（私密与否、光标前文）已经报给 Server 了。
    /// 行内模式下靠「组句刚起」判断，`preedit = window` 模式应用里没有组句，得另记一个标记。
    context_reported: Cell<bool>,

    privacy: RefCell<Option<(ITfContext, bool)>>,

    privacy_probe: RefCell<Option<ITfContext>>,

    privacy_revision: Cell<u64>,

    /// Server 上次回的帧说面板停在翻译框（[`Frame::panel_text_box`]）：Ctrl+A 交给 Server 全选框里的字。
    text_box: Cell<bool>,

    /// 「翻译选中文字」评审进行中：所有键交给 Server 定接受 / 取消，轮询定时器照常拉云端译文。
    translating: Cell<bool>,

    /// 评审开始时读到的选区范围：接受译文时直接替换它。有的编辑器（ChatGPT 桌面版等）在候选窗出来后
    /// 把选区收成光标，按「当前选区」插入就成了插在旁边。结束评审时清掉。
    review_range: RefCell<Option<ITfRange>>,

    /// 最近一次收键的文档上下文；失焦 / 停用回调不带上下文，落定拼音要用它。
    last_context: RefCell<Option<ITfContext>>,

    /// 组句被应用强行终止过：拼音已成普通文本，但 Server 的缓冲还在，下次说话前先让它清空。
    server_stale: Cell<bool>,

    /// 本线程当前有键盘焦点（`OnSetFocus`）；轮询定时器只在前台时问状态条的切模式请求。
    foreground: Cell<bool>,

    /// 与 `TextService` 共用的引擎客户端；DLL 侧结束组句时要通知 Server 收候选窗口（它无从知晓）。
    client: SharedClient,

    /// 给自己画候选的应用（全屏游戏）的候选列表；应用自己画时不报光标位置，Server 就不画候选窗。
    candidate_list: CandidateList,
}

impl Shared {
    pub(crate) fn new(client: SharedClient) -> Rc<Self> {
        Rc::new(Self {
            composition: RefCell::new(None),
            preedit: RefCell::new(String::new()),
            composing: Cell::new(false),
            anchor: Cell::new(None),
            context_reported: Cell::new(false),
            privacy: RefCell::new(None),
            privacy_probe: RefCell::new(None),
            privacy_revision: Cell::new(0),
            text_box: Cell::new(false),
            translating: Cell::new(false),
            review_range: RefCell::new(None),
            last_context: RefCell::new(None),
            server_stale: Cell::new(false),
            foreground: Cell::new(false),
            client,
            candidate_list: CandidateList::default(),
        })
    }

    pub(crate) fn candidate_list(&self) -> &CandidateList {
        &self.candidate_list
    }

    pub(crate) fn foreground(&self) -> bool {
        self.foreground.get()
    }

    pub(crate) fn set_foreground(&self, value: bool) {
        self.foreground.set(value);
        if !value {
            self.clear_privacy();
        }
    }

    pub(crate) fn last_context(&self) -> Option<ITfContext> {
        self.last_context.borrow().clone()
    }

    pub(crate) fn set_last_context(&self, context: Option<ITfContext>) {
        *self.last_context.borrow_mut() = context;
    }

    pub(crate) fn take_server_stale(&self) -> bool {
        self.server_stale.replace(false)
    }

    pub(crate) fn preedit(&self) -> String {
        self.preedit.borrow().clone()
    }

    pub(crate) fn set_preedit(&self, text: &str) {
        text.clone_into(&mut self.preedit.borrow_mut());
    }

    pub(crate) fn composing(&self) -> bool {
        self.composing.get()
    }

    pub(crate) fn set_composing(&self, value: bool) {
        self.composing.set(value);
        // 组句结束：下一段重新报输入框状态、重新定锚点。
        if !value {
            self.text_box.set(false);
            self.context_reported.set(false);
            self.anchor.set(None);
        }
    }

    pub(crate) fn anchor(&self) -> Option<ScreenRect> {
        self.anchor.get()
    }

    pub(crate) fn set_anchor(&self, anchor: Option<ScreenRect>) {
        self.anchor.set(anchor);
    }

    pub(crate) fn privacy(&self, context: &ITfContext) -> Option<bool> {
        self.privacy
            .borrow()
            .as_ref()
            .filter(|(document, _)| document == context)
            .map(|(_, private)| *private)
    }

    pub(crate) fn clear_privacy(&self) {
        self.privacy.borrow_mut().take();
        self.privacy_probe.borrow_mut().take();
    }

    pub(crate) fn begin_privacy_probe(&self, context: &ITfContext) -> bool {
        let mut probe = self.privacy_probe.borrow_mut();
        begin_probe_slot(self.privacy(context).is_some(), &mut probe, context)
    }

    pub(crate) fn cancel_privacy_probe(&self, context: &ITfContext) {
        let mut probe = self.privacy_probe.borrow_mut();
        clear_probe_slot(&mut probe, context);
    }

    pub(crate) fn finish_privacy_probe(&self, context: &ITfContext, private: bool) {
        let was_probing = {
            let mut probe = self.privacy_probe.borrow_mut();
            clear_probe_slot(&mut probe, context)
        };
        if was_probing && self.privacy(context).is_none() {
            self.note_privacy(context, private);
            if private {
                self.end_restricted_composition();
            }
        }
    }

    pub(crate) fn privacy_revision(&self) -> u64 {
        self.privacy_revision.get()
    }

    pub(crate) fn note_privacy(&self, context: &ITfContext, private: bool) {
        let was_private = self
            .privacy
            .borrow()
            .as_ref()
            .is_some_and(|(_, private)| *private);
        self.record_privacy_transition(was_private, private);
        *self.privacy.borrow_mut() = Some((context.clone(), private));
        super::report_privacy(&self.client, private);
    }

    fn record_privacy_transition(&self, was_private: bool, private: bool) {
        if private && !was_private {
            self.privacy_revision
                .set(self.privacy_revision.get().wrapping_add(1));
        }
    }

    pub(crate) fn context_reported(&self) -> bool {
        self.context_reported.get()
    }

    pub(crate) fn set_context_reported(&self, value: bool) {
        self.context_reported.set(value);
    }

    /// 按 Server 回的帧记下在不在组句、面板是不是停在翻译框。
    pub(crate) fn follow_frame(&self, frame: &Frame) {
        self.set_composing(!frame.is_empty());
        self.text_box.set(frame.panel_text_box);
    }

    pub(crate) fn text_box(&self) -> bool {
        self.text_box.get()
    }

    pub(crate) fn translating(&self) -> bool {
        self.translating.get()
    }

    pub(crate) fn set_translating(&self, value: bool) {
        self.translating.set(value);
        if !value {
            self.review_range.replace(None);
        }
    }

    /// 评审开始：记下选区范围，接受时替换它。
    pub(crate) fn start_review(&self, range: ITfRange) {
        self.translating.set(true);
        self.review_range.replace(Some(range));
    }

    /// 取走评审的选区范围（只用一次）。
    pub(crate) fn take_review_range(&self) -> Option<ITfRange> {
        self.review_range.take()
    }

    pub(crate) fn hide_candidates(&self) {
        let failed = {
            let Ok(mut guard) = self.client.try_borrow_mut() else {
                return;
            };
            guard
                .as_mut()
                .and_then(|client| client.hide_candidates().err())
        };
        if let Some(error) = failed {
            crate::com::service::on_transport_error(&error);
        }
    }

    pub(crate) fn has_composition(&self) -> bool {
        self.composition.borrow().is_some()
    }

    /// clone 出来再用，别把 `borrow()` 挂在 match 上（分支里再 `borrow_mut` 会 panic）。
    pub(super) fn composition(&self) -> Option<ITfComposition> {
        self.composition.borrow().clone()
    }

    pub(crate) fn set_composition(&self, composition: Option<ITfComposition>) {
        *self.composition.borrow_mut() = composition;
    }

    pub(crate) fn take_composition(&self) -> Option<ITfComposition> {
        self.composition.borrow_mut().take()
    }

    /// 组句结束（应用终止组句 / 断线 / 失焦上屏）：不再当作在组句，收起应用的候选列表，并让 Server 收候选窗口。
    pub(crate) fn end_composing(&self) {
        self.composing.set(false);
        self.text_box.set(false);
        self.context_reported.set(false);
        self.anchor.set(None);
        self.set_translating(false);
        self.candidate_list.end();
        self.hide_candidates();
    }

    pub(crate) fn end_restricted_composition(&self) {
        if self.composing() || self.translating() {
            self.end_composing();
        }
    }

    /// 清掉一切本地组句状态，不碰文档。
    pub(crate) fn reset(&self) {
        self.set_composition(None);
        self.set_preedit("");
        self.set_last_context(None);
        self.end_composing();
    }

    /// 组句被应用强行终止：本地清掉，并记下 Server 的缓冲还没清。
    pub(super) fn terminated(&self) {
        self.reset();
        self.server_stale.set(true);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        crate::com::external::forget_on_exit(self.composition.get_mut());
        crate::com::external::forget_on_exit(self.privacy.get_mut());
        crate::com::external::forget_on_exit(self.privacy_probe.get_mut());
        crate::com::external::forget_on_exit(self.review_range.get_mut());
        crate::com::external::forget_on_exit(self.last_context.get_mut());
    }
}

fn begin_probe_slot<T: PartialEq + Clone>(
    privacy_known: bool,
    probe: &mut Option<T>,
    context: &T,
) -> bool {
    if privacy_known || probe.as_ref() == Some(context) {
        return false;
    }
    *probe = Some(context.clone());
    true
}

fn clear_probe_slot<T: PartialEq>(probe: &mut Option<T>, context: &T) -> bool {
    if probe.as_ref() == Some(context) {
        probe.take();
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{begin_probe_slot, clear_probe_slot};

    #[test]
    fn privacy_probe_slot_clears_on_finish_and_cancel_for_future_probes() {
        let mut probe: Option<u32> = None;
        assert!(begin_probe_slot(false, &mut probe, &1));
        assert!(!begin_probe_slot(false, &mut probe, &1));
        assert!(!clear_probe_slot(&mut probe, &2));
        assert_eq!(probe, Some(1));
        assert!(clear_probe_slot(&mut probe, &1));
        assert_eq!(probe, None);
        assert!(begin_probe_slot(false, &mut probe, &1));
        assert!(!begin_probe_slot(true, &mut probe, &2));
    }
    #[test]
    fn leaving_private_keeps_first_public_update_revision() {
        let shared = super::Shared::new(Default::default());
        let public_revision = shared.privacy_revision();
        shared.record_privacy_transition(false, true);
        let first_public_update = shared.privacy_revision();
        assert_ne!(first_public_update, public_revision);
        shared.record_privacy_transition(true, true);
        shared.record_privacy_transition(true, false);
        shared.clear_privacy();
        assert_eq!(shared.privacy_revision(), first_public_update);
    }

    #[test]
    fn end_composing_clears_context_reported_and_anchor() {
        use qingjian_ipc::protocol::ScreenRect;

        let shared = super::Shared::new(Default::default());
        shared.set_composing(true);
        shared.set_context_reported(true);
        shared.set_anchor(Some(ScreenRect {
            left: 10,
            top: 20,
            right: 30,
            bottom: 40,
        }));
        shared.end_composing();
        assert!(!shared.composing());
        assert!(!shared.context_reported());
        assert_eq!(shared.anchor(), None);
    }
}
