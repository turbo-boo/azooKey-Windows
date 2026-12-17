use shared::proto::{
    window_service_server::WindowService as WindowServiceProto, EmptyResponse, SetCandidateRequest,
    SetInputModeRequest, SetPositionRequest, SetSelectionRequest, WindowState,
};
use tokio::sync::{mpsc, Mutex};
use tonic::{Request, Response, Status};

#[derive(Debug, Clone)]
pub struct WindowController {
    sender: mpsc::Sender<WindowAction>,
}

impl WindowController {
    pub fn new(sender: mpsc::Sender<WindowAction>) -> Self {
        Self { sender }
    }

    async fn send(&self, action: WindowAction) -> Result<(), Status> {
        self.sender
            .send(action)
            .await
            .map_err(|_| Status::unavailable("the window has closed"))
    }
}

// ウィンドウ操作コマンド
#[derive(Debug, serde::Serialize)]
pub enum WindowAction {
    Show,
    Hide,
    SetPosition {
        top: i32,
        left: i32,
        bottom: i32,
        right: i32,
    },
    SetSelection {
        index: i32,
    },
    SetCandidate {
        candidates: Vec<String>,
    },
    SetInputMode(String),
}

/// Which text service the candidate window shows the state of. Every
/// application's IME updates it over its own connection, so a hide that
/// arrives late from one must not hide what another has shown since.
#[derive(Debug, Default)]
struct Ownership {
    owner: Option<u64>,
    visible: bool,
}

impl Ownership {
    /// Whether a state from `sender` that shows or hides the window is
    /// applied; a sender that does not say who it is always is.
    fn admit(&mut self, sender: Option<u64>, visible: bool) -> bool {
        if let Some(sender) = sender {
            if !visible && self.visible && self.owner.is_some_and(|owner| owner != sender) {
                return false;
            }
            self.owner = Some(sender);
        }
        self.visible = visible;
        true
    }
}

#[derive(Debug, Default)]
struct Shown {
    ownership: Ownership,
    /// What the candidate page lists, so an unchanged list is not drawn again.
    candidates: Vec<String>,
}

#[derive(Debug)]
pub struct WindowService {
    pub controller: WindowController,
    // held while a request's actions are queued, so the actions of two
    // requests do not interleave
    shown: Mutex<Shown>,
}

impl WindowService {
    pub fn new(controller: WindowController) -> Self {
        Self {
            controller,
            shown: Mutex::default(),
        }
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

fn set_position(position: shared::proto::WindowPosition) -> WindowAction {
    WindowAction::SetPosition {
        top: position.top,
        left: position.left,
        bottom: position.bottom,
        right: position.right,
    }
}

#[tonic::async_trait]
impl WindowServiceProto for WindowService {
    async fn show_window(
        &self,
        request: Request<EmptyResponse>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let mut shown = self.shown.lock().await;
        if shown.ownership.admit(sender(&request), true) {
            self.controller.send(WindowAction::Show).await?;
        }
        Ok(Response::new(EmptyResponse {}))
    }

    async fn hide_window(
        &self,
        request: Request<EmptyResponse>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let mut shown = self.shown.lock().await;
        if shown.ownership.admit(sender(&request), false) {
            self.controller.send(WindowAction::Hide).await?;
        }
        Ok(Response::new(EmptyResponse {}))
    }

    async fn set_window_position(
        &self,
        request: Request<SetPositionRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let position = request
            .into_inner()
            .position
            .ok_or_else(|| Status::invalid_argument("position is required"))?;
        let _shown = self.shown.lock().await;
        self.controller.send(set_position(position)).await?;
        Ok(Response::new(EmptyResponse {}))
    }

    async fn set_candidate(
        &self,
        request: Request<SetCandidateRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let candidates = request.into_inner().candidates;
        let mut shown = self.shown.lock().await;
        shown.candidates = candidates.clone();
        self.controller
            .send(WindowAction::SetCandidate { candidates })
            .await?;
        Ok(Response::new(EmptyResponse {}))
    }

    async fn set_selection(
        &self,
        request: Request<SetSelectionRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let index = request.into_inner().index;
        let _shown = self.shown.lock().await;
        self.controller
            .send(WindowAction::SetSelection { index })
            .await?;
        Ok(Response::new(EmptyResponse {}))
    }

    async fn set_input_mode(
        &self,
        request: Request<SetInputModeRequest>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let mode = request.into_inner().mode;
        let _shown = self.shown.lock().await;
        self.controller.send(WindowAction::SetInputMode(mode)).await?;
        Ok(Response::new(EmptyResponse {}))
    }

    /// Applies the whole state at once: a window server that started anew
    /// (ui.exe restarted) or that another application changed in between
    /// still ends up showing exactly this.
    async fn set_window_state(
        &self,
        request: Request<WindowState>,
    ) -> Result<Response<EmptyResponse>, Status> {
        let sender = sender(&request);
        let state = request.into_inner();
        let mut shown = self.shown.lock().await;
        if !shown.ownership.admit(sender, state.visible) {
            return Ok(Response::new(EmptyResponse {}));
        }
        if let Some(position) = state.position {
            self.controller.send(set_position(position)).await?;
        }
        if !state.visible {
            self.controller.send(WindowAction::Hide).await?;
            return Ok(Response::new(EmptyResponse {}));
        }
        if shown.candidates != state.candidates {
            shown.candidates = state.candidates.clone();
            self.controller
                .send(WindowAction::SetCandidate {
                    candidates: state.candidates,
                })
                .await?;
        }
        self.controller
            .send(WindowAction::SetSelection {
                index: state.selection,
            })
            .await?;
        self.controller.send(WindowAction::Show).await?;
        Ok(Response::new(EmptyResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use super::Ownership;

    #[test]
    fn a_late_hide_from_another_application_is_ignored() {
        let mut window = Ownership::default();
        assert!(window.admit(Some(1), true));
        // the second application shows its candidates
        assert!(window.admit(Some(2), true));
        // the first one's hide arrives afterwards
        assert!(!window.admit(Some(1), false));
        // the owner hides it
        assert!(window.admit(Some(2), false));
        // once hidden, anyone's hide is harmless
        assert!(window.admit(Some(1), false));
    }

    #[test]
    fn senders_that_do_not_say_who_they_are_always_apply() {
        let mut window = Ownership::default();
        assert!(window.admit(Some(1), true));
        assert!(window.admit(None, false));
        assert!(window.admit(None, true));
        // and do not take the window over
        assert!(!window.admit(Some(2), false));
    }
}
