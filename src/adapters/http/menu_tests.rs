use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    adapters::{
        persistence::{InMemorySessionOperationLock, InMemorySessionRepository},
        protocol::ProtoToJsonAdapter,
    },
    application::{
        ports::session::{BotGateway, GatewayConnectionId, GatewayError, SessionRepository},
        use_cases::menu_navigation::{MenuNavigationService, MenuNavigationUseCase},
    },
    domain::{
        model::Session,
        protocol::{
            MENU_TYPE_CLASS, MENU_TYPE_METHOD, MENU_TYPE_MODULE, PROTO_EVENT_CLICK,
            PROTO_FINALIZER, PROTO_MODULES, PROTO_SEPARATOR,
        },
    },
};

use super::menu_command;

#[derive(Default)]
struct FakeGateway {
    sent: Mutex<Vec<String>>,
    replies: Mutex<VecDeque<String>>,
}

#[async_trait]
impl BotGateway for FakeGateway {
    async fn connect(&self, _: &str, _: u16) -> Result<GatewayConnectionId, GatewayError> {
        Err(GatewayError::Connection)
    }

    async fn send_handshake(&self, _: &GatewayConnectionId, _: &str) -> Result<(), GatewayError> {
        Err(GatewayError::Send)
    }

    async fn send_session_message(
        &self,
        _: &GatewayConnectionId,
        _: &str,
        _: &str,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::Send)
    }

    async fn send_to_session(&self, session_id: &str, message: &str) -> Result<(), GatewayError> {
        assert_eq!(session_id, "session-1");
        self.sent.lock().unwrap().push(message.to_owned());
        Ok(())
    }

    async fn receive(&self, _: &GatewayConnectionId) -> Result<String, GatewayError> {
        Err(GatewayError::Receive)
    }

    async fn receive_session(&self, session_id: &str) -> Result<String, GatewayError> {
        assert_eq!(session_id, "session-1");
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(GatewayError::Receive)
    }

    async fn bind_session(&self, _: &GatewayConnectionId, _: &str) -> Result<(), GatewayError> {
        Err(GatewayError::SessionBound)
    }

    async fn disconnect(&self, _: &GatewayConnectionId) -> Result<(), GatewayError> {
        Err(GatewayError::Disconnect)
    }

    async fn disconnect_session(&self, _: &str) -> Result<(), GatewayError> {
        Err(GatewayError::Disconnect)
    }
}

#[tokio::test]
async fn navigates_numeric_module_and_class_clicks_using_the_selected_id() {
    let gateway = Arc::new(FakeGateway::default());
    let sessions = InMemorySessionRepository::default();
    let mut session = Session::new("session-1");
    session.set_application(Some("APP".to_owned()));
    session.mark_authenticated();
    session.mark_initialized();
    assert!(sessions.save_if_absent(session).unwrap());
    let service = MenuNavigationService::new(
        gateway.clone(),
        sessions,
        InMemorySessionOperationLock::default(),
        ProtoToJsonAdapter,
        Duration::from_secs(1),
    );

    let requests = [
        (
            json!({"sessionId": "session-1"}),
            "Módulo 1",
            "1",
            MENU_TYPE_MODULE,
            "MENU_TYPE_MODULE",
        ),
        (
            json!({"sessionId": "session-1", "click": 1, "type": "MENU_TYPE_MODULE"}),
            "Classe do módulo 1",
            "10",
            MENU_TYPE_CLASS,
            "MENU_TYPE_CLASS",
        ),
        (
            json!({"sessionId": "session-1", "click": 2, "type": "MENU_TYPE_MODULE"}),
            "Classe do módulo 2",
            "20",
            MENU_TYPE_CLASS,
            "MENU_TYPE_CLASS",
        ),
        (
            json!({"sessionId": "session-1", "click": 10, "type": "MENU_TYPE_CLASS"}),
            "Método",
            "100",
            MENU_TYPE_METHOD,
            "MENU_TYPE_METHOD",
        ),
        (
            json!({"sessionID": "session-1", "click": "001", "type": "MENU_TYPE_CLASS"}),
            "Outro método",
            "101",
            MENU_TYPE_METHOD,
            "MENU_TYPE_METHOD",
        ),
    ];
    for (request, label, id, proto_type, json_type) in requests {
        let reply = ["H", label, id, proto_type].join(PROTO_SEPARATOR) + PROTO_FINALIZER;
        gateway.replies.lock().unwrap().push_back(reply);
        let result = service.navigate(menu_command(&request)).await.unwrap();
        let actual: Value = serde_json::from_str(&result.content_json).unwrap();
        assert_eq!(
            actual,
            json!({"modules": [{"menu": label, "id": id, "type": json_type}]})
        );
    }

    assert_eq!(
        *gateway.sent.lock().unwrap(),
        [
            format!("{PROTO_MODULES}{PROTO_SEPARATOR}APP"),
            format!("{PROTO_EVENT_CLICK}{PROTO_SEPARATOR}1"),
            format!("{PROTO_EVENT_CLICK}{PROTO_SEPARATOR}2"),
            format!("{PROTO_EVENT_CLICK}{PROTO_SEPARATOR}10"),
            format!("{PROTO_EVENT_CLICK}{PROTO_SEPARATOR}001"),
        ]
    );
}
