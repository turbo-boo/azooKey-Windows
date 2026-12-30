use azookey_server::presentation::{presentation, CompositionEdit, Presentation};
use azookey_server::{PipeConnectInfo, TonicNamedPipeServer};
use tonic::{transport::Server, Request, Response, Status};
use tonic_reflection::server::Builder as ReflectionBuilder;

use shared::proto::azookey_service_server::{AzookeyService, AzookeyServiceServer};
use shared::proto::{
    AppendTextRequest, AppendTextResponse, BeginCompositionRequest, BeginCompositionResponse,
    ClearTextRequest, ClearTextResponse, ComposingText,
    ClearPostCompositionPredictionsRequest, ClearPostCompositionPredictionsResponse,
    CommitPredictionRequest, CommitPredictionResponse, FinishCompositionRequest,
    FinishCompositionResponse, GetPostCompositionPredictionsRequest,
    GetPostCompositionPredictionsResponse, MagicConvertRequest, MagicConvertResponse,
    MoveCursorRequest, MoveCursorResponse, PingRequest, PingResponse, PredictionSuggestion,
    RemoveTextRequest, RemoveTextResponse, RequestConversionRequest, RequestConversionResponse,
    ShrinkTextRequest, ShrinkTextResponse, Suggestion,
};
use shared::{parse_magic_candidates, validate_magic_endpoint_parts, AppConfig};

use std::collections::{hash_map::RandomState, HashSet};
use std::ffi::{c_char, c_int, CStr, CString};
use std::fs::{File, OpenOptions};
use std::hash::BuildHasher;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

const USE_ZENZAI: bool = true;
static LIVE_CONVERSION_ENABLED: AtomicBool = AtomicBool::new(true);
/// Files in the converter's learning directory, see with_learning_lock.
static LEARNING_FILES: OnceLock<LearningFiles> = OnceLock::new();
/// The learning generation (see LearningFiles) this server last wrote or
/// read its learning data at.
static SEEN_GENERATION: Mutex<Option<Vec<u8>>> = Mutex::new(None);

struct LearningFiles {
    lock: PathBuf,
    /// Rewritten after every save or reset, so the servers of the other
    /// sessions know that the files their cached index points into changed.
    generation: PathBuf,
}

/// The converter's current composition (see ComposingText.composition_id).
/// Starts from a random value so a restarted server never repeats the
/// previous instance's identifiers.
static COMPOSITION_ID: LazyLock<AtomicU64> =
    LazyLock::new(|| AtomicU64::new(RandomState::new().hash_one(std::process::id())));

/// The connection (PipeConnectInfo::connection) whose composition the
/// converter holds; 0 for none. See claim_composition.
static COMPOSITION_OWNER: AtomicU64 = AtomicU64::new(0);

struct RawComposingText {
    text: String,
    cursor: i32,
}

#[derive(Debug, Clone)]
#[repr(C)]
struct FFICandidate {
    text: *mut c_char,
    subtext: *mut c_char,
    hiragana: *mut c_char,
    corresponding_count: c_int,
    candidate_index: c_int,
}

unsafe extern "C" {
    fn Initialize(path: *const c_char, use_zenzai: bool);
    fn BenchmarkBackend(directory: *const c_char, model: *const c_char) -> u64;
    fn SetContext(context: *const c_char);
    fn AppendText(input: *const c_char, cursorPtr: *mut c_int) -> *mut c_char;
    fn RemoveText(cursorPtr: *mut c_int) -> *mut c_char;
    fn MoveCursor(offset: c_int, cursorPtr: *mut c_int) -> *mut c_char;
    fn ShrinkText(offset: c_int) -> *mut c_char;
    fn ClearText();
    fn GetInputCount() -> c_int;
    fn GetInputText() -> *mut c_char;
    fn GetLearningMemoryDirectory() -> *mut c_char;
    fn HasUnsavedLearning() -> bool;
    fn ReloadLearningMemory();
    fn GetComposedText(lengthPtr: *mut c_int, requestRichCandidates: bool) -> *mut *mut FFICandidate;
    fn CommitCandidate(candidateIndex: c_int);
    fn FlushLearning();
    fn ResetLearning();
    fn GetPostCompositionPredictions(lengthPtr: *mut c_int) -> *mut *mut FFICandidate;
    fn CommitPrediction(predictionIndex: c_int);
    fn ClearPostCompositionPredictions();
    fn LoadConfig();
    fn FreeString(ptr: *mut c_char);
    fn FreeCandidates(list: *mut *mut FFICandidate, length: c_int);
}

