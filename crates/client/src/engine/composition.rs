use crate::{
    engine::user_action::UserAction,
    extension::VKeyExt as _,
    tsf::{
        edit_session::IfRefused,
        factory::{TextServiceFactory, TextServiceFactory_Impl},
    },
};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    client_action::{ClientAction, SetSelectionType, SetTextType},
    full_width::{to_fullwidth, to_fullwidth_latin, to_halfwidth},
    input_mode::InputMode,
    ipc_service::{
        converter_budget, is_composition_lost, magic_convert_in_background, Candidates,
        IPCService, PredictionCandidates,
    },
    state::IMEState,
    text_util::{to_half_katakana, to_katakana},
    user_action::{consume_translation, Function, Navigation},
};
use shared::AppConfig;
use windows::core::{IUnknown, Interface};
use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_MENU, VK_RCONTROL, VK_RMENU,
        },
        TextServices::{
            ITfComposition, ITfCompositionSink_Impl, ITfContext, GUID_PROP_ATTRIBUTE,
        },
    },
};

use anyhow::{Context as _, Result};

#[derive(Default, Clone, PartialEq, Debug)]
pub enum CompositionState {
    #[default]
    None,
    Composing,
    Previewing,
    Selecting,
}

#[derive(Default, Clone, Debug)]
pub struct Composition {
    pub preview: String, // text to be previewed
    pub suffix: String,  // text to be appended after preview
    // the converter's input units (ComposingText.input_text), for F9/F10
    pub raw_input: String,
    pub raw_hiragana: String,

    pub corresponding_count: i32, // corresponding count of the preview

    pub selection_index: i32,
    pub candidates: Candidates,
    pub should_learn_candidate: bool,

    pub state: CompositionState,
    pub tip_composition: Option<ITfComposition>,
    // ComposingText.composition_id of the converter's composition holding
    // raw_input; None when the converter's content is not known to match
    // (no composition yet, or after a failure): the next edit gives the
    // converter raw_input back first (BeginComposition)
    pub composition_id: Option<u64>,
    // the AI conversion whose result the composition is waiting for
    pub magic_request: Option<MagicRequest>,
}

impl Composition {
    /// Composing and Previewing show text in a TSF composition; without one
    /// there is nothing left to edit.
    fn lost_tip_composition(&self) -> bool {
        self.tip_composition.is_none()
            && matches!(
                self.state,
                CompositionState::Composing | CompositionState::Previewing
            )
    }

    /// Forgets the composition's text, candidates and pending AI request.
    /// The TSF composition is left to the edit sessions that manage it.
    pub fn reset(&mut self) {
        let tip_composition = self.tip_composition.take();
        *self = Composition {
            tip_composition,
            ..Composition::default()
        };
    }
}

/// An AI conversion running in the background for the text `source`.
#[derive(Clone, Debug, PartialEq)]
pub struct MagicRequest {
    id: u64,
    source: String,
}

/// Whether [`TextServiceFactory::deliver_magic_results`] could take the
/// queued results.
#[derive(Debug, PartialEq)]
pub enum Delivery {
    Done,
    /// The text service is in use; the results are still queued.
    Busy,
}

#[derive(Debug)]
pub struct MagicResult {
    request: MagicRequest,
    candidates: Result<Vec<String>>,
}

static NEXT_MAGIC_REQUEST: AtomicU64 = AtomicU64::new(0);

/// The text sent for AI conversion: what the composition currently shows.
fn magic_source(preview: &str, suffix: &str, raw_hiragana: &str) -> String {
    if preview.is_empty() {
        raw_hiragana.to_string()
    } else {
        format!("{preview}{suffix}")
    }
}

/// Whether the composition still waits for `request`: the user may have typed,
/// committed or pressed F5 again while the AI conversion was running.
fn magic_result_is_current(composition: &Composition, request: &MagicRequest) -> bool {
    composition.state != CompositionState::None
        && composition.magic_request.as_ref() == Some(request)
        && magic_source(
            &composition.preview,
            &composition.suffix,
            &composition.raw_hiragana,
        ) == request.source
}

/// The AI conversion still awaited after a key produced `actions`. Any handled
/// key (typing, Backspace, Escape, commit, selection) withdraws the pending
/// request, so its result cannot rewrite a composition the user has since
/// edited or replaced, even one showing the same text. Keys that produce no
/// action keep it; MagicConvert then sets a new one.
fn pending_magic_request(
    current: &Option<MagicRequest>,
    actions: &[ClientAction],
) -> Option<MagicRequest> {
    if actions.is_empty() {
        current.clone()
    } else {
        None
    }
}

impl ITfCompositionSink_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn OnCompositionTerminated(
        &self,
        ecwrite: u32,
        pcomposition: Option<&ITfComposition>,
    ) -> Result<()> {
        // if user clicked outside the composition, the composition will be terminated
        tracing::debug!("OnCompositionTerminated");

        // TSF already ended the composition and lends its write cookie here;
        // a new edit session cannot be requested from inside this one. Clear
        // the marking through the composition's own document: the text
        // service's context follows the last key and can be another one.
        if let Some(composition) = pcomposition {
            let cleared = unsafe {
                composition.GetRange().and_then(|range| {
                    range
                        .GetContext()?
                        .GetProperty(&GUID_PROP_ATTRIBUTE)?
                        .Clear(ecwrite, &range)
                })
            };
            if let Err(error) = cleared {
                tracing::warn!("Failed to clear the terminated composition's marking: {error:?}");
            }
        }

        // The composition is gone whatever happened above: forget it and
        // reset the engine, which needs neither the document nor the server.
        {
            let text_service = self.borrow()?;
            let current = text_service.borrow_composition()?;
            let ours = match (current.tip_composition.as_ref(), pcomposition) {
                (Some(tip), Some(terminated)) => same_object(tip, terminated),
                // already let go of; reset only an engine left composing
                (None, Some(_)) => current.lost_tip_composition(),
                (_, None) => true,
            };
            if !ours {
                // not the composition the engine is editing
                return Ok(());
            }
        }

        self.forget_composition()
    }
}

/// Whether `a` and `b` are the same COM object. Interface pointers identify
/// an object only through IUnknown; if that cannot be queried, they are
/// taken to be the same, which keeps the engine on its current composition.
fn same_object<T: Interface>(a: &T, b: &T) -> bool {
    match (a.cast::<IUnknown>(), b.cast::<IUnknown>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => true,
    }
}

/// Hides the candidates and clears the converter after the TSF composition
/// ended. The engine has already forgotten the composition, so a failure
/// here must not undo that: the window shows candidates of a finished
/// composition at worst, and edit_converter clears the converter again
/// before the next composition uses it.
fn release_ended_composition(ipc_service: &mut IPCService) {
    let results = [
        ipc_service.hide_window(),
        ipc_service.set_candidates(vec![]),
        ipc_service.clear_text(),
    ];
    for error in results.into_iter().filter_map(Result::err) {
        tracing::warn!("Cleanup after the composition ended failed: {error:?}");
    }
}

/// Records which composition of the converter `candidates` came from and
/// its input, which is kept once, in `raw_input`.
fn adopt(
    composition_id: &mut Option<u64>,
    raw_input: &mut String,
    mut candidates: Candidates,
) -> Candidates {
    *composition_id = Some(candidates.composition_id);
    *raw_input = std::mem::take(&mut candidates.input_text);
    candidates
}

/// Gives the converter this composition's input `raw_input` back as a new
/// composition, without converting it. The converter does not hold it: it
/// was never told (no id yet), another connection took the converter over,
/// or the server restarted. `context` is the text before the composition.
fn restore_converter(
    ipc_service: &mut IPCService,
    composition_id: &mut Option<u64>,
    raw_input: &str,
    context: &dyn Fn() -> String,
) -> Result<u64> {
    let id = ipc_service
        .begin_composition(context(), raw_input.to_string(), false)?
        .composition_id;
    *composition_id = Some(id);
    Ok(id)
}

