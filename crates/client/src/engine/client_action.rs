use super::input_mode::InputMode;

#[derive(Debug, PartialEq)]
pub enum ClientAction {
    StartComposition,
    EndComposition,
    CancelComposition,

    AppendText(String),
    RequestConversion,
    RemoveText,
    ShrinkText(String),
    CommitCandidate,
    // commit all of the composition as shown, then show the predictions
    // that may follow it
    CommitComposition,
    AcceptPrediction,
    DismissPredictions,
    MagicConvert,
    // AI candidates that arrived for the current composition
    ShowMagicCandidates(Vec<String>),

    SetTextWithType(SetTextType),

    SetSelection(SetSelectionType),

    SetIMEMode(InputMode),
}

impl ClientAction {
    /// Whether the action edits or commits through the converter, which has
    /// to be connected for it.
    pub fn uses_converter(&self) -> bool {
        matches!(
            self,
            ClientAction::AppendText(_)
                | ClientAction::RequestConversion
                | ClientAction::RemoveText
                | ClientAction::ShrinkText(_)
                | ClientAction::CommitCandidate
                | ClientAction::CommitComposition
                | ClientAction::AcceptPrediction
        )
    }
}

#[derive(Debug, PartialEq)]
pub enum SetSelectionType {
    Up,
    Down,
    Number(i32),
}

#[derive(Debug, PartialEq)]
pub enum SetTextType {
    Hiragana,     // F6
    Katakana,     // F7
    HalfKatakana, // F8
    FullLatin,    // F9
    HalfLatin,    // F10
}
