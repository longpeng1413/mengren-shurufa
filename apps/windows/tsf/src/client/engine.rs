use std::io::{Read, Write};

use qingjian_ipc::protocol::{
    ClientMessage, EditSignalKind, Frame, IndicatorCommand, InputSettings, KeyEvent,
    PROTOCOL_VERSION, ScreenRect, ServerMessage, SessionId, read_message, write_message,
};

const V10_PROTOCOL: u32 = 10;

use super::{KeyReply, KeyResponse, ModeSyncReply};
use crate::error::ClientError;

/// 支持按单次协议交互设置超时截止时间的双工字节流。
/// Windows 命名管道在 `begin_exchange` 时启动 80ms 总截止时间，测试用内存/套接字流保持空操作。
pub trait TimedStream: Read + Write {
    fn begin_exchange(&mut self) {}

    fn finish_exchange(&mut self) {}
}

impl TimedStream for std::net::TcpStream {}

impl TimedStream for std::io::Cursor<Vec<u8>> {}

#[cfg(unix)]
impl TimedStream for std::os::unix::net::UnixStream {}

struct ExchangeGuard<'a, S: TimedStream>(&'a mut S);

impl<'a, S: TimedStream> ExchangeGuard<'a, S> {
    fn new(stream: &'a mut S) -> Self {
        stream.begin_exchange();
        Self(stream)
    }
}

impl<S: TimedStream> Drop for ExchangeGuard<'_, S> {
    fn drop(&mut self) {
        self.0.finish_exchange();
    }
}

/// 连 Server 的一个会话客户端，开在一条已连好的双工流上（Windows 下是命名管道，测试里是内存流）。
/// 传输是一问一答；开关会话与通知类消息单向发。
pub struct EngineClient<S> {
    stream: S,

    /// 本会话标识，随每条消息带上。
    session: SessionId,

    /// 上次报给 Server 的私密状态；`None` 是还没报过（Server 按不私密起算）。
    private: Option<bool>,

    server_protocol: u32,
}