/// Copies a string returned by the converter and releases the original.
unsafe fn take_string(ptr: *mut c_char) -> String {
    let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    FreeString(ptr);
    text
}

/// Keep the first occurrence and its original learning id. The set borrows
/// the converter's strings only until the list is released by the caller.
unsafe fn copy_suggestions(list: *mut *mut FFICandidate, length: c_int) -> Vec<Suggestion> {
    let count = length.max(0) as usize;
    let mut seen = HashSet::with_capacity(count);
    let mut suggestions = Vec::with_capacity(count);
    for index in 0..count {
        let candidate = &**list.add(index);
        let text = CStr::from_ptr(candidate.text);
        if seen.insert(text) {
            suggestions.push(Suggestion {
                text: text.to_string_lossy().into_owned(),
                subtext: CStr::from_ptr(candidate.subtext)
                    .to_string_lossy()
                    .into_owned(),
                corresponding_count: candidate.corresponding_count,
                candidate_id: candidate.candidate_index,
            });
        }
    }
    suggestions
}

fn initialize(path: &str) {
    let directory = unsafe {
        let path = CString::new(path).expect("CString::new failed");
        Initialize(path.as_ptr(), USE_ZENZAI);
        PathBuf::from(take_string(GetLearningMemoryDirectory()))
    };
    let files = LearningFiles {
        lock: directory.join("memory.lock"),
        generation: directory.join("memory.generation"),
    };
    // the converter has just read the learning data
    *lock_ignoring_poison(&SEEN_GENERATION) = std::fs::read(&files.generation).ok();
    let _ = LEARNING_FILES.set(files);
}

fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `update`, a save or reset of the learning data, while holding the
/// learning lock. Every session of the user runs its own server and all of
/// them keep learning in the same directory. Saving reads the stored data,
/// merges into it and replaces the files, so two servers saving at once
/// lose one's learning or mix their files. The lock is waited for on a
/// blocking thread: another session's save must not stop this server's
/// conversions. `update` runs on the converter's thread.
async fn with_learning_lock(update: impl FnOnce()) -> Result<(), Status> {
    let files = LEARNING_FILES
        .get()
        .ok_or_else(|| Status::unavailable("the converter is not initialized"))?;
    let path = files.lock.clone();
    let lock = tokio::task::spawn_blocking(move || -> std::io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        // released when the file is closed
        file.lock()?;
        Ok(file)
    })
    .await
    .map_err(|error| Status::internal(error.to_string()))?;
    let _lock =
        lock.map_err(|error| Status::unavailable(format!("cannot lock the learning data: {error}")))?;
    update();

    let generation = format!(
        "{}-{}",
        std::process::id(),
        RandomState::new().hash_one(std::time::SystemTime::now())
    );
    if let Err(error) = std::fs::write(&files.generation, &generation) {
        eprintln!("Cannot publish the learning data generation: {error}");
    }
    *lock_ignoring_poison(&SEEN_GENERATION) = Some(generation.into_bytes());
    Ok(())
}

/// Drops the converter's cached index of the learning data when another
/// session's server saved or reset it since this server last read it:
/// the index would point into the new files at the wrong places.
fn reload_learning_if_changed() {
    let Some(files) = LEARNING_FILES.get() else {
        return;
    };
    let Ok(current) = std::fs::read(&files.generation) else {
        return;
    };
    let mut seen = lock_ignoring_poison(&SEEN_GENERATION);
    if seen.as_deref() != Some(current.as_slice()) {
        unsafe { ReloadLearningMemory() };
        *seen = Some(current);
    }
}

