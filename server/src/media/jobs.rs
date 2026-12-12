//! Post-processing of recordings with ffmpeg, one job at a time at low priority.
//!
//! `finalize` makes a recording playable as soon as possible: a single-part H.264
//! recording is only remuxed into HLS (seconds). Anything else (VP8, codec or
//! resolution changes) is transcoded. `ladder` then adds lower qualities.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::recorder::{PartMeta, RecordingMeta};
use crate::db::{self, Db, Rendition};
use crate::hub::Hub;

const MAX_ATTEMPTS: i64 = 3;
/// ffmpeg reports progress about twice a second, however long the job; this long
/// without a report means it hangs, and the whole queue would wait behind it.
const FFMPEG_STALL: Duration = Duration::from_secs(5 * 60);
/// ffprobe reads at most every packet of one recording (seconds even for hours).
const PROBE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
pub struct Jobs {
    db: Db,
    raw_dir: PathBuf,
    public_dir: PathBuf,
    hub: Arc<Hub>,
    pub notify: Arc<Notify>,
    ffmpeg: String,
    ffprobe: String,
}

impl Jobs {
    pub fn new(db: Db, raw_dir: PathBuf, public_dir: PathBuf, hub: Arc<Hub>) -> Self {
        Jobs {
            db,
            raw_dir,
            public_dir,
            hub,
            notify: Arc::new(Notify::new()),
            ffmpeg: std::env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".into()),
            ffprobe: std::env::var("FFPROBE").unwrap_or_else(|_| "ffprobe".into()),
        }
    }

    pub fn spawn(&self) {
        let this = self.clone();
        tokio::spawn(async move { this.run().await });
    }

    pub async fn enqueue_finalize(&self, recording_id: &str) -> Result<()> {
        db::set_recording_status(&self.db, recording_id, "processing", None).await?;
        db::enqueue_job(&self.db, recording_id, "finalize").await?;
        self.notify.notify_one();
        Ok(())
    }