impl<S: TimedStream> EngineClient<S> {
    /// 开一个会话；Server 随即回一次按键行为设置（切换键、内置英文模式），带出来交给调用方。
    /// `app` 是宿主应用的 exe 文件名，Server 据此查按应用的设置。
    pub fn open(
        mut stream: S,
        session: SessionId,
        app: Option<String>,
    ) -> Result<(Self, InputSettings), ClientError> {
        let input = {
            let guard = ExchangeGuard::new(&mut stream);
            write_message(
                guard.0,
                &ClientMessage::OpenSession {
                    session,
                    app,
                    protocol: PROTOCOL_VERSION,
                },
            )?;
            match read_message(guard.0)?.ok_or(ClientError::Closed)? {
                ServerMessage::SessionOpened { input, .. } => input,
                _ => InputSettings::default(),
            }
        };
        Ok((
            Self {
                stream,
                session,
                private: None,
                server_protocol: input.server_protocol,
            },
            input,
        ))
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn supports_v10(&self) -> bool {
        self.server_protocol >= V10_PROTOCOL
    }

    /// 在一条临时流上通知 Server「本线程切成了别的输入法」（状态条收起）。不开会话、不回话。
    pub fn notify_ime_switched(mut stream: S, session: SessionId) -> Result<(), ClientError> {
        let guard = ExchangeGuard::new(&mut stream);
        write_message(guard.0, &ClientMessage::ImeSwitched { session })?;
        Ok(())
    }

    /// 送一个按键等结果。触发「翻译选中文字」快捷键时回 [`KeyReply::NeedSelection`]，
    /// 调用方须读当前选区再用 [`Self::selection`] 回给 Server。
    pub fn key(&mut self, event: KeyEvent) -> Result<KeyReply, ClientError> {
        let message = ClientMessage::Key {
            session: self.session,
            event,
        };
        match self.call(&message)? {
            ServerMessage::KeyResult {
                outcome,
                commit,
                frame,
                ..
            } => Ok(KeyReply::Result(KeyResponse {
                outcome,
                commit,
                frame,
            })),
            ServerMessage::RequestSelection { request, .. } => {
                Ok(KeyReply::NeedSelection { request })
            }
            _ => Err(ClientError::Unexpected("expected key result")),
        }
    }

    /// 把读到的选区发给 Server，等它回翻译候选帧。空选区时 Server 不进入翻译、回空帧。
    /// `unreadable` 是文档拒绝读取（不是没选中），Server 据此改用别的办法取。
    pub fn selection(
        &mut self,
        request: u64,
        text: String,
        rect: ScreenRect,
        unreadable: bool,
    ) -> Result<KeyResponse, ClientError> {
        let message = ClientMessage::Selection {
            session: self.session,
            request,
            text,
            rect,
            unreadable,
        };
        match self.call(&message)? {
            ServerMessage::KeyResult {
                outcome,
                commit,
                frame,
                ..
            } => Ok(KeyResponse {
                outcome,
                commit,
                frame,
            }),
            _ => Err(ClientError::Unexpected("expected key result for selection")),
        }
    }

    /// 组句期间定时拉一次云联想的异步结果，回最新一帧，外加鼠标点候选窗口上屏的文本（没点过为 `None`）。
    pub fn poll(&mut self) -> Result<(Frame, Option<String>), ClientError> {
        match self.call(&ClientMessage::Poll {
            session: self.session,
        })? {
            ServerMessage::Update { frame, commit, .. } => Ok((frame, commit)),
            _ => Err(ClientError::Unexpected("expected update for poll")),
        }
    }

    /// 让 Server 清空缓冲，拿回要原样上屏的文本（没在组句时为 `None`）。
    pub fn commit(&mut self) -> Result<Option<String>, ClientError> {
        match self.call(&ClientMessage::Commit {
            session: self.session,
        })? {
            ServerMessage::Committed { text, .. } => Ok(text),
            _ => Err(ClientError::Unexpected("expected committed for commit")),
        }
    }

    pub fn surrounding(
        &mut self,
        text: String,
        selected: Option<String>,
    ) -> Result<(), ClientError> {
        let selected = self.supports_v10().then_some(selected).flatten();
        self.send(&ClientMessage::Surrounding {
            session: self.session,
            text,
            selected,
        })
    }

    pub fn edit_signal(&mut self, kind: EditSignalKind) -> Result<(), ClientError> {
        self.send(&ClientMessage::EditSignal {
            session: self.session,
            kind,
        })
    }

    /// 起组句时报输入框私密与否；与上次报的相同就不发（Server 缺省按不私密）。不回话。
    pub fn set_private(&mut self, private: bool) -> Result<(), ClientError> {
        if self.private == Some(private) || (self.private.is_none() && !private) {
            self.private = Some(private);
            return Ok(());
        }
        self.send(&ClientMessage::Privacy {
            session: self.session,
            private,
        })?;
        self.private = Some(private);
        Ok(())
    }

    /// 报组句范围的屏幕矩形，Server 据此摆候选窗口。不回话。
    pub fn position_candidates(&mut self, rect: ScreenRect) -> Result<(), ClientError> {
        self.send(&ClientMessage::PositionCandidates {
            session: self.session,
            rect,
        })
    }

    /// 问 Server 有没有待处理的目标模式，顺路取回最新的按键行为设置（每一拍都带）。
    /// 有焦点文档时才声明能上屏、能读选区：那时才写得进、读得到。
    pub fn sync_mode(&mut self, has_document: bool) -> Result<ModeSyncReply, ClientError> {
        match self.call(&ClientMessage::SyncMode {
            accepts_commit: has_document,
            reads_selection: has_document,
            in_place_review: true,
            session: self.session,
        })? {
            ServerMessage::ModeSync {
                commit,
                english,
                vietnamese,
                input,
                indicator,
                read_selection,
                review_selection,
                start_review,
                ..
            } => {
                if input.server_protocol != 0 {
                    self.server_protocol = input.server_protocol;
                }
                Ok(ModeSyncReply {
                    commit,
                    english,
                    vietnamese,
                    input,
                    indicator,
                    read_selection,
                    review_selection,
                    start_review,
                })
            }
            _ => Err(ClientError::Unexpected("expected mode sync")),
        }
    }

    /// 把当前会话的中英模式推给 Server（悬浮状态条）。不回话。
    pub fn mode_changed(&mut self, english: bool, vietnamese: bool) -> Result<(), ClientError> {
        self.send(&ClientMessage::ModeChanged {
            session: self.session,
            english,
            vietnamese,
        })
    }

    /// 任务栏图标右键菜单里点的项交给 Server。不回话。
    pub fn indicator(&mut self, command: IndicatorCommand) -> Result<(), ClientError> {
        self.send(&ClientMessage::Indicator {
            session: self.session,
            command,
        })
    }

    /// 让 Server 收起候选窗口（组句在 DLL 侧结束、Server 无从知晓时用）。不回话。
    pub fn hide_candidates(&mut self) -> Result<(), ClientError> {
        self.send(&ClientMessage::HideCandidates {
            session: self.session,
        })
    }

    /// 关闭会话，释放 Server 侧状态。不回话。
    pub fn close(mut self) -> Result<(), ClientError> {
        self.send(&ClientMessage::CloseSession {
            session: self.session,
        })
    }

    fn send(&mut self, message: &ClientMessage) -> Result<(), ClientError> {
        let guard = ExchangeGuard::new(&mut self.stream);
        write_message(guard.0, message)?;
        Ok(())
    }

    /// 一问一答；对端在帧边界关闭算 [`ClientError::Closed`]。整趟写+读共用单次超时预算。
    fn call(&mut self, message: &ClientMessage) -> Result<ServerMessage, ClientError> {
        let guard = ExchangeGuard::new(&mut self.stream);
        write_message(guard.0, message)?;
        read_message(guard.0)?.ok_or(ClientError::Closed)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor, Read, Write};

    use qingjian_ipc::protocol::{
        ClientMessage, EditSignalKind, InputSettings, PROTOCOL_VERSION, ServerMessage, SessionId,
        read_message, write_message,
    };

    use super::{EngineClient, TimedStream};

    struct MemoryDuplex {
        incoming: Cursor<Vec<u8>>,
        outgoing: Vec<u8>,
    }

    impl MemoryDuplex {
        fn with_open_reply(session: SessionId, server_protocol: u32) -> Self {
            let mut incoming = Vec::new();
            let input = InputSettings {
                server_protocol,
                ..InputSettings::default()
            };
            write_message(
                &mut incoming,
                &ServerMessage::SessionOpened { session, input },
            )
            .unwrap();
            Self {
                incoming: Cursor::new(incoming),
                outgoing: Vec::new(),
            }
        }

        fn take_sent_messages(&self) -> Vec<ClientMessage> {
            let mut cursor = Cursor::new(self.outgoing.as_slice());
            let mut messages = Vec::new();
            while let Some(msg) = read_message::<_, ClientMessage>(&mut cursor).unwrap() {
                messages.push(msg);
            }
            messages
        }
    }

    impl Read for MemoryDuplex {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.incoming.read(buf)
        }
    }

