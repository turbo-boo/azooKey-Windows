use super::*;
use shared::proto::{
    window_service_server::WindowService as _, EmptyResponse, SetCandidateRequest,
    SetInputModeRequest, SetPositionRequest, SetSelectionRequest, WindowPosition, WindowState,
    WINDOW_OWNER_METADATA,
};
use tonic::Request;

fn from_owner<T>(owner: &'static str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(WINDOW_OWNER_METADATA, owner.parse().unwrap());
    request
}

#[tokio::test]
async fn window_requests_keep_the_latest_owners_selection_and_caret() {
    let events = EventLoopBuilder::<UserEvent>::with_user_event()
        .with_any_thread(true)
        .build();
    let service = WindowService::new(events.create_proxy());
    let error = service
        .set_window_position(Request::new(SetPositionRequest { position: None }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert!(service.take_update().is_none());

    let caret = WindowPosition {
        left: 50,
        top: 30,
        right: 51,
        bottom: 50,
    };
    service
        .set_window_position(Request::new(SetPositionRequest {
            position: Some(caret.clone()),
        }))
        .await
        .unwrap();
    service
        .set_candidate(Request::new(SetCandidateRequest {
            candidates: vec!["旧".into()],
        }))
        .await
        .unwrap();
    service
        .show_window(from_owner("1", EmptyResponse {}))
        .await
        .unwrap();
    let first = service.take_update().unwrap();
    assert_eq!(first.candidates.unwrap(), ["旧"]);
    assert_eq!(first.position, Some(caret.clone()));
    assert_eq!(first.visible, Some(true));

    service
        .set_window_state(from_owner(
            "2",
            WindowState {
                visible: true,
                candidates: vec!["感じ".into(), "漢字".into()],
                ..Default::default()
            },
        ))
        .await
        .unwrap();
    service
        .set_selection(Request::new(SetSelectionRequest { index: 1 }))
        .await
        .unwrap();
    service
        .hide_window(from_owner("1", EmptyResponse {}))
        .await
        .unwrap();
    let frame = service.take_update().unwrap();
    assert_eq!(frame.visible, Some(true));
    assert_eq!(
        frame.candidates.unwrap()[frame.selection.unwrap() as usize],
        "漢字"
    );
    assert_eq!(frame.position, None);
    assert_eq!(frame.indicator, Some(Indicator::Hide));
    assert!(service.take_update().is_none());

    service
        .hide_window(from_owner("2", EmptyResponse {}))
        .await
        .unwrap();
    service
        .set_input_mode(Request::new(SetInputModeRequest { mode: "あ".into() }))
        .await
        .unwrap();
    let hidden = service.take_update().unwrap();
    assert_eq!(hidden.visible, Some(false));
    assert_eq!(hidden.indicator, Some(Indicator::Show("あ".into())));

    let popup = create_popup(&events, "CandidateLayoutTest").unwrap();
    let layout = WindowLayout {
        width: MIN_CANDIDATE_WIDTH,
        height: 150.0,
        offset_x: CANDIDATE_OFFSET_X,
    };
    let rect = RECT {
        left: caret.left,
        top: caret.top,
        right: caret.right,
        bottom: caret.bottom,
    };
    layout.apply(Some(rect), &popup);
    let position = popup.outer_position().unwrap();
    let size = popup.outer_size();
    let (work, _) = monitor_work_area(rect);
    assert!(position.x >= work.left && position.x + size.width as i32 <= work.right);
    assert!(position.y >= rect.bottom && position.y + size.height as i32 <= work.bottom);
    assert!(!unsafe { IsWindowVisible(HWND(popup.hwnd() as _)) }.as_bool());
}
