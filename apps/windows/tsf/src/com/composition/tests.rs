use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use windows::Win32::Foundation::{E_FAIL, E_NOINTERFACE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_ThreadMgr, ITfCompositionSink, ITfContext, ITfContextComposition, ITfEditSession,
    ITfEditSession_Impl, ITfThreadMgr, TF_AE_END, TF_ANCHOR_END, TF_DEFAULT_SELECTION,
    TF_ES_READWRITE, TF_ES_SYNC, TF_SELECTION, TF_SELECTIONSTYLE,
};
use windows::core::{Error, Interface, Result, implement};

use super::sink::TransientCompositionSink;
use super::{
    CommitPolicy, Shared, TransientCommitOps, TransientCommitOutcome, apply,
    commit_via_transient_composition, run_transient_commit, should_block_unreported_commit,
    should_report_input, should_use_transient_composition,
};

#[derive(Default)]
struct MockTransientOps {
    log: Vec<&'static str>,
    fail_start: Option<Error>,
    fail_write: Option<Error>,
    fail_end: Option<Error>,
    panic_on_write: bool,
    terminate_during_start: bool,
    terminate_during_write: bool,
    terminated: bool,
}

impl TransientCommitOps for MockTransientOps {
    type Composition = u32;

    fn start_composition(&mut self) -> Result<Self::Composition> {
        self.log.push("start");
        if let Some(error) = self.fail_start.take() {
            return Err(error);
        }
        if self.terminate_during_start {
            self.terminated = true;
        }
        Ok(1)
    }

    fn write_and_move_caret(&mut self, _composition: &Self::Composition) -> Result<()> {
        self.log.push("write");
        if self.terminate_during_write {
            self.terminated = true;
        }
        if self.panic_on_write {
            panic!("simulated write panic");
        }
        if let Some(error) = self.fail_write.take() {
            return Err(error);
        }
        Ok(())
    }

    fn host_terminated(&self) -> bool {
        self.terminated
    }

    fn end_composition(&mut self, _composition: Self::Composition) -> Result<()> {
        self.log.push("end");
        if let Some(error) = self.fail_end.take() {
            return Err(error);
        }
        Ok(())
    }

    fn fallback_insert(&mut self) -> Result<()> {
        self.log.push("fallback");
        Ok(())
    }
}

#[test]
fn non_composing_voice_commit_skips_input_context_report() {
    assert!(!should_report_input("", false, false));
    assert!(should_report_input("ni", false, false));
    assert!(should_report_input("", true, false));
    assert!(!should_report_input("ni", true, true));
    assert!(!should_report_input("", false, true));
}

#[test]
fn unreported_commit_blocks_first_private_scope_without_extra_probes() {
    let mut probed = false;
    assert!(!should_block_unreported_commit(false, None, || {
        probed = true;
        true
    }));
    assert!(!probed);

    assert!(!should_block_unreported_commit(true, Some(false), || {
        probed = true;
        true
    }));
    assert!(!probed);

    assert!(!should_block_unreported_commit(true, Some(true), || {
        probed = true;
        true
    }));
    assert!(!probed);

    assert!(!should_block_unreported_commit(true, None, || {
        probed = true;
        false
    }));
    assert!(probed);

    probed = false;
    assert!(should_block_unreported_commit(true, None, || {
        probed = true;
        true
    }));
    assert!(probed);
}

#[test]
fn transient_commit_policy_covers_voice_and_non_ascii_or_multi_char_auto_commits() {
    assert!(!should_use_transient_composition(
        CommitPolicy::ForceTransient,
        ""
    ));
    assert!(should_use_transient_composition(
        CommitPolicy::ForceTransient,
        "a"
    ));
    assert!(should_use_transient_composition(
        CommitPolicy::ForceTransient,
        "你好世界"
    ));

    assert!(!should_use_transient_composition(
        CommitPolicy::AutoByText,
        ""
    ));
    assert!(!should_use_transient_composition(
        CommitPolicy::AutoByText,
        "a"
    ));
    assert!(!should_use_transient_composition(
        CommitPolicy::AutoByText,
        "-"
    ));
    assert!(should_use_transient_composition(
        CommitPolicy::AutoByText,
        "ok"
    ));
    assert!(should_use_transient_composition(
        CommitPolicy::AutoByText,
        "，"
    ));
    assert!(should_use_transient_composition(
        CommitPolicy::AutoByText,
        "语音文字"
    ));
}

