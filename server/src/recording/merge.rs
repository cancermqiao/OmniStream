use std::{
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::Value;
use tokio::process::Command;

const SHORT_SEGMENT_SECONDS: f64 = 300.0;
const MAX_MERGED_SECONDS: f64 = 7200.0;

struct Clip {
    filename: String,
    duration: f64,
    signature: Value,
    started_at: Option<i64>,
    ended_at: i64,
    bytes: u64,
}

pub(super) struct PreparedUpload {
    pub(super) filenames: Vec<String>,
    directory: PathBuf,
}

impl PreparedUpload {
    pub(super) async fn cleanup(&self) {
        if let Err(error) = tokio::fs::remove_dir_all(&self.directory).await {
            tracing::warn!(
                "Failed to clean merged upload directory {}: {}",
                self.directory.display(),
                error
            );
        }
    }
}

pub(super) async fn prepare(task_id: &str, filenames: &[String]) -> Option<PreparedUpload> {
    if filenames.len() < 2 {
        return None;
    }
    match prepare_inner(task_id, filenames).await {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(
                "Task {} short-segment merge skipped; original files retained: {:#}",
                task_id,
                error
            );
            None
        }
    }
}

async fn probe(filename: &str) -> Result<Clip> {
    let mut command = Command::new("ffprobe");
    command.args(["-v", "error", "-show_data_hash", "sha256", "-show_entries",
        "format=format_name,start_time,duration:stream=codec_type,codec_name,width,height,pix_fmt,sample_rate,channels,channel_layout,extradata_hash", "-of", "json"])
        .arg(filename).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output()).await??;
    ensure!(output.status.success(), "ffprobe failed for {filename}");
    let body: Value = serde_json::from_slice(&output.stdout)?;
    let format = &body["format"];
    let end = format["duration"].as_str().context("missing media duration")?.parse::<f64>()?;
    let signature = Value::Array(
        body["streams"]
            .as_array()
            .context("missing media streams")?
            .iter()
            .filter(|stream| matches!(stream["codec_type"].as_str(), Some("audio" | "video")))
            .cloned()
            .collect(),
    );
    ensure!(
        signature.as_array().is_some_and(|streams| !streams.is_empty()),
        "no audio/video streams"
    );
    // FLV headers may contain elapsed duration or the final source timestamp.
    // Measure packet timestamps instead of guessing which convention was used.
    let duration = if format["format_name"].as_str() == Some("flv") {
        packet_duration(
            filename,
            signature.as_array().unwrap().iter().any(|stream| stream["codec_type"] == "video"),
        )
        .await?
    } else {
        end
    };
    ensure!(duration.is_finite() && duration > 0.0, "invalid media duration");
    let metadata = tokio::fs::metadata(filename).await?;
    let started_at = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.rsplit_once('-').map(|(_, timestamp)| timestamp))
        .and_then(|timestamp| {
            chrono::NaiveDateTime::parse_from_str(timestamp, "%Y%m%d_%H%M%S").ok()
        })
        .and_then(|date| date.and_local_timezone(chrono::Local).single())
        .map(|date| date.timestamp());
    Ok(Clip {
        filename: filename.to_string(),
        duration,
        signature,
        started_at,
        ended_at: metadata.modified()?.duration_since(UNIX_EPOCH)?.as_secs() as i64,
        bytes: metadata.len(),
    })
}

async fn packet_duration(filename: &str, has_video: bool) -> Result<f64> {
    let mut command = Command::new("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            if has_video { "v:0" } else { "a:0" },
            "-show_entries",
            "packet=pts_time,duration_time",
            "-of",
            "json",
        ])
        .arg(filename)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output()).await??;
    ensure!(output.status.success(), "failed to inspect FLV packet timestamps");
    let body: Value = serde_json::from_slice(&output.stdout)?;
    let mut start = f64::INFINITY;
    let mut end = f64::NEG_INFINITY;
    for packet in body["packets"].as_array().context("missing FLV packets")? {
        if let Some(pts) = packet["pts_time"]
            .as_str()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
        {
            let duration = packet["duration_time"]
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0)
                .max(0.0);
            start = start.min(pts);
            end = end.max(pts + duration);
        }
    }
    ensure!(start.is_finite() && end.is_finite() && end > start, "invalid FLV packet timestamps");
    Ok(end - start)
}

