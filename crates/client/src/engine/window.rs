//! The candidate window and the mode indicator that ui.exe shows. All UI
//! threads of the process update one state; a thread of its own sends
//! ui.exe the latest one, so nothing here waits for ui.exe, and states
//! replaced before they could be sent are never sent.

use std::{
    future::Future,
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use shared::proto::{
    window_service_client::WindowServiceClient, ComposingText, SetInputModeRequest, WindowPosition,
    WindowState,
};
use tokio::{sync::Notify, time};
use tower::service_fn;
use windows::Win32::System::Threading::GetCurrentProcessId;

use super::ipc_service::{current_thread_runtime, endpoint, open_pipe};

/// A hung window server only delays the next update by this much.
const RPC_TIMEOUT: Duration = Duration::from_secs(2);
/// After an update failed (ui.exe is restarting), the state is sent again
/// this often, at most RETRIES times, and otherwise with the next change.
const RETRY_DELAY: Duration = Duration::from_millis(500);
const RETRIES: u32 = 20;

#[derive(Clone, Default)]
struct Display {
    list: Option<(Arc<ComposingText>, i32)>,
    position: Option<WindowPosition>,
}

impl Display {
    fn show(&mut self, candidates: &Arc<ComposingText>, selection: i32) -> bool {
        if let Some((previous, index)) = &self.list {
            if *index == selection
                && (Arc::ptr_eq(previous, candidates)
                    || previous
                        .suggestions
                        .iter()
                        .map(|s| &s.text)
                        .eq(candidates.suggestions.iter().map(|s| &s.text)))
            {
                return false;
            }
        }
        self.list = Some((Arc::clone(candidates), selection));
        true
    }

    // Only the dispatcher materializes the wire format, outside the lock.
    fn into_message(self) -> WindowState {
        let mut state = WindowState {
            position: self.position,
            ..WindowState::default()
        };
        if let Some((list, selection)) = self.list {
            state.candidates = list.suggestions.iter().map(|s| s.text.clone()).collect();
            state.selection = selection;
            state.visible = true;
        }
        state
    }
}

#[derive(Default)]
struct Pending {
    state: Display,
    /// the state changed since it was last sent
    changed: bool,
    input_mode: Option<String>,
}

struct Channel {
    pending: Mutex<Pending>,
    wake: Notify,
}

impl Channel {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

static CHANNEL: LazyLock<Channel> = LazyLock::new(|| Channel {
    pending: Mutex::default(),
    wake: Notify::new(),
});

/// The channel to ui.exe, whose thread starts with the first update.
fn channel() -> Option<&'static Channel> {
    static STARTED: OnceLock<bool> = OnceLock::new();
    let started = *STARTED.get_or_init(|| {
        start()
            .inspect_err(|error| tracing::error!("Cannot update the candidate window: {error:?}"))
            .is_ok()
    });
    started.then_some(&*CHANNEL)
}

fn start() -> std::io::Result<()> {
    let runtime = current_thread_runtime()?;
    std::thread::Builder::new()
        .name("azookey-window-ipc".to_string())
        .spawn(move || runtime.block_on(dispatch(&CHANNEL)))?;
    Ok(())
}

fn update(change: impl FnOnce(&mut Display) -> bool) {
    let Some(channel) = channel() else {
        return;
    };
    {
        let mut pending = channel.pending();
        if !change(&mut pending.state) {
            return;
        }
        pending.changed = true;
    }
    channel.wake.notify_one();
}

/// Shows `candidates` with `selection` selected.
pub fn show_candidates(candidates: &Arc<ComposingText>, selection: i32) {
    update(|state| state.show(candidates, selection));
}

pub fn hide() {
    update(|state| state.list.take().is_some());
}

/// Places the windows at the caret, given in physical screen coordinates.
pub fn set_position(top: i32, left: i32, bottom: i32, right: i32) {
    let position = WindowPosition {
        top,
        left,
        bottom,
        right,
    };
    update(|state| state.position.replace(position) != Some(position));
}

/// Shows the mode indicator for `mode` for a moment.
pub fn show_input_mode(mode: &str) {
    let Some(channel) = channel() else {
        return;
    };
    channel.pending().input_mode = Some(mode.to_string());
    channel.wake.notify_one();
}

/// `message` sent on behalf of this process: ui.exe keeps another
/// application's late hide from hiding what this one shows.
fn from_this_process<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    let owner = u64::from(unsafe { GetCurrentProcessId() });
    request.metadata_mut().insert(
        shared::proto::WINDOW_OWNER_METADATA,
        tonic::metadata::MetadataValue::from(owner),
    );
    request
}

async fn within_deadline<T>(
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<(), tonic::Status> {
    match time::timeout(RPC_TIMEOUT, call).await {
        Ok(result) => result.map(drop),
        Err(_) => Err(tonic::Status::deadline_exceeded(
            "the window server did not answer",
        )),
    }
}

async fn dispatch(channel: &'static Channel) {
    let endpoint = match endpoint("http://[::]:50052") {
        Ok(endpoint) => endpoint,
        Err(error) => {
            tracing::error!("Invalid window endpoint: {error:?}");
            return;
        }
    };
    let mut client = WindowServiceClient::new(
        endpoint.connect_with_connector_lazy(service_fn(|_| open_pipe(shared::pipe::UI_PIPE))),
    );

    let mut failures = 0;
    loop {
        if failures == 0 {
            channel.wake.notified().await;
        } else {
            time::sleep(RETRY_DELAY).await;
        }
        let (state, input_mode) = {
            let mut pending = channel.pending();
            let state = std::mem::take(&mut pending.changed).then(|| pending.state.clone());
            (state, pending.input_mode.take())
        };

        let mut failed = false;
        if let Some(state) = state {
            let request = from_this_process(state.into_message());
            if let Err(error) = within_deadline(client.set_window_state(request)).await {
                tracing::warn!("Candidate window update failed: {error:?}");
                failed = true;
                // sent again unless a newer state replaced it meanwhile
                channel.pending().changed = true;
            }
        }
        if let Some(mode) = input_mode {
            let request = from_this_process(SetInputModeRequest { mode });
            if let Err(error) = within_deadline(client.set_input_mode(request)).await {
                tracing::warn!("Mode indicator update failed: {error:?}");
            }
        }
        failures = if failed && failures < RETRIES {
            failures + 1
        } else {
            0
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::proto::Suggestion;

    #[test]
    fn in_flight_state_survives_selection_changes_and_hide() {
        let list = Arc::new(ComposingText {
            suggestions: ["感じ", "漢字"]
                .map(|text| Suggestion {
                    text: text.into(),
                    ..Suggestion::default()
                })
                .into(),
            ..ComposingText::default()
        });
        let mut display = Display::default();
        assert!(display.show(&list, 0));
        let first = display.clone();
        assert!(display.show(&list, 1));
        assert!(!display.show(&list, 1));
        let second = display.clone();
        display.list = None;
        assert_eq!(first.into_message().selection, 0);
        let message = second.into_message();
        assert_eq!(message.candidates, ["感じ", "漢字"]);
        assert_eq!(message.selection, 1);
        assert!(message.visible);
        assert!(!display.clone().into_message().visible);
        assert!(display.show(&list, 1));
    }
}