#[test]
fn transient_commit_runs_start_write_end_without_fallback() {
    let mut ops = MockTransientOps::default();
    let outcome = run_transient_commit(&mut ops, |_| panic!("unexpected"), |_, _| {}).unwrap();
    assert_eq!(
        outcome,
        TransientCommitOutcome::Transient {
            host_terminated: false
        }
    );
    assert_eq!(ops.log, vec!["start", "write", "end"]);
}

#[test]
fn transient_commit_falls_back_only_when_start_fails() {
    let mut ops = MockTransientOps {
        fail_start: Some(Error::from(E_NOINTERFACE)),
        ..MockTransientOps::default()
    };
    let mut start_failed = false;
    let outcome = run_transient_commit(
        &mut ops,
        |_| start_failed = true,
        |_, _| panic!("unexpected"),
    )
    .unwrap();
    assert!(start_failed);
    assert_eq!(outcome, TransientCommitOutcome::FallbackInsert);
    assert_eq!(ops.log, vec!["start", "fallback"]);
}

#[test]
fn transient_commit_always_ends_composition_on_write_error_and_never_falls_back() {
    let mut ops = MockTransientOps {
        fail_write: Some(Error::from(E_FAIL)),
        ..MockTransientOps::default()
    };
    let err = run_transient_commit(&mut ops, |_| panic!("unexpected"), |_, _| {}).unwrap_err();
    assert_eq!(err.code(), E_FAIL);
    assert_eq!(ops.log, vec!["start", "write", "end"]);
}

#[test]
fn transient_commit_ends_composition_on_unwind_and_handles_host_termination() {
    let mut panic_ops = MockTransientOps {
        panic_on_write: true,
        ..MockTransientOps::default()
    };
    let caught = catch_unwind(AssertUnwindSafe(|| {
        let _ = run_transient_commit(&mut panic_ops, |_| {}, |_, _| {});
    }));
    assert!(caught.is_err());
    assert_eq!(panic_ops.log, vec!["start", "write", "end"]);

    let mut host_term_start_ops = MockTransientOps {
        terminate_during_start: true,
        ..MockTransientOps::default()
    };
    let start_outcome = run_transient_commit(&mut host_term_start_ops, |_| {}, |_, _| {}).unwrap();
    assert_eq!(
        start_outcome,
        TransientCommitOutcome::Transient {
            host_terminated: true
        }
    );
    assert_eq!(host_term_start_ops.log, vec!["start"]);

    let mut host_term_ops = MockTransientOps {
        terminate_during_write: true,
        ..MockTransientOps::default()
    };
    let outcome = run_transient_commit(&mut host_term_ops, |_| {}, |_, _| {}).unwrap();
    assert_eq!(
        outcome,
        TransientCommitOutcome::Transient {
            host_terminated: true
        }
    );
    assert_eq!(host_term_ops.log, vec!["start", "write"]);
}

#[test]
fn transient_commit_surfaces_end_error_without_fallback() {
    let mut ops = MockTransientOps {
        fail_end: Some(Error::from(E_FAIL)),
        ..MockTransientOps::default()
    };
    let err = run_transient_commit(&mut ops, |_| {}, |_, _| {}).unwrap_err();
    assert_eq!(err.code(), E_FAIL);
    assert_eq!(ops.log, vec!["start", "write", "end"]);
}

#[test]
fn transient_sink_termination_does_not_mark_shared_server_stale() {
    let shared = Shared::new(Default::default());
    shared.set_composing(true);
    let terminated = Rc::new(Cell::new(false));
    let sink: ITfCompositionSink = TransientCompositionSink::new(Rc::clone(&terminated)).into();
    unsafe { sink.OnCompositionTerminated(0, None) }.unwrap();
    assert!(terminated.get());
    assert!(!shared.take_server_stale());
    assert!(shared.composing());
}

#[implement(ITfEditSession)]
struct VerifyMsctfTransientSession {
    context: ITfContext,
    passed: Rc<Cell<bool>>,
}

impl VerifyMsctfTransientSession_Impl {
    fn read_full_text(context: &ITfContext, ec: u32) -> Result<String> {
        let start = unsafe { context.GetStart(ec)? };
        let end = unsafe { context.GetEnd(ec)? };
        unsafe { start.ShiftEndToRange(ec, &end, TF_ANCHOR_END)? };
        let mut buf = vec![0u16; 512];
        let mut fetched = 0u32;
        unsafe { start.GetText(ec, 0, &mut buf, &mut fetched)? };
        Ok(String::from_utf16_lossy(&buf[..fetched as usize]))
    }

