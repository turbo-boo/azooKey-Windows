use shared::proto::{WindowPosition, WindowState};

#[derive(Debug, PartialEq)]
pub enum Indicator {
    Hide,
    Show(String),
}

/// A missing field leaves that part of the window unchanged.
#[derive(Debug, Default)]
pub struct WindowUpdate {
    pub position: Option<WindowPosition>,
    pub candidates: Option<Vec<String>>,
    pub selection: Option<i32>,
    pub visible: Option<bool>,
    pub indicator: Option<Indicator>,
}

impl From<WindowState> for WindowUpdate {
    fn from(state: WindowState) -> Self {
        Self {
            position: state.position,
            candidates: state.visible.then_some(state.candidates),
            selection: state.visible.then_some(state.selection),
            visible: Some(state.visible),
            indicator: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Pending {
    owner: Option<u64>,
    visible: bool,
    update: Option<WindowUpdate>,
}

impl Pending {
    /// Only the first change needs to wake the event loop. Check ownership
    /// on arrival, even when the previous show has not been drawn yet.
    pub fn push(&mut self, sender: Option<u64>, change: WindowUpdate) -> bool {
        if let Some(visible) = change.visible {
            if let Some(sender) = sender {
                if !visible && self.visible && self.owner.is_some_and(|owner| owner != sender) {
                    return false;
                }
                self.owner = Some(sender);
            }
            self.visible = visible;
        }

        let wake = self.update.is_none();
        let pending = self.update.get_or_insert_with(WindowUpdate::default);
        if let Some(position) = change.position {
            pending.position = Some(position);
        }
        if let Some(candidates) = change.candidates {
            pending.candidates = Some(candidates);
        }
        if let Some(selection) = change.selection {
            pending.selection = Some(selection);
        }
        if let Some(visible) = change.visible {
            pending.visible = Some(visible);
            if visible {
                pending.indicator = Some(Indicator::Hide);
            }
        }
        if let Some(indicator) = change.indicator {
            pending.indicator = Some(indicator);
        }
        wake
    }

    pub fn take(&mut self) -> Option<WindowUpdate> {
        self.update.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visibility(visible: bool) -> WindowUpdate {
        WindowUpdate {
            visible: Some(visible),
            ..WindowUpdate::default()
        }
    }

    #[test]
    fn a_late_hide_from_another_application_is_ignored() {
        let mut window = Pending::default();
        assert!(window.push(Some(1), visibility(true)));
        let second = WindowState {
            visible: true,
            candidates: vec!["新しい候補".into()],
            position: Some(WindowPosition {
                left: 80,
                ..WindowPosition::default()
            }),
            ..WindowState::default()
        };
        assert!(!window.push(Some(2), second.into()));
        let late = WindowState {
            position: Some(WindowPosition {
                left: 20,
                ..WindowPosition::default()
            }),
            ..WindowState::default()
        };
        assert!(!window.push(Some(1), late.into()));
        let frame = window.take().unwrap();
        assert_eq!(frame.visible, Some(true));
        assert_eq!(frame.position.unwrap().left, 80);
        assert_eq!(frame.candidates.unwrap(), ["新しい候補"]);
        assert!(window.push(Some(2), visibility(false)));
        assert_eq!(window.take().unwrap().visible, Some(false));
        assert!(window.push(Some(1), visibility(false)));
    }

    #[test]
    fn senders_that_do_not_say_who_they_are_always_apply() {
        let mut window = Pending::default();
        window.push(Some(1), visibility(true));
        window.push(None, visibility(false));
        assert_eq!(window.take().unwrap().visible, Some(false));
        window.push(None, visibility(true));
        window.push(Some(2), visibility(false));
        assert_eq!(window.take().unwrap().visible, Some(true));
    }

    #[test]
    fn a_burst_keeps_the_latest_list_selection_and_last_supplied_caret() {
        let mut window = Pending::default();
        let caret = WindowPosition {
            top: 25,
            left: 50,
            bottom: 45,
            right: 52,
        };
        for index in 0..100 {
            let state = WindowState {
                candidates: vec![format!("候補{index}"), "別候補".into()],
                selection: index % 2,
                visible: true,
                position: (index == 5).then_some(caret),
            };
            assert_eq!(window.push(Some(1), state.into()), index == 0);
        }
        let frame = window.take().unwrap();
        assert_eq!(frame.candidates.unwrap(), ["候補99", "別候補"]);
        assert_eq!(frame.position, Some(caret));
        assert_eq!(frame.selection, Some(1));
        assert_eq!(frame.visible, Some(true));
        assert!(window.take().is_none());
        assert!(window.push(Some(1), visibility(false)));
        assert_eq!(window.take().unwrap().visible, Some(false));
    }

    #[test]
    fn mode_changes_and_partial_updates_keep_their_order() {
        let mut window = Pending::default();
        let mode = || WindowUpdate {
            indicator: Some(Indicator::Show("あ".into())),
            ..WindowUpdate::default()
        };
        window.push(None, mode());
        window.push(None, visibility(true));
        window.push(
            None,
            WindowUpdate {
                selection: Some(2),
                ..WindowUpdate::default()
            },
        );
        let frame = window.take().unwrap();
        assert_eq!(frame.indicator, Some(Indicator::Hide));
        assert_eq!(frame.selection, Some(2));
        window.push(None, visibility(false));
        window.push(None, mode());
        let frame = window.take().unwrap();
        assert_eq!(frame.visible, Some(false));
        assert_eq!(frame.indicator, Some(Indicator::Show("あ".into())));
    }
}