/// Applies `edit` to the converter's copy of this composition. Every edit
/// names the composition, so the server refuses it when it does not hold
/// that one any more; the input is then restored and the edit applied once
/// more, to the text the user typed rather than to an empty or foreign one.
fn edit_converter(
    ipc_service: &mut IPCService,
    composition_id: &mut Option<u64>,
    raw_input: &mut String,
    context: impl Fn() -> String,
    mut edit: impl FnMut(&mut IPCService, u64) -> Result<Candidates>,
) -> Result<Candidates> {
    let id = match *composition_id {
        Some(id) => id,
        None => restore_converter(ipc_service, composition_id, raw_input, &context)?,
    };
    let candidates = match edit(ipc_service, id) {
        Err(error) if is_composition_lost(&error) => {
            tracing::warn!("The converter lost the composition; restoring its input");
            let id = restore_converter(ipc_service, composition_id, raw_input, &context)?;
            edit(ipc_service, id)?
        }
        result => result?,
    };
    Ok(adopt(composition_id, raw_input, candidates))
}

/// Types `text` into the composition. A composition the converter does not
/// hold (a new one, or one it lost) is started with all of its input in a
/// single call.
fn append_to_converter(
    ipc_service: &mut IPCService,
    composition_id: &mut Option<u64>,
    raw_input: &mut String,
    context: impl Fn() -> String,
    text: &str,
) -> Result<Candidates> {
    if let Some(id) = *composition_id {
        match ipc_service.append_text(id, text.to_string()) {
            Ok(candidates) => return Ok(adopt(composition_id, raw_input, candidates)),
            Err(error) if is_composition_lost(&error) => {
                tracing::warn!("The converter lost the composition; restoring its input");
            }
            Err(error) => return Err(error),
        }
    }
    let input = format!("{raw_input}{text}");
    let candidates = ipc_service.begin_composition(context(), input, true)?;
    Ok(adopt(composition_id, raw_input, candidates))
}

/// The candidate shown for a part of the composition: what the user saw,
/// how many input units it stands for, and the converter's id for it.
struct ShownCandidate {
    text: String,
    count: i32,
    id: i32,
}

fn shown_candidate(candidates: &Candidates, index: i32) -> Option<ShownCandidate> {
    let (text, _, count) = candidate_parts(candidates, index)?;
    let id = *candidates.candidate_ids.get(usize::try_from(index).ok()?)?;
    Some(ShownCandidate { text, count, id })
}

/// The id of the candidate in `candidates` that shows `shown`'s text for as
/// many input units: the ids of a composition the converter lost do not
/// apply to the one restored in its place.
fn matching_candidate(candidates: &Candidates, shown: &ShownCandidate) -> Option<i32> {
    (0..candidates.texts.len())
        .filter_map(|index| i32::try_from(index).ok())
        .find(|&index| {
            candidate_parts(candidates, index)
                .is_some_and(|(text, _, count)| text == shown.text && count == shown.count)
        })
        .and_then(|index| candidates.candidate_ids.get(index as usize).copied())
        .filter(|id| *id >= 0)
}

/// After the converter lost the composition: restores its input and finds
/// the candidate the user chose among the restored composition's.
fn restore_candidate(
    ipc_service: &mut IPCService,
    composition_id: &mut Option<u64>,
    raw_input: &str,
    context: &dyn Fn() -> String,
    shown: &ShownCandidate,
) -> Result<(u64, Option<i32>)> {
    let id = restore_converter(ipc_service, composition_id, raw_input, context)?;
    let converted = ipc_service.request_conversion(id)?;
    Ok((id, matching_candidate(&converted, shown)))
}