    fn count_active_compositions(context: &ITfContext) -> Result<usize> {
        let comp: ITfContextComposition = context.cast()?;
        let enumerator = unsafe { comp.EnumCompositions()? };
        let mut count = 0usize;
        loop {
            let mut slot = [None];
            let mut fetched = 0u32;
            let res = unsafe { enumerator.Next(&mut slot, &mut fetched) };
            count += fetched as usize;
            if fetched == 0 {
                break;
            }
            res?;
        }
        Ok(count)
    }

    fn set_selection_utf16(
        context: &ITfContext,
        ec: u32,
        start_off: i32,
        end_off: i32,
    ) -> Result<()> {
        let range = unsafe { context.GetStart(ec)? };
        let mut shifted = 0i32;
        unsafe {
            range.ShiftEnd(ec, end_off, &mut shifted, std::ptr::null())?;
            range.ShiftStart(ec, start_off, &mut shifted, std::ptr::null())?;
        }
        let sel = TF_SELECTION {
            range: ManuallyDrop::new(Some(range)),
            style: TF_SELECTIONSTYLE {
                ase: TF_AE_END,
                fInterimChar: false.into(),
            },
        };
        let res = unsafe { context.SetSelection(ec, std::slice::from_ref(&sel)) };
        drop(ManuallyDrop::into_inner(sel.range));
        res
    }

    fn selection_is_empty(context: &ITfContext, ec: u32) -> Result<bool> {
        let mut sel = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        unsafe { context.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)? };
        let range = unsafe { ManuallyDrop::take(&mut sel[0].range) }.expect("selection range");
        let empty = unsafe { range.IsEmpty(ec)? }.as_bool();
        Ok(empty)
    }
}

impl ITfEditSession_Impl for VerifyMsctfTransientSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        let first = "第一段语音识别结果，精确只出现一遍🙂";
        let utf16: Vec<u16> = first.encode_utf16().collect();
        let outcome = commit_via_transient_composition(
            &self.context,
            ec,
            &utf16,
            first.chars().count(),
            "test_empty",
        )?;
        assert_eq!(
            outcome,
            TransientCommitOutcome::Transient {
                host_terminated: false
            }
        );
        assert_eq!(Self::read_full_text(&self.context, ec)?, first);
        assert_eq!(Self::count_active_compositions(&self.context)?, 0);
        assert!(Self::selection_is_empty(&self.context, ec)?);

        for piece in ["。第二段", "。第三段", "。第四段"] {
            let u16s: Vec<u16> = piece.encode_utf16().collect();
            let outcome = commit_via_transient_composition(
                &self.context,
                ec,
                &u16s,
                piece.chars().count(),
                "test_append",
            )?;
            assert_eq!(
                outcome,
                TransientCommitOutcome::Transient {
                    host_terminated: false
                }
            );
        }
        assert_eq!(
            Self::read_full_text(&self.context, ec)?,
            format!("{first}。第二段。第三段。第四段")
        );
        assert_eq!(Self::count_active_compositions(&self.context)?, 0);

        let doc = unsafe { self.context.GetStart(ec)? };
        let doc_end = unsafe { self.context.GetEnd(ec)? };
        unsafe {
            doc.ShiftEndToRange(ec, &doc_end, TF_ANCHOR_END)?;
            let seed: Vec<u16> = "前缀旧选区后缀".encode_utf16().collect();
            doc.SetText(ec, 0, &seed)?;
        }
        Self::set_selection_utf16(&self.context, ec, 2, 5)?;
        let replacement = "新语音内容";
        let rep_u16: Vec<u16> = replacement.encode_utf16().collect();
        let outcome = commit_via_transient_composition(
            &self.context,
            ec,
            &rep_u16,
            replacement.chars().count(),
            "test_replace",
        )?;
        assert_eq!(
            outcome,
            TransientCommitOutcome::Transient {
                host_terminated: false
            }
        );
        assert_eq!(
            Self::read_full_text(&self.context, ec)?,
            "前缀新语音内容后缀"
        );
        assert_eq!(Self::count_active_compositions(&self.context)?, 0);
        assert!(Self::selection_is_empty(&self.context, ec)?);

        let bang: Vec<u16> = "！".encode_utf16().collect();
        let outcome =
            commit_via_transient_composition(&self.context, ec, &bang, 1, "test_after_replace")?;
        assert_eq!(
            outcome,
            TransientCommitOutcome::Transient {
                host_terminated: false
            }
        );
        assert_eq!(
            Self::read_full_text(&self.context, ec)?,
            "前缀新语音内容！后缀"
        );
        assert_eq!(Self::count_active_compositions(&self.context)?, 0);

        let engine = Default::default();
        let shared = Shared::new(Rc::clone(&engine));
        shared.set_composing(true);
        apply(
            &shared,
            &engine,
            &self.context,
            ec,
            None,
            "nihao",
            CommitPolicy::AutoByText,
        )?;
        assert!(shared.has_composition());
        assert_eq!(Self::count_active_compositions(&self.context)?, 1);

        shared.end_composing();
        apply(
            &shared,
            &engine,
            &self.context,
            ec,
            None,
            "",
            CommitPolicy::AutoByText,
        )?;
        assert!(!shared.has_composition());
        assert!(!shared.context_reported());
        assert_eq!(Self::count_active_compositions(&self.context)?, 0);
        assert_eq!(
            Self::read_full_text(&self.context, ec)?,
            "前缀新语音内容！后缀"
        );

        self.passed.set(true);
        Ok(())
    }
}