/// Saves the learning data unless there is nothing new to save. The text
/// service asks for this whenever it is deactivated (an application closes
/// or switches the input method), so the caller does not wait for the save
/// or for another session's server to finish its own.
fn flush_learning_in_background() {
    static PENDING: AtomicBool = AtomicBool::new(false);
    if !unsafe { HasUnsavedLearning() } || PENDING.swap(true, Ordering::Relaxed) {
        return;
    }
    // A current-thread runtime runs the task on the converter's thread.
    tokio::spawn(async {
        if let Err(error) = with_learning_lock(|| unsafe { FlushLearning() }).await {
            eprintln!("Cannot save the learning data: {error}");
        }
        PENDING.store(false, Ordering::Relaxed);
    });
}

/// The text after the last line break of the text before the composition,
/// which is what the converter takes as the composition's context.
fn last_paragraph(context: &str) -> &str {
    context
        .split('\r')
        .filter(|s| !s.is_empty())
        .last()
        .unwrap_or_default()
}

/// The text the converter is given crosses the FFI as a C string, which
/// cannot carry NUL; protobuf strings can.
fn c_string(text: &str) -> Result<CString, Status> {
    CString::new(text).map_err(|_| Status::invalid_argument("text must not contain NUL"))
}

fn add_text(input: &CString) -> RawComposingText {
    unsafe {
        let mut cursor: c_int = 0;

        let result = AppendText(input.as_ptr(), &mut cursor);

        RawComposingText {
            text: take_string(result),
            cursor,
        }
    }
}

fn move_cursor(offset: i32) -> RawComposingText {
    unsafe {
        let mut cursor: c_int = 0;

        let result = MoveCursor(offset, &mut cursor);

        RawComposingText {
            text: take_string(result),
            cursor,
        }
    }
}

fn remove_text() -> RawComposingText {
    unsafe {
        let mut cursor: c_int = 0;

        let result = RemoveText(&mut cursor);

        RawComposingText {
            text: take_string(result),
            cursor,
        }
    }
}

fn clear_text() {
    unsafe {
        ClearText();
    }
    // the converter starts a new composition
    COMPOSITION_ID.fetch_add(1, Ordering::Relaxed);
}

fn caller<T>(request: &Request<T>) -> Result<&PipeConnectInfo, Status> {
    request
        .extensions()
        .get::<PipeConnectInfo>()
        .ok_or_else(|| Status::internal("the connection is not identified"))
}

/// Hands the converter's single composition to the caller before it reads or
/// edits it. Every application's IME and sandboxed processes connect to
/// this server, so a composition started by another connection is discarded
/// first (new composition_id, no predictions, no context): the caller can
/// neither read nor continue another application's input. The previous
/// owner sees the new composition_id in its next response and replays its
/// input.
///
/// A request naming the composition it applies to (COMPOSITION_ID_METADATA)
/// is refused instead when the converter no longer holds that composition
/// for the caller, so it neither edits nor commits the one that replaced it.
fn claim_composition<T>(request: &Request<T>) -> Result<(), Status> {
    let connection = caller(request)?.connection();
    if let Some(expected) = expected_composition(request)? {
        if COMPOSITION_OWNER.load(Ordering::Relaxed) != connection
            || COMPOSITION_ID.load(Ordering::Relaxed) != expected
        {
            return Err(Status::aborted("the composition changed"));
        }
        return Ok(());
    }
    take_composition(connection);
    Ok(())
}

fn take_composition(connection: u64) {
    if COMPOSITION_OWNER.swap(connection, Ordering::Relaxed) != connection {
        clear_text();
        clear_post_composition_predictions();
        unsafe { SetContext(c"".as_ptr()) };
    }
}

