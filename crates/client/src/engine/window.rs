//! The candidate window and the mode indicator that ui.exe shows. All UI
//! threads of the process update one state; a thread of its own sends
//! ui.exe the latest one, so nothing here waits for ui.exe, and states
//! replaced before they could be sent are never sent.

use std::{
    future::Future,
    sync::{LazyLock, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use shared::proto::{
    window_service_client::WindowServiceClient, SetInputModeRequest, WindowPosition, WindowState,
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

#[derive(Default)]
struct Pending {
    state: WindowState,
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

fn update(change: impl FnOnce(&mut WindowState)) {
    let Some(channel) = channel() else {
        return;
    };
    {
        let mut pending = channel.pending();
        let before = pending.state.clone();
        change(&mut pending.state);
        if pending.state == before {
            return;
        }
        pending.changed = true;
    }
    channel.wake.notify_one();
}

/// Shows `candidates` with `selection` selected.
pub fn show_candidates(candidates: Vec<String>, selection: i32) {
    update(|state| {
        state.candidates = candidates;
        state.selection = selection;
        state.visible = true;
    });
}

pub fn hide() {
    update(|state| {
        state.candidates.clear();
        state.selection = 0;
        state.visible = false;
    });
}

/// Places the windows at the caret, given in physical screen coordinates.
pub fn set_position(top: i32, left: i32, bottom: i32, right: i32) {
    update(|state| {
        state.position = Some(WindowPosition {
            top,
            left,
            bottom,
            right,
        })
    });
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
        Err(_) => Err(tonic::Status::deadline_exceeded("the window server did not answer")),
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
            let request = from_this_process(state);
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
        failures = if failed && failures < RETRIES { failures + 1 } else { 0 };
    }
}
