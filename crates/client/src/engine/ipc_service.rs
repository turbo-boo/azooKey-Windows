use anyhow::Result;
use hyper_util::rt::TokioIo;
use shared::proto::azookey_service_client::AzookeyServiceClient;
use std::{
    cell::Cell,
    future::Future,
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};
use tokio::{net::windows::named_pipe::NamedPipeClient, sync::Notify, time};
use tonic::transport::{Channel, Endpoint};
use tower::service_fn;
use windows::Win32::Foundation::ERROR_PIPE_BUSY;

/// Opening the local pipe normally takes microseconds. This also bounds the
/// ERROR_PIPE_BUSY retries in `open_pipe`: tonic applies it to the whole
/// connector future, including when a channel reconnects.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the TSF thread waits for one converter call. TSF runs key
/// handling on the application's UI thread, and Windows reports a window as
/// not responding once it has not pumped messages for 5 seconds, so a call
/// must give up before that. Zenzai runs a single LLM pass per request
/// (inferenceLimit 1), which takes well under a second for typical input
/// even on the CPU backend; 4 seconds leaves room for long input and a busy
/// GPU without letting a hung server freeze the application.
const CONVERTER_RPC_TIMEOUT: Duration = Duration::from_secs(4);

/// The AI conversion runs on a worker thread. The server gives the HTTP API
/// at most 60 seconds (magic_conversion.timeout_seconds is clamped to 1..=60).
const MAGIC_RPC_TIMEOUT: Duration = Duration::from_secs(70);

/// After a converter call missed its deadline the server is taken to be hung
/// and is left alone for this long: keys go to the application as when no
/// server runs, instead of each stalling the UI thread for a deadline. Then a
/// single probe within PROBE_TIMEOUT decides whether it answers again. A
/// still hung server so costs one PROBE_TIMEOUT stall per 10 seconds of
/// typing, and a recovered one is used again at most 10 seconds later.
const PAUSE_AFTER_MISSED_DEADLINE: Duration = Duration::from_secs(10);

/// Ping does no work; a server that cannot answer it within a second is not
/// usable for typing.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Whether the converter may be called.
#[derive(Debug, PartialEq)]
pub enum Availability {
    Available,
    /// It missed a deadline recently.
    Paused,
    /// The pause is over and this caller probes it; others wait for the
    /// outcome as if still paused.
    ProbeDue,
}

#[derive(Debug)]
struct Pause {
    until: Option<Instant>,
}

impl Pause {
    fn check(&mut self, now: Instant) -> Availability {
        match self.until {
            None => Availability::Available,
            Some(until) if now < until => Availability::Paused,
            Some(_) => {
                // a probe that misses its deadline pauses again anyway
                self.until = Some(now + PAUSE_AFTER_MISSED_DEADLINE);
                Availability::ProbeDue
            }
        }
    }

    fn start(&mut self, now: Instant) {
        self.until = Some(now + PAUSE_AFTER_MISSED_DEADLINE);
    }

    fn end(&mut self) {
        self.until = None;
    }

    fn is_active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }
}

// process-wide: every thread's text service talks to the same server
static PAUSE: Mutex<Pause> = Mutex::new(Pause { until: None });