fn expected_composition<T>(request: &Request<T>) -> Result<Option<u64>, Status> {
    let Some(value) = request
        .metadata()
        .get(shared::proto::COMPOSITION_ID_METADATA)
    else {
        return Ok(None);
    };
    value
        .to_str()
        .ok()
        .and_then(|value| value.parse().ok())
        .map(Some)
        .ok_or_else(|| Status::invalid_argument("malformed composition id"))
}

/// Settings and learning data belong to the user, not to sandboxed
/// processes (AppContainer, low integrity) that may also open the pipe.
fn require_medium_integrity<T>(request: &Request<T>) -> Result<(), Status> {
    if caller(request)?.integrity() < shared::pipe::MEDIUM_INTEGRITY {
        return Err(Status::permission_denied(
            "the caller runs below medium integrity",
        ));
    }
    Ok(())
}

fn get_composed_text(rich_candidates: bool) -> Vec<Suggestion> {
    unsafe {
        let mut length = 0;
        let list = GetComposedText(&mut length, rich_candidates);
        let suggestions = copy_suggestions(list, length);
        FreeCandidates(list, length);
        suggestions
    }
}

fn refresh_runtime_config() {
    LIVE_CONVERSION_ENABLED.store(
        AppConfig::read().live_conversion.enabled,
        Ordering::Relaxed,
    );
}

type SettingsStamp = Option<(std::time::SystemTime, u64)>;
/// The settings file as it was when the settings were last loaded.
static SETTINGS_STAMP: Mutex<SettingsStamp> = Mutex::new(None);

/// Loads the settings into the server and the converter. The stamp is taken
/// first, so a save that lands during the load is seen by the next check.
fn load_settings() {
    let stamp = AppConfig::file_stamp();
    refresh_runtime_config();
    unsafe { LoadConfig() };
    *lock_ignoring_poison(&SETTINGS_STAMP) = stamp;
}

/// Loads the settings again when the file changed since they were loaded.
/// The settings app asks only the server of its own session to reload
/// (UpdateConfig); the servers of the user's other sessions see the change
/// here, when a composition starts.
fn reload_settings_if_changed() {
    let stamp = AppConfig::file_stamp();
    if stamp.is_some() && *lock_ignoring_poison(&SETTINGS_STAMP) != stamp {
        load_settings();
    }
}

fn composing_text_response(raw: RawComposingText, edit: CompositionEdit) -> ComposingText {
    let live_conversion = LIVE_CONVERSION_ENABLED.load(Ordering::Relaxed);
    let shown = presentation(edit, live_conversion, &raw.text);
    let is_converted = matches!(shown, Presentation::Converted { .. });
    let input_count = unsafe { GetInputCount() };
    let suggestions = if let Presentation::Converted { rich_candidates } = shown {
        get_composed_text(rich_candidates)
    } else if raw.text.is_empty() {
        vec![]
    } else {
        vec![Suggestion {
            text: raw.text.clone(),
            subtext: String::new(),
            corresponding_count: input_count,
            candidate_id: -1,
        }]
    };

    ComposingText {
        hiragana: raw.text,
        suggestions,
        is_converted,
        input_count,
        composition_id: COMPOSITION_ID.load(Ordering::Relaxed),
        input_text: unsafe { take_string(GetInputText()) },
    }
}

fn get_post_composition_predictions() -> Vec<PredictionSuggestion> {
    unsafe {
        let mut length = 0;
        let list = GetPostCompositionPredictions(&mut length);
        let predictions = (0..length.max(0) as usize)
            .map(|index| {
                let candidate = &**list.add(index);
                PredictionSuggestion {
                    text: CStr::from_ptr(candidate.text).to_string_lossy().into_owned(),
                    prediction_id: candidate.candidate_index,
                }
            })
            .collect();
        FreeCandidates(list, length);
        predictions
    }
}

fn commit_prediction(prediction_id: i32) -> Vec<PredictionSuggestion> {
    unsafe {
        CommitPrediction(prediction_id);
    }
    get_post_composition_predictions()
}

