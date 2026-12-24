use std::time::{Duration, Instant};

use anyhow::Context as _;
use azookey_server::TonicNamedPipeServer;
use ipc::{WindowAction, WindowController, WindowService};
use shared::{proto::window_service_server::WindowServiceServer, AppConfig};
use tao::dpi::PhysicalSize;
use tao::platform::windows::{
    EventLoopBuilderExtWindows, WindowBuilderExtWindows, WindowExtWindows,
};
use tao::{
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder},
    window::{Window, WindowBuilder},
};
use tokio::sync::mpsc;
use tonic::transport::Server;
use uiaccess::run_with_uiaccess;
use utils::{monitor_work_area, place_at_caret, Placement};
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::{
        IsWindowVisible, SetWindowLongW, SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE,
        HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SW_HIDE, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    },
};

pub mod candidate;
pub mod compositor;
pub mod indicator;
pub mod ipc;
pub mod uiaccess;
pub mod utils;

/// How long the mode indicator stays after the input mode changes.
const INDICATOR_DURATION: Duration = Duration::from_millis(500);
/// Mode indicator width and height in CSS pixels; it is centred on the caret.
const INDICATOR_SIZE: f64 = 90.0;

/// Candidate window width in CSS pixels when the candidates are short.
const MIN_CANDIDATE_WIDTH: f64 = 225.0;
/// Distance in CSS pixels from the window's left edge to the candidate text
/// (body and main padding), which is aligned with the caret.
const CANDIDATE_OFFSET_X: f64 = 15.0;

#[derive(Debug)]
pub enum UserEvent {
    UpdateHeight(i32),
    /// Place the windows again after a scale factor change.
    Relayout,
    /// The candidate page finished loading.
    CandidatePageReady,
    /// The mode indicator page finished loading.
    IndicatorPageReady,
    WindowAction(WindowAction),
}

/// The size of a window that follows the caret, in CSS (logical) pixels,
/// converted with the scale factor of the monitor the window goes to, and
/// how far its left edge is left of the caret.
struct WindowLayout {
    width: f64,
    height: f64,
    offset_x: f64,
}

impl WindowLayout {
    fn placement(&self, caret: Option<RECT>, window: &Window) -> Placement {
        let caret = caret.unwrap_or_else(|| {
            let position = window.outer_position().unwrap_or_default();
            RECT {
                left: position.x,
                top: position.y,
                right: position.x,
                bottom: position.y,
            }
        });
        let (work, scale) = monitor_work_area(caret);
        place_at_caret(caret, work, scale, self.width, self.height, self.offset_x)
    }

    fn apply(&self, caret: Option<RECT>, window: &Window) {
        let placement = self.placement(caret, window);
        unsafe {
            let _ = SetWindowPos(
                HWND(window.hwnd() as *mut std::ffi::c_void),
                HWND_TOPMOST,
                placement.x,
                placement.y,
                placement.width,
                placement.height,
                SWP_NOACTIVATE,
            );
        }
    }
}

fn create_popup(event_loop: &EventLoop<UserEvent>, title: &str) -> anyhow::Result<Window> {
    let window = WindowBuilder::new()
        .with_decorations(false)
        .with_title(title)
        .with_focused(false)
        .with_visible(false)
        .with_undecorated_shadow(false)
        .with_transparent(true)
        .build(event_loop)
        .with_context(|| format!("Failed to create {title}"))?;

    let hwnd = HWND(window.hwnd() as *mut std::ffi::c_void);
    unsafe {
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style.0 as i32);
        SetWindowLongW(hwnd, GWL_STYLE, WS_POPUP.0 as i32);
        // Apply the cached frame styles before WebView2 sizes its child windows.
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
    }
    Ok(window)
}

/// The WebView2 user data folder. WebView2 cannot share one between logon
/// sessions, and every session of the user runs its own ui.exe, so each
/// gets a folder of its own.
fn webview_data_directory() -> std::path::PathBuf {
    let directory = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Azookey")
        .join("WebView2");
    match shared::pipe::current_session() {
        Ok(session) => directory.join(format!("Session{session}")),
        Err(error) => {
            eprintln!("Cannot tell the logon session: {error}");
            directory
        }
    }
}

