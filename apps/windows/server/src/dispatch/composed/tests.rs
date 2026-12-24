//! 组句与云联想的光标前文。

use crate::dispatch::{Router, RouterConfig};
use qingjian_core::Engine;
use qingjian_dictionary::Dictionary;
use qingjian_platform::protocol::PROTOCOL_VERSION;
use qingjian_platform::protocol::{ClientMessage, KeyEvent, KeyModifiers, SessionId};

fn router() -> Router {
    let mut router = Router::new(
        Engine::new(Dictionary::parse("你\tni\t100\n").unwrap()),
        RouterConfig::default(),
    );
    router.handle(ClientMessage::OpenSession {
        session: SessionId(1),
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    router
}

fn compose(router: &mut Router, text: &str) {
    for c in text.chars() {
        router
            .handle(ClientMessage::Key {
                session: SessionId(1),
                event: KeyEvent::new(c as u32, Some(c), KeyModifiers::default()),
            })
            .unwrap();
    }
}

/// 回归 #283：DLL 报来的光标前文要成为云联想的 `before` 上下文；
/// 没前文时不带上下文，空文本不算上下文，组句结束即作废。
#[test]
fn surrounding_context_flows_to_prediction_and_clears_on_reset() {
    let mut router = router();
    compose(&mut router, "ni");
    assert!(router.surrounding_for_prediction().is_none());

    router.handle(ClientMessage::Surrounding {
        session: SessionId(1),
        text: "这个文件权限有问题，".to_owned(),
        selected: None,
    });
    let surrounding = router.surrounding_for_prediction().expect("应带上前文");
    assert_eq!(surrounding.before, "这个文件权限有问题，");
    assert_eq!(surrounding.after, "");

    router.handle(ClientMessage::Surrounding {
        session: SessionId(1),
        text: String::new(),
        selected: None,
    });
    assert!(router.surrounding_for_prediction().is_none());

    router.handle(ClientMessage::Surrounding {
        session: SessionId(1),
        text: "别的内容".to_owned(),
        selected: None,
    });
    router.stop_rescoring();
    assert!(router.surrounding_for_prediction().is_none());
}

#[test]
fn surrounding_from_unfocused_session_is_dropped() {
    let mut router = router();
    compose(&mut router, "ni");
    router.handle(ClientMessage::Surrounding {
        session: SessionId(99),
        text: "别的应用的前文".to_owned(),
        selected: None,
    });
    assert!(router.surrounding_for_prediction().is_none());
}