fn groups(clips: &[Clip]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut duration = 0.0;
    for (index, clip) in clips.iter().enumerate() {
        let can_append = groups.last().and_then(|group| group.last()).is_some_and(|&previous| {
            let previous = &clips[previous];
            clip.duration < SHORT_SEGMENT_SECONDS
                && previous.duration < SHORT_SEGMENT_SECONDS
                && clip.signature == previous.signature
                && Path::new(&clip.filename).parent() == Path::new(&previous.filename).parent()
                && clip
                    .started_at
                    .is_some_and(|start| (-5..=120).contains(&(start - previous.ended_at)))
                && duration + clip.duration <= MAX_MERGED_SECONDS
        });
        if can_append {
            groups.last_mut().expect("existing group").push(index);
            duration += clip.duration;
        } else {
            groups.push(vec![index]);
            duration = clip.duration;
        }
    }
    groups
}

async fn prepare_inner(task_id: &str, filenames: &[String]) -> Result<Option<PreparedUpload>> {
    let mut clips = Vec::new();
    for filename in filenames {
        clips.push(probe(filename).await?);
    }
    let groups = groups(&clips);
    if !groups.iter().any(|group| group.len() > 1) {
        return Ok(None);
    }
    let snapshot = crate::storage_guard::recording_disk_space_snapshot()
        .await
        .map_err(|error| anyhow!(error))?;
    let required = groups
        .iter()
        .filter(|group| group.len() > 1)
        .flatten()
        .fold(64 * 1024 * 1024u64, |bytes, &index| {
            bytes.saturating_add(clips[index].bytes.saturating_mul(2))
        });
    let reserve = snapshot.total_kb.saturating_mul(1024) / 50;
    ensure!(
        snapshot.available_kb.saturating_mul(1024) >= required.saturating_add(reserve),
        "insufficient free space for safe remux and merge"
    );
    let parent = Path::new(&filenames[0]).parent().context("recording has no parent directory")?;
    let directory = parent.join(".upload-prepared").join(uuid::Uuid::new_v4().to_string());
    tokio::fs::create_dir_all(&directory).await?;
    let result = build_groups(&clips, &groups, &directory).await;
    match result {
        Ok(filenames) => {
            tracing::info!(
                "Task {} prepared short segments for upload: source_files={}, upload_parts={}; originals retained until successful post-processing",
                task_id,
                clips.len(),
                filenames.len()
            );
            Ok(Some(PreparedUpload { filenames, directory }))
        }
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&directory).await;
            Err(error)
        }
    }
}