    impl Write for MemoryDuplex {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.outgoing.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl TimedStream for MemoryDuplex {}

    #[test]
    fn edit_signal_and_surrounding_encode_v10_fields() {
        let session = SessionId(42);
        let stream = MemoryDuplex::with_open_reply(session, PROTOCOL_VERSION);
        let (mut client, _) = EngineClient::open(stream, session, None).unwrap();
        assert!(client.supports_v10());

        client.edit_signal(EditSignalKind::Backspace).unwrap();
        client.edit_signal(EditSignalKind::Delete).unwrap();
        client
            .surrounding("前文".to_owned(), Some("错字".to_owned()))
            .unwrap();

        let sent = client.stream.take_sent_messages();
        assert_eq!(
            sent[1],
            ClientMessage::EditSignal {
                session,
                kind: EditSignalKind::Backspace,
            }
        );
        assert_eq!(
            sent[2],
            ClientMessage::EditSignal {
                session,
                kind: EditSignalKind::Delete,
            }
        );
        assert_eq!(
            sent[3],
            ClientMessage::Surrounding {
                session,
                text: "前文".to_owned(),
                selected: Some("错字".to_owned()),
            }
        );
    }

    #[test]
    fn surrounding_omits_selected_for_legacy_server() {
        let session = SessionId(9);
        let stream = MemoryDuplex::with_open_reply(session, 0);
        let (mut client, _) = EngineClient::open(stream, session, None).unwrap();
        assert!(!client.supports_v10());

        client
            .surrounding("前文".to_owned(), Some("选区".to_owned()))
            .unwrap();

        let sent = client.stream.take_sent_messages();
        assert_eq!(
            sent[1],
            ClientMessage::Surrounding {
                session,
                text: "前文".to_owned(),
                selected: None,
            }
        );
    }
}