    async fn run(self) {
        loop {
            match db::claim_job(&self.db).await {
                Ok(Some(job)) => {
                    tracing::info!(recording = %job.recording_id, kind = %job.kind, "обработка записи");
                    let result = match job.kind.as_str() {
                        "finalize" => self.finalize(&job.recording_id).await,
                        "ladder" => self.ladder(&job.recording_id).await,
                        other => Err(anyhow::anyhow!("unknown job kind {other}")),
                    };
                    match result {
                        Ok(()) => {
                            let _ = db::finish_job(&self.db, job.id, None, false).await;
                        }
                        Err(e) => {
                            let msg = format!("{e:#}");
                            tracing::error!(recording = %job.recording_id, "ошибка обработки: {msg}");
                            let retry = job.attempts < MAX_ATTEMPTS;
                            let _ = db::finish_job(&self.db, job.id, Some(&msg), retry).await;
                            if !retry && job.kind == "finalize" {
                                let _ = db::set_recording_status(
                                    &self.db,
                                    &job.recording_id,
                                    "failed",
                                    Some(&msg),
                                )
                                .await;
                            }
                        }
                    }
                    self.hub.archive_changed();
                }
                Ok(None) => {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(60), self.notify.notified()).await;
                }
                Err(e) => {
                    tracing::error!("очередь задач: {e:#}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }

    async fn finalize(&self, id: &str) -> Result<()> {
        let raw = self.raw_dir.join(id);
        let mut parts: Vec<PartMeta> = match RecordingMeta::load(&raw) {
            Some(m) => m.parts,
            None => self.scan_parts(&raw).await,
        };
        parts.retain(|p| raw.join(&p.file).metadata().is_ok_and(|m| m.len() > 1024));
        if parts.is_empty() {
            // Nothing was recorded (the camera never connected): no archive entry.
            tracing::info!(recording = %id, "запись пуста, удаляю");
            sqlx::query("DELETE FROM recordings WHERE id = ?")
                .bind(id)
                .execute(&self.db)
                .await?;
            let _ = tokio::fs::remove_dir_all(&raw).await;
            return Ok(());
        }

        let out = self.public_dir.join("rec").join(id);
        let _ = tokio::fs::remove_dir_all(&out).await;
        tokio::fs::create_dir_all(out.join("v0")).await?;

        let copyable = parts.len() == 1 && parts[0].codec == "h264";
        let mut source = None;
        if copyable {
            match self.remux(&raw.join(&parts[0].file), &out.join("v0")).await {
                Ok(()) => {
                    let p = &parts[0];
                    source = Some((
                        p.width,
                        p.height,
                        p.codec_string
                            .clone()
                            .unwrap_or_else(|| "avc1.42e01f".into()),
                    ));
                }
                Err(e) => {
                    tracing::warn!("remux не удался, перекодирую: {e:#}");
                    let _ = tokio::fs::remove_dir_all(out.join("v0")).await;
                    tokio::fs::create_dir_all(out.join("v0")).await?;
                }
            }
        }
        let (width, height, codec) = match source {
            Some(s) => s,
            None => {
                let (w, h) = canvas_size(&parts);
                self.transcode_parts(&raw, &parts, (w, h), &out.join("v0"))
                    .await?;
                (w, h, high_profile_codec(w, h).to_string())
            }
        };

        let (duration_ms, avg, peak) = playlist_stats(&out.join("v0")).await?;
        let has_thumb = self.thumbnail(&out, duration_ms).await.is_ok();
        let renditions = vec![Rendition {
            dir: "v0".into(),
            codec,
            width,
            height,
            bandwidth: avg.max(1),
        }];
        write_master(&out, &[(renditions[0].clone(), peak)]).await?;
        db::set_recording_media(
            &self.db,
            id,
            duration_ms as i64,
            width,
            height,
            &renditions,
            has_thumb,
        )
        .await?;
        db::set_recording_status(&self.db, id, "ready", None).await?;
        db::enqueue_job(&self.db, id, "ladder").await?;
        // The HLS copy is now the source of truth.
        if std::env::var("KEEP_RAW").ok().as_deref() != Some("1") {
            let _ = tokio::fs::remove_dir_all(&raw).await;
        }
        tracing::info!(recording = %id, duration_s = duration_ms / 1000, "запись готова к просмотру");
        Ok(())
    }

    async fn ladder(&self, id: &str) -> Result<()> {
        let Some(rec) = db::get_recording(&self.db, id).await? else {
            return Ok(());
        };
        let out = self.public_dir.join("rec").join(id);
        let mut renditions: Vec<Rendition> =
            serde_json::from_str(&rec.renditions).unwrap_or_default();
        let Some(source) = renditions.first().cloned() else {
            return Ok(());
        };

        let mut variants = vec![(source.clone(), 0)];
        for (i, rung) in ladder_rungs(source.width, source.height)
            .into_iter()
            .enumerate()
        {
            let name = format!("v{}", i + 1);
            let dir = out.join(&name);
            let _ = tokio::fs::remove_dir_all(&dir).await;
            tokio::fs::create_dir_all(&dir).await?;
            let vf = format!("{}:flags=bicubic,setsar=1", rung.scale);
            let mut args = vec![
                "-i".to_string(),
                out.join("v0/index.m3u8").display().to_string(),
            ];
            args.extend(
                [
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0?",
                    "-vf",
                    &vf,
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-profile:v",
                    "high",
                    "-crf",
                    "23",
                    "-maxrate",
                    rung.maxrate,
                    "-bufsize",
                    rung.bufsize,
                    "-g",
                    "60",
                    "-keyint_min",
                    "60",
                    "-sc_threshold",
                    "0",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "96k",
                ]
                .map(String::from),
            );
            args.extend(hls_args(&dir));
            self.ffmpeg(&args)
                .await
                .with_context(|| format!("{}p", rung.short))?;
            let (_, avg, peak) = playlist_stats(&dir).await?;
            let (width, height) = rung.size;
            variants.push((
                Rendition {
                    dir: name,
                    codec: high_profile_codec(width, height).into(),
                    width,
                    height,
                    bandwidth: avg,
                },
                peak,
            ));
        }
        // Peak of the source rendition for the master playlist.
        let (_, _, peak0) = playlist_stats(&out.join("v0")).await?;
        variants[0].1 = peak0;
        write_master(&out, &variants).await?;
        renditions = variants.into_iter().map(|(r, _)| r).collect();
        db::set_recording_media(
            &self.db,
            id,
            rec.duration_ms.unwrap_or(0),
            rec.width.map_or(source.width, |w| w as u32),
            rec.height.map_or(source.height, |h| h as u32),
            &renditions,
            rec.has_thumb,
        )
        .await?;
        Ok(())
    }

    async fn remux(&self, input: &Path, dir: &Path) -> Result<()> {
        let mut args = vec!["-i".to_string(), input.display().to_string()];
        args.extend(
            [
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                "-ac",
                "2",
                "-af",
                "aresample=async=1000",
            ]
            .map(String::from),
        );
        args.extend(hls_args(dir));
        self.ffmpeg(&args).await
    }

    /// Normalizes every part to the same `canvas` and codec, then joins them.
    /// Parts of another shape are scaled to fit and padded with black.
    /// Each intermediate is cut to exactly its video duration (audio padded with
    /// silence), so joining cannot drift or truncate; the result is verified.
    async fn transcode_parts(
        &self,
        raw: &Path,
        parts: &[PartMeta],
        canvas: (u32, u32),
        dir: &Path,
    ) -> Result<()> {
        let (width, height) = canvas;
        let tmp = raw.join("tmp");
        let _ = tokio::fs::remove_dir_all(&tmp).await;
        tokio::fs::create_dir_all(&tmp).await?;
        let mut list = String::new();
        let mut expected = 0.0f64;
        for (i, part) in parts.iter().enumerate() {
            let input = raw.join(&part.file);
            let duration = self.video_duration(&input).await.unwrap_or(0.0);
            if duration < 0.1 {
                tracing::warn!(file = %part.file, "часть без видео пропущена");
                continue;
            }
            expected += duration;
            let out = tmp.join(format!("p{i:03}.mp4"));
            let has_audio = self.has_audio(&input).await;
            let video = format!(
                "[0:v]scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2,\
                 pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30,setpts=PTS-STARTPTS[v]"
            );
            let graph = if has_audio {
                format!("{video};[0:a]aresample=48000:async=1000,asetpts=PTS-STARTPTS,apad[a]")
            } else {
                format!("{video};[1:a]anull[a]")
            };
            let mut args = vec!["-i".to_string(), input.display().to_string()];
            if !has_audio {
                args.extend(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"].map(String::from));
            }
            args.extend(
                [
                    "-filter_complex",
                    &graph,
                    "-map",
                    "[v]",
                    "-map",
                    "[a]",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-profile:v",
                    "high",
                    "-crf",
                    "21",
                    "-maxrate",
                    "6M",
                    "-bufsize",
                    "12M",
                    "-g",
                    "60",
                    "-keyint_min",
                    "60",
                    "-sc_threshold",
                    "0",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "160k",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-t",
                ]
                .map(String::from),
            );
            args.push(format!("{duration:.3}"));
            args.push(out.display().to_string());
            self.ffmpeg(&args)
                .await
                .with_context(|| format!("перекодирование {}", part.file))?;
            list.push_str(&format!(
                "file '{}'\n",
                out.display().to_string().replace('\'', "'\\''")
            ));
        }
        if list.is_empty() {
            bail!("ни в одной части нет видео");
        }
        let list_path = tmp.join("list.txt");
        tokio::fs::write(&list_path, list).await?;
        let mut args = ["-f", "concat", "-safe", "0", "-i"]
            .map(String::from)
            .to_vec();
        args.push(list_path.display().to_string());
        args.extend(["-c", "copy"].map(String::from));
        args.extend(hls_args(dir));
        let result = self.ffmpeg(&args).await;
        let _ = tokio::fs::remove_dir_all(&tmp).await;
        result?;
        let (got_ms, _, _) = playlist_stats(dir).await?;
        let got = got_ms as f64 / 1000.0;
        if (got - expected).abs() > 2.0 + expected * 0.02 {
            bail!("длительность после склейки {got:.1} с, ожидалось {expected:.1} с");
        }
        Ok(())
    }

    async fn video_duration(&self, input: &Path) -> Option<f64> {
        // Last video packet time; live Matroska files have no duration header.
        let out = self
            .probe(
                &[
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                ],
                input,
            )
            .await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let times: Vec<f64> = text
            .lines()
            .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
            .collect();
        let first = times.iter().cloned().fold(f64::INFINITY, f64::min);
        let last = times.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        (times.len() > 1).then(|| last - first + 1.0 / 30.0)
    }

    async fn thumbnail(&self, out: &Path, duration_ms: u64) -> Result<()> {
        let at = ((duration_ms as f64 / 1000.0) * 0.1).clamp(0.0, 30.0);
        let mut args = vec!["-ss".to_string(), format!("{at:.2}")];
        args.extend([
            "-i".to_string(),
            out.join("v0/index.m3u8").display().to_string(),
        ]);
        args.extend(["-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "4"].map(String::from));
        args.push(out.join("thumb.jpg").display().to_string());
        self.ffmpeg(&args).await
    }

    /// Rebuilds part info from the files when meta.json is missing (hard crash).
    async fn scan_parts(&self, raw: &Path) -> Vec<PartMeta> {
        let mut files = Vec::new();
        if let Ok(mut dir) = tokio::fs::read_dir(raw).await {
            while let Ok(Some(e)) = dir.next_entry().await {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("part-") && name.ends_with(".mkv") {
                    files.push(name);
                }
            }
        }
        files.sort();
        let mut parts = Vec::new();
        for file in files {
            let args = [
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height",
                "-of",
                "csv=p=0",
            ];
            let Some(out) = self.probe(&args, &raw.join(&file)).await else {
                continue;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let mut f = text.trim().split(',');
            let (Some(codec), Some(w), Some(h)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            parts.push(PartMeta {
                file,
                codec: codec.to_string(),
                codec_string: None,
                width: w.parse().unwrap_or(0),
                height: h.parse().unwrap_or(0),
                first_ms: 0,
                last_ms: 0,
            });
        }
        parts
    }

    async fn has_audio(&self, input: &Path) -> bool {
        let args = [
            "-v",
            "error",
            "-select_streams",
            "a",
            "-count_packets",
            "-show_entries",
            "stream=nb_read_packets",
            "-of",
            "csv=p=0",
        ];
        match self.probe(&args, input).await {
            Some(o) => {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(0)
                    > 0
            }
            None => false,
        }
    }

    /// Runs ffprobe on one file; `None` if it fails to start or takes too long (killed).
    async fn probe(&self, args: &[&str], input: &Path) -> Option<std::process::Output> {
        let mut cmd = Command::new(&self.ffprobe);
        cmd.args(args)
            .arg(input)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match timeout(PROBE_TIMEOUT, cmd.output()).await {
            Ok(out) => out.ok(),
            Err(_) => {
                tracing::warn!(file = %input.display(), "ffprobe завис, остановлен");
                None
            }
        }
    }

    async fn ffmpeg(&self, args: &[String]) -> Result<()> {
        run_ffmpeg(&self.ffmpeg, args, FFMPEG_STALL).await
    }
}

/// Runs ffmpeg at low priority. It must keep reporting progress: one that stays silent
/// for `stall` is killed, so a hung process cannot block the queue for good.
async fn run_ffmpeg(program: &str, args: &[String], stall: Duration) -> Result<()> {
    let mut cmd = if cfg!(unix) {
        let mut c = Command::new("nice");
        c.args(["-n", "10"]).arg(program);
        c
    } else {
        Command::new(program)
    };
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-nostats",
        "-progress",
        "pipe:1",
    ])
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .context("ffmpeg не запустился (установлен ли ffmpeg?)")?;
    let stdout = child.stdout.take().context("ffmpeg stdout")?;
    let mut stderr = child.stderr.take().context("ffmpeg stderr")?;
    // Errors are collected on the side so a full pipe can never stall ffmpeg itself.
    let errors = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        buf
    });
    let mut progress = BufReader::new(stdout).lines();
    loop {
        match timeout(stall, progress.next_line()).await {
            Ok(Ok(Some(_))) => {}
            // Output closed: ffmpeg is exiting.
            Ok(Ok(None) | Err(_)) => break,
            Err(_) => {
                let _ = child.kill().await;
                errors.abort();
                bail!(
                    "ffmpeg завис: нет прогресса {} с, остановлен",
                    stall.as_secs()
                );
            }
        }
    }
    let status = match timeout(stall, child.wait()).await {
        Ok(status) => status.context("ffmpeg")?,
        Err(_) => {
            let _ = child.kill().await;
            bail!("ffmpeg не завершился, остановлен");
        }
    };
    if !status.success() {
        let err = errors.await.unwrap_or_default();
        let err = String::from_utf8_lossy(&err);
        let tail: String = err
            .lines()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        bail!("ffmpeg: {tail}");
    }
    Ok(())
}

fn hls_args(dir: &Path) -> Vec<String> {
    let mut v = [
        "-f",
        "hls",
        "-hls_time",
        "4",
        "-hls_playlist_type",
        "vod",
        "-hls_segment_type",
        "fmp4",
        "-hls_fmp4_init_filename",
        "init.mp4",
        "-hls_flags",
        "independent_segments",
        "-hls_segment_filename",
    ]
    .map(String::from)
    .to_vec();
    v.push(dir.join("seg_%05d.m4s").display().to_string());
    v.push(dir.join("index.m3u8").display().to_string());
    v
}

/// Frame of short side `short` with the orientation and aspect ratio of a `w×h`
/// source. The long side is rounded to even exactly like ffmpeg rounds
/// `scale=-2:N` / `scale=N:-2`, so this is the size ffmpeg will produce.
/// An unknown (zero) source size counts as 16:9 landscape.
fn frame_size(w: u32, h: u32, short: u32) -> (u32, u32) {
    let (w, h) = if w == 0 || h == 0 { (16, 9) } else { (w, h) };
    let (src_long, src_short) = (u64::from(w.max(h)), u64::from(w.min(h)));
    // av_rescale(short, src_long, src_short * 2) * 2, rounding half up.
    let long = ((u64::from(short) * src_long + src_short) / (2 * src_short) * 2) as u32;
    if w >= h { (long, short) } else { (short, long) }
}

/// Canvas that all parts of a transcoded recording share. Its shape is that of
/// the part covering most of the recording (the longest; the largest when
/// durations are unknown), so a portrait broadcast stays portrait. Its short side
/// is 1080 if any part is Full HD, else 720.
fn canvas_size(parts: &[PartMeta]) -> (u32, u32) {
    let known = || parts.iter().filter(|p| p.width > 0 && p.height > 0);
    let main = known().max_by_key(|p| {
        (
            p.last_ms.saturating_sub(p.first_ms),
            u64::from(p.width) * u64::from(p.height),
        )
    });
    let sharpest = known().map(|p| p.width.min(p.height)).max().unwrap_or(720);
    let short = if sharpest >= 1000 { 1080 } else { 720 };
    main.map_or(frame_size(16, 9, short), |p| {
        frame_size(p.width, p.height, short)
    })
}

/// A lower quality made by `ladder`.
#[derive(Debug, PartialEq)]
struct Rung {
    /// Short side: the "720" of 720p, whichever way the video is turned.
    short: u32,
    /// Output width × height, as written to the master playlist.
    size: (u32, u32),
    /// ffmpeg scale filter that produces `size` and keeps the aspect ratio.
    scale: String,
    maxrate: &'static str,
    bufsize: &'static str,
}

/// Up to two lower qualities (720/480/360 by the short side) clearly below a
/// `w×h` source. Portrait sources are scaled by width so they stay portrait.
fn ladder_rungs(w: u32, h: u32) -> Vec<Rung> {
    let source_short = if w == 0 || h == 0 { 720 } else { w.min(h) };
    [
        (720, "2800k", "5600k"),
        (480, "1200k", "2400k"),
        (360, "700k", "1400k"),
    ]
    .into_iter()
    .filter(|(short, _, _)| short + 60 < source_short)
    .take(2)
    .map(|(short, maxrate, bufsize)| Rung {
        short,
        size: frame_size(w, h, short),
        scale: if w >= h {
            format!("scale=-2:{short}")
        } else {
            format!("scale={short}:-2")
        },
        maxrate,
        bufsize,
    })
    .collect()
}

/// RFC 6381 string for H.264 High at the lowest level that fits `w×h` at 30 fps,
/// the level libx264 picks by itself. Portrait and landscape of the same size
/// get the same level.
fn high_profile_codec(w: u32, h: u32) -> &'static str {
    let (mb_w, mb_h) = (u64::from(w.div_ceil(16)), u64::from(h.div_ceil(16)));
    let mbs = mb_w * mb_h;
    // (max frame size in macroblocks, max macroblocks per second, codec) per level.
    const LEVELS: [(u64, u64, &str); 6] = [
        (1_620, 40_500, "avc1.64001e"),   // 3.0
        (3_600, 108_000, "avc1.64001f"),  // 3.1
        (5_120, 216_000, "avc1.640020"),  // 3.2
        (8_192, 245_760, "avc1.640028"),  // 4.0
        (8_704, 522_240, "avc1.64002a"),  // 4.2
        (22_080, 589_824, "avc1.640032"), // 5.0
    ];
    LEVELS
        .iter()
        .find(|(fs, mbps, _)| mbs <= *fs && mbs * 30 <= *mbps && mb_w.max(mb_h).pow(2) <= 8 * fs)
        .map_or("avc1.640033", |l| l.2)
}

/// Duration (ms), average and peak bitrate of an HLS rendition.
async fn playlist_stats(dir: &Path) -> Result<(u64, u64, u64)> {
    let text = tokio::fs::read_to_string(dir.join("index.m3u8")).await?;
    let mut total_s = 0.0f64;
    let mut total_bytes = 0u64;
    let mut peak = 0u64;
    let mut pending: Option<f64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending = rest.split(',').next().and_then(|d| d.parse().ok());
        } else if !line.starts_with('#')
            && !line.trim().is_empty()
            && let Some(d) = pending.take()
        {
            let size = tokio::fs::metadata(dir.join(line.trim()))
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            total_s += d;
            total_bytes += size;
            if d > 0.5 {
                peak = peak.max((size as f64 * 8.0 / d) as u64);
            }
        }
    }
    if total_s <= 0.0 {
        bail!("пустой плейлист");
    }
    let avg = (total_bytes as f64 * 8.0 / total_s) as u64;
    Ok(((total_s * 1000.0) as u64, avg, peak.max(avg)))
}

async fn write_master(out: &Path, variants: &[(Rendition, u64)]) -> Result<()> {
    let mut sorted: Vec<&(Rendition, u64)> = variants.iter().collect();
    sorted.sort_by_key(|(r, _)| r.bandwidth);
    let mut m = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for (r, peak) in sorted {
        m.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={},AVERAGE-BANDWIDTH={},RESOLUTION={}x{},CODECS=\"{},mp4a.40.2\"\n{}/index.m3u8\n",
            (*peak).max(r.bandwidth),
            r.bandwidth,
            r.width,
            r.height,
            r.codec,
            r.dir
        ));
    }
    let tmp = out.join("master.m3u8.tmp");
    tokio::fs::write(&tmp, m).await?;
    tokio::fs::rename(tmp, out.join("master.m3u8")).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for ffmpeg: a shell script that ignores its arguments.
    #[cfg(unix)]
    fn fake_ffmpeg(name: &str, script: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("schoollive-{name}-{}", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_ffmpeg_is_stopped() {
        let hung = fake_ffmpeg("hung", "sleep 30");
        let started = std::time::Instant::now();
        let err = run_ffmpeg(&hung, &[], Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("завис"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stopped after {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_file(hung);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn long_ffmpeg_with_progress_is_not_stopped() {
        let busy = fake_ffmpeg(
            "busy",
            "for i in 1 2 3 4 5 6; do echo progress=continue; sleep 0.25; done",
        );
        run_ffmpeg(&busy, &[], Duration::from_millis(800))
            .await
            .unwrap();
        let _ = std::fs::remove_file(busy);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_errors_are_reported() {
        let failing = fake_ffmpeg("failing", "echo 'Invalid data found' >&2; exit 1");
        let err = run_ffmpeg(&failing, &[], Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid data found"), "{err}");
        let _ = std::fs::remove_file(failing);
    }

    fn part(width: u32, height: u32, first_ms: u64, last_ms: u64) -> PartMeta {
        PartMeta {
            file: "part-001.mkv".into(),
            codec: "vp8".into(),
            codec_string: None,
            width,
            height,
            first_ms,
            last_ms,
        }
    }

    fn sizes(w: u32, h: u32) -> Vec<(u32, u32)> {
        ladder_rungs(w, h).into_iter().map(|r| r.size).collect()
    }

    #[test]
    fn frame_size_keeps_shape_and_rounds_like_ffmpeg() {
        // 16:9
        assert_eq!(frame_size(1920, 1080, 720), (1280, 720));
        assert_eq!(frame_size(1920, 1080, 480), (854, 480)); // 853.3 -> 854, as scale=-2:480
        assert_eq!(frame_size(1280, 720, 360), (640, 360));
        // 9:16 phone held upright
        assert_eq!(frame_size(720, 1280, 720), (720, 1280));
        assert_eq!(frame_size(1080, 1920, 720), (720, 1280));
        assert_eq!(frame_size(1080, 1920, 480), (480, 854));
        assert_eq!(frame_size(720, 1280, 360), (360, 640));
        // 4:3
        assert_eq!(frame_size(640, 480, 720), (960, 720));
        assert_eq!(frame_size(1440, 1080, 480), (640, 480));
        assert_eq!(frame_size(480, 640, 360), (360, 480));
        // Unknown size falls back to 16:9 landscape.
        assert_eq!(frame_size(0, 0, 720), (1280, 720));
    }

    #[test]
    fn canvas_follows_the_main_part() {
        // Portrait broadcast: no more 1920x1080 canvas with burned-in pillarbox.
        assert_eq!(canvas_size(&[part(720, 1280, 0, 60_000)]), (720, 1280));
        assert_eq!(canvas_size(&[part(1080, 1920, 0, 60_000)]), (1080, 1920));
        assert_eq!(canvas_size(&[part(1280, 720, 0, 60_000)]), (1280, 720));
        assert_eq!(canvas_size(&[part(1920, 1080, 0, 60_000)]), (1920, 1080));
        assert_eq!(canvas_size(&[part(640, 480, 0, 60_000)]), (960, 720));
        // Phone rotated: the longer part decides, the other is fitted into it.
        assert_eq!(
            canvas_size(&[part(1280, 720, 0, 5_000), part(720, 1280, 5_000, 600_000)]),
            (720, 1280)
        );
        assert_eq!(
            canvas_size(&[
                part(1280, 720, 0, 600_000),
                part(720, 1280, 600_000, 605_000)
            ]),
            (1280, 720)
        );
        // A Full HD part lifts the whole recording to a 1080 short side.
        assert_eq!(
            canvas_size(&[
                part(720, 1280, 0, 600_000),
                part(1920, 1080, 600_000, 605_000)
            ]),
            (1080, 1920)
        );
        // Durations unknown (parts rebuilt from files): the largest part decides.
        assert_eq!(
            canvas_size(&[part(640, 360, 0, 0), part(720, 1280, 0, 0)]),
            (720, 1280)
        );
        // Nothing known: 16:9 at 720.
        assert_eq!(canvas_size(&[part(0, 0, 0, 0)]), (1280, 720));
    }

    #[test]
    fn ladder_picks_rungs_by_short_side() {
        assert_eq!(sizes(1920, 1080), [(1280, 720), (854, 480)]);
        assert_eq!(sizes(1280, 720), [(854, 480), (640, 360)]);
        assert_eq!(sizes(1080, 1920), [(720, 1280), (480, 854)]);
        assert_eq!(sizes(720, 1280), [(480, 854), (360, 640)]);
        assert_eq!(sizes(1440, 1080), [(960, 720), (640, 480)]);
        assert_eq!(sizes(960, 720), [(640, 480), (480, 360)]);
        assert_eq!(sizes(640, 480), [(480, 360)]);
        assert!(sizes(640, 360).is_empty());

        let portrait = ladder_rungs(720, 1280);
        assert_eq!(portrait[0].scale, "scale=480:-2");
        assert_eq!(portrait[0].short, 480);
        assert_eq!(portrait[0].maxrate, "1200k");
        assert_eq!(ladder_rungs(1280, 720)[0].scale, "scale=-2:480");
    }

    #[test]
    fn codec_level_depends_on_frame_area_not_orientation() {
        assert_eq!(high_profile_codec(640, 360), "avc1.64001e");
        assert_eq!(high_profile_codec(854, 480), "avc1.64001f"); // 1620 MB × 30 fps is over level 3.0
        assert_eq!(high_profile_codec(480, 854), "avc1.64001f");
        assert_eq!(high_profile_codec(1280, 720), "avc1.64001f");
        assert_eq!(high_profile_codec(720, 1280), "avc1.64001f");
        assert_eq!(high_profile_codec(960, 720), "avc1.64001f");
        assert_eq!(high_profile_codec(1920, 1080), "avc1.640028");
        assert_eq!(high_profile_codec(1080, 1920), "avc1.640028");
        assert_eq!(high_profile_codec(1440, 1080), "avc1.640028");
    }
}
