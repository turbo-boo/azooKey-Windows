use std::sync::{Arc, Mutex, PoisonError};

use shared::proto::{
    window_service_server::WindowService as WindowServiceProto, EmptyResponse, SetCandidateRequest,
    SetInputModeRequest, SetPositionRequest, SetSelectionRequest, WindowState,
};
use tao::event_loop::EventLoopProxy;
use tonic::{Request, Response, Status};

use crate::{
    updates::{Indicator, Pending, WindowUpdate},
    UserEvent,
};

#[derive(Clone)]
pub struct WindowService {
    proxy: EventLoopProxy<UserEvent>,
    pending: Arc<Mutex<Pending>>,
}

impl WindowService {
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        Self {
            proxy,
            pending: Arc::default(),
        }
    }

    pub fn take_update(&self) -> Option<WindowUpdate> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn queue(
        &self,
        sender: Option<u64>,
        update: WindowUpdate,
    ) -> Result<Response<EmptyResponse>, Status> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.push(sender, update) && self.proxy.send_event(UserEvent::WindowUpdate).is_err() {
            pending.take();
            return Err(Status::unavailable("the window has closed"));
        }
        Ok(Response::new(EmptyResponse {}))
    }
}

fn sender<T>(request: &Request<T>) -> Option<u64> {
    request
        .metadata()
        .get(shared::proto::WINDOW_OWNER_METADATA)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

#[tonic::async_trait]
impl WindowServiceProto for WindowService {
    async fn show_window(
        &self,
        request: Request<EmptyResponse>,
    ) -> Result<Response<EmptyResponse>, Status> {
        self.queue(
            sender(&request),
            WindowUpdate {
                visible: Some(true),
                ..WindowUpdate::default()
            },
        )
    }

    async fn hide_window(
        &self,
        request: Request<EmptyResponse>,
    ) -> Result<Response<EmptyResponse>, Status> {
        self.queue(
            sender(&request),
            WindowUpdate {
                visible: Some(false),
                ..WindowUpdate::default()
            },
        )
    }

    async fn set_window_position(
        &self,
        request: Request<SetPositionRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let position = request
            .into_inner()
            .position
            .ok_or_else(|| Status::invalid_argument("position is required"))?;
        self.queue(
            None,
            WindowUpdate {
                position: Some(position),
                ..WindowUpdate::default()
            },
        )
    }

    async fn set_candidate(
        &self,
        request: Request<SetCandidateRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        self.queue(
            None,
            WindowUpdate {
                candidates: Some(request.into_inner().candidates),
                ..WindowUpdate::default()
            },
        )
    }

    async fn set_selection(
        &self,
        request: Request<SetSelectionRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        self.queue(
            None,
            WindowUpdate {
                selection: Some(request.into_inner().index),
                ..WindowUpdate::default()
            },
        )
    }

    async fn set_input_mode(
        &self,
        request: Request<SetInputModeRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        self.queue(
            None,
            WindowUpdate {
                indicator: Some(Indicator::Show(request.into_inner().mode)),
                ..WindowUpdate::default()
            },
        )
    }

    async fn set_window_state(
        &self,
        request: Request<WindowState>,
    ) -> Result<Response<EmptyResponse>, Status> {
        self.queue(sender(&request), request.into_inner().into())
    }
}