fn with_pause<T>(f: impl FnOnce(&mut Pause) -> T) -> T {
    f(&mut PAUSE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Whether the converter may be called now; see [`Availability`].
pub fn converter_availability() -> Availability {
    with_pause(|pause| pause.check(Instant::now()))
}

thread_local! {
    /// When the converter calls of the event handled on this thread must be
    /// done; see [`converter_budget`].
    static CALL_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Gives the converter calls this thread makes until the returned value is
/// dropped one CONVERTER_RPC_TIMEOUT together: a key that needs several
/// calls (restoring a composition, then editing it) must not stall the
/// application for a whole deadline per call. A budget taken while another
/// is in force shares the outer one.
pub fn converter_budget() -> ConverterBudget {
    let nested = CALL_DEADLINE.get().is_some();
    if !nested {
        CALL_DEADLINE.set(Some(Instant::now() + CONVERTER_RPC_TIMEOUT));
    }
    ConverterBudget { nested }
}

pub struct ConverterBudget {
    nested: bool,
}

impl Drop for ConverterBudget {
    fn drop(&mut self) {
        if !self.nested {
            CALL_DEADLINE.set(None);
        }
    }
}

/// How long the next converter call may take: `limit`, cut to what is left
/// of the current budget.
fn call_timeout(limit: Duration) -> Duration {
    match CALL_DEADLINE.get() {
        Some(deadline) => deadline.saturating_duration_since(Instant::now()).min(limit),
        None => limit,
    }
}

// connect to kkc server
#[derive(Debug, Clone)]
pub struct IPCService {
    // kkc server client
    azookey_client: AzookeyServiceClient<Channel>,
    // current-thread runtime: block_on drives the pipe I/O on the calling
    // thread instead of waiting for a wakeup from a worker thread
    runtime: Arc<tokio::runtime::Runtime>,
}

#[derive(Debug, Clone, Default)]
pub struct PredictionCandidates {
    pub texts: Vec<String>,
    pub prediction_ids: Vec<i32>,
}

#[derive(Debug, Clone, Default)]
pub struct Candidates {
    pub texts: Vec<String>,
    pub sub_texts: Vec<String>,
    pub hiragana: String,
    pub corresponding_count: Vec<i32>,
    pub candidate_ids: Vec<i32>,
    pub is_converted: bool,
    /// Number of input units (typed keys, or kana after the converter folded
    /// them) in the whole composition. ShrinkText counts in these units.
    pub input_count: i32,
    /// The input units themselves, one character each.
    pub input_text: String,
    /// The converter's composition these candidates belong to.
    pub composition_id: u64,
}

impl Candidates {
    fn from_composing_text(
        composing_text: Option<shared::proto::ComposingText>,
    ) -> anyhow::Result<Self> {
        let composing_text =
            composing_text.ok_or_else(|| anyhow::anyhow!("composing_text is None"))?;
        let suggestions = &composing_text.suggestions;
        Ok(Self {
            texts: suggestions.iter().map(|s| s.text.clone()).collect(),
            sub_texts: suggestions.iter().map(|s| s.subtext.clone()).collect(),
            corresponding_count: suggestions.iter().map(|s| s.corresponding_count).collect(),
            candidate_ids: suggestions.iter().map(|s| s.candidate_id).collect(),
            is_converted: composing_text.is_converted,
            input_count: composing_text.input_count,
            input_text: composing_text.input_text,
            composition_id: composing_text.composition_id,
            hiragana: composing_text.hiragana,
        })
    }
}

/// Opens the pipe, retrying while every server instance is busy. Callers bound
/// the retries with CONNECT_TIMEOUT (`Endpoint::connect_timeout`).
pub(super) async fn open_pipe(base: &'static str) -> std::io::Result<TokioIo<NamedPipeClient>> {
    let path = shared::pipe::path(base)?;
    let client = loop {
        match shared::pipe::open_client(&path) {
            Ok(client) => break client,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => (),
            Err(e) => return Err(e),
        }

        time::sleep(Duration::from_millis(50)).await;
    };

    Ok(TokioIo::new(client))
}

pub(super) fn endpoint(uri: &'static str) -> Result<Endpoint> {
    Ok(Endpoint::try_from(uri)?.connect_timeout(CONNECT_TIMEOUT))
}

/// Waits for `call` at most `deadline`.
async fn with_deadline<T>(
    deadline: Duration,
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T> {
    match time::timeout(deadline, call).await {
        Ok(response) => Ok(response?.into_inner()),
        Err(_) => anyhow::bail!("server did not answer within {deadline:?}"),
    }
}

pub(super) fn current_thread_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// Runs `call` on `runtime` from a thread outside it (the TSF thread),
/// waiting at most `deadline`. tokio registers the timer when `timeout` is
/// created, which panics outside a runtime context, and a panic in a COM
/// method aborts the application: so it is created inside `block_on`.
fn block_on_with_deadline<F: Future>(
    runtime: &tokio::runtime::Runtime,
    deadline: Duration,
    call: F,
) -> std::result::Result<F::Output, time::error::Elapsed> {
    runtime.block_on(async { time::timeout(deadline, call).await })
}

async fn connect_converter() -> Result<AzookeyServiceClient<Channel>> {
    let channel = endpoint("http://[::]:50051")?
        .connect_with_connector(service_fn(|_| open_pipe(shared::pipe::SERVER_PIPE)))
        .await?;
    Ok(AzookeyServiceClient::new(channel))
}

struct MagicJob {
    text: String,
    done: Box<dyn FnOnce(Result<Vec<String>>) + Send>,
}

/// The AI conversion waiting for the worker; see [`magic_convert_in_background`].
struct MagicQueue {
    next: Mutex<Option<MagicJob>>,
    wake: Notify,
}

static MAGIC: LazyLock<MagicQueue> = LazyLock::new(|| MagicQueue {
    next: Mutex::new(None),
    wake: Notify::new(),
});

/// Requests an AI conversion of `text` on a worker thread with its own
/// connection, so the TSF thread does not wait for the HTTP API (up to a
/// minute). `done` runs on the worker thread with the result. One request
/// runs at a time: a newer one replaces one still waiting and cancels one
/// that runs, and `done` of those is never called.
pub fn magic_convert_in_background(
    text: String,
    done: impl FnOnce(Result<Vec<String>>) + Send + 'static,
) -> Result<()> {
    static WORKER: OnceLock<Result<(), String>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let runtime = current_thread_runtime().map_err(|error| error.to_string())?;
            std::thread::Builder::new()
                .name("azookey-magic-convert".to_string())
                .spawn(move || runtime.block_on(run_magic_conversions(&MAGIC)))
                .map(drop)
                .map_err(|error| error.to_string())
        })
        .clone()
        .map_err(anyhow::Error::msg)?;
    let job = MagicJob {
        text,
        done: Box::new(done),
    };
    *MAGIC.next.lock().unwrap_or_else(PoisonError::into_inner) = Some(job);
    MAGIC.wake.notify_one();
    Ok(())
}

/// Withdraws the AI conversion requested last: it is cancelled if it runs,
/// and its result is not delivered.
pub fn cancel_magic_conversion() {
    let withdrawn = MAGIC.next.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(withdrawn);
    MAGIC.wake.notify_one();
}

async fn run_magic_conversions(queue: &'static MagicQueue) {
    let mut client: Option<AzookeyServiceClient<Channel>> = None;
    loop {
        queue.wake.notified().await;
        let job = queue.next.lock().unwrap_or_else(PoisonError::into_inner).take();
        let Some(MagicJob { text, done }) = job else {
            continue;
        };
        let call = async {
            let mut connected = match client.take() {
                Some(connected) => connected,
                None => connect_converter().await?,
            };
            let request = shared::proto::MagicConvertRequest { text };
            let response =
                with_deadline(MAGIC_RPC_TIMEOUT, connected.magic_convert(request)).await;
            // a failed connection is opened again for the next request
            if response.is_ok() {
                client = Some(connected);
            }
            Ok::<_, anyhow::Error>(response?.candidates)
        };
        tokio::select! {
            result = call => done(result),
            // a newer request, or the request was withdrawn: dropping the
            // call cancels it on the server as well
            () = queue.wake.notified() => queue.wake.notify_one(),
        }
    }
}

impl IPCService {
    pub fn new() -> Result<Self> {
        let runtime = current_thread_runtime()?;

        let azookey_client = runtime.block_on(connect_converter())?;
        tracing::debug!("Connected to server: {:?}", azookey_client);

        Ok(Self {
            azookey_client,
            runtime: Arc::new(runtime),
        })
    }

    /// Fails at once while the converter is paused after a missed deadline,
    /// so a hung server stalls the UI thread at most once per pause.
    fn ensure_responsive(&self) -> Result<()> {
        if with_pause(|pause| pause.is_active(Instant::now())) {
            anyhow::bail!("server did not answer a recent call");
        }
        Ok(())
    }

    /// Checks within PROBE_TIMEOUT that the converter answers, ending or
    /// renewing the pause. Ping leaves the composition of other
    /// applications alone.
    pub fn probe(&mut self) -> Result<()> {
        let request = tonic::Request::new(shared::proto::PingRequest {});
        let runtime = self.runtime.clone();
        let timeout = call_timeout(PROBE_TIMEOUT);
        let result = block_on_with_deadline(&runtime, timeout, self.azookey_client.ping(request));
        match result {
            Ok(response) => {
                // an error reply still comes from a server that answers
                with_pause(Pause::end);
                response?;
                Ok(())
            }
            Err(_) => {
                with_pause(|pause| pause.start(Instant::now()));
                anyhow::bail!("server did not answer the probe within {timeout:?}")
            }
        }
    }

    fn finish<T>(
        &mut self,
        timeout: Duration,
        result: Result<Result<tonic::Response<T>, tonic::Status>, time::error::Elapsed>,
    ) -> Result<T> {
        match result {
            Ok(response) => Ok(response?.into_inner()),
            Err(_) => {
                with_pause(|pause| pause.start(Instant::now()));
                anyhow::bail!("server did not answer within {timeout:?}")
            }
        }
    }
}

/// `message` as a request for the converter's composition `composition`: the
/// server refuses it (ABORTED) if that is no longer the composition it holds
/// for this connection.
fn for_composition<T>(message: T, composition: u64) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert(
        shared::proto::COMPOSITION_ID_METADATA,
        tonic::metadata::MetadataValue::from(composition),
    );
    request
}

/// Whether the server refused a request because the converter no longer
/// holds the composition it named: another connection took the converter
/// over, or the server restarted.
pub fn is_composition_lost(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<tonic::Status>()
        .is_some_and(|status| status.code() == tonic::Code::Aborted)
}

/// Runs `$method` of the converter client on this thread, waiting at most
/// CONVERTER_RPC_TIMEOUT and what is left of the current budget, and
/// returns the response message.
macro_rules! converter_call {
    ($self:ident, $method:ident($request:expr)) => {{
        $self.ensure_responsive()?;
        let runtime = $self.runtime.clone();
        let timeout = call_timeout(CONVERTER_RPC_TIMEOUT);
        let result =
            block_on_with_deadline(&runtime, timeout, $self.azookey_client.$method($request));
        $self.finish(timeout, result)
    }};
}

// implement methods to interact with kkc server
impl IPCService {
    /// Starts a new composition with `input` after `context`, the text
    /// before it; with `convert` unset the input is only restored.
    #[tracing::instrument]
    pub fn begin_composition(
        &mut self,
        context: String,
        input: String,
        convert: bool,
    ) -> anyhow::Result<Candidates> {
        let request = tonic::Request::new(shared::proto::BeginCompositionRequest {
            context,
            input,
            convert,
        });
        let response = converter_call!(self, begin_composition(request))?;
        Candidates::from_composing_text(response.composing_text)
    }

    #[tracing::instrument]
    pub fn append_text(&mut self, composition: u64, text: String) -> anyhow::Result<Candidates> {
        let request = for_composition(
            shared::proto::AppendTextRequest {
                text_to_append: text,
            },
            composition,
        );
        let response = converter_call!(self, append_text(request))?;
        Candidates::from_composing_text(response.composing_text)
    }

    #[tracing::instrument]
    pub fn remove_text(&mut self, composition: u64) -> anyhow::Result<Candidates> {
        let request = for_composition(shared::proto::RemoveTextRequest {}, composition);
        let response = converter_call!(self, remove_text(request))?;
        Candidates::from_composing_text(response.composing_text)
    }

    #[tracing::instrument]
    pub fn request_conversion(&mut self, composition: u64) -> anyhow::Result<Candidates> {
        let request = for_composition(shared::proto::RequestConversionRequest {}, composition);
        let response = converter_call!(self, request_conversion(request))?;
        Candidates::from_composing_text(response.composing_text)
    }

    /// Learns candidate `candidate_id` for the start of the composition, which
    /// goes on with the rest of the input.
    #[tracing::instrument]
    pub fn commit_candidate(&mut self, composition: u64, candidate_id: i32) -> anyhow::Result<()> {
        let request = for_composition(
            shared::proto::CommitCandidateRequest { candidate_id },
            composition,
        );
        converter_call!(self, commit_candidate(request))?;
        Ok(())
    }

    /// Ends the composition, learning candidate `candidate_id` unless it is
    /// negative; with `predictions` returns what may follow it.
    #[tracing::instrument]
    pub fn finish_composition(
        &mut self,
        composition: u64,
        candidate_id: i32,
        predictions: bool,
    ) -> anyhow::Result<PredictionCandidates> {
        let request = for_composition(
            shared::proto::FinishCompositionRequest {
                candidate_id,
                predictions,
            },
            composition,
        );
        let response = converter_call!(self, finish_composition(request))?;
        Ok(PredictionCandidates {
            texts: response.suggestions.iter().map(|item| item.text.clone()).collect(),
            prediction_ids: response.suggestions.iter().map(|item| item.prediction_id).collect(),
        })
    }

    #[tracing::instrument]
    pub fn flush_learning(&mut self) -> anyhow::Result<()> {
        let request = tonic::Request::new(shared::proto::FlushLearningRequest {});
        converter_call!(self, flush_learning(request))?;

        Ok(())
    }

    #[tracing::instrument]
    pub fn commit_prediction(&mut self, prediction_id: i32) -> anyhow::Result<PredictionCandidates> {
        let request = tonic::Request::new(shared::proto::CommitPredictionRequest { prediction_id });
        let response = converter_call!(self, commit_prediction(request))?;
        Ok(PredictionCandidates {
            texts: response.suggestions.iter().map(|item| item.text.clone()).collect(),
            prediction_ids: response.suggestions.iter().map(|item| item.prediction_id).collect(),
        })
    }

    #[tracing::instrument]
    pub fn shrink_text(&mut self, composition: u64, offset: i32) -> anyhow::Result<Candidates> {
        let request = for_composition(shared::proto::ShrinkTextRequest { offset }, composition);
        let response = converter_call!(self, shrink_text(request))?;
        Candidates::from_composing_text(response.composing_text)
    }

    pub fn set_context(&mut self, composition: u64, context: String) -> anyhow::Result<()> {
        let request = for_composition(shared::proto::SetContextRequest { context }, composition);
        converter_call!(self, set_context(request))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        block_on_with_deadline, call_timeout, converter_budget, current_thread_runtime,
        Availability, Pause, CONVERTER_RPC_TIMEOUT, PAUSE_AFTER_MISSED_DEADLINE,
    };
    use std::time::{Duration, Instant};

    // TSF calls come in on the application's thread, which is not inside
    // the runtime. Building the deadline there panicked, and the panic
    // aborted every application that typed with the IME.
    #[test]
    fn deadlines_work_when_called_from_outside_the_runtime() {
        let runtime = current_thread_runtime().unwrap();

        let missed = block_on_with_deadline(
            &runtime,
            Duration::from_millis(20),
            std::future::pending::<()>(),
        );
        assert!(missed.is_err());

        let answered = block_on_with_deadline(&runtime, Duration::from_secs(5), async { 7 });
        assert_eq!(answered.ok(), Some(7));
    }

    #[test]
    fn calls_of_one_key_share_one_deadline() {
        assert_eq!(call_timeout(CONVERTER_RPC_TIMEOUT), CONVERTER_RPC_TIMEOUT);
        {
            let _key = converter_budget();
            std::thread::sleep(Duration::from_millis(50));
            let nested = converter_budget();
            let left = call_timeout(CONVERTER_RPC_TIMEOUT);
            assert!(left <= CONVERTER_RPC_TIMEOUT - Duration::from_millis(50));
            drop(nested);
            // the outer budget is still in force
            assert!(call_timeout(CONVERTER_RPC_TIMEOUT) <= left);
        }
        assert_eq!(call_timeout(CONVERTER_RPC_TIMEOUT), CONVERTER_RPC_TIMEOUT);
    }

    #[test]
    fn a_missed_deadline_pauses_the_converter_until_one_probe() {
        let now = Instant::now();
        let mut pause = Pause { until: None };
        assert_eq!(pause.check(now), Availability::Available);

        pause.start(now);
        assert!(pause.is_active(now));
        assert_eq!(
            pause.check(now + Duration::from_secs(1)),
            Availability::Paused
        );

        // one caller probes after the pause; the others still see it paused
        let later = now + PAUSE_AFTER_MISSED_DEADLINE;
        assert_eq!(pause.check(later), Availability::ProbeDue);
        assert_eq!(pause.check(later), Availability::Paused);

        // the probe answered
        pause.end();
        assert!(!pause.is_active(later));
        assert_eq!(pause.check(later), Availability::Available);
    }
}