fn clear_post_composition_predictions() {
    unsafe {
        ClearPostCompositionPredictions();
    }
}

fn shrink_text(offset: i32) -> RawComposingText {
    unsafe {
        let result = ShrinkText(offset);

        RawComposingText {
            text: take_string(result),
            cursor: 0,
        }
    }
}

async fn request_magic_conversion(text: &str) -> Result<Vec<String>, String> {
    let config = AppConfig::read();
    let magic = config.magic_conversion;
    if !magic.enabled {
        return Err("いい感じ変換が無効です".to_string());
    }
    if text.trim().is_empty() {
        return Err("変換対象が空です".to_string());
    }

    let endpoint = reqwest::Url::parse(&magic.endpoint)
        .map_err(|error| format!("APIエンドポイントが不正です: {error}"))?;
    validate_magic_endpoint_parts(endpoint.scheme(), endpoint.host_str())?;
    if magic.model.trim().is_empty() {
        return Err("APIモデル名が空です".to_string());
    }

    // The endpoint checks above apply to this URL only. A redirect (307/308
    // re-sends the body) could move the input text to plain HTTP or another
    // host, so redirects are not followed; a 3xx is reported as an API error.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(magic.timeout_seconds.clamp(1, 60)))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;

    let body = serde_json::json!({
        "model": magic.model,
        "messages": [
            {
                "role": "system",
                "content": "日本語入力支援です。入力文をユーザーの指示に従って自然に書き換えてください。返答は {\"predictions\":[\"候補1\",\"候補2\",\"候補3\"]} のJSONだけにしてください。候補は1〜5個にしてください。"
            },
            {
                "role": "user",
                "content": format!("指示: {}\n入力: {}", magic.instruction, text)
            }
        ]
    });

    let mut request = client.post(endpoint).json(&body);
    if !magic.api_key.trim().is_empty() {
        request = request.bearer_auth(magic.api_key.trim());
    }

    let response = request.send().await.map_err(|error| error.to_string())?;
    let status = response.status();
    let response_text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        let compact = response_text.chars().take(500).collect::<String>();
        return Err(format!("APIエラー {}: {}", status.as_u16(), compact));
    }

    let value: serde_json::Value = serde_json::from_str(&response_text)
        .map_err(|error| format!("APIレスポンスのJSON解析に失敗しました: {error}"))?;
    parse_magic_candidates(&value)
}

#[derive(Debug, Default)]
pub struct MyAzookeyService;

#[tonic::async_trait]
impl AzookeyService for MyAzookeyService {
    async fn append_text(
        &self,
        request: Request<AppendTextRequest>,
    ) -> Result<Response<AppendTextResponse>, Status> {
        let input = c_string(&request.get_ref().text_to_append)?;
        claim_composition(&request)?;
        let composing_text = add_text(&input);

        Ok(Response::new(AppendTextResponse {
            composing_text: Some(composing_text_response(composing_text, CompositionEdit::Typed)),
        }))
    }

    async fn remove_text(
        &self,
        request: Request<RemoveTextRequest>,
    ) -> Result<Response<RemoveTextResponse>, Status> {
        claim_composition(&request)?;
        let composing_text = remove_text();

        Ok(Response::new(RemoveTextResponse {
            composing_text: Some(composing_text_response(composing_text, CompositionEdit::Deleted)),
        }))
    }

    async fn move_cursor(
        &self,
        request: Request<MoveCursorRequest>,
    ) -> Result<Response<MoveCursorResponse>, Status> {
        claim_composition(&request)?;
        let offset = request.into_inner().offset;
        let composing_text = move_cursor(offset);

        Ok(Response::new(MoveCursorResponse {
            composing_text: Some(composing_text_response(composing_text, CompositionEdit::Typed)),
        }))
    }

