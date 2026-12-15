use std::{collections::VecDeque, process::Stdio, sync::Arc, time::Duration};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};

use super::{RecorderRuntimeConfig, prepare_segment_file, resolve_task_name, stop_segment_process};
use crate::{
    checker::STREAMLINK_PATH,
    platform::{LivePlatform, detect_platform, resolve_stream},
    state::SharedState,
    storage_guard::recording_storage_below_min_free_percent,
};
use shared::TaskStatus;

const FFMPEG_PATH: &str = "ffmpeg";
const RECORDER_OUTPUT_LINES: usize = 20;
const STORAGE_GUARD_CHECK_INTERVAL: Duration = Duration::from_secs(30);

type RecorderOutputBuffer = Arc<Mutex<VecDeque<String>>>;

pub(super) enum SegmentLoopAction {
    Continue,
    Stop,
}

pub(super) struct SegmentRecordResult {
    pub(super) filename: String,
    pub(super) elapsed: Duration,
    pub(super) limit_reached: bool,
    pub(super) terminal_error: Option<String>,
    pub(super) disk_full: bool,
    pub(super) storage_guard_triggered: bool,
}

pub(super) async fn record_segment(
    task_id: &str,
    url: &str,
    state: &SharedState,
    runtime: &RecorderRuntimeConfig,
    streamlink_quality: Option<&str>,
) -> SegmentRecordResult {
    let current_filename = match prepare_segment_file(state, task_id).await {
        Ok(filename) => filename,
        Err(e) => {
            let task_name = resolve_task_name(state, task_id);
            let task_dir = super::recording_task_dir(&task_name);
            tracing::error!(
                "Task {} failed to create recording directory {}: {}",
                task_id,
                task_dir.display(),
                e
            );
            return SegmentRecordResult {
                filename: String::new(),
                elapsed: Duration::ZERO,
                limit_reached: false,
                terminal_error: Some(format!("Failed to prepare recording file: {}", e)),
                disk_full: is_disk_full_error(&e),
                storage_guard_triggered: false,
            };
        }
    };

    tracing::info!("Task {} starting segment: {}", task_id, current_filename);

    let recorder = match resolve_stream(url, &runtime.quality).await {
        Ok(Some(stream)) => {
            tracing::info!(
                "Task {} resolved platform stream: original={}, resolved={}",
                task_id,
                url,
                stream.input_url
            );
            if stream.direct_input {
                RecorderCommand::Ffmpeg {
                    input_url: stream.input_url,
                    fragment_by_duration: detect_platform(url) == LivePlatform::Ximalaya,
                }
            } else {
                RecorderCommand::Streamlink {
                    input_url: stream.input_url,
                    quality: "best".to_string(),
                }
            }
        }
        Ok(None) => RecorderCommand::Streamlink {
            input_url: url.to_string(),
            quality: streamlink_quality.unwrap_or(&runtime.quality).to_string(),
        },
        Err(e) => {
            tracing::warn!(
                "Task {} failed to resolve platform stream, falling back to original URL: {}",
                task_id,
                e
            );
            RecorderCommand::Streamlink {
                input_url: url.to_string(),
                quality: streamlink_quality.unwrap_or(&runtime.quality).to_string(),
            }
        }
    };

    let (mut command, recorder_name) = build_recorder_command(&recorder, &current_filename);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let message = format!("Failed to spawn {recorder_name}: {e}");
            tracing::error!("Task {} {}", task_id, message);
            return SegmentRecordResult {
                filename: current_filename,
                elapsed: Duration::ZERO,
                limit_reached: false,
                terminal_error: Some(message),
                disk_full: is_disk_full_error(&e),
                storage_guard_triggered: false,
            };
        }
    };
    let recorder_output = Arc::new(Mutex::new(VecDeque::with_capacity(RECORDER_OUTPUT_LINES)));
    let stdout_collector = spawn_recorder_output_collector(
        child.stdout.take(),
        task_id.to_string(),
        recorder_name,
        "stdout",
        false,
        recorder_output.clone(),
    );
    let stderr_collector = spawn_recorder_output_collector(
        child.stderr.take(),
        task_id.to_string(),
        recorder_name,
        "stderr",
        true,
        recorder_output.clone(),
    );

    let mut limit_reached = false;
    let mut storage_guard_triggered = false;
    let mut recorder_error = None;
    let segment_started_at = Instant::now();
    let mut last_storage_guard_check: Option<Instant> = None;
    let mut check_interval = interval(Duration::from_secs(1));
    check_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            status = child.wait() => {
                match status {
                    Ok(s) if s.success() => {
                        tracing::info!("Task {} {} segment finished with status: {}", task_id, recorder_name, s);
                    }
                    Ok(s) => {
                        let recent_output = recent_recorder_output(&recorder_output).await;
                        let message = format!(
                            "{} exited unsuccessfully: status={}, input={}, quality={}, output={}, recent_output={}",
                            recorder_name,
                            s,
                            redact_recorder_output(recorder.input_url()),
                            recorder.quality_label(),
                            current_filename,
                            recent_output.unwrap_or_else(|| "<empty>".to_string())
                        );
                        tracing::error!("Task {} {}", task_id, message);
                        recorder_error = Some(message);
                    }
                    Err(e) => {
                        let recent_output = recent_recorder_output(&recorder_output).await;
                        let message = format!(
                            "{} segment wait failed: {}, input={}, quality={}, output={}, recent_output={}",
                            recorder_name,
                            e,
                            redact_recorder_output(recorder.input_url()),
                            recorder.quality_label(),
                            current_filename,
                            recent_output.unwrap_or_else(|| "<empty>".to_string())
                        );
                        tracing::error!("Task {} {}", task_id, message);
                        recorder_error = Some(message);
                    }
                }
                break;
            }
            _ = check_interval.tick() => {
                if let Some(limit_sec) = runtime.segment_time_sec
                    && segment_started_at.elapsed() >= Duration::from_secs(limit_sec)
                {
                    tracing::info!(
                        "Task {} segment time limit reached: elapsed={}s >= {}s",
                        task_id,
                        segment_started_at.elapsed().as_secs(),
                        limit_sec
                    );
                    limit_reached = true;
                    stop_segment_process(&mut child, task_id, "time split").await;
                    break;
                }

                if let Some(limit) = runtime.segment_size_bytes
                    && let Ok(meta) = tokio::fs::metadata(&current_filename).await
                    && meta.len() > limit
                {
                    tracing::info!("Task {} segment size limit reached: {} > {}", task_id, meta.len(), limit);
                    limit_reached = true;
                    stop_segment_process(&mut child, task_id, "size split").await;
                    break;
                }

                if last_storage_guard_check
                    .map(|last| last.elapsed() >= STORAGE_GUARD_CHECK_INTERVAL)
                    .unwrap_or(true)
                {
                    last_storage_guard_check = Some(Instant::now());
                    match recording_storage_below_min_free_percent().await {
                        Ok(Some(snapshot)) => {
                            tracing::warn!(
                                "Task {} stopping current segment because recording storage is below 2% free: path={}, available_kb={}, total_kb={}, free_percent={:.2}",
                                task_id,
                                snapshot.path.display(),
                                snapshot.available_kb,
                                snapshot.total_kb,
                                snapshot.free_percent
                            );
                            storage_guard_triggered = true;
                            stop_segment_process(&mut child, task_id, "storage guard").await;
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!(
                                "Task {} failed to check recording storage during segment: {}",
                                task_id,
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    for collector in [stdout_collector, stderr_collector].into_iter().flatten() {
        let mut collector = collector;
        if tokio::time::timeout(Duration::from_secs(1), &mut collector).await.is_err() {
            collector.abort();
        }
    }
    let elapsed = segment_started_at.elapsed();
    if !limit_reached && !storage_guard_triggered {
        tracing::warn!(
            "Task {} recorder ended before configured split: recorder={}, quality={}, elapsed={}s, file={}, recent_output={}",
            task_id,
            recorder_name,
            recorder.quality_label(),
            elapsed.as_secs(),
            current_filename,
            recent_recorder_output(&recorder_output).await.unwrap_or_else(|| "<empty>".to_string())
        );
    }
    let disk_full = recorder_error.as_deref().is_some_and(is_disk_full_message);
    if disk_full {
        tracing::error!(
            "Task {} detected disk full while recording {}, stopping recorder loop and starting upload for completed files",
            task_id,
            current_filename
        );
    }

    let terminal_error = if !limit_reached
        && !storage_guard_triggered
        && recorder_error.is_some()
        && !recorded_file_has_content(&current_filename).await
    {
        recorder_error
    } else {
        None
    };

    SegmentRecordResult {
        filename: current_filename,
        elapsed,
        limit_reached,
        terminal_error,
        disk_full,
        storage_guard_triggered,
    }
}

fn is_disk_full_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(28) || is_disk_full_message(&error.to_string())
}

fn is_disk_full_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no space left on device")
        || lower.contains("errno 28")
        || lower.contains("enospc")
        || lower.contains("disk full")
}

enum RecorderCommand {
    Streamlink { input_url: String, quality: String },
    Ffmpeg { input_url: String, fragment_by_duration: bool },
}

impl RecorderCommand {
    fn input_url(&self) -> &str {
        match self {
            RecorderCommand::Streamlink { input_url, .. }
            | RecorderCommand::Ffmpeg { input_url, .. } => input_url,
        }
    }

    fn quality_label(&self) -> &str {
        match self {
            RecorderCommand::Streamlink { quality, .. } => quality,
            RecorderCommand::Ffmpeg { .. } => "copy",
        }
    }
}

fn build_recorder_command(recorder: &RecorderCommand, output: &str) -> (Command, &'static str) {
    match recorder {
        RecorderCommand::Streamlink { input_url, quality } => {
            let mut command = Command::new(STREAMLINK_PATH);
            command.arg("-o").arg(output).arg(input_url).arg(quality);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.kill_on_drop(true);
            (command, STREAMLINK_PATH)
        }
        RecorderCommand::Ffmpeg { input_url, fragment_by_duration } => {
            let mut command = Command::new(FFMPEG_PATH);
            command
                .arg("-hide_banner")
                .arg("-loglevel")
                .arg("warning")
                .arg("-y")
                .arg("-reconnect")
                .arg("1")
                .arg("-reconnect_streamed")
                .arg("1")
                .arg("-reconnect_delay_max")
                .arg("5")
                .arg("-headers")
                .arg(ffmpeg_headers_for_input(input_url))
                .arg("-i")
                .arg(input_url)
                .arg("-c")
                .arg("copy")
                .arg("-bsf:a")
                .arg("aac_adtstoasc")
                .arg("-movflags")
                .arg("frag_keyframe+empty_moov")
                .arg("-f")
                .arg("mp4");
            // Audio-only streams have no video keyframes to trigger MP4 fragment writes.
            // Flush timed fragments so stopping at the split threshold preserves playable audio.
            if *fragment_by_duration {
                command.args(["-frag_duration", "1000000", "-flush_packets", "1"]);
            }
            command.arg(output);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.kill_on_drop(true);
            (command, FFMPEG_PATH)
        }
    }
}

fn ffmpeg_headers_for_input(input_url: &str) -> &'static str {
    if is_bilibili_cdn_url(input_url) {
        "Referer: https://live.bilibili.com/\r\nUser-Agent: Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36\r\n"
    } else if is_xiaohongshu_cdn_url(input_url) {
        "Referer: https://app.xhs.cn/\r\nUser-Agent: ios/7.830 (ios 17.0; ; iPhone 15 (A2846/A3089/A3090/A3092))\r\n"
    } else {
        "User-Agent: Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36\r\n"
    }
}

fn is_bilibili_cdn_url(input_url: &str) -> bool {
    input_url.contains("bilivideo.com")
        || input_url.contains("bilivideo.cn")
        || input_url.contains("bilibili.com")
        || input_url.contains("biliapi.net")
}

fn is_xiaohongshu_cdn_url(input_url: &str) -> bool {
    input_url.contains("xhscdn.com")
}

fn spawn_recorder_output_collector<R>(
    reader: Option<R>,
    task_id: String,
    recorder_name: &'static str,
    stream_name: &'static str,
    log_lines: bool,
    output: RecorderOutputBuffer,
) -> Option<tokio::task::JoinHandle<()>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let reader = reader?;

    Some(tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let trimmed = redact_recorder_output(line.trim());
                    if trimmed.is_empty() {
                        continue;
                    }
                    {
                        let mut output = output.lock().await;
                        if output.len() == RECORDER_OUTPUT_LINES {
                            output.pop_front();
                        }
                        output.push_back(format!("{stream_name}: {trimmed}"));
                    }
                    if log_lines {
                        tracing::warn!(
                            "Task {} {} {}: {}",
                            task_id,
                            recorder_name,
                            stream_name,
                            trimmed
                        );
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(
                        "Task {} failed to read {} {}: {}",
                        task_id,
                        recorder_name,
                        stream_name,
                        e
                    );
                    break;
                }
            }
        }
    }))
}