fn main() -> anyhow::Result<()> {
    // Without UIAccess the windows still work for normal applications; they
    // just cannot be shown above elevated or immersive ones.
    match run_with_uiaccess() {
        Ok(Some(exit_code)) => std::process::exit(exit_code as i32),
        Ok(None) => {}
        Err(error) => eprintln!("Running without UIAccess: {error:#}"),
    }
    run()
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event()
        .with_any_thread(true)
        .build();

    // initialize window controller
    let (tx, mut rx) = mpsc::channel(32);
    let window_controller = WindowController::new(tx.clone());
    let grpc_service = WindowService::new(window_controller.clone());

    // start grpc server
    let incoming = TonicNamedPipeServer::new(shared::pipe::UI_PIPE)?;
    tokio::spawn(async move {
        println!("WindowServer listening");
        let result = Server::builder()
            .add_service(WindowServiceServer::new(grpc_service))
            .serve_with_incoming(incoming)
            .await;
        // The server also returns Ok when the pipe stream ends, e.g. because
        // another ui.exe owns the pipe. Without its pipe this process can
        // never be reached again; exit so that the launcher restarts it.
        match result {
            Ok(()) => eprintln!("The window service stopped accepting connections"),
            Err(error) => eprintln!("The window service failed: {error}"),
        }
        std::process::exit(1);
    });

    let event_loop_proxy = event_loop.create_proxy();

    // WebView2 defaults its user data folder to "<exe>.WebView2" next to the
    // executable, which is not writable under Program Files.
    let mut web_context = wry::WebContext::new(Some(webview_data_directory()));

    let candidate_window = create_popup(&event_loop, "CandidateList")?;
    let mut candidate_webview = Some(compositor::create_view(
        &candidate_window,
        &mut web_context,
        event_loop_proxy.clone(),
        candidate::HTML,
    )?);
    let mut candidate_theme = candidate::ThemeState::default();
    // Replay the current state after switching pages on a shared WebView.
    let mut candidate_list: Option<String> = None;
    let mut candidate_selection: Option<i32> = None;
    let mut content_check = compositor::ContentCheck::default();

    let indicator_window = create_popup(&event_loop, "Indicator")?;
    let mut indicator_webview = Some(compositor::create_view(
        &indicator_window,
        &mut web_context,
        event_loop_proxy.clone(),
        indicator::HTML,
    )?);
    let mut indicator_theme = indicator::IndicatorTheme::default();
    let mut input_mode: Option<String> = None;

    // handle window actions
    let proxy_clone = event_loop_proxy.clone();
    tokio::spawn(async move {
        while let Some(action) = rx.recv().await {
            match action {
                WindowAction::Show => {
                    proxy_clone
                        .send_event(UserEvent::WindowAction(WindowAction::Show))
                        .unwrap();
                }
                WindowAction::Hide => {
                    proxy_clone
                        .send_event(UserEvent::WindowAction(WindowAction::Hide))
                        .unwrap();
                }
                WindowAction::SetPosition {
                    top,
                    left,
                    bottom,
                    right,
                } => {
                    proxy_clone
                        .send_event(UserEvent::WindowAction(WindowAction::SetPosition {
                            top,
                            left,
                            bottom,
                            right,
                        }))
                        .unwrap();
                }
                WindowAction::SetCandidate { candidates } => {
                    proxy_clone
                        .send_event(UserEvent::WindowAction(WindowAction::SetCandidate {
                            candidates,
                        }))
                        .unwrap();
                }
                WindowAction::SetSelection { index } => {
                    proxy_clone
                        .send_event(UserEvent::WindowAction(WindowAction::SetSelection {
                            index,
                        }))
                        .unwrap();
                }
                WindowAction::SetInputMode(input_method) => {
                    proxy_clone
                        .send_event(UserEvent::WindowAction(WindowAction::SetInputMode(
                            input_method,
                        )))
                        .unwrap();
                }
            }
        }
    });

    // The indicator is shown for a moment after the input mode changes. All
    // ShowWindow calls happen on this thread, so a hide cannot overtake a
    // show that is still pending.
    let mut indicator_hide_at: Option<Instant> = None;

    let mut caret: Option<RECT> = None;
    let mut candidate_layout = WindowLayout {
        width: MIN_CANDIDATE_WIDTH,
        height: candidate_window
            .inner_size()
            .to_logical::<f64>(candidate_window.scale_factor())
            .height,
        offset_x: CANDIDATE_OFFSET_X,
    };
    let indicator_layout = WindowLayout {
        width: INDICATOR_SIZE,
        height: INDICATOR_SIZE,
        offset_x: INDICATOR_SIZE / 2.0,
    };
    let relayout_proxy = event_loop_proxy.clone();

    event_loop.run(move |event, _, control_flow| {
        let indicator_hwnd = indicator_window.hwnd();

        match event {
            Event::NewEvents(StartCause::Init) => {}
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            // Moving a window onto a monitor with another scale factor makes
            // tao resize it to keep its logical size and move it to where
            // Windows suggests. Give it the size computed for that monitor
            // and place it again once tao is done.
            Event::WindowEvent {
                window_id,
                event: WindowEvent::ScaleFactorChanged { new_inner_size, .. },
                ..
            } => {
                let placement = if window_id == candidate_window.id() {
                    Some(candidate_layout.placement(caret, &candidate_window))
                } else if window_id == indicator_window.id() {
                    Some(indicator_layout.placement(caret, &indicator_window))
                } else {
                    None
                };
                if let Some(placement) = placement {
                    *new_inner_size =
                        PhysicalSize::new(placement.width as u32, placement.height as u32);
                    let _ = relayout_proxy.send_event(UserEvent::Relayout);
                }
            }
            Event::UserEvent(script) => match script {
                UserEvent::UpdateHeight(height) => {
                    candidate_layout.height = f64::from(height);
                    candidate_layout.apply(caret, &candidate_window);
                }
                UserEvent::Relayout => {
                    candidate_layout.apply(caret, &candidate_window);
                    indicator_layout.apply(caret, &indicator_window);
                }
                UserEvent::CandidatePageReady => {
                    if let Some(webview) = &candidate_webview {
                        candidate_theme.forget_applied();
                        candidate_theme.apply(webview, &AppConfig::read_cached().theme);
                        if let Some(list) = &candidate_list {
                            webview
                                .evaluate_script(&format!("updateCandidates({list})"))
                                .unwrap();
                        }
                        if let Some(index) = candidate_selection {
                            webview
                                .evaluate_script(&format!("updateSelection({index})"))
                                .unwrap();
                        }
                    }
                }
                UserEvent::IndicatorPageReady => {
                    if let Some(view) = &indicator_webview {
                        indicator_theme.forget_applied();
                        indicator_theme.apply(view, &AppConfig::read_cached().theme.mode);
                        if let Some(script) = &input_mode {
                            view.evaluate_script(script).unwrap();
                        }
                    }
                }
                UserEvent::WindowAction(action) => {
                    match action {
                        WindowAction::Show => {
                            indicator_hide_at = None;
                            let _ = unsafe {
                                ShowWindow(HWND(indicator_hwnd as *mut std::ffi::c_void), SW_HIDE)
                            };
                            if let Some(webview) = &candidate_webview {
                                candidate_theme.apply(webview, &AppConfig::read_cached().theme);
                                if indicator_webview.is_some() {
                                    content_check.show(Instant::now());
                                }
                            } else if let Err(error) = compositor::transfer(
                                &mut indicator_webview,
                                &mut candidate_webview,
                                &candidate_window,
                                candidate::HTML,
                            ) {
                                eprintln!("Cannot show candidates: {error}");
                            }
                            let _ = unsafe {
                                ShowWindow(
                                    HWND(candidate_window.hwnd() as *mut std::ffi::c_void),
                                    SW_SHOWNOACTIVATE,
                                )
                            };
                        }
                        WindowAction::Hide => {
                            let _ = unsafe {
                                ShowWindow(
                                    HWND(candidate_window.hwnd() as *mut std::ffi::c_void),
                                    SW_HIDE,
                                )
                            };
                            content_check.hide();
                        }
                        WindowAction::SetPosition {
                            top,
                            left,
                            bottom,
                            right,
                        } => {
                            caret = Some(RECT {
                                left,
                                top,
                                right,
                                bottom,
                            });
                            candidate_layout.apply(caret, &candidate_window);
                            indicator_layout.apply(caret, &indicator_window);
                        }
                        WindowAction::SetCandidate { candidates } => {
                            let max_len = candidates
                                .iter()
                                .map(|s| s.chars().count())
                                .max()
                                .unwrap_or(0);
                            candidate_layout.width =
                                MIN_CANDIDATE_WIDTH.max(120.0 + max_len as f64 * 18.0);
                            candidate_layout.apply(caret, &candidate_window);

                            let candidates = serde_json::to_string(&candidates)
                                .context("Failed to serialize candidates")
                                .unwrap();

                            // Apply right away: re-posting it would put it
                            // behind a Show that is already queued, and the
                            // window would appear with the previous list.
                            if let Some(webview) = &candidate_webview {
                                webview
                                    .evaluate_script(&format!("updateCandidates({})", candidates))
                                    .unwrap();
                            }
                            candidate_list = Some(candidates);
                        }
                        WindowAction::SetSelection { index } => {
                            if let Some(webview) = &candidate_webview {
                                webview
                                    .evaluate_script(&format!("updateSelection({})", index))
                                    .unwrap();
                            }
                            candidate_selection = Some(index);
                        }
                        WindowAction::SetInputMode(input_method) => {
                            let script = indicator::input_mode_script(&input_method);
                            if let Some(view) = &indicator_webview {
                                view.evaluate_script(&script).unwrap();
                                indicator_theme.apply(view, &AppConfig::read_cached().theme.mode);
                            } else {
                                let hwnd = HWND(candidate_window.hwnd() as *mut std::ffi::c_void);
                                if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                                    return;
                                }
                                if let Err(error) = compositor::transfer(
                                    &mut candidate_webview,
                                    &mut indicator_webview,
                                    &indicator_window,
                                    indicator::HTML,
                                ) {
                                    eprintln!("Cannot show input mode: {error}");
                                    return;
                                }
                            }
                            input_mode = Some(script);
                            indicator_layout.apply(caret, &indicator_window);
                            let _ = unsafe {
                                ShowWindow(
                                    HWND(indicator_hwnd as *mut std::ffi::c_void),
                                    SW_SHOWNOACTIVATE,
                                )
                            };
                            indicator_hide_at = Some(Instant::now() + INDICATOR_DURATION);
                        }
                    }
                }
            },
            _ => (),
        }

        if matches!(*control_flow, ControlFlow::ExitWithCode(_)) {
            return;
        }
        if indicator_hide_at.is_some_and(|deadline| Instant::now() >= deadline) {
            indicator_hide_at = None;
            let _ = unsafe { ShowWindow(HWND(indicator_hwnd as *mut std::ffi::c_void), SW_HIDE) };
        }
        if content_check.should_share(
            Instant::now(),
            || compositor::has_content_window(HWND(candidate_window.hwnd() as _)),
            || compositor::has_content_window(HWND(indicator_hwnd as _)),
        ) {
            indicator_hide_at = None;
            let _ = unsafe { ShowWindow(HWND(indicator_hwnd as _), SW_HIDE) };
            compositor::close_view(candidate_webview.take().unwrap());
            if let Err(error) = compositor::transfer(
                &mut indicator_webview,
                &mut candidate_webview,
                &candidate_window,
                candidate::HTML,
            ) {
                eprintln!("Cannot move the working WebView to the candidate window: {error}");
            }
        }
        *control_flow = match [indicator_hide_at, content_check.deadline]
            .into_iter()
            .flatten()
            .min()
        {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        };
    });
}
