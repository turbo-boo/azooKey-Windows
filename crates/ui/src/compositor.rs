//! A WebView missing its usual D3D child can stay transparent even when
//! the popup is visible (WebView2Feedback#5348).

use std::time::{Duration, Instant};

use tao::{event_loop::EventLoopProxy, platform::windows::WindowExtWindows, window::Window};
use windows::Win32::{
    Foundation::{BOOL, HWND, LPARAM},
    UI::WindowsAndMessaging::{DestroyWindow, EnumChildWindows, GetClassNameW},
};
use wry::{WebContext, WebView, WebViewBuilder, WebViewExtWindows};

use crate::UserEvent;

pub fn create_view(
    window: &Window,
    context: &mut WebContext,
    proxy: EventLoopProxy<UserEvent>,
    html: &str,
) -> wry::Result<WebView> {
    WebViewBuilder::with_web_context(context)
        .with_transparent(true)
        .with_focused(false)
        .with_ipc_handler(move |message| {
            let event = if message.body() == "ready" {
                UserEvent::IndicatorPageReady
            } else {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(message.body()) else {
                    return;
                };
                match value["type"].as_str() {
                    Some("ready") => UserEvent::CandidatePageReady,
                    Some("resize") => {
                        let Some(height) = value["height"].as_i64() else {
                            return;
                        };
                        UserEvent::UpdateHeight(height as i32)
                    }
                    _ => return,
                }
            };
            let _ = proxy.send_event(event);
        })
        .with_html(html)
        .build(window)
}

// Loading the other page in a working controller avoids creating another
// WebView2 environment synchronously in the UI event loop.
pub fn transfer(
    from: &mut Option<WebView>,
    to: &mut Option<WebView>,
    window: &Window,
    html: &str,
) -> wry::Result<()> {
    let view = from.as_ref().expect("one popup always owns a WebView");
    view.reparent(window.hwnd())?;
    view.load_html(html)?;
    *to = from.take();
    Ok(())
}

pub fn close_view(view: WebView) {
    // Wry removes the parent hook on drop but leaves its container behind.
    let mut container = HWND::default();
    let _ = unsafe { view.controller().ParentWindow(&mut container) };
    drop(view);
    if !container.is_invalid() {
        let _ = unsafe { DestroyWindow(container) };
    }
}

/// Class of the window WebView2 draws a WebView's content into.
const CONTENT_WINDOW_CLASS: &str = "Intermediate D3D Window";

/// How long the candidate window stays shown before its content is checked,
/// so that a WebView built a moment ago has its content window.
const CHECK_DELAY: Duration = Duration::from_millis(400);

/// Whether WebView2's content window is inside `window`.
pub fn has_content_window(window: HWND) -> bool {
    unsafe extern "system" fn visit(child: HWND, found: LPARAM) -> BOOL {
        let mut class = [0u16; 32];
        let len = GetClassNameW(child, &mut class) as usize;
        if class[..len]
            .iter()
            .copied()
            .eq(CONTENT_WINDOW_CLASS.encode_utf16())
        {
            *(found.0 as *mut bool) = true;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut found = false;
    unsafe {
        let _ = EnumChildWindows(
            window,
            Some(visit),
            LPARAM(&mut found as *mut bool as isize),
        );
    }
    found
}

#[derive(Default)]
pub struct ContentCheck {
    pub deadline: Option<Instant>,
}

impl ContentCheck {
    pub fn show(&mut self, now: Instant) {
        self.deadline.get_or_insert(now + CHECK_DELAY);
    }

    pub fn hide(&mut self) {
        self.deadline = None;
    }

    pub fn should_share(
        &mut self,
        now: Instant,
        candidate_draws: impl FnOnce() -> bool,
        indicator_draws: impl FnOnce() -> bool,
    ) -> bool {
        if !self.deadline.is_some_and(|deadline| now >= deadline) {
            return false;
        }
        self.deadline = None;
        // Some renderers use no D3D child in either window.
        !candidate_draws() && indicator_draws()
    }
}

#[cfg(test)]
mod tests {
    use super::{ContentCheck, CHECK_DELAY};
    use std::time::Instant;

    #[test]
    fn typing_does_not_postpone_the_check_and_hiding_cancels_it() {
        let start = Instant::now();
        let mut check = ContentCheck::default();
        check.show(start);
        check.show(start + CHECK_DELAY / 2);
        assert!(!check.should_share(start, || false, || true));
        assert!(check.should_share(start + CHECK_DELAY, || false, || true));
        assert!(!check.should_share(start + CHECK_DELAY, || false, || true));

        check.show(start + CHECK_DELAY);
        check.hide();
        assert!(!check.should_share(start + CHECK_DELAY * 2, || false, || true));
    }

    #[test]
    fn keep_both_views_if_the_list_draws_or_the_renderer_has_no_d3d_windows() {
        let start = Instant::now();
        let mut check = ContentCheck::default();
        for (list, mode) in [(true, true), (true, false), (false, false)] {
            check.show(start);
            assert!(!check.should_share(start + CHECK_DELAY, || list, || mode));
        }
    }
}