fn redact_recorder_output(line: &str) -> String {
    use std::sync::OnceLock;
    static URL_PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let lower = line.to_ascii_lowercase();
    if ["cookie", "authorization", "access_token", "access_key"]
        .iter()
        .any(|key| lower.contains(key))
    {
        return "<redacted recorder output>".to_string();
    }
    URL_PATTERN
        .get_or_init(|| regex::Regex::new(r#"https?://[^\s<>\"']+"#).expect("valid URL pattern"))
        .replace_all(line, "<stream-url>")
        .into_owned()
}

async fn recent_recorder_output(output: &RecorderOutputBuffer) -> Option<String> {
    let output = output.lock().await;
    if output.is_empty() {
        None
    } else {
        Some(output.iter().cloned().collect::<Vec<_>>().join(" | "))
    }
}

async fn recorded_file_has_content(path: &str) -> bool {
    tokio::fs::metadata(path).await.map(|meta| meta.len() > 0).unwrap_or(false)
}

pub(super) fn update_recorded_files(
    task_id: &str,
    current_filename: String,
    recorded_files: &mut Vec<String>,
    consecutive_empty_segments: &mut u8,
) {
    if std::fs::metadata(&current_filename)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    {
        recorded_files.push(current_filename);
        *consecutive_empty_segments = 0;
    } else {
        *consecutive_empty_segments = consecutive_empty_segments.saturating_add(1);
        tracing::warn!(
            "Task {} segment produced no file (consecutive: {})",
            task_id,
            *consecutive_empty_segments
        );
    }
}

pub(super) async fn decide_next_segment_action(
    state: &SharedState,
    task_id: &str,
    url: &str,
    consecutive_empty_segments: u8,
    retry_delay: Duration,
) -> SegmentLoopAction {
    if consecutive_empty_segments >= 3 {
        tracing::error!(
            "Task {} stopped after {} empty segments: stream appears unavailable",
            task_id,
            consecutive_empty_segments
        );
        return SegmentLoopAction::Stop;
    }

    match state.checker.check_live(url).await {
        Ok(true) => {
            tracing::warn!(
                "Task {} recorder exited but stream is still live, restarting after {}s...",
                task_id,
                retry_delay.as_secs()
            );
            let deadline = Instant::now() + retry_delay;
            while Instant::now() < deadline {
                if state.tasks.get(task_id).is_some_and(|task| task.status == TaskStatus::Stopped) {
                    return SegmentLoopAction::Stop;
                }
                sleep(
                    deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(1)),
                )
                .await;
            }
            if state.tasks.get(task_id).is_some_and(|task| task.status == TaskStatus::Stopped) {
                return SegmentLoopAction::Stop;
            }
            SegmentLoopAction::Continue
        }
        Ok(false) => {
            tracing::info!("Task {} stream ended, stopping recorder", task_id);
            SegmentLoopAction::Stop
        }
        Err(e) => {
            tracing::error!(
                "Task {} failed to check live status after recorder exit, url={}: {}",
                task_id,
                url,
                e
            );
            SegmentLoopAction::Stop
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn recorder_output_is_drained_and_stream_urls_are_redacted() {
        use tokio::io::AsyncWriteExt;
        let (reader, mut writer) = tokio::io::duplex(1024);
        let output =
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::VecDeque::new()));
        let collector = super::spawn_recorder_output_collector(
            Some(reader),
            "test-task".into(),
            "streamlink",
            "stdout",
            false,
            output.clone(),
        )
        .unwrap();
        writer
            .write_all(b"Stream ended: https://cdn.example/live?sign=private\nCookie: private\n")
            .await
            .unwrap();
        drop(writer);
        collector.await.unwrap();
        let recent = super::recent_recorder_output(&output).await.unwrap();
        assert!(recent.contains("Stream ended: <stream-url>"));
        assert!(!recent.contains("private"));
        assert!(!recent.contains("cdn.example"));
    }

    #[tokio::test]
    #[ignore = "requires a public Ximalaya live room, FFmpeg and a temporary BILIUP_RECORDINGS_DIR"]
    async fn ximalaya_live_recording_creates_two_audio_segments() {
        use crate::{checker::StreamlinkChecker, db::Db, state::AppState};
        use dashmap::DashMap;
        use std::sync::Arc;
        use tokio::{process::Command, sync::RwLock};

        let root =
            std::env::var("BILIUP_RECORDINGS_DIR").expect("set isolated recording directory");
        let canonical_root = std::fs::canonicalize(&root).expect("temporary root must exist");
        assert!(
            canonical_root.starts_with(std::fs::canonicalize(std::env::temp_dir()).unwrap())
                || canonical_root.starts_with(std::fs::canonicalize("/tmp").unwrap())
        );
        let url = std::env::var("XIMALAYA_TEST_URL")
            .unwrap_or_else(|_| "https://m.ximalaya.com/live/room/412".to_owned());
        let state = Arc::new(AppState {
            tasks: DashMap::new(),
            handles: DashMap::new(),
            checking_urls: DashMap::new(),
            db: Db::new(&format!("{root}/test.db")).await.expect("create isolated database"),
            checker: StreamlinkChecker::new(),
            recording_settings: Arc::new(RwLock::new(Default::default())),
            login_sessions: DashMap::new(),
        });
        assert!(state.checker.check_live(&url).await.expect("check live room"));
        assert!(state.checker.fetch_live_title(&url).await.is_some());
        let settings = shared::RecordingSettings {
            segment_time_sec: Some(60),
            min_upload_file_size_mb: 0,
            ..Default::default()
        };
        let runtime = crate::recording::build_runtime_config(&url, &settings);
        let task_id = format!("ximalaya-test-{}", uuid::Uuid::new_v4());
        let mut filenames = Vec::new();
        for _ in 0..2 {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(90),
                super::record_segment(&task_id, &url, &state, &runtime, None),
            )
            .await
            .expect("recording must reach time limit");
            assert!(result.limit_reached, "{:?}", result.terminal_error);
            let output = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name",
                    "-show_entries",
                    "format=duration,size",
                    "-of",
                    "json",
                ])
                .arg(&result.filename)
                .output()
                .await
                .expect("probe segment");
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let probe: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("probe JSON");
            assert!(
                probe["streams"]
                    .as_array()
                    .expect("streams")
                    .iter()
                    .any(|stream| stream["codec_type"] == "audio")
            );
            assert!(probe["format"]["duration"].as_str().unwrap().parse::<f64>().unwrap() > 0.0);
            println!("Ximalaya segment: {} {}", result.filename, probe);
            filenames.push(result.filename);
        }
        assert_ne!(filenames[0], filenames[1]);
    }

    use super::{
        ffmpeg_headers_for_input, is_bilibili_cdn_url, is_disk_full_message, is_xiaohongshu_cdn_url,
    };

    #[test]
    fn ffmpeg_headers_include_bilibili_referer_for_bilibili_cdn() {
        let headers = ffmpeg_headers_for_input("https://d1--ov-gotcha05.bilivideo.com/live.flv");

        assert!(is_bilibili_cdn_url("https://d1--ov-gotcha05.bilivideo.com/live.flv"));
        assert!(headers.contains("Referer: https://live.bilibili.com/"));
        assert!(headers.contains("User-Agent: Mozilla/5.0"));
    }

    #[test]
    fn ffmpeg_headers_keep_generic_user_agent_for_other_inputs() {
        let headers = ffmpeg_headers_for_input("https://example.com/live.m3u8");

        assert!(!headers.contains("Referer: https://live.bilibili.com/"));
        assert!(headers.contains("User-Agent: Mozilla/5.0"));
    }

    #[test]
    fn ffmpeg_headers_include_xiaohongshu_referer_for_xhs_cdn() {
        let input_url = "https://live-source-play.xhscdn.com/live/room.flv";
        let headers = ffmpeg_headers_for_input(input_url);

        assert!(is_xiaohongshu_cdn_url(input_url));
        assert!(headers.contains("Referer: https://app.xhs.cn/"));
        assert!(headers.contains("User-Agent: ios/7.830"));
    }

    #[test]
    fn disk_full_detector_recognizes_common_recorder_messages() {
        assert!(is_disk_full_message("OSError: [Errno 28] No space left on device"));
        assert!(is_disk_full_message("write failed: ENOSPC"));
        assert!(is_disk_full_message("fatal error: disk full"));
        assert!(!is_disk_full_message("network timeout"));
    }
}