#[test]
fn real_msctf_transient_composition_commits_replaces_and_advances_without_duplication() {
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let _com = ComGuard(hr.is_ok());

    let thread_mgr: ITfThreadMgr =
        unsafe { CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER) }
            .expect("create ITfThreadMgr");
    let client_id = unsafe { thread_mgr.Activate() }.expect("activate thread_mgr");
    let doc_mgr = unsafe { thread_mgr.CreateDocumentMgr() }.expect("create doc_mgr");
    let mut context = None;
    let mut edit_cookie = 0u32;
    unsafe { doc_mgr.CreateContext(client_id, 0, None, &mut context, &mut edit_cookie) }
        .expect("create default msctf context");
    let context = context.expect("context created");
    unsafe { doc_mgr.Push(&context) }.expect("push context");

    let passed = Rc::new(Cell::new(false));
    let session: ITfEditSession = VerifyMsctfTransientSession {
        context: context.clone(),
        passed: Rc::clone(&passed),
    }
    .into();
    let session_hr =
        unsafe { context.RequestEditSession(client_id, &session, TF_ES_SYNC | TF_ES_READWRITE) }
            .expect("request edit session");
    session_hr.ok().expect("edit session succeeded");
    assert!(passed.get(), "msctf transient composition assertions ran");

    #[implement(ITfEditSession)]
    struct ReentrantDisconnectCloseSession {
        context: ITfContext,
        client_id: u32,
        engine: crate::com::service::SharedClient,
        shared: Rc<Shared>,
        queued_ok: Rc<Cell<bool>>,
    }

    impl ITfEditSession_Impl for ReentrantDisconnectCloseSession_Impl {
        fn DoEditSession(&self, ec: u32) -> Result<()> {
            self.shared.set_composing(true);
            apply(
                &self.shared,
                &self.engine,
                &self.context,
                ec,
                None,
                "ceshi",
                CommitPolicy::AutoByText,
            )?;
            assert!(self.shared.has_composition());
            assert_eq!(
                VerifyMsctfTransientSession_Impl::count_active_compositions(&self.context)?,
                1
            );

            self.shared.end_composing();
            let comp = self
                .shared
                .take_composition()
                .expect("composition exists before disconnect close");
            assert!(!self.shared.has_composition());
            crate::com::edit::request_close_composition(
                &self.context,
                self.client_id,
                comp,
                Rc::clone(&self.shared),
            )?;
            self.shared.note_privacy(&self.context, true);
            self.queued_ok.set(true);
            Ok(())
        }
    }

    let engine = Default::default();
    let shared = Shared::new(Rc::clone(&engine));
    let queued_ok = Rc::new(Cell::new(false));
    let reentrant: ITfEditSession = ReentrantDisconnectCloseSession {
        context: context.clone(),
        client_id,
        engine,
        shared: Rc::clone(&shared),
        queued_ok: Rc::clone(&queued_ok),
    }
    .into();
    let reentrant_hr =
        unsafe { context.RequestEditSession(client_id, &reentrant, TF_ES_SYNC | TF_ES_READWRITE) }
            .expect("request reentrant edit session");
    reentrant_hr.ok().expect("reentrant edit session succeeded");
    assert!(queued_ok.get());
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };
        let mut msg = MSG::default();
        for _ in 0..32 {
            if VerifyMsctfTransientSession_Impl::count_active_compositions(&context).unwrap() == 0 {
                break;
            }
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if VerifyMsctfTransientSession_Impl::count_active_compositions(&context).unwrap() == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    assert!(!shared.has_composition());
    assert!(shared.preedit().is_empty());
    assert_eq!(
        VerifyMsctfTransientSession_Impl::count_active_compositions(&context).unwrap(),
        0,
        "msctf document must have zero dangling compositions after reentrant disconnect close"
    );

    let _ = unsafe { doc_mgr.Pop(0) };
    let _ = unsafe { thread_mgr.Deactivate() };
}