async fn ffmpeg(args: &[&str], input: &Path, output: &Path) -> Result<()> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg("-i")
        .arg(input)
        .args([
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-c",
            "copy",
            "-avoid_negative_ts",
            "make_zero",
            "-movflags",
            "+faststart",
        ])
        .arg(output)
        .kill_on_drop(true);
    let result = tokio::time::timeout(Duration::from_secs(300), command.output()).await??;
    ensure!(
        result.status.success(),
        "ffmpeg merge/remux failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

async fn build_groups(
    clips: &[Clip],
    groups: &[Vec<usize>],
    directory: &Path,
) -> Result<Vec<String>> {
    let mut filenames = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        if group.len() == 1 {
            filenames.push(clips[group[0]].filename.clone());
            continue;
        }
        let mut remuxed = Vec::new();
        for &index in group {
            let output = directory.join(format!("remux-{index}.mp4"));
            ffmpeg(&[], Path::new(&clips[index].filename), &output).await?;
            let normalized = probe(&output.to_string_lossy()).await?;
            ensure!(
                (normalized.duration - clips[index].duration).abs() < 2.0,
                "remux duration differs from source"
            );
            remuxed.push(output);
        }
        // Relative names are generated internally; source paths never enter concat syntax.
        let manifest = directory.join(format!("concat-{group_index}.txt"));
        let content = remuxed
            .iter()
            .map(|path| format!("file '{}'\n", path.file_name().unwrap().to_str().unwrap()))
            .collect::<String>();
        tokio::fs::write(&manifest, content).await?;
        let first = Path::new(&clips[group[0]].filename)
            .file_stem()
            .context("missing file stem")?
            .to_string_lossy();
        let merged = directory.join(format!("{first}-merged.mp4"));
        ffmpeg(&["-f", "concat", "-safe", "1"], &manifest, &merged).await?;
        let actual = probe(&merged.to_string_lossy()).await?;
        let expected = group.iter().map(|&index| clips[index].duration).sum::<f64>();
        ensure!(
            (actual.duration - expected).abs() < 2.0,
            "merged duration differs from source clips"
        );
        for path in remuxed {
            tokio::fs::remove_file(path).await?;
        }
        tokio::fs::remove_file(manifest).await?;
        filenames.push(merged.to_string_lossy().to_string());
    }
    Ok(filenames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(index: i64, duration: f64) -> Clip {
        Clip {
            filename: format!("/recordings/FY/{index}.mp4"),
            duration,
            signature: serde_json::json!([{"codec_name":"h264"}]),
            started_at: Some(index * 100),
            ended_at: index * 100 + 95,
            bytes: 1,
        }
    }

    #[test]
    fn grouping_preserves_long_clips_codec_changes_and_night_boundaries() {
        let mut clips = vec![
            clip(0, 80.0),
            clip(1, 80.0),
            clip(2, 400.0),
            clip(3, 80.0),
            clip(4, 80.0),
            clip(5, 80.0),
        ];
        clips[4].signature = serde_json::json!([{"codec_name":"hevc"}]);
        clips[5].started_at = Some(100000);
        assert_eq!(groups(&clips), vec![vec![0, 1], vec![2], vec![3], vec![4], vec![5]]);
    }

    #[test]
    fn merged_parts_stay_within_two_hours() {
        let clips = (0..100).map(|index| clip(index, 299.0)).collect::<Vec<_>>();
        let groups = groups(&clips);
        assert_eq!(groups.iter().flatten().count(), clips.len());
        assert!(groups.iter().all(|group| group.len() as f64 * 299.0 <= MAX_MERGED_SECONDS));
    }

    #[tokio::test]
    async fn merge_normalizes_flv_timestamps_and_keeps_original_files() {
        let directory =
            std::env::temp_dir().join(format!("omnistream-merge-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let mut originals = Vec::new();
        for (index, timestamp) in ["20261202_190000", "20261202_190002"].into_iter().enumerate() {
            let path = directory.join(format!("FY-{timestamp}.mp4"));
            let status = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=blue:s=160x90:r=25",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=44100",
                    "-t",
                    "1.5",
                    "-c:v",
                    "libx264",
                    "-c:a",
                    "aac",
                    "-output_ts_offset",
                    &(10 + index * 10).to_string(),
                    "-f",
                    "flv",
                ])
                .arg(&path)
                .status()
                .await
                .expect("ffmpeg is required for media merge tests");
            assert!(status.success());
            let start = chrono::NaiveDateTime::parse_from_str(timestamp, "%Y%m%d_%H%M%S")
                .unwrap()
                .and_local_timezone(chrono::Local)
                .single()
                .unwrap()
                .timestamp();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(start as u64 + 2))
                .unwrap();
            originals.push(path.to_string_lossy().to_string());
        }
        let before =
            originals.iter().map(|filename| std::fs::read(filename).unwrap()).collect::<Vec<_>>();
        let prepared = prepare_inner("media-test", &originals)
            .await
            .unwrap()
            .expect("two short clips should merge");
        assert_eq!(prepared.filenames.len(), 1);
        let merged = probe(&prepared.filenames[0]).await.unwrap();
        assert!((merged.duration - 3.0).abs() < 0.3, "duration={}", merged.duration);
        assert!(
            merged
                .signature
                .as_array()
                .unwrap()
                .iter()
                .any(|stream| stream["codec_type"] == "video")
        );
        assert!(
            merged
                .signature
                .as_array()
                .unwrap()
                .iter()
                .any(|stream| stream["codec_type"] == "audio")
        );
        for (index, filename) in originals.iter().enumerate() {
            assert_eq!(std::fs::read(filename).unwrap(), before[index]);
        }
        prepared.cleanup().await;
        assert!(originals.iter().all(|filename| Path::new(filename).exists()));
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn malformed_media_falls_back_without_deleting_sources() {
        let directory =
            std::env::temp_dir().join(format!("omnistream-merge-invalid-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let originals = [directory.join("a.mp4"), directory.join("b.mp4")];
        for path in &originals {
            tokio::fs::write(path, b"invalid media").await.unwrap();
        }
        let filenames =
            originals.iter().map(|path| path.to_string_lossy().to_string()).collect::<Vec<_>>();
        assert!(prepare("invalid-media-test", &filenames).await.is_none());
        assert!(originals.iter().all(|path| std::fs::read(path).unwrap() == b"invalid media"));
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }
}