    async fn clear_text(
        &self,
        request: Request<ClearTextRequest>,
    ) -> Result<Response<ClearTextResponse>, Status> {
        take_composition(caller(&request)?.connection());
        clear_text();
        reload_learning_if_changed();
        reload_settings_if_changed();
        Ok(Response::new(ClearTextResponse {}))
    }

    async fn shrink_text(
        &self,
        request: Request<ShrinkTextRequest>,
    ) -> Result<Response<ShrinkTextResponse>, Status> {
        let offset = request.get_ref().offset;
        // The converter traps on a negative count.
        if offset < 0 {
            return Err(Status::invalid_argument("offset must not be negative"));
        }
        claim_composition(&request)?;
        let composing_text = shrink_text(offset);

        Ok(Response::new(ShrinkTextResponse {
            composing_text: Some(composing_text_response(
                composing_text,
                CompositionEdit::ConversionRequested,
            )),
        }))
    }

    async fn request_conversion(
        &self,
        request: Request<RequestConversionRequest>,
    ) -> Result<Response<RequestConversionResponse>, Status> {
        claim_composition(&request)?;
        let composing_text = move_cursor(0);
        Ok(Response::new(RequestConversionResponse {
            composing_text: Some(composing_text_response(
                composing_text,
                CompositionEdit::ConversionRequested,
            )),
        }))
    }

    async fn set_context(
        &self,
        request: Request<shared::proto::SetContextRequest>,
    ) -> Result<Response<shared::proto::SetContextResponse>, Status> {
        let context = c_string(last_paragraph(&request.get_ref().context))?;
        // the context belongs to the composition about to start or going on
        claim_composition(&request)?;

        unsafe { SetContext(context.as_ptr()) };
        Ok(Response::new(shared::proto::SetContextResponse {}))
    }

    async fn update_config(
        &self,
        request: Request<shared::proto::UpdateConfigRequest>,
    ) -> Result<Response<shared::proto::UpdateConfigResponse>, Status> {
        require_medium_integrity(&request)?;
        load_settings();
        Ok(Response::new(shared::proto::UpdateConfigResponse {}))
    }

    async fn commit_candidate(
        &self,
        request: Request<shared::proto::CommitCandidateRequest>,
    ) -> Result<Response<shared::proto::CommitCandidateResponse>, Status> {
        claim_composition(&request)?;
        let candidate_id = request.into_inner().candidate_id;
        unsafe { CommitCandidate(candidate_id) };
        Ok(Response::new(shared::proto::CommitCandidateResponse {}))
    }

    async fn flush_learning(
        &self,
        _: Request<shared::proto::FlushLearningRequest>,
    ) -> Result<Response<shared::proto::FlushLearningResponse>, Status> {
        flush_learning_in_background();
        Ok(Response::new(shared::proto::FlushLearningResponse {}))
    }

    async fn reset_learning(
        &self,
        request: Request<shared::proto::ResetLearningRequest>,
    ) -> Result<Response<shared::proto::ResetLearningResponse>, Status> {
        require_medium_integrity(&request)?;
        with_learning_lock(|| unsafe { ResetLearning() }).await?;
        Ok(Response::new(shared::proto::ResetLearningResponse {}))
    }

    async fn magic_convert(
        &self,
        request: Request<MagicConvertRequest>,
    ) -> Result<Response<MagicConvertResponse>, Status> {
        let text = request.into_inner().text;
        let candidates = request_magic_conversion(&text)
            .await
            .map_err(Status::failed_precondition)?;
        Ok(Response::new(MagicConvertResponse { candidates }))
    }

    async fn get_post_composition_predictions(
        &self,
        request: Request<GetPostCompositionPredictionsRequest>,
    ) -> Result<Response<GetPostCompositionPredictionsResponse>, Status> {
        claim_composition(&request)?;
        Ok(Response::new(GetPostCompositionPredictionsResponse {
            suggestions: get_post_composition_predictions(),
        }))
    }

    async fn commit_prediction(
        &self,
        request: Request<CommitPredictionRequest>,
    ) -> Result<Response<CommitPredictionResponse>, Status> {
        claim_composition(&request)?;
        Ok(Response::new(CommitPredictionResponse {
            suggestions: commit_prediction(request.into_inner().prediction_id),
        }))
    }