/// Learns `shown` for the start of the composition, which goes on.
fn commit_to_converter(
    ipc_service: &mut IPCService,
    composition_id: &mut Option<u64>,
    raw_input: &str,
    context: impl Fn() -> String,
    shown: &ShownCandidate,
) -> Result<()> {
    if let Some(id) = *composition_id {
        match ipc_service.commit_candidate(id, shown.id) {
            Ok(()) => return Ok(()),
            Err(error) if is_composition_lost(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let (id, found) = restore_candidate(ipc_service, composition_id, raw_input, &context, shown)?;
    if let Some(found) = found {
        ipc_service.commit_candidate(id, found)?;
    }
    Ok(())
}

/// Ends the converter's composition after the whole of it was committed,
/// learning `learnt` if given, and returns the predictions that may follow
/// it. Without anything to learn nothing is sent: the next composition
/// starts the converter over anyway.
fn finish_converter(
    ipc_service: &mut IPCService,
    composition_id: &mut Option<u64>,
    raw_input: &str,
    context: impl Fn() -> String,
    learnt: Option<&ShownCandidate>,
) -> Result<PredictionCandidates> {
    let Some(shown) = learnt else {
        return Ok(PredictionCandidates::default());
    };
    if let Some(id) = *composition_id {
        match ipc_service.finish_composition(id, shown.id, true) {
            Ok(predictions) => return Ok(predictions),
            Err(error) if is_composition_lost(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let (id, found) = restore_candidate(ipc_service, composition_id, raw_input, &context, shown)?;
    ipc_service.finish_composition(id, found.unwrap_or(-1), found.is_some())
}

/// What a key that steps into the candidates does: move to the next one in
/// the list already on screen, or ask for conversion. A list is shown only
/// for converted candidates; one without a second candidate has nowhere to
/// move, and conversion may find more.
fn conversion_key_action(candidates: &Candidates) -> ClientAction {
    if candidates.is_converted && candidates.texts.len() > 1 {
        ClientAction::SetSelection(SetSelectionType::Down)
    } else {
        ClientAction::RequestConversion
    }
}

fn candidate_is_learnable(candidates: &Candidates, index: usize) -> bool {
    candidates.is_converted
        && candidates
            .candidate_ids
            .get(index)
            .is_some_and(|id| *id >= 0)
}

fn candidate_parts(candidates: &Candidates, index: i32) -> Option<(String, String, i32)> {
    let index = usize::try_from(index).ok()?;
    Some((
        candidates.texts.get(index)?.clone(),
        candidates.sub_texts.get(index)?.clone(),
        *candidates.corresponding_count.get(index)?,
    ))
}

/// What the composition shows after Backspace, given the fresh candidate list
/// returned by the converter. Always starts from the first candidate and falls
/// back to the remaining hiragana when there is none.
#[derive(Debug, PartialEq)]
struct RemovedTextView {
    text: String,
    sub_text: String,
    corresponding_count: i32,
    learnable: bool,
    show_candidates: bool,
}

fn view_after_remove(candidates: &Candidates) -> RemovedTextView {
    match candidate_parts(candidates, 0) {
        Some((text, sub_text, corresponding_count)) => RemovedTextView {
            text,
            sub_text,
            corresponding_count,
            learnable: candidate_is_learnable(candidates, 0),
            show_candidates: candidates.is_converted,
        },
        // the hiragana stands for the whole remaining input
        None => RemovedTextView {
            text: candidates.hiragana.clone(),
            sub_text: String::new(),
            corresponding_count: candidates.input_count,
            learnable: false,
            show_candidates: false,
        },
    }
}

fn next_selection_index(
    candidate_count: usize,
    current: i32,
    selection: &SetSelectionType,
) -> Option<i32> {
    if candidate_count == 0 {
        return None;
    }
    let last = i32::try_from(candidate_count - 1).ok()?;
    Some(match selection {
        SetSelectionType::Up => (current - 1).clamp(0, last),
        SetSelectionType::Down => (current + 1).clamp(0, last),
        SetSelectionType::Number(number) => (*number).clamp(0, last),
    })
}

fn is_ctrl_pressed() -> bool {
    VK_CONTROL.is_pressed() || VK_LCONTROL.is_pressed() || VK_RCONTROL.is_pressed()
}

fn is_alt_backquote_key(wparam: WPARAM, lparam: LPARAM, alt_pressed: bool) -> bool {
    const VK_OEM_3: usize = 0xC0;
    const SCAN_CODE_BACKQUOTE: usize = 0x29;
    const ALT_CONTEXT_BIT: usize = 0x2000_0000;

    let alt_context = ((lparam.0 as usize) & ALT_CONTEXT_BIT) != 0;
    let scan_code = ((lparam.0 as usize) >> 16) & 0xFF;
    let is_backquote = wparam.0 == VK_OEM_3 || scan_code == SCAN_CODE_BACKQUOTE;
    (alt_pressed || alt_context) && is_backquote
}

pub(crate) fn ctrl_space_shortcut_enabled(wparam: WPARAM) -> bool {
    if !is_ctrl_pressed() || wparam.0 != 0x20 {
        return false;
    }
    AppConfig::read_cached().shortcuts.ctrl_space_toggle
}

impl TextServiceFactory {
    #[tracing::instrument]
    pub fn has_active_composition(&self) -> Result<bool> {
        let text_service = self.borrow()?;
        let active = {
            let composition = text_service.borrow_composition()?;
            composition.state != CompositionState::None
        };
        Ok(active)
    }

    pub fn process_key(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<Option<(Vec<ClientAction>, CompositionState)>> {
        if context.is_none() {
            return Ok(None);
        };
        let _budget = converter_budget();

        // Without the server nothing can be converted; let the key reach the
        // app. An active composition is committed first (handle_key), so a
        // key needs OnKeyDown then.
        if let Err(error) = IMEState::ipc_service() {
            tracing::debug!("Passing key through, IPC service unavailable: {error:?}");
            let commit = self.has_active_composition()?;
            return Ok(commit.then(|| (vec![ClientAction::EndComposition], CompositionState::None)));
        }

        let ctrl_pressed = is_ctrl_pressed();
        let ctrl_space = ctrl_pressed && wparam.0 == 0x20;
        let alt_pressed = VK_MENU.is_pressed() || VK_LMENU.is_pressed() || VK_RMENU.is_pressed();
        let alt_backquote = !ctrl_pressed && is_alt_backquote_key(wparam, lparam, alt_pressed);

        if ctrl_space || alt_backquote {
            let config = AppConfig::read_cached();
            let shortcuts = &config.shortcuts;
            if ctrl_space && !shortcuts.ctrl_space_toggle {
                return Ok(None);
            }
            if alt_backquote && !shortcuts.alt_backquote_toggle {
                return Ok(None);
            }
        }

        // Other Ctrl shortcuts are passed back to the application. key_event_sink
        // cancels an active composition first.
        if ctrl_pressed && !ctrl_space {
            return Ok(None);
        }

        #[allow(clippy::let_and_return)]
        let (mut composition, mode) = {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?.clone();
            let mode = IMEState::get()?.input_mode.clone();
            (composition, mode)
        };
        // handle_key ends a composition of another document before it
        // handles the key, so classify the key as if none was active
        if let Some(context) = context {
            if self.composition_in_other_document(context)? {
                composition.reset();
            }
        }

        let action = if ctrl_space || alt_backquote {
            UserAction::ToggleInputMode
        } else {
            UserAction::from_key(wparam, lparam)?
        };

        let explicit_input_mode = match &action {
            UserAction::InputModeOn => Some(InputMode::Kana),
            UserAction::InputModeOff => Some(InputMode::Latin),
            _ => None,
        };
        if let Some(target_mode) = explicit_input_mode {
            let actions = match composition.state {
                CompositionState::None => vec![ClientAction::SetIMEMode(target_mode)],
                CompositionState::Selecting => vec![
                    ClientAction::DismissPredictions,
                    ClientAction::SetIMEMode(target_mode),
                ],
                CompositionState::Composing | CompositionState::Previewing => vec![
                    ClientAction::EndComposition,
                    ClientAction::SetIMEMode(target_mode),
                ],
            };
            return Ok(Some((actions, CompositionState::None)));
        }

        let (transition, actions) = match composition.state {
            CompositionState::None => match action {
                UserAction::Input(text) if mode == InputMode::Kana => (
                    CompositionState::Composing,
                    vec![
                        ClientAction::StartComposition,
                        ClientAction::AppendText(text),
                    ],
                ),
                UserAction::Number(number) if mode == InputMode::Kana => (
                    CompositionState::Composing,
                    vec![
                        ClientAction::StartComposition,
                        ClientAction::AppendText(number.to_string()),
                    ],
                ),
                UserAction::ToggleInputMode => (
                    CompositionState::None,
                    vec![match mode {
                        InputMode::Kana => ClientAction::SetIMEMode(InputMode::Latin),
                        InputMode::Latin => ClientAction::SetIMEMode(InputMode::Kana),
                    }],
                ),
                _ => {
                    return Ok(None);
                }
            },
            CompositionState::Composing => match action {
                UserAction::Input(text) => (
                    CompositionState::Composing,
                    vec![ClientAction::AppendText(text)],
                ),
                UserAction::Number(number) => (
                    CompositionState::Composing,
                    vec![ClientAction::AppendText(number.to_string())],
                ),
                UserAction::Backspace => (
                    CompositionState::Composing,
                    vec![ClientAction::RemoveText],
                ),
                UserAction::Enter => {
                    if composition.suffix.is_empty() {
                        (CompositionState::None, vec![ClientAction::CommitComposition])
                    } else {
                        (
                            CompositionState::Composing,
                            vec![
                                ClientAction::CommitCandidate,
                                ClientAction::ShrinkText("".to_string()),
                            ],
                        )
                    }
                }
                UserAction::Escape => (
                    CompositionState::None,
                    vec![ClientAction::CancelComposition],
                ),
                UserAction::Navigation(direction) => match direction {
                    // azooKey-Desktop consumes Left/Right while composing; the
                    // caret stays at the end of the composition.
                    Navigation::Right | Navigation::Left => (CompositionState::Composing, vec![]),
                    Navigation::Up => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Up)],
                    ),
                    // Live conversion shows the candidates with the first one
                    // selected, so Down moves to the second one in that list,
                    // as Up already moves within it. Without a list to move
                    // in, Down converts like Space.
                    Navigation::Down => (
                        CompositionState::Previewing,
                        vec![conversion_key_action(&composition.candidates)],
                    ),
                },
                UserAction::ToggleInputMode => (
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Latin),
                    ],
                ),
                // As in azooKey-Desktop, the first Space/Tab always asks for
                // conversion: live-converted text was produced without rich
                // candidates, so the candidate list is generated afresh.
                UserAction::Space | UserAction::Tab => (
                    CompositionState::Previewing,
                    vec![ClientAction::RequestConversion],
                ),
                UserAction::Function(key) => match key {
                    Function::Five => (
                        CompositionState::Previewing,
                        vec![ClientAction::MagicConvert],
                    ),
                    Function::Six => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::Hiragana)],
                    ),
                    Function::Seven => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::Katakana)],
                    ),
                    Function::Eight => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::HalfKatakana)],
                    ),
                    Function::Nine => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::FullLatin)],
                    ),
                    Function::Ten => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::HalfLatin)],
                    ),
                },
                _ => {
                    return Ok(None);
                }
            },
            CompositionState::Previewing => match action {
                UserAction::Input(text) => (
                    CompositionState::Composing,
                    vec![
                        ClientAction::CommitCandidate,
                        ClientAction::ShrinkText(text),
                    ],
                ),
                UserAction::Number(number) => (
                    CompositionState::Composing,
                    vec![
                        ClientAction::CommitCandidate,
                        ClientAction::ShrinkText(number.to_string()),
                    ],
                ),
                UserAction::Backspace => (
                    CompositionState::Composing,
                    vec![ClientAction::RemoveText],
                ),
                UserAction::Enter => {
                    if composition.suffix.is_empty() {
                        (CompositionState::None, vec![ClientAction::CommitComposition])
                    } else {
                        (
                            CompositionState::Composing,
                            vec![
                                ClientAction::CommitCandidate,
                                ClientAction::ShrinkText("".to_string()),
                            ],
                        )
                    }
                }
                UserAction::Escape => (
                    CompositionState::None,
                    vec![ClientAction::CancelComposition],
                ),
                UserAction::Navigation(direction) => match direction {
                    // consumed without moving, as in Composing
                    Navigation::Right | Navigation::Left => (CompositionState::Previewing, vec![]),
                    Navigation::Up => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Up)],
                    ),
                    Navigation::Down => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Down)],
                    ),
                },
                UserAction::ToggleInputMode => (
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Latin),
                    ],
                ),
                UserAction::Space | UserAction::Tab => (
                    CompositionState::Previewing,
                    vec![conversion_key_action(&composition.candidates)],
                ),
                UserAction::Function(key) => match key {
                    Function::Five => (
                        CompositionState::Previewing,
                        vec![ClientAction::MagicConvert],
                    ),
                    Function::Six => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::Hiragana)],
                    ),
                    Function::Seven => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::Katakana)],
                    ),
                    Function::Eight => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::HalfKatakana)],
                    ),
                    Function::Nine => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::FullLatin)],
                    ),
                    Function::Ten => (
                        CompositionState::Previewing,
                        vec![ClientAction::SetTextWithType(SetTextType::HalfLatin)],
                    ),
                },
                _ => {
                    return Ok(None);
                }
            },
            CompositionState::Selecting => match action {
                UserAction::Input(text) if mode == InputMode::Kana => (
                    CompositionState::Composing,
                    vec![
                        ClientAction::DismissPredictions,
                        ClientAction::StartComposition,
                        ClientAction::AppendText(text),
                    ],
                ),
                UserAction::Number(number) if mode == InputMode::Kana => (
                    CompositionState::Composing,
                    vec![
                        ClientAction::DismissPredictions,
                        ClientAction::StartComposition,
                        ClientAction::AppendText(number.to_string()),
                    ],
                ),
                UserAction::Enter => (
                    CompositionState::Selecting,
                    vec![ClientAction::AcceptPrediction],
                ),
                UserAction::Space | UserAction::Tab => (
                    CompositionState::Selecting,
                    vec![ClientAction::SetSelection(SetSelectionType::Down)],
                ),
                UserAction::Navigation(Navigation::Up) => (
                    CompositionState::Selecting,
                    vec![ClientAction::SetSelection(SetSelectionType::Up)],
                ),
                UserAction::Navigation(Navigation::Down) => (
                    CompositionState::Selecting,
                    vec![ClientAction::SetSelection(SetSelectionType::Down)],
                ),
                UserAction::Escape | UserAction::Backspace => (
                    CompositionState::None,
                    vec![ClientAction::DismissPredictions],
                ),
                UserAction::ToggleInputMode => (
                    CompositionState::None,
                    vec![
                        ClientAction::DismissPredictions,
                        ClientAction::SetIMEMode(match mode {
                            InputMode::Kana => InputMode::Latin,
                            InputMode::Latin => InputMode::Kana,
                        }),
                    ],
                ),
                _ => {
                    return Ok(None);
                }
            },
        };

        Ok(Some((actions, transition)))
    }

    #[tracing::instrument]
    pub fn handle_key(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<bool> {
        let _budget = converter_budget();
        if let Some(context) = context {
            self.end_composition_in_other_document(context)?;
            self.borrow_mut()?.context = Some(context.clone());
        } else {
            return Ok(false);
        };

        // As in process_key: commit what the composition shows, then let the
        // key reach the application.
        if let Err(error) = IMEState::ipc_service() {
            tracing::debug!("Passing key through, IPC service unavailable: {error:?}");
            if self.has_active_composition()? {
                self.end_composition_without_converter(false)?;
            }
            return Ok(false);
        }

        if let Some((actions, transition)) = self.process_key(context, wparam, lparam)? {
            consume_translation(wparam, lparam);
            self.handle_action(&actions, transition)?;
        } else {
            return Ok(false);
        }

        Ok(true)
    }

    /// Whether the engine's TSF composition lives in another document than
    /// `context`. After a focus change the end of the old composition may be
    /// queued until its document can be locked, while keys already arrive in
    /// the new document.
    fn composition_in_other_document(&self, context: &ITfContext) -> Result<bool> {
        let tip_composition = self.borrow()?.borrow_composition()?.tip_composition.clone();
        let Some(tip_composition) = tip_composition else {
            return Ok(false);
        };
        let owner = unsafe {
            tip_composition
                .GetRange()
                .and_then(|range| range.GetContext())
        };
        Ok(match owner {
            Ok(owner) => !same_object(&owner, context),
            // the composition has ended
            Err(_) => true,
        })
    }

    /// Ends a composition of another document before a key in `context` is
    /// handled, so the key cannot edit it: its text is committed there, or,
    /// if that document cannot be edited now, the engine lets go of it.
    fn end_composition_in_other_document(&self, context: &ITfContext) -> Result<()> {
        if !self.composition_in_other_document(context)? {
            return Ok(());
        }
        if let Err(error) = self.end_composition() {
            tracing::warn!("Cannot end the composition in the other document: {error:?}");
        }
        self.forget_composition()
    }

    /// Ends the composition while the converter is unavailable: commits what
    /// it shows, or removes it first if `remove`, and resets the engine.
    fn end_composition_without_converter(&self, remove: bool) -> Result<()> {
        if remove {
            if let Err(error) = self.set_text("", "") {
                tracing::warn!("Cannot remove the composition's text: {error:?}");
            }
        }
        if let Err(error) = self.end_composition() {
            tracing::warn!("Cannot end the composition: {error:?}");
        }
        self.forget_composition()
    }

    /// Forgets the TSF composition and resets the engine. The candidate
    /// window and the converter are cleaned up through the existing
    /// connection only: connecting here could stall the application, and
    /// without a connection there is nothing to clean up.
    fn forget_composition(&self) -> Result<()> {
        {
            let text_service = self.borrow()?;
            let mut composition = text_service.borrow_mut_composition()?;
            composition.tip_composition = None;
            composition.reset();
        }

        let ipc_service = IMEState::get()
            .ok()
            .and_then(|state| state.ipc_service.clone());
        if let Some(mut ipc_service) = ipc_service {
            release_ended_composition(&mut ipc_service);
        }
        Ok(())
    }

/// Applies AI conversion results queued by the background requests.
    /// Runs on the TSF thread, from the text service's message window.
    ///
    /// Applying a result edits the composition, which needs the text
    /// service to itself. If it is in use (the message was dispatched from a
    /// message loop nested in our own work), the results stay queued and
    /// the window tries again shortly: no other message would come for them.
    pub fn deliver_magic_results(&self) -> Delivery {
        let results = match self.borrow_mut() {
            Ok(text_service) => match text_service.message_window.as_ref() {
                Some(window) => window.take_results(),
                None => return Delivery::Done,
            },
            Err(error) => {
                tracing::debug!("Text service in use, delivering AI results later: {error:?}");
                return Delivery::Busy;
            }
        };
        for result in results {
            // The staleness check runs when the edit session does, so a result
            // queued behind the document lock is still checked against the
            // composition it would replace.
            // An AI result that cannot be written into the document is
            // dropped: showing it would let Enter commit text the document
            // never received.
            let applied = self.run_outside_key_event(IfRefused::Skip, move |factory| {
                factory.apply_magic_result(result)
            });
            if let Err(error) = applied {
                tracing::warn!("Failed to show AI conversion candidates: {error:?}");
            }
        }
        Delivery::Done
    }

    fn apply_magic_result(&self, result: MagicResult) -> Result<()> {
        let composition = self.borrow()?.borrow_composition()?.clone();
        if !magic_result_is_current(&composition, &result.request) {
            tracing::debug!("Dropping AI conversion result for an outdated composition");
            return Ok(());
        }

        let converted = match result.candidates {
            Ok(converted) if !converted.is_empty() => converted,
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::warn!("Magic conversion failed: {error:?}");
                return Ok(());
            }
        };
        self.handle_action(
            &[ClientAction::ShowMagicCandidates(converted)],
            composition.state,
        )
    }

    /// Tells the converter the text before the composition, which shows
    /// `shown`, after a prefix was committed into the document. Without it
    /// conversions only use an older context; a lost composition is restored
    /// with the current one by the next edit.
    fn send_context(
        &self,
        ipc_service: &mut IPCService,
        composition_id: &mut Option<u64>,
        shown: &str,
    ) {
        let Some(id) = *composition_id else {
            return;
        };
        if let Err(error) = ipc_service.set_context(id, self.preceding_text(shown)) {
            if is_composition_lost(&error) {
                *composition_id = None;
            }
            tracing::warn!("Cannot send the text before the composition: {error:?}");
        }
    }

    #[tracing::instrument]
    pub fn handle_action(
        &self,
        actions: &[ClientAction],
        transition: CompositionState,
    ) -> Result<()> {
        let _budget = converter_budget();
        #[allow(clippy::let_and_return)]
        let (composition, mode) = {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?.clone();
            let mode = IMEState::get()?.input_mode.clone();
            (composition, mode)
        };

        let mut preview = composition.preview.clone();
        let mut suffix = composition.suffix.clone();
        let mut raw_input = composition.raw_input.clone();
        let mut composition_id = composition.composition_id;
        let mut raw_hiragana = composition.raw_hiragana.clone();
        let mut corresponding_count = composition.corresponding_count.clone();
        let mut candidates = composition.candidates.clone();
        let mut should_learn_candidate = composition.should_learn_candidate;
        let mut selection_index = composition.selection_index;
        let mut magic_request = pending_magic_request(&composition.magic_request, actions);
        let mut ipc_service = match IMEState::ipc_service() {
            Ok(ipc_service) => ipc_service,
            Err(error) => {
                // The composition cannot go on without the converter (e.g. it
                // is paused after a missed deadline): end it the way these
                // actions would, rather than keep one nobody can edit.
                if composition.state != CompositionState::None {
                    let remove = actions.contains(&ClientAction::CancelComposition);
                    self.end_composition_without_converter(remove)?;
                }
                return Err(error);
            }
        };
        let mut transition = transition;

        let applied = (|| -> Result<()> {
            // The text before the composition only changes when a composition
            // starts (BeginComposition carries it) or a prefix is committed
            // (ShrinkText), so it is not read on every keystroke.
            for action in actions {
                match action {
                    ClientAction::StartComposition => {
                        self.start_composition()?;
                        self.update_pos()?;
                    }
                    ClientAction::EndComposition => {
                        self.end_composition()?;
                        selection_index = 0;
                        corresponding_count = 0;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        composition_id = None;
                        raw_hiragana.clear();
                        candidates = Candidates::default();
                        should_learn_candidate = false;
                        release_ended_composition(&mut ipc_service);
                    }
                    ClientAction::CancelComposition => {
                        // Remove the marked text before ending the TSF composition so
                        // shortcut keys and Escape do not commit a partial conversion.
                        self.set_text("", "")?;
                        self.end_composition()?;

                        selection_index = 0;
                        corresponding_count = 0;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        composition_id = None;
                        raw_hiragana.clear();
                        candidates = Candidates::default();
                        should_learn_candidate = false;
                        transition = CompositionState::None;

                        release_ended_composition(&mut ipc_service);
                        if let Err(error) = ipc_service.clear_post_composition_predictions() {
                            tracing::warn!("Failed to clear prediction state while cancelling: {error:?}");
                        }
                    }
                    ClientAction::AppendText(text) => {
                        let text = match mode {
                            InputMode::Kana => to_fullwidth(text),
                            InputMode::Latin => text.to_string(),
                        };

                        candidates = append_to_converter(
                            &mut ipc_service,
                            &mut composition_id,
                            &mut raw_input,
                            || self.preceding_text(&format!("{preview}{suffix}")),
                            &text,
                        )?;
                        let hiragana = candidates.hiragana.clone();
                        let Some((text, sub_text, count)) =
                            candidate_parts(&candidates, selection_index)
                        else {
                            selection_index = 0;
                            corresponding_count = 0;
                            preview = hiragana.clone();
                            suffix.clear();
                            raw_hiragana = hiragana;
                            should_learn_candidate = false;
                            self.set_text(&preview, "")?;
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                            continue;
                        };

                        corresponding_count = count;
                        preview = text.clone();
                        suffix = sub_text.clone();
                        raw_hiragana = hiragana.clone();
                        should_learn_candidate =
                            candidate_is_learnable(&candidates, selection_index as usize);

                        self.set_text(&text, &sub_text)?;
                        if candidates.is_converted {
                            ipc_service.set_candidates(candidates.texts.clone())?;
                            ipc_service.set_selection(selection_index as i32)?;
                            ipc_service.show_window()?;
                        } else {
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                        }
                    }
                    ClientAction::RequestConversion => {
                        let converted = edit_converter(
                            &mut ipc_service,
                            &mut composition_id,
                            &mut raw_input,
                            || self.preceding_text(&format!("{preview}{suffix}")),
                            |ipc, id| ipc.request_conversion(id),
                        )?;
                        if converted.texts.is_empty() {
                            continue;
                        }

                        candidates = converted;
                        selection_index = 0;
                        let Some((text, sub_text, count)) = candidate_parts(&candidates, 0) else {
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                            continue;
                        };
                        corresponding_count = count;
                        preview = text.clone();
                        suffix = sub_text.clone();
                        if !candidates.hiragana.is_empty() {
                            raw_hiragana = candidates.hiragana.clone();
                        }
                        should_learn_candidate = candidates
                            .candidate_ids
                            .first()
                            .is_some_and(|id| *id >= 0);

                        self.set_text(&text, &sub_text)?;
                        ipc_service.set_candidates(candidates.texts.clone())?;
                        ipc_service.set_selection(0)?;
                        ipc_service.show_window()?;
                        transition = CompositionState::Previewing;
                    }
                    ClientAction::CommitCandidate => {
                        if should_learn_candidate {
                            if let Some(shown) = shown_candidate(&candidates, selection_index) {
                                commit_to_converter(
                                    &mut ipc_service,
                                    &mut composition_id,
                                    &raw_input,
                                    || self.preceding_text(&format!("{preview}{suffix}")),
                                    &shown,
                                )?;
                            }
                        }
                        should_learn_candidate = false;
                    }
                    ClientAction::CommitComposition => {
                        let learnt = should_learn_candidate
                            .then(|| shown_candidate(&candidates, selection_index))
                            .flatten();
                        let finished = finish_converter(
                            &mut ipc_service,
                            &mut composition_id,
                            &raw_input,
                            || self.preceding_text(&format!("{preview}{suffix}")),
                            learnt.as_ref(),
                        );
                        // what the user saw is committed even if it was not learnt
                        self.end_composition()?;
                        selection_index = 0;
                        corresponding_count = 0;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        composition_id = None;
                        raw_hiragana.clear();
                        should_learn_candidate = false;
                        transition = CompositionState::None;

                        let predictions = finished.unwrap_or_else(|error| {
                            tracing::warn!("Failed to learn the committed candidate: {error:?}");
                            PredictionCandidates::default()
                        });
                        if predictions.texts.is_empty() {
                            candidates = Candidates::default();
                            transition = CompositionState::None;
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                        } else {
                            candidates = Candidates {
                                texts: predictions.texts.clone(),
                                sub_texts: vec![String::new(); predictions.texts.len()],
                                hiragana: String::new(),
                                corresponding_count: vec![0; predictions.texts.len()],
                                candidate_ids: predictions.prediction_ids,
                                is_converted: true,
                                ..Candidates::default()
                            };
                            ipc_service.set_candidates(candidates.texts.clone())?;
                            ipc_service.set_selection(0)?;
                            ipc_service.show_window()?;
                            transition = CompositionState::Selecting;
                        }
                    }
                    ClientAction::AcceptPrediction => {
                        let Some(text) = candidates.texts.get(selection_index as usize).cloned() else {
                            transition = CompositionState::None;
                            ipc_service.hide_window()?;
                            continue;
                        };
                        let Some(prediction_id) = candidates.candidate_ids.get(selection_index as usize).copied() else {
                            transition = CompositionState::None;
                            ipc_service.hide_window()?;
                            continue;
                        };

                        self.start_composition()?;
                        self.set_text(&text, "")?;
                        self.update_pos()?;
                        self.end_composition()?;

                        let predictions = match ipc_service.commit_prediction(prediction_id) {
                            Ok(predictions) => predictions,
                            Err(error) => {
                                tracing::warn!("Failed to update post-composition predictions: {error:?}");
                                candidates = Candidates::default();
                                selection_index = 0;
                                ipc_service.hide_window()?;
                                ipc_service.set_candidates(vec![])?;
                                transition = CompositionState::None;
                                continue;
                            }
                        };
                        if predictions.texts.is_empty() {
                            candidates = Candidates::default();
                            selection_index = 0;
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                            transition = CompositionState::None;
                        } else {
                            candidates = Candidates {
                                texts: predictions.texts.clone(),
                                sub_texts: vec![String::new(); predictions.texts.len()],
                                hiragana: String::new(),
                                corresponding_count: vec![0; predictions.texts.len()],
                                candidate_ids: predictions.prediction_ids,
                                is_converted: true,
                                ..Candidates::default()
                            };
                            selection_index = 0;
                            ipc_service.set_candidates(candidates.texts.clone())?;
                            ipc_service.set_selection(0)?;
                            ipc_service.show_window()?;
                            transition = CompositionState::Selecting;
                        }
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        composition_id = None;
                        raw_hiragana.clear();
                        corresponding_count = 0;
                        should_learn_candidate = false;
                    }
                    ClientAction::DismissPredictions => {
                        ipc_service.clear_post_composition_predictions()?;
                        candidates = Candidates::default();
                        selection_index = 0;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        composition_id = None;
                        raw_hiragana.clear();
                        corresponding_count = 0;
                        should_learn_candidate = false;
                        ipc_service.hide_window()?;
                        ipc_service.set_candidates(vec![])?;
                    }
                    ClientAction::MagicConvert => {
                        // The HTTP API can take up to a minute: request it in the
                        // background and show the candidates when they arrive
                        // (ShowMagicCandidates), unless the composition changed.
                        let source = magic_source(&preview, &suffix, &raw_hiragana);
                        let request = MagicRequest {
                            id: NEXT_MAGIC_REQUEST.fetch_add(1, Ordering::Relaxed),
                            source: source.clone(),
                        };
                        let sender = self
                            .borrow()?
                            .message_window
                            .as_ref()
                            .context("message window is not available")?
                            .sender();
                        magic_request = Some(request.clone());
                        magic_convert_in_background(source, move |candidates| {
                            sender.send(MagicResult {
                                request,
                                candidates,
                            })
                        })?;
                    }
                    ClientAction::ShowMagicCandidates(converted) => {
                        magic_request = None;
                        // The AI candidate replaces the whole composition, so it
                        // covers every input unit (not the number of kana).
                        let count = candidates.input_count;
                        candidates = Candidates {
                            texts: converted.clone(),
                            sub_texts: vec![String::new(); converted.len()],
                            hiragana: raw_hiragana.clone(),
                            corresponding_count: vec![count; converted.len()],
                            candidate_ids: vec![],
                            is_converted: true,
                            input_count: count,
                            composition_id: candidates.composition_id,
                            ..Candidates::default()
                        };
                        selection_index = 0;
                        corresponding_count = count;
                        preview = converted.first().cloned().unwrap_or_default();
                        suffix.clear();
                        should_learn_candidate = false;
                        self.set_text(&preview, "")?;
                        ipc_service.set_candidates(candidates.texts.clone())?;
                        ipc_service.set_selection(0)?;
                        ipc_service.show_window()?;
                    }
                    ClientAction::RemoveText => {
                        // The converter may rewrite romaji it keeps into kana
                        // ("sha" -> "し"): only its input says what remains, and
                        // edit_converter takes raw_input from it.
                        candidates = edit_converter(
                            &mut ipc_service,
                            &mut composition_id,
                            &mut raw_input,
                            || self.preceding_text(&format!("{preview}{suffix}")),
                            |ipc, id| ipc.remove_text(id),
                        )?;
                        let hiragana = candidates.hiragana.clone();

                        // The visible candidate can have a different character count
                        // from the converter input. End the composition only after the
                        // converter itself reports that no input remains.
                        if hiragana.is_empty() {
                            self.set_text("", "")?;
                            self.end_composition()?;

                            selection_index = 0;
                            corresponding_count = 0;
                            preview.clear();
                            suffix.clear();
                            raw_input.clear();
                            composition_id = None;
                            raw_hiragana.clear();
                            candidates = Candidates::default();
                            should_learn_candidate = false;
                            transition = CompositionState::None;

                            release_ended_composition(&mut ipc_service);
                            continue;
                        }

                        // The converter returns a fresh candidate list, so the
                        // previous selection index does not apply to it.
                        selection_index = 0;
                        let view = view_after_remove(&candidates);
                        corresponding_count = view.corresponding_count;
                        preview = view.text;
                        suffix = view.sub_text;
                        raw_hiragana = hiragana;
                        should_learn_candidate = view.learnable;

                        self.set_text(&preview, &suffix)?;
                        if view.show_candidates {
                            ipc_service.set_candidates(candidates.texts.clone())?;
                            ipc_service.set_selection(selection_index)?;
                            ipc_service.show_window()?;
                        } else {
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                        }
                    }
                    ClientAction::SetIMEMode(mode) => {
                        // An empty composition only locates the caret for the mode
                        // indicator; the mode must still switch when the document
                        // cannot be edited right now.
                        match self.start_composition() {
                            Ok(()) => {
                                self.update_pos()?;
                                self.end_composition()?;
                            }
                            Err(error) => {
                                tracing::warn!("Cannot locate the caret for the indicator: {error:?}")
                            }
                        }
                        // After the indicator composition: in IMM32 applications
                        // starting one opens the IME again.
                        self.update_open_close(mode);

                        // Hold the process-wide state only for the assignment: the
                        // language bar (GetIcon) and other threads' keys read it
                        // while the COM and IPC calls below run.
                        IMEState::get()?.input_mode = mode.clone();

                        // update the language bar
                        self.update_lang_bar()?;

                        let mode = match mode {
                            InputMode::Latin => "A",
                            InputMode::Kana => "あ",
                        };

                        ipc_service.set_input_mode(mode)?;

                        selection_index = 0;
                        corresponding_count = 0;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        composition_id = None;
                        raw_hiragana.clear();
                        should_learn_candidate = false;
                        // the next composition clears the converter anyway
                        if let Err(error) = ipc_service.clear_text() {
                            tracing::warn!("Failed to clear the converter: {error:?}");
                        }
                    }
                    ClientAction::SetSelection(selection) => {
                        let candidates = {
                            let text_service = self.borrow()?;
                            let composition = text_service.borrow_composition()?.clone();
                            let candidates = composition.candidates.clone();
                            candidates
                        };

                        let texts = candidates.texts.clone();

                        let Some(next_index) =
                            next_selection_index(texts.len(), selection_index, selection)
                        else {
                            selection_index = 0;
                            should_learn_candidate = false;
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                            continue;
                        };
                        selection_index = next_index;

                        ipc_service.set_selection(selection_index)?;
                        if composition.state != CompositionState::Selecting {
                            let Some((text, sub_text, count)) =
                                candidate_parts(&candidates, selection_index)
                            else {
                                should_learn_candidate = false;
                                ipc_service.hide_window()?;
                                ipc_service.set_candidates(vec![])?;
                                continue;
                            };
                            let hiragana = candidates.hiragana.clone();
                            corresponding_count = count;

                            preview = text.clone();
                            suffix = sub_text.clone();
                            raw_hiragana = hiragana.clone();
                            should_learn_candidate =
                                candidate_is_learnable(&candidates, selection_index as usize);

                            self.set_text(&text, &sub_text)?;
                        }
                    }
                    ClientAction::ShrinkText(text) => {
                        let shrunk = edit_converter(
                            &mut ipc_service,
                            &mut composition_id,
                            &mut raw_input,
                            || self.preceding_text(&format!("{preview}{suffix}")),
                            |ipc, id| ipc.shrink_text(id, corresponding_count),
                        )?;
                        let text = match mode {
                            InputMode::Kana => to_fullwidth(text),
                            InputMode::Latin => text.to_string(),
                        };
                        candidates = if text.is_empty() {
                            shrunk
                        } else {
                            append_to_converter(
                                &mut ipc_service,
                                &mut composition_id,
                                &mut raw_input,
                                || self.preceding_text(&format!("{preview}{suffix}")),
                                &text,
                            )?
                        };
                        selection_index = 0;

                        let hiragana = candidates.hiragana.clone();
                        let Some((text, sub_text, count)) =
                            candidate_parts(&candidates, selection_index)
                        else {
                            corresponding_count = 0;
                            let remaining = hiragana.clone();
                            self.shift_start(&preview, &remaining)?;
                            preview = remaining;
                            self.send_context(&mut ipc_service, &mut composition_id, &preview);
                            suffix.clear();
                            raw_hiragana = hiragana;
                            should_learn_candidate = false;
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                            transition = CompositionState::Composing;
                            continue;
                        };
                        self.shift_start(&preview, &text)?;

                        corresponding_count = count;
                        preview = text.clone();
                        self.send_context(&mut ipc_service, &mut composition_id, &preview);
                        suffix = sub_text.clone();
                        raw_hiragana = hiragana.clone();
                        should_learn_candidate =
                            candidate_is_learnable(&candidates, selection_index as usize);

                        if candidates.is_converted {
                            ipc_service.set_candidates(candidates.texts.clone())?;
                            ipc_service.set_selection(selection_index as i32)?;
                            ipc_service.show_window()?;
                        } else {
                            ipc_service.hide_window()?;
                            ipc_service.set_candidates(vec![])?;
                        }
                        self.update_pos()?;

                        transition = CompositionState::Composing;
                    }
                    ClientAction::SetTextWithType(set_type) => {
                        let text = match set_type {
                            SetTextType::Hiragana => raw_hiragana.clone(),
                            SetTextType::Katakana => to_katakana(&raw_hiragana),
                            SetTextType::HalfKatakana => to_half_katakana(&raw_hiragana),
                            // the converter holds kana-mode symbols in their
                            // Japanese form ("ー"); F9 shows the ASCII key's
                            SetTextType::FullLatin => to_fullwidth_latin(&to_halfwidth(&raw_input)),
                            SetTextType::HalfLatin => to_halfwidth(&raw_input),
                        };

                        // The displayed text now stands for the whole composition;
                        // keep preview/suffix and the commit range in sync so the
                        // next key commits exactly what is shown.
                        preview = text;
                        suffix.clear();
                        corresponding_count = candidates.input_count;
                        should_learn_candidate = false;
                        self.set_text(&preview, "")?;
                    }
                }
            }
            Ok(())
        })();

        let text_service = self.borrow()?;
        let mut composition = text_service.borrow_mut_composition()?;

        if let Err(error) = applied {
            // The actions stopped part way. The converter may have applied
            // an edit whose result was never shown: replay the known input
            // before the next edit. A TSF composition that already ended
            // cannot be continued: forget it instead of composing without it.
            composition.composition_id = None;
            if composition.lost_tip_composition() {
                composition.reset();
                drop(composition);
                drop(text_service);
                release_ended_composition(&mut ipc_service);
            }
            return Err(error);
        }

        composition.preview = preview.clone();
        composition.state = transition;
        composition.selection_index = selection_index;
        composition.raw_input = raw_input.clone();
        composition.composition_id = composition_id;
        composition.raw_hiragana = raw_hiragana.clone();
        composition.candidates = candidates;
        composition.should_learn_candidate = should_learn_candidate;
        composition.suffix = suffix.clone();
        composition.corresponding_count = corresponding_count;
        composition.magic_request = magic_request;

        // The application can end the composition while an edit session
        // runs (OnCompositionTerminated), after which the actions continued
        // without one.
        if composition.lost_tip_composition() {
            composition.reset();
            drop(composition);
            drop(text_service);
            release_ended_composition(&mut ipc_service);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        candidate_is_learnable, candidate_parts, conversion_key_action, is_alt_backquote_key,
        magic_result_is_current, matching_candidate, next_selection_index, pending_magic_request,
        shown_candidate, view_after_remove, Composition, CompositionState, MagicRequest,
    };
    use crate::engine::{
        client_action::{ClientAction, SetSelectionType},
        ipc_service::Candidates,
    };
    use windows::Win32::Foundation::{LPARAM, WPARAM};

    #[test]
    fn conversion_key_moves_in_the_shown_list_or_converts() {
        let shown = Candidates {
            texts: vec!["本人".to_string(), "ほんにん".to_string()],
            is_converted: true,
            ..Candidates::default()
        };
        assert_eq!(
            conversion_key_action(&shown),
            ClientAction::SetSelection(SetSelectionType::Down)
        );

        // hiragana only (live conversion off, or after Backspace): no list
        let hiragana = Candidates {
            is_converted: false,
            ..shown.clone()
        };
        assert_eq!(
            conversion_key_action(&hiragana),
            ClientAction::RequestConversion
        );

        // a single candidate has no next one; conversion may find more
        let single = Candidates {
            texts: vec!["本人".to_string()],
            is_converted: true,
            ..Candidates::default()
        };
        assert_eq!(
            conversion_key_action(&single),
            ClientAction::RequestConversion
        );
    }

    #[test]
    fn alt_backquote_accepts_vk_or_scan_code_with_alt_context() {
        const ALT_CONTEXT: isize = 0x2000_0000;
        const BACKQUOTE_SCAN: isize = 0x29 << 16;

        assert!(is_alt_backquote_key(WPARAM(0xC0), LPARAM(ALT_CONTEXT), false));
        assert!(is_alt_backquote_key(
            WPARAM(0),
            LPARAM(ALT_CONTEXT | BACKQUOTE_SCAN),
            false,
        ));
        assert!(!is_alt_backquote_key(WPARAM(0xC0), LPARAM(0), false));
    }

    #[test]
    fn candidate_parts_rejects_missing_or_misaligned_candidates() {
        let empty = Candidates::default();
        assert!(candidate_parts(&empty, 0).is_none());

        let malformed = Candidates {
            texts: vec!["候補".to_string()],
            sub_texts: vec![],
            corresponding_count: vec![1],
            ..Candidates::default()
        };
        assert!(candidate_parts(&malformed, 0).is_none());
        assert!(candidate_parts(&malformed, -1).is_none());
    }

    #[test]
    fn selection_index_is_clamped_and_empty_lists_are_rejected() {
        assert_eq!(next_selection_index(0, 0, &SetSelectionType::Down), None);
        assert_eq!(
            next_selection_index(3, 2, &SetSelectionType::Down),
            Some(2)
        );
        assert_eq!(next_selection_index(3, 0, &SetSelectionType::Up), Some(0));
        assert_eq!(
            next_selection_index(3, 0, &SetSelectionType::Number(99)),
            Some(2)
        );
    }

    #[test]
    fn synthetic_raw_candidate_is_never_learnable() {
        let raw = Candidates {
            texts: vec!["かな".to_string()],
            sub_texts: vec![String::new()],
            hiragana: "かな".to_string(),
            corresponding_count: vec![2],
            candidate_ids: vec![-1],
            is_converted: false,
            input_count: 2,
            input_text: "kana".to_string(),
            composition_id: 1,
        };
        assert!(!candidate_is_learnable(&raw, 0));

        let converted = Candidates {
            is_converted: true,
            candidate_ids: vec![0],
            ..raw
        };
        assert!(candidate_is_learnable(&converted, 0));
    }

    #[test]
    fn backspace_shows_first_candidate_of_the_fresh_list() {
        // After Backspace the server returns only the unconverted text (as
        // azooKey-Desktop does), even if the 3rd candidate was selected before.
        // "kyou": 4 input units for 3 kana
        let after_remove = Candidates {
            texts: vec!["きょう".to_string()],
            sub_texts: vec![String::new()],
            hiragana: "きょう".to_string(),
            corresponding_count: vec![4],
            candidate_ids: vec![-1],
            is_converted: false,
            input_count: 4,
            input_text: "kyou".to_string(),
            composition_id: 1,
        };

        let view = view_after_remove(&after_remove);
        assert_eq!(view.text, "きょう");
        assert_eq!(view.corresponding_count, 4);
        assert!(!view.learnable);
        assert!(!view.show_candidates);
    }

    #[test]
    fn backspace_without_candidates_keeps_remaining_hiragana_visible() {
        // "kyo": 3 input units
        let after_remove = Candidates {
            hiragana: "きょ".to_string(),
            input_count: 3,
            ..Candidates::default()
        };

        let view = view_after_remove(&after_remove);
        assert_eq!(view.text, "きょ");
        assert_eq!(view.sub_text, "");
        // committing it later must consume all of the remaining input
        assert_eq!(view.corresponding_count, 3);
    }

    #[test]
    fn ai_result_applies_only_to_the_composition_that_requested_it() {
        let request = MagicRequest {
            id: 1,
            source: "きょう".to_string(),
        };
        let waiting = Composition {
            raw_hiragana: "きょう".to_string(),
            state: CompositionState::Composing,
            magic_request: Some(request.clone()),
            ..Composition::default()
        };
        assert!(magic_result_is_current(&waiting, &request));

        // typed another character while waiting
        let typed = Composition {
            raw_hiragana: "きょうは".to_string(),
            ..waiting.clone()
        };
        assert!(!magic_result_is_current(&typed, &request));

        // pressed F5 again: only the newer request's result is shown
        let newer = Composition {
            magic_request: Some(MagicRequest { id: 2, ..request.clone() }),
            ..waiting.clone()
        };
        assert!(!magic_result_is_current(&newer, &request));

        // committed or cancelled
        let ended = Composition {
            state: CompositionState::None,
            ..waiting
        };
        assert!(!magic_result_is_current(&ended, &request));
    }

    #[test]
    fn ai_result_is_dropped_after_cancelling_and_retyping_the_same_text() {
        let request = MagicRequest {
            id: 1,
            source: "か".to_string(),
        };
        let waiting = Some(request.clone());

        // F5 on "か", then Escape before the result arrives
        let after_escape =
            pending_magic_request(&waiting, &[ClientAction::CancelComposition]);
        // typing "か" again starts a new composition showing the same text
        let after_retyping = pending_magic_request(
            &after_escape,
            &[
                ClientAction::StartComposition,
                ClientAction::AppendText("k".to_string()),
            ],
        );
        let retyped = Composition {
            raw_hiragana: "か".to_string(),
            state: CompositionState::Composing,
            magic_request: after_retyping,
            ..Composition::default()
        };
        assert!(!magic_result_is_current(&retyped, &request));

        // a key that does nothing (e.g. Left while composing) keeps waiting
        assert_eq!(pending_magic_request(&waiting, &[]), waiting);
    }

    #[test]
    fn a_restored_composition_commits_the_candidate_the_user_saw() {
        let candidates = |texts: &[&str], counts: &[i32], ids: &[i32]| Candidates {
            texts: texts.iter().map(|text| text.to_string()).collect(),
            sub_texts: vec![String::new(); texts.len()],
            corresponding_count: counts.to_vec(),
            candidate_ids: ids.to_vec(),
            is_converted: true,
            ..Candidates::default()
        };
        let before = candidates(&["今日は", "京は"], &[5, 5], &[0, 1]);
        let shown = shown_candidate(&before, 1).unwrap();

        // the restored composition lists the same candidates in another order
        let restored = candidates(&["今日は", "京", "京は"], &[5, 3, 5], &[0, 1, 2]);
        assert_eq!(matching_candidate(&restored, &shown), Some(2));

        // the same text for a different part of the input is another candidate
        let shorter = candidates(&["京は"], &[4], &[0]);
        assert_eq!(matching_candidate(&shorter, &shown), None);

        // the unconverted input has no id to learn
        let raw = Candidates {
            candidate_ids: vec![-1],
            ..candidates(&["京は"], &[5], &[0])
        };
        assert_eq!(matching_candidate(&raw, &shown), None);
    }

    #[test]
    fn composing_without_a_tsf_composition_is_reset() {
        let composing = Composition {
            preview: "かな".to_string(),
            raw_input: "kana".to_string(),
            composition_id: Some(3),
            state: CompositionState::Composing,
            magic_request: Some(MagicRequest {
                id: 1,
                source: "かな".to_string(),
            }),
            ..Composition::default()
        };
        assert!(composing.lost_tip_composition());

        let mut reset = composing;
        reset.reset();
        assert_eq!(reset.state, CompositionState::None);
        assert!(reset.preview.is_empty() && reset.raw_input.is_empty());
        assert_eq!(reset.composition_id, None);
        assert_eq!(reset.magic_request, None);

        // predictions are shown without a TSF composition
        let selecting = Composition {
            state: CompositionState::Selecting,
            ..Composition::default()
        };
        assert!(!selecting.lost_tip_composition());
    }
}
