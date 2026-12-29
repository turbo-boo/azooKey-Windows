//! End-to-end smoke test and latency probe for a built Azookey.
//!
//! Talks to azookey-server and ui.exe over their named pipes the way the IME
//! does. With `--start <dir>` it first runs `<dir>\launcher.exe` and waits for
//! both pipes. Exits non-zero when a check fails. Run it on a disposable
//! Windows machine (CI): it drives the shared converter state.

use std::{
    future::Future,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use hyper_util::rt::TokioIo;
use shared::proto::{
    azookey_service_client::AzookeyServiceClient, window_service_client::WindowServiceClient,
    AppendTextRequest, BeginCompositionRequest, ClearTextRequest, EmptyResponse,
    FinishCompositionRequest, MoveCursorRequest, PingRequest, RequestConversionRequest,
    RemoveTextRequest, SetCandidateRequest, SetInputModeRequest, SetSelectionRequest,
    ShrinkTextRequest, WindowState,
};
use tonic::transport::{Channel, Endpoint};
use tower::service_fn;

mod peer;
mod pipe_acl;
mod wakeup_probe;

const ERROR_PIPE_BUSY: i32 = 231;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

struct Args {
    start: Option<PathBuf>,
    keys: String,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        start: None,
        keys: "kyouhaiitenkidesune".to_string(),
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--start" => args.start = Some(iter.next().context("--start needs a directory")?.into()),
            "--keys" => args.keys = iter.next().context("--keys needs romaji")?,
            other => bail!("unknown argument: {other}"),
        }
    }
    Ok(args)
}