    async fn ping(&self, _: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        Ok(Response::new(PingResponse {}))
    }

    async fn begin_composition(
        &self,
        request: Request<BeginCompositionRequest>,
    ) -> Result<Response<BeginCompositionResponse>, Status> {
        let connection = caller(&request)?.connection();
        let BeginCompositionRequest {
            context,
            input,
            convert,
        } = request.get_ref();
        let context = c_string(last_paragraph(context))?;
        let input = c_string(input)?;

        take_composition(connection);
        clear_text();
        clear_post_composition_predictions();
        reload_learning_if_changed();
        reload_settings_if_changed();
        unsafe { SetContext(context.as_ptr()) };
        let composing_text = if input.is_empty() {
            RawComposingText {
                text: String::new(),
                cursor: 0,
            }
        } else {
            add_text(&input)
        };
        let edit = if *convert {
            CompositionEdit::Typed
        } else {
            CompositionEdit::Restored
        };
        Ok(Response::new(BeginCompositionResponse {
            composing_text: Some(composing_text_response(composing_text, edit)),
        }))
    }

    async fn finish_composition(
        &self,
        request: Request<FinishCompositionRequest>,
    ) -> Result<Response<FinishCompositionResponse>, Status> {
        claim_composition(&request)?;
        let FinishCompositionRequest {
            candidate_id,
            predictions,
        } = *request.get_ref();
        if candidate_id >= 0 {
            unsafe { CommitCandidate(candidate_id) };
        }
        clear_text();
        let suggestions = if predictions {
            get_post_composition_predictions()
        } else {
            clear_post_composition_predictions();
            vec![]
        };
        Ok(Response::new(FinishCompositionResponse { suggestions }))
    }

    async fn clear_post_composition_predictions(
        &self,
        request: Request<ClearPostCompositionPredictionsRequest>,
    ) -> Result<Response<ClearPostCompositionPredictionsResponse>, Status> {
        claim_composition(&request)?;
        clear_post_composition_predictions();
        Ok(Response::new(ClearPostCompositionPredictionsResponse {}))
    }
}

// The converter keeps a single global composition and is not thread-safe, and
// its entry points are @MainActor. A current-thread runtime runs every handler
// on the main thread, one at a time; handlers do not await between FFI calls.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let current_exe = std::env::current_exe()?;
    let parent_dir = current_exe.parent().unwrap();
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--benchmark-backend")) {
        let directory = CString::new(parent_dir.to_str().ok_or("invalid install path")?)?;
        let model = CString::new(std::env::args().nth(2).ok_or("missing model")?)?;
        let micros = unsafe { BenchmarkBackend(directory.as_ptr(), model.as_ptr()) };
        if micros == 0 {
            return Err("inference benchmark failed".into());
        }
        println!("benchmark_us={micros}");
        return Ok(());
    }
    println!("AzookeyServer started");
    let settings_stamp = AppConfig::file_stamp();
    initialize(parent_dir.to_str().unwrap());
    refresh_runtime_config();
    // Initialize loaded the converter's settings
    *lock_ignoring_poison(&SETTINGS_STAMP) = settings_stamp;

    let service = MyAzookeyService::default();

    println!("AzookeyServer listening");

    Server::builder()
        .add_service(AzookeyServiceServer::new(service))
        .add_service(
            ReflectionBuilder::configure()
                .register_encoded_file_descriptor_set(shared::proto::FILE_DESCRIPTOR_SET)
                .build_v1()
                .unwrap(),
        )
        .serve_with_incoming(TonicNamedPipeServer::new(shared::pipe::SERVER_PIPE)?)
        .await?;

    // Serving only ends when the pipe listener failed (see
    // TonicNamedPipeServer::new); exit non-zero so the launcher restarts us.
    Err("the pipe listener stopped".into())
}