async fn connect(pipe: &str) -> Result<Channel> {
    let pipe = pipe.to_string();
    let channel = Endpoint::try_from("http://[::]:50051")?
        .connect_with_connector(service_fn(move |_| {
            let pipe = pipe.clone();
            async move {
                loop {
                    match shared::pipe::open_client(&pipe) {
                        Ok(client) => return Ok::<_, std::io::Error>(TokioIo::new(client)),
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                            tokio::time::sleep(Duration::from_millis(50)).await
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }))
        .await?;
    Ok(channel)
}

/// Connects to `pipe`, retrying until `within` has passed. The deadline also
/// bounds a connection attempt itself, which waits as long as every
/// instance of the pipe is busy.
async fn wait_for(pipe: &str, within: Duration) -> Result<Channel> {
    let mut last_error = None;
    let attempts = async {
        loop {
            match connect(pipe).await {
                Ok(channel) => return channel,
                Err(error) => {
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    };
    match tokio::time::timeout(within, attempts).await {
        Ok(channel) => Ok(channel),
        Err(_) => Err(last_error.unwrap_or_else(|| anyhow!("every instance stayed busy")))
            .with_context(|| format!("{pipe} did not come up within {within:?}")),
    }
}

/// Runs one RPC with a timeout and records how long it took.
async fn timed<T>(
    samples: &mut Vec<Duration>,
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T> {
    let start = Instant::now();
    let response = tokio::time::timeout(CALL_TIMEOUT, call)
        .await
        .context("RPC timed out")??;
    samples.push(start.elapsed());
    Ok(response.into_inner())
}

fn report(name: &str, samples: &[Duration]) {
    if samples.is_empty() {
        return;
    }
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    let pick = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
    println!(
        "{name:<18} n={:<3} p50={:>8.2}ms p95={:>8.2}ms max={:>8.2}ms",
        ms.len(),
        pick(0.5),
        pick(0.95),
        pick(1.0)
    );
}

async fn check_converter(client: &mut AzookeyServiceClient<Channel>, keys: &str) -> Result<()> {
    let mut append = Vec::new();
    let mut convert = Vec::new();
    let mut other = Vec::new();

    timed(&mut other, client.clear_text(ClearTextRequest {})).await?;

    // A single typed character is shown as is, never replaced by a
    // prediction such as と -> とか (azooKey-Desktop behaviour).
    let mut single = None;
    for key in ["t", "o"] {
        single = timed(
            &mut append,
            client.append_text(AppendTextRequest {
                text_to_append: key.to_string(),
            }),
        )
        .await?
        .composing_text;
    }
    let single = single.context("AppendText returned no composing text")?;
    let shown: Vec<&str> = single.suggestions.iter().map(|s| s.text.as_str()).collect();
    ensure!(
        single.hiragana == "と" && !single.is_converted && shown == ["と"],
        "typing \"to\" showed {shown:?} (converted: {}), expected [\"と\"]",
        single.is_converted
    );
    timed(&mut other, client.clear_text(ClearTextRequest {})).await?;

    // Commit ranges count converter input units, not kana: after "kaki" and
    // Backspace, "か" still stands for the two inputs "k" and "a".
    for key in ["k", "a", "k", "i"] {
        timed(
            &mut append,
            client.append_text(AppendTextRequest {
                text_to_append: key.to_string(),
            }),
        )
        .await?;
    }
    let removed = timed(&mut other, client.remove_text(RemoveTextRequest {}))
        .await?
        .composing_text
        .context("RemoveText returned no composing text")?;
    let counts: Vec<i32> = removed.suggestions.iter().map(|s| s.corresponding_count).collect();
    ensure!(
        removed.hiragana == "か" && removed.input_count == 2 && counts == [2],
        "after kaki + Backspace: {:?}, input_count {}, corresponding counts {counts:?}; expected か, 2, [2]",
        removed.hiragana,
        removed.input_count
    );
    timed(&mut other, client.clear_text(ClearTextRequest {})).await?;

    // typing, as the IME sends it in kana mode
    let mut last = None;
    for key in keys.chars() {
        let response = timed(
            &mut append,
            client.append_text(AppendTextRequest {
                text_to_append: key.to_string(),
            }),
        )
        .await?;
        last = response.composing_text;
    }
    let typed = last.context("AppendText returned no composing text")?;
    ensure!(!typed.hiragana.is_empty(), "typing produced no hiragana");
    println!("typed {keys:?} -> {:?}", typed.hiragana);

    // Space: explicit conversion
    let converted = timed(&mut convert, client.request_conversion(RequestConversionRequest {}))
        .await?
        .composing_text
        .context("RequestConversion returned no composing text")?;
    ensure!(
        !converted.suggestions.is_empty(),
        "conversion of {:?} returned no candidates",
        converted.hiragana
    );
    println!("converted -> {:?}", converted.suggestions[0].text);
    // reported before the checks below so a failure there keeps the timings
    report("AppendText", &append);
    report("RequestConversion", &convert);

    // Committing a prefix longer than 127 characters must not wrap the count.
    timed(&mut other, client.clear_text(ClearTextRequest {})).await?;
    let long = "a".repeat(130);
    let before = timed(
        &mut other,
        client.append_text(AppendTextRequest {
            text_to_append: long,
        }),
    )
    .await?
    .composing_text
    .context("AppendText returned no composing text")?;
    ensure!(
        before.hiragana.chars().count() == 130,
        "expected 130 kana, got {}",
        before.hiragana.chars().count()
    );
    let after = timed(&mut other, client.shrink_text(ShrinkTextRequest { offset: 128 }))
        .await?
        .composing_text
        .context("ShrinkText returned no composing text")?;
    ensure!(
        after.hiragana.chars().count() == 2,
        "ShrinkText(128) left {} of 130 kana, expected 2",
        after.hiragana.chars().count()
    );

    // A negative count is rejected instead of crashing the converter.
    let negative = tokio::time::timeout(
        CALL_TIMEOUT,
        client.shrink_text(ShrinkTextRequest { offset: -1 }),
    )
    .await
    .context("ShrinkText(-1) timed out")?;
    ensure!(
        matches!(&negative, Err(status) if status.code() == tonic::Code::InvalidArgument),
        "ShrinkText(-1) returned {negative:?}, expected InvalidArgument"
    );
    let still = timed(&mut other, client.move_cursor(MoveCursorRequest { offset: 0 }))
        .await?
        .composing_text
        .context("MoveCursor returned no composing text")?;
    ensure!(
        still.hiragana.chars().count() == 2,
        "composition changed after rejected ShrinkText(-1): {:?}",
        still.hiragana
    );

    timed(&mut other, client.clear_text(ClearTextRequest {})).await?;
    report("other server RPCs", &other);
    Ok(())
}

/// Another connection, such as another application's IME or a sandboxed
/// process, must neither see nor continue this connection's composition.
async fn check_isolation(
    owner: &mut AzookeyServiceClient<Channel>,
    server_pipe: &str,
) -> Result<()> {
    let mut other = AzookeyServiceClient::new(wait_for(server_pipe, CALL_TIMEOUT).await?);
    let mut samples = Vec::new();

    timed(&mut samples, owner.clear_text(ClearTextRequest {})).await?;
    let typed = timed(
        &mut samples,
        owner.append_text(AppendTextRequest {
            text_to_append: "a".to_string(),
        }),
    )
    .await?
    .composing_text
    .context("AppendText returned no composing text")?;

    let seen = timed(
        &mut samples,
        other.move_cursor(MoveCursorRequest { offset: 0 }),
    )
    .await?
    .composing_text
    .context("MoveCursor returned no composing text")?;
    ensure!(
        seen.hiragana.is_empty() && seen.composition_id != typed.composition_id,
        "another connection saw {:?} in composition {} (owner's: {})",
        seen.hiragana,
        seen.composition_id,
        typed.composition_id
    );

    // The owner learns from the new composition_id that it has to replay.
    let resumed = timed(
        &mut samples,
        owner.append_text(AppendTextRequest {
            text_to_append: "i".to_string(),
        }),
    )
    .await?
    .composing_text
    .context("AppendText returned no composing text")?;
    ensure!(
        resumed.hiragana == "い" && resumed.composition_id != typed.composition_id,
        "after another connection took over, the owner continued {:?} in composition {} \
         (expected い in a new composition)",
        resumed.hiragana,
        resumed.composition_id
    );

    timed(&mut samples, owner.clear_text(ClearTextRequest {})).await?;
    Ok(())
}

/// `message` as a request for the composition `id` (COMPOSITION_ID_METADATA).
fn for_composition<T>(message: T, id: u64) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert(
        shared::proto::COMPOSITION_ID_METADATA,
        id.to_string().parse().expect("a number is valid metadata"),
    );
    request
}

fn is_aborted<T: std::fmt::Debug>(result: &Result<tonic::Response<T>, tonic::Status>) -> bool {
    matches!(result, Err(status) if status.code() == tonic::Code::Aborted)
}

/// What the IME relies on to keep its composition when other applications
/// use the converter: Ping leaves it alone, an edit naming a composition
/// that was replaced is refused, and BeginComposition/FinishComposition
/// start and end one in a call.
async fn check_protocol(
    owner: &mut AzookeyServiceClient<Channel>,
    server_pipe: &str,
) -> Result<()> {
    let mut other = AzookeyServiceClient::new(wait_for(server_pipe, CALL_TIMEOUT).await?);
    let mut samples = Vec::new();

    let begun = timed(
        &mut samples,
        owner.begin_composition(BeginCompositionRequest {
            context: "天気は\rきょうは".to_string(),
            input: "ka".to_string(),
            convert: true,
        }),
    )
    .await?
    .composing_text
    .context("BeginComposition returned no composing text")?;
    ensure!(begun.hiragana == "か", "BeginComposition(\"ka\") showed {:?}", begun.hiragana);
    let id = begun.composition_id;

    timed(&mut samples, other.ping(PingRequest {})).await?;
    let kept = timed(
        &mut samples,
        owner.append_text(for_composition(
            AppendTextRequest {
                text_to_append: "i".to_string(),
            },
            id,
        )),
    )
    .await?
    .composing_text
    .context("AppendText returned no composing text")?;
    ensure!(
        kept.hiragana == "かい" && kept.composition_id == id,
        "after another connection's Ping the owner had {:?} in composition {} (expected かい in {id})",
        kept.hiragana,
        kept.composition_id
    );

    let stale = owner
        .append_text(for_composition(
            AppendTextRequest {
                text_to_append: "u".to_string(),
            },
            id.wrapping_add(1),
        ))
        .await;
    ensure!(is_aborted(&stale), "an edit naming another composition returned {stale:?}");

    timed(&mut samples, other.clear_text(ClearTextRequest {})).await?;
    let lost = owner
        .append_text(for_composition(
            AppendTextRequest {
                text_to_append: "u".to_string(),
            },
            id,
        ))
        .await;
    ensure!(is_aborted(&lost), "an edit after another connection took over returned {lost:?}");
    let lost_commit = owner
        .finish_composition(for_composition(
            FinishCompositionRequest {
                candidate_id: 0,
                predictions: false,
            },
            id,
        ))
        .await;
    ensure!(
        is_aborted(&lost_commit),
        "a commit after another connection took over returned {lost_commit:?}"
    );

    let restored = timed(
        &mut samples,
        owner.begin_composition(BeginCompositionRequest {
            context: String::new(),
            input: "kai".to_string(),
            convert: false,
        }),
    )
    .await?
    .composing_text
    .context("BeginComposition returned no composing text")?;
    ensure!(
        restored.hiragana == "かい" && !restored.is_converted && restored.composition_id != id,
        "restoring \"kai\" gave {:?} (converted: {}) in composition {}",
        restored.hiragana,
        restored.is_converted,
        restored.composition_id
    );

    let finished = timed(
        &mut samples,
        owner.finish_composition(for_composition(
            FinishCompositionRequest {
                candidate_id: -1,
                predictions: false,
            },
            restored.composition_id,
        )),
    )
    .await?;
    ensure!(
        finished.suggestions.is_empty(),
        "FinishComposition without predictions returned {:?}",
        finished.suggestions
    );
    let after = timed(&mut samples, owner.move_cursor(MoveCursorRequest { offset: 0 }))
        .await?
        .composing_text
        .context("MoveCursor returned no composing text")?;
    ensure!(
        after.hiragana.is_empty() && after.composition_id != restored.composition_id,
        "after FinishComposition the converter held {:?} in composition {}",
        after.hiragana,
        after.composition_id
    );

    timed(&mut samples, owner.clear_text(ClearTextRequest {})).await?;
    report("protocol RPCs", &samples);
    Ok(())
}

/// Title of ui.exe's candidate window.
const CANDIDATE_WINDOW: &str = "CandidateList";

/// Waits until ui.exe's candidate window is shown or hidden. The UI answers
/// an RPC when it accepts the change, before its event loop draws it.
async fn wait_for_candidate_window(process_id: u32, visible: bool) -> Result<()> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    loop {
        match peer::window_visible(process_id, CANDIDATE_WINDOW) {
            None => bail!("ui.exe (process {process_id}) has no {CANDIDATE_WINDOW} window"),
            Some(state) if state == visible => return Ok(()),
            Some(_) if Instant::now() >= deadline => bail!(
                "the candidate window was not {} within {CALL_TIMEOUT:?}: the UI does not apply \
                 window actions",
                if visible { "shown" } else { "hidden" }
            ),
            Some(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

async fn check_window(client: &mut WindowServiceClient<Channel>, ui_pipe: &str) -> Result<()> {
    let (ui_process, _) = peer::pipe_server(ui_pipe)?;
    // Exercise both individual updates and the IME's full snapshots.
    let mut samples = Vec::new();
    let candidates: Vec<String> = ["今日", "京", "強"].iter().map(|s| s.to_string()).collect();
    for round in 0..20 {
        timed(
            &mut samples,
            client.set_candidate(SetCandidateRequest {
                candidates: candidates.clone(),
            }),
        )
        .await
        .with_context(|| format!("SetCandidate #{round}"))?;
        timed(&mut samples, client.set_selection(SetSelectionRequest { index: round % 3 }))
            .await
            .with_context(|| format!("SetSelection #{round}"))?;
        timed(&mut samples, client.show_window(EmptyResponse {})).await?;
        let mode = if round % 2 == 0 { "あ" } else { "A" };
        timed(
            &mut samples,
            client.set_input_mode(SetInputModeRequest {
                mode: mode.to_string(),
            }),
        )
        .await?;
    }
    wait_for_candidate_window(ui_process, true).await?;
    timed(&mut samples, client.hide_window(EmptyResponse {})).await?;
    wait_for_candidate_window(ui_process, false).await?;
    for index in 0..20 {
        timed(
            &mut samples,
            client.set_window_state(WindowState {
                candidates: candidates.clone(),
                selection: index % 3,
                visible: true,
                position: None,
            }),
        )
        .await?;
    }
    wait_for_candidate_window(ui_process, true).await?;
    timed(
        &mut samples,
        client.set_window_state(WindowState::default()),
    )
    .await?;
    wait_for_candidate_window(ui_process, false).await?;
    report("window RPCs", &samples);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = parse_args()?;

    if let Some(dir) = &args.start {
        use std::os::windows::process::CommandExt as _;
        // The startup task runs launcher.exe at Task Scheduler priority 7,
        // i.e. BELOW_NORMAL_PRIORITY_CLASS; start it the same way.
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let launcher = dir.join("launcher.exe");
        std::process::Command::new(&launcher)
            .current_dir(dir)
            .creation_flags(BELOW_NORMAL_PRIORITY_CLASS)
            .spawn()
            .with_context(|| format!("failed to start {}", launcher.display()))?;
    }

    let server_pipe = shared::pipe::path(shared::pipe::SERVER_PIPE)?;
    let ui_pipe = shared::pipe::path(shared::pipe::UI_PIPE)?;
    let server = wait_for(&server_pipe, Duration::from_secs(180)).await?;
    let window = wait_for(&ui_pipe, Duration::from_secs(60)).await?;
    println!("connected to {server_pipe} and {ui_pipe}");

    // An Azookey left running in this session keeps its pipes, so the
    // processes just started fail to create theirs and the old ones would be
    // tested instead.
    if let Some(dir) = &args.start {
        let dir = std::fs::canonicalize(dir)
            .with_context(|| format!("cannot resolve {}", dir.display()))?;
        for pipe in [&server_pipe, &ui_pipe] {
            let (process_id, image) = peer::pipe_server(pipe)?;
            let image = std::fs::canonicalize(&image)
                .with_context(|| format!("cannot resolve {}", image.display()))?;
            ensure!(
                image.parent() == Some(dir.as_path()),
                "{pipe} is served by {} (process {process_id}), not by the build in {}; \
                 stop the running Azookey first",
                image.display(),
                dir.display()
            );
        }
    }

    let mut failures = Vec::new();
    for pipe in [&server_pipe, &ui_pipe] {
        if let Err(error) = pipe_acl::check_dacl(pipe) {
            failures.push(format!("{pipe} ACL: {error:#}"));
        }
    }
    let idle = wakeup_probe::WakeupProbe::start();
    tokio::time::sleep(Duration::from_secs(2)).await;
    report("wakeup lateness (idle)", &idle.finish());

    let busy = wakeup_probe::WakeupProbe::start();
    let mut converter_client = AzookeyServiceClient::new(server);
    let converter = check_converter(&mut converter_client, &args.keys).await;
    report("wakeup lateness (converting)", &busy.finish());
    if let Err(error) = converter {
        failures.push(format!("converter: {error:#}"));
    }
    if let Err(error) = check_isolation(&mut converter_client, &server_pipe).await {
        failures.push(format!("composition isolation: {error:#}"));
    }
    if let Err(error) = check_protocol(&mut converter_client, &server_pipe).await {
        failures.push(format!("composition protocol: {error:#}"));
    }
    if let Err(error) = check_window(&mut WindowServiceClient::new(window), &ui_pipe).await {
        failures.push(format!("candidate window: {error:#}"));
    }

    if failures.is_empty() {
        println!("smoke test passed");
        Ok(())
    } else {
        for failure in &failures {
            eprintln!("FAILED {failure}");
        }
        bail!("{} smoke check(s) failed", failures.len())
    }
}
