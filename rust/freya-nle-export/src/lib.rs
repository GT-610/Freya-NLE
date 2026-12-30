#![forbid(unsafe_code)]

use freya_nle_audio::{TimelineAudioMixer, TimelineAudioSource};
use freya_nle_core::api::{
    AudioLayerPlan, ExportConfigurationError, ImageSequenceExportPlan, ImageSequenceExportRequest,
    VideoExportPlan, VideoExportRequest, export_codec_fallback, plan_export_audio_frame,
    plan_export_progress, plan_image_sequence_export, plan_video_export,
};
pub use freya_nle_core::api::{ExportImageFormat, ExportProgressPlan};
use freya_nle_core::exo::ScriptAudio;
use freya_nle_media::{
    StillImageFormat, VideoEncoder, VideoEncoderConfig, VideoFrame,
    available_audio_encoders as media_audio_encoders,
    available_video_encoders as media_video_encoders, save_still_image,
};
use freya_nle_preview::{MediaPreview, PreviewScene, PreviewSurface};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportProject {
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub duration: i32,
    pub sample_rate: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    Video,
    ImageSequence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRequest {
    pub mode: ExportMode,
    pub output_path: PathBuf,
    pub image_format: ExportImageFormat,
    pub video_codec: String,
    pub crf: Option<i32>,
    pub bitrate_mbps: i32,
    pub preset: String,
    pub profile: String,
    pub audio_codec: String,
    pub audio_bitrate_kbps: i32,
    pub full_range: bool,
    pub start_frame: i32,
    pub end_frame: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRuntimeSettings {
    pub image_quality: u8,
    pub sequence_padding: i32,
    pub progress_interval: i32,
    pub max_plugin_block_size: usize,
}

impl Default for ExportRuntimeSettings {
    fn default() -> Self {
        Self {
            image_quality: 95,
            sequence_padding: 6,
            progress_interval: 5,
            max_plugin_block_size: 1_024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportResult {
    pub success: bool,
    pub message: String,
    /// A warning about a successful export, such as clip audio it had to drop.
    ///
    /// Absent for a clean success, so a consumer can tell "nothing to report"
    /// from "the file is not what was asked for" without matching message text.
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportFrameRequest {
    pub project_instance_id: u64,
    pub frame: i32,
}

#[derive(Debug, Clone)]
pub enum ExportEvent {
    Progress(ExportProgressPlan),
    Finished(ExportResult),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportStartError {
    AlreadyRunning,
    Configuration(ExportConfigurationError),
    Worker(String),
}

impl fmt::Display for ExportStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => formatter.write_str("Export is already running"),
            Self::Configuration(error) => formatter.write_str(configuration_error_message(*error)),
            Self::Worker(error) => write!(formatter, "Export worker failed to start: {error}"),
        }
    }
}

impl std::error::Error for ExportStartError {}

impl From<ExportConfigurationError> for ExportStartError {
    fn from(error: ExportConfigurationError) -> Self {
        Self::Configuration(error)
    }
}

#[derive(Debug, Clone)]
enum ExportJob {
    Video {
        plan: VideoExportPlan,
        config: VideoEncoderConfig,
        fps: f64,
        max_plugin_block_size: usize,
        progress_interval: i32,
    },
    ImageSequence {
        plan: ImageSequenceExportPlan,
        output_directory: PathBuf,
        quality: u8,
        progress_interval: i32,
    },
}

impl ExportJob {
    fn start_frame(&self) -> i32 {
        match self {
            Self::Video { plan, .. } => plan.start_frame,
            Self::ImageSequence { plan, .. } => plan.start_frame,
        }
    }

    fn end_frame(&self) -> i32 {
        match self {
            Self::Video { plan, .. } => plan.end_frame,
            Self::ImageSequence { plan, .. } => plan.end_frame,
        }
    }

    fn total_frames(&self) -> i32 {
        match self {
            Self::Video { plan, .. } => plan.total_frames,
            Self::ImageSequence { plan, .. } => plan.total_frames,
        }
    }
}

struct ExportFrame {
    timeline_frame: i32,
    frame: VideoFrame,
    audio_sources: Vec<TimelineAudioSource>,
}

enum WorkerCommand {
    /// Mix before drawing so the visual scripts and encoder consume the same block.
    Mix {
        frame: i32,
        sources: Vec<TimelineAudioSource>,
        reply: Sender<Arc<ScriptAudio>>,
    },
    Frame(ExportFrame),
    Cancel,
}

enum WorkerEvent {
    FrameProcessed {
        done: i32,
        progress: Option<ExportProgressPlan>,
    },
    Finished {
        success: bool,
        message: String,
        notice: Option<String>,
    },
}

struct ActiveExport {
    project_instance_id: u64,
    job: ExportJob,
    next_frame: i32,
    ready_for_frame: bool,
    awaiting_decode: bool,
    pending_readback: Option<PendingExportFrame>,
    pending_audio: Option<Vec<TimelineAudioSource>>,
    commands: Sender<WorkerCommand>,
    events: Receiver<WorkerEvent>,
    worker: Option<JoinHandle<()>>,
    failure_override: Option<String>,
}

struct PendingExportFrame {
    timeline_frame: i32,
    width: u32,
    height: u32,
    timestamp_seconds: f64,
    audio_sources: Vec<TimelineAudioSource>,
}

pub struct ExportManager {
    media_preview: MediaPreview,
    preview: PreviewSurface,
    active: Option<ActiveExport>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl ExportManager {
    pub fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let preview = PreviewSurface::new(device, queue);
        Self {
            media_preview: preview.media_preview(wake.clone()),
            preview,
            active: None,
            wake,
        }
    }

    pub fn is_exporting(&self) -> bool {
        self.active.is_some()
    }

    pub fn start(
        &mut self,
        project_instance_id: u64,
        project: ExportProject,
        request: ExportRequest,
        settings: ExportRuntimeSettings,
    ) -> Result<i32, ExportStartError> {
        if self.active.is_some() {
            return Err(ExportStartError::AlreadyRunning);
        }
        let job = build_job(project, request, settings)?;
        let total_frames = job.total_frames();
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::channel();
        let worker_job = job.clone();
        let wake = self.wake.clone();
        let worker = thread::Builder::new()
            .name("freya-nle-export".to_owned())
            .spawn(move || run_export_worker(worker_job, command_receiver, event_sender, wake))
            .map_err(|error| ExportStartError::Worker(error.to_string()))?;
        self.media_preview.reset();
        self.active = Some(ActiveExport {
            project_instance_id,
            next_frame: job.start_frame(),
            ready_for_frame: true,
            awaiting_decode: false,
            pending_readback: None,
            pending_audio: None,
            commands: command_sender,
            events: event_receiver,
            worker: Some(worker),
            failure_override: None,
            job,
        });
        Ok(total_frames)
    }

    pub fn next_frame_request(&mut self) -> Option<ExportFrameRequest> {
        let active = self.active.as_mut()?;
        if !active.ready_for_frame || active.awaiting_decode || active.failure_override.is_some() {
            return None;
        }
        active.awaiting_decode = true;
        Some(ExportFrameRequest {
            project_instance_id: active.project_instance_id,
            frame: active.next_frame,
        })
    }

    pub fn submit_scene(
        &mut self,
        scene: PreviewScene,
        audio_plans: Vec<AudioLayerPlan>,
        project_path: Option<&Path>,
    ) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let sources = resolve_audio_sources(audio_plans, project_path);
        if matches!(active.job, ExportJob::Video { .. }) && scene.script_audio.is_some() {
            let (reply, receiver) = mpsc::channel();
            if active
                .commands
                .send(WorkerCommand::Mix {
                    frame: active.next_frame,
                    sources,
                    reply,
                })
                .is_err()
            {
                self.fail_current_frame("Export audio worker stopped unexpectedly".into());
                return;
            }
            self.media_preview.request_export(scene, receiver);
        } else {
            active.pending_audio = Some(sources);
            self.media_preview.request_fresh(scene);
        }
    }

    pub fn fail_current_frame(&mut self, message: String) {
        if let Some(active) = self.active.as_mut() {
            active.failure_override = Some(message);
            active.awaiting_decode = false;
            active.ready_for_frame = false;
            active.pending_audio = None;
            let _ = active.commands.send(WorkerCommand::Cancel);
        }
        self.preview.discard_pending_readback();
    }

    pub fn cancel(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.ready_for_frame = false;
            active.awaiting_decode = false;
            active.pending_audio = None;
            let _ = active.commands.send(WorkerCommand::Cancel);
        }
        self.preview.discard_pending_readback();
    }

    pub fn poll(&mut self) -> Vec<ExportEvent> {
        self.poll_decoded_frame();
        self.poll_pending_readback();
        self.poll_worker_events()
    }

    fn poll_decoded_frame(&mut self) {
        let Some(batch) = self.media_preview.poll() else {
            return;
        };
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if !active.awaiting_decode {
            return;
        }
        if !batch.errors.is_empty() {
            // The preview can skip an unreadable layer to keep editing responsive.
            // An export with that layer missing must fail before the worker
            // publishes its video or keeps the previously written sequence frames.
            let message = format!(
                "Frame render error: could not decode visual content at frame {}:\n{}",
                active.next_frame,
                batch.errors.join("\n")
            );
            self.fail_current_frame(message);
            return;
        }
        self.preview.compose(&batch.scene, batch.generation);
        let audio_sources = active.pending_audio.take().unwrap_or_default();
        let timestamp_seconds = match &active.job {
            ExportJob::Video { fps, .. } => f64::from(active.next_frame) / fps.max(1.0),
            ExportJob::ImageSequence { .. } => 0.0,
        };
        if let Err(error) = self.preview.begin_read_rgba() {
            active.failure_override = Some(format!("Frame grab error: {error}"));
            active.awaiting_decode = false;
            active.ready_for_frame = false;
            let _ = active.commands.send(WorkerCommand::Cancel);
            return;
        }
        active.pending_readback = Some(PendingExportFrame {
            timeline_frame: active.next_frame,
            width: batch.scene.width.max(1),
            height: batch.scene.height.max(1),
            timestamp_seconds,
            audio_sources,
        });
        active.awaiting_decode = false;
        active.ready_for_frame = false;
    }

    fn poll_pending_readback(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.pending_readback.is_none() {
            return;
        }
        match self.preview.poll_read_rgba() {
            Ok(None) => {}
            Ok(Some(rgba)) => {
                let Some(pending) = active.pending_readback.take() else {
                    return;
                };
                let frame = VideoFrame {
                    revision: freya_nle_media::next_frame_revision(),
                    width: pending.width,
                    height: pending.height,
                    rgba,
                    timestamp_seconds: pending.timestamp_seconds,
                };
                if active
                    .commands
                    .send(WorkerCommand::Frame(ExportFrame {
                        timeline_frame: pending.timeline_frame,
                        frame,
                        audio_sources: pending.audio_sources,
                    }))
                    .is_err()
                {
                    active.failure_override = Some("Export worker stopped unexpectedly".to_owned());
                }
            }
            Err(error) => {
                active.pending_readback = None;
                active.failure_override = Some(format!("Frame grab error: {error}"));
                active.awaiting_decode = false;
                active.ready_for_frame = false;
                let _ = active.commands.send(WorkerCommand::Cancel);
            }
        }
    }

    fn poll_worker_events(&mut self) -> Vec<ExportEvent> {
        let mut public_events = Vec::new();
        let mut finished = None;
        if let Some(active) = self.active.as_mut() {
            loop {
                match active.events.try_recv() {
                    Ok(WorkerEvent::FrameProcessed { done, progress }) => {
                        if let Some(progress) = progress {
                            public_events.push(ExportEvent::Progress(progress));
                        }
                        active.next_frame = active.job.start_frame().saturating_add(done);
                        active.ready_for_frame = active.next_frame < active.job.end_frame();
                    }
                    Ok(WorkerEvent::Finished {
                        success,
                        message,
                        notice,
                    }) => {
                        finished = Some((success, message, notice));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished =
                            Some((false, "Export worker stopped unexpectedly".to_owned(), None));
                        break;
                    }
                }
            }
        }
        let Some((mut success, mut message, notice)) = finished else {
            return public_events;
        };
        if let Some(mut active) = self.active.take() {
            if let Some(override_message) = active.failure_override.take() {
                success = false;
                message = override_message;
            }
            if let Some(worker) = active.worker.take() {
                let _ = worker.join();
            }
        }
        self.media_preview.reset();
        self.preview.discard_pending_readback();
        public_events.push(ExportEvent::Finished(ExportResult {
            success,
            message,
            notice,
        }));
        public_events
    }
}

impl Drop for ExportManager {
    fn drop(&mut self) {
        if let Some(mut active) = self.active.take() {
            let _ = active.commands.send(WorkerCommand::Cancel);
            if let Some(worker) = active.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

pub fn available_video_encoders() -> Vec<String> {
    media_video_encoders()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

pub fn available_audio_encoders() -> Vec<String> {
    media_audio_encoders()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

pub fn valid_export_path(path: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        !path.trim().is_empty()
            && !path.contains('\0')
            && !path
                .chars()
                .any(|character| matches!(character, '<' | '>' | '"' | '|' | '?' | '*'))
            && path.find(':').is_none_or(|first_colon| {
                let bytes = path.as_bytes();
                first_colon == 1
                    && bytes.first().is_some_and(u8::is_ascii_alphabetic)
                    && bytes
                        .get(2)
                        .is_some_and(|value| matches!(*value, b'\\' | b'/'))
                    && !path[first_colon + 1..].contains(':')
            })
    }
    #[cfg(not(target_os = "windows"))]
    {
        !path.trim().is_empty() && !path.contains('\0')
    }
}

pub fn is_software_codec(codec: &str) -> bool {
    codec.starts_with("lib") || codec == "libaom-av1"
}

/// Picks the closest supported audio bitrate.
///
/// The distance is computed in `i64`: `candidate - value` overflows in `i32`
/// when the requested rate is near `i32::MIN`, and the value reaches this
/// function straight from the hand-editable settings file.
pub fn nearest_audio_bitrate(value: i32) -> i32 {
    [96, 128, 192, 256, 320]
        .into_iter()
        .min_by_key(|candidate| (i64::from(*candidate) - i64::from(value)).abs())
        .unwrap_or(192)
}

fn build_job(
    project: ExportProject,
    request: ExportRequest,
    settings: ExportRuntimeSettings,
) -> Result<ExportJob, ExportConfigurationError> {
    let (start_frame, end_frame) = if request.full_range {
        (0, -1)
    } else {
        (request.start_frame, request.end_frame)
    };
    match request.mode {
        ExportMode::Video => {
            let (fps_num, fps_den) = fps_rational(project.fps);
            let plan = plan_video_export(&VideoExportRequest {
                width: project.width,
                height: project.height,
                fps_num,
                fps_den,
                start_frame,
                end_frame,
                timeline_duration: project.duration,
                output_path: request.output_path.clone(),
                project_fps: project.fps,
            })?;
            Ok(ExportJob::Video {
                plan,
                config: VideoEncoderConfig {
                    width: project.width.max(1) as u32,
                    height: project.height.max(1) as u32,
                    fps_num,
                    fps_den,
                    bitrate: request.bitrate_mbps.max(1) as usize * 1_000_000,
                    crf: request.crf.map(|value| value.clamp(0, 51)),
                    gop_size: None,
                    codec_name: request.video_codec.clone(),
                    audio_codec_name: request.audio_codec,
                    audio_bitrate: request.audio_bitrate_kbps.max(1) as usize * 1_000,
                    sample_rate: project.sample_rate.max(1) as u32,
                    output_path: request.output_path,
                    preset: if is_software_codec(&request.video_codec) {
                        request.preset
                    } else {
                        String::new()
                    },
                    profile: if is_software_codec(&request.video_codec) {
                        request.profile
                    } else {
                        String::new()
                    },
                },
                fps: project.fps,
                max_plugin_block_size: settings.max_plugin_block_size.clamp(1, 8_192),
                progress_interval: settings.progress_interval.max(1),
            })
        }
        ExportMode::ImageSequence => {
            let plan = plan_image_sequence_export(&ImageSequenceExportRequest {
                start_frame,
                end_frame,
                timeline_duration: project.duration,
                configured_padding: settings.sequence_padding,
                output_directory: request.output_path.clone(),
                format: request.image_format,
            })?;
            Ok(ExportJob::ImageSequence {
                plan,
                output_directory: request.output_path,
                quality: settings.image_quality.clamp(1, 100),
                progress_interval: settings.progress_interval.max(1),
            })
        }
    }
}

fn resolve_audio_sources(
    plans: Vec<AudioLayerPlan>,
    project_path: Option<&Path>,
) -> Vec<TimelineAudioSource> {
    plans
        .into_iter()
        .filter_map(|plan| {
            let source_path = plan.source_path.as_deref()?;
            let path = resolve_project_path(project_path, source_path);
            Some(TimelineAudioSource { path, plan })
        })
        .collect()
}

fn resolve_project_path(project_path: Option<&Path>, source: &str) -> PathBuf {
    let path = PathBuf::from(source);
    if path.is_absolute() {
        path
    } else {
        project_path
            .and_then(Path::parent)
            .map_or(path.clone(), |directory| directory.join(path))
    }
}

fn run_export_worker(
    job: ExportJob,
    commands: Receiver<WorkerCommand>,
    events: Sender<WorkerEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let result = match &job {
        ExportJob::Video { config, .. } => run_video_export(&job, config, &commands, &events),
        ExportJob::ImageSequence { .. } => {
            run_image_sequence_export(&job, &commands, &events).map(|()| String::new())
        }
    };
    // A successful encode can still have dropped clip audio; saying so is the
    // only way the operator learns the output is partly silent. The notice is
    // kept separate from the message so a clean success is not mistaken for one.
    let (success, message, notice) = match result {
        Ok(notice) if notice.is_empty() => (true, "Export complete".to_owned(), None),
        Ok(notice) => (true, notice.clone(), Some(notice)),
        Err(message) => (false, message, None),
    };
    let _ = events.send(WorkerEvent::Finished {
        success,
        message,
        notice,
    });
    (wake)();
}

fn run_video_export(
    job: &ExportJob,
    config: &VideoEncoderConfig,
    commands: &Receiver<WorkerCommand>,
    events: &Sender<WorkerEvent>,
) -> Result<String, String> {
    let ExportJob::Video {
        plan,
        fps,
        max_plugin_block_size,
        progress_interval,
        ..
    } = job
    else {
        return Err("internal error: video worker received a non-video job".to_owned());
    };
    // Preserve an existing export until encoding and finalization both succeed.
    // Keep the extension because FFmpeg chooses the container from the path.
    let parent = config
        .output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut suffix = std::ffi::OsString::new();
    if let Some(extension) = config.output_path.extension() {
        suffix.push(".");
        suffix.push(extension);
    }
    let temporary = tempfile::Builder::new()
        .prefix(".freya-nle-export-")
        .suffix(&suffix)
        .tempfile_in(parent)
        .map_err(|error| format!("Output error: cannot create temporary file: {error}"))?
        .into_temp_path();
    let mut temporary_config = config.clone();
    temporary_config.output_path = temporary.to_path_buf();
    let encoder = open_video_encoder(&temporary_config)
        .map_err(|error| format!("Encoder error: initialization failed: {error}"))?;
    let notice = encode_video_frames(
        plan,
        *fps,
        *max_plugin_block_size,
        *progress_interval,
        &temporary_config,
        encoder,
        commands,
        events,
    )?;
    temporary
        .persist(&config.output_path)
        .map_err(|error| format!("Output error: cannot publish video: {}", error.error))?;
    Ok(notice)
}

#[allow(clippy::too_many_arguments)]
fn encode_video_frames(
    plan: &VideoExportPlan,
    job_fps: f64,
    max_plugin_block_size: usize,
    progress_interval: i32,
    config: &VideoEncoderConfig,
    mut encoder: VideoEncoder,
    commands: &Receiver<WorkerCommand>,
    events: &Sender<WorkerEvent>,
) -> Result<String, String> {
    // The encoder is configured with the integer rational, so the audio blocks
    // must be placed on that same clock. A rounded job rate such as 29.97 is a
    // hair faster than 30000/1001, which moves a block's start by one sample
    // against the planner's length every few frames.
    let fps = audio_frame_rate(job_fps, config);
    let mut mixer = TimelineAudioMixer::default();
    let mut mix = |frame: i32, sources: &[TimelineAudioSource]| {
        let count = export_frame_samples(frame, config)? as usize;
        mixer
            .mix_frame_with_sample_count_and_plugin_block_size(
                frame,
                fps,
                config.sample_rate,
                count,
                max_plugin_block_size,
                sources,
            )
            .map_err(|error| format!("Encoder error: audio timing failed: {error:?}"))
    };
    let mut mixed = None;
    let mut next_frame = plan.start_frame;
    let timer = Instant::now();
    // Clip audio that could not be decoded or resampled. The frame still encodes
    // so the rest of the export is not lost, but the result must not claim a
    // complete success.
    let mut audio_warnings = Vec::new();
    loop {
        match commands.recv() {
            Ok(WorkerCommand::Cancel) | Err(_) => return Err("Export cancelled".to_owned()),
            Ok(WorkerCommand::Mix {
                frame,
                sources,
                reply,
            }) => {
                if frame != next_frame || mixed.is_some() {
                    return Err("Frame render error: unexpected audio request".into());
                }
                let block = mix(frame, &sources)?;
                // A script need not actually request the mix. The block is
                // still due to the encoder, even if the receiver went away.
                //
                // A block above the script-audio limit (a frame longer than a
                // second, such as 0.1 FPS) still encodes: only a script that
                // reads it is refused, so drop the reply instead of failing
                // the export.
                if let Some(audio) = ScriptAudio::from_stereo(block.sample_rate, &block.samples) {
                    let _ = reply.send(Arc::new(audio));
                }
                mixed = Some(block);
            }
            Ok(WorkerCommand::Frame(frame)) => {
                if frame.timeline_frame != next_frame || frame.timeline_frame >= plan.end_frame {
                    return Err("Frame render error: unexpected export frame".to_owned());
                }
                let pts = i64::from(frame.timeline_frame - plan.start_frame);
                encoder.push_frame(&frame.frame, pts).map_err(|error| {
                    format!("Encoder error: failed to queue video frame: {error}")
                })?;
                let done = frame.timeline_frame - plan.start_frame + 1;
                let audio = match mixed.take() {
                    Some(block) => block,
                    None => mix(frame.timeline_frame, &frame.audio_sources)?,
                };
                if !audio.samples.is_empty() {
                    for warning in &audio.errors {
                        // One bad clip repeats every frame; report each distinct
                        // problem once instead of thousands of times.
                        if !audio_warnings.contains(warning) {
                            audio_warnings.push(warning.clone());
                        }
                    }
                    encoder.push_audio(&audio.samples).map_err(|error| {
                        format!("Encoder error: failed to queue audio: {error}")
                    })?;
                }
                let progress = progress_for(done, plan.total_frames, progress_interval, timer);
                let _ = events.send(WorkerEvent::FrameProcessed { done, progress });
                if done == plan.total_frames {
                    encoder
                        .finish()
                        .map_err(|error| format!("Encoder error: finalization failed: {error}"))?;
                    return Ok(export_audio_notice(&audio_warnings));
                }
                next_frame += 1;
            }
        }
    }
}

/// The success message for a video export, naming any clip audio it lost.
fn export_audio_notice(warnings: &[String]) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let mut message = format!(
        "Export complete, but {} audio problem(s) left part of the mix silent:",
        warnings.len()
    );
    for warning in warnings {
        message.push('\n');
        message.push_str(warning);
    }
    message
}

fn run_image_sequence_export(
    job: &ExportJob,
    commands: &Receiver<WorkerCommand>,
    events: &Sender<WorkerEvent>,
) -> Result<(), String> {
    let ExportJob::ImageSequence {
        plan,
        output_directory,
        quality,
        progress_interval,
    } = job
    else {
        return Err("internal error: image worker received a non-image job".to_owned());
    };
    let created_directory = !output_directory.exists();
    if created_directory {
        fs::create_dir_all(output_directory)
            .map_err(|_| "Output error: cannot create output directory".to_owned())?;
    }
    if let Some(existing) = (plan.start_frame..plan.end_frame)
        .map(|frame| image_sequence_path(output_directory, frame, *plan))
        .find(|path| path.exists())
    {
        cleanup_image_sequence(&[], output_directory, created_directory);
        return Err(format!(
            "Output error: output file already exists: {}",
            existing.display()
        ));
    }
    let mut written = Vec::new();
    let mut next_frame = plan.start_frame;
    let timer = Instant::now();
    loop {
        match commands.recv() {
            Ok(WorkerCommand::Cancel | WorkerCommand::Mix { .. }) | Err(_) => {
                cleanup_image_sequence(&written, output_directory, created_directory);
                return Err("Export cancelled".to_owned());
            }
            Ok(WorkerCommand::Frame(frame)) => {
                if frame.timeline_frame != next_frame || frame.timeline_frame >= plan.end_frame {
                    cleanup_image_sequence(&written, output_directory, created_directory);
                    return Err("Frame render error: unexpected export frame".to_owned());
                }
                let path = image_sequence_path(output_directory, frame.timeline_frame, *plan);
                let format = match plan.format {
                    ExportImageFormat::Png => StillImageFormat::Png,
                    ExportImageFormat::Jpeg => StillImageFormat::Jpeg,
                };
                if let Err(error) = save_still_image(&path, &frame.frame, format, *quality) {
                    let _ = fs::remove_file(&path);
                    cleanup_image_sequence(&written, output_directory, created_directory);
                    return Err(format!(
                        "Output error: failed to save frame {}: {error}",
                        frame.timeline_frame
                    ));
                }
                written.push(path);
                let done = frame.timeline_frame - plan.start_frame + 1;
                let progress = progress_for(done, plan.total_frames, *progress_interval, timer);
                let _ = events.send(WorkerEvent::FrameProcessed { done, progress });
                if done == plan.total_frames {
                    return Ok(());
                }
                next_frame += 1;
            }
        }
    }
}

/// Frame rate the audio side must use for a video export.
///
/// `fps_rational` rounds the job's rate into the integer pair the encoder takes,
/// and both numbers then describe the same nominal rate slightly differently. The
/// encoder and the audio clock have to agree, so the rational wins; `job_fps` is
/// only a fallback for a configuration that cannot express one.
fn audio_frame_rate(job_fps: f64, config: &VideoEncoderConfig) -> f64 {
    let rational = f64::from(config.fps_num) / f64::from(config.fps_den);
    if rational.is_finite() && rational > 0.0 {
        rational
    } else {
        job_fps
    }
}

/// Sample frames the audio encoder owes for one exported timeline frame.
///
/// Indexed by the absolute timeline frame: the plan's counts are the difference
/// between two absolute sample positions, so consecutive frames join exactly. An
/// export-relative index would instead leave a one-sample gap on most frames of a
/// fractional-fps export that does not begin at frame 0, and a stateful plugin
/// chain reads that gap as a seek.
fn export_frame_samples(timeline_frame: i32, config: &VideoEncoderConfig) -> Result<i32, String> {
    let sample_rate = i32::try_from(config.sample_rate)
        .map_err(|_| "Encoder error: audio sample rate is invalid".to_owned())?;
    plan_export_audio_frame(timeline_frame, sample_rate, config.fps_num, config.fps_den)
        .map(|plan| plan.samples_for_frame)
        .ok_or_else(|| "Encoder error: audio timing failed".to_owned())
}

fn open_video_encoder(config: &VideoEncoderConfig) -> Result<VideoEncoder, String> {
    match VideoEncoder::open(config) {
        Ok(encoder) => Ok(encoder),
        Err(primary_error) => {
            let Some(fallback) = export_codec_fallback(&config.codec_name) else {
                return Err(primary_error.to_string());
            };
            let mut fallback_config = config.clone();
            fallback_config.codec_name = fallback.to_owned();
            VideoEncoder::open(&fallback_config).map_err(|fallback_error| {
                format!(
                    "{}; fallback {} failed: {}",
                    primary_error, fallback, fallback_error
                )
            })
        }
    }
}

fn progress_for(
    done: i32,
    total_frames: i32,
    interval: i32,
    timer: Instant,
) -> Option<ExportProgressPlan> {
    let elapsed = timer.elapsed().as_millis().min(i64::MAX as u128) as i64;
    plan_export_progress(done, total_frames, interval, elapsed)
        .filter(|progress| progress.should_emit)
}

fn cleanup_image_sequence(written: &[PathBuf], directory: &Path, created_directory: bool) {
    for path in written {
        let _ = fs::remove_file(path);
    }
    if created_directory {
        let _ = fs::remove_dir(directory);
    }
}

fn image_sequence_path(directory: &Path, frame: i32, plan: ImageSequenceExportPlan) -> PathBuf {
    directory.join(format!(
        "frame_{:0width$}.{}",
        frame,
        plan.format.extension(),
        width = plan.pad_digits.max(1) as usize
    ))
}

fn fps_rational(fps: f64) -> (i32, i32) {
    if fps.fract().abs() < f64::EPSILON {
        ((fps * 1_000.0).round() as i32, 1_000)
    } else {
        ((fps * 1_001.0).round() as i32, 1_001)
    }
}

fn configuration_error_message(error: ExportConfigurationError) -> &'static str {
    match error {
        ExportConfigurationError::MissingOutputPath => "Configuration error: missing output path",
        ExportConfigurationError::InvalidOutputSize => "Configuration error: invalid output size",
        ExportConfigurationError::InvalidFps => "Configuration error: invalid FPS",
        ExportConfigurationError::InvalidRange => {
            "Configuration error: export range must be ordered and within the timeline"
        }
        ExportConfigurationError::ProjectFpsMismatch => {
            "Configuration error: export FPS does not match project FPS"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The requested rate comes straight from a settings file, so the whole
    /// `i32` domain has to answer. `i32::MIN` used to overflow the subtraction
    /// and panic while the export dialog was being set up.
    #[test]
    fn the_nearest_audio_bitrate_answers_across_the_whole_i32_range() {
        for value in [0, 96, 100, 190, 192, 320, 10_000, i32::MAX, i32::MIN] {
            let picked = nearest_audio_bitrate(value);
            assert!(
                [96, 128, 192, 256, 320].contains(&picked),
                "{value} picked {picked}, which is not a supported rate"
            );
        }
        // The picking still has to be a nearest choice, not just a safe one.
        assert_eq!(nearest_audio_bitrate(0), 96);
        assert_eq!(nearest_audio_bitrate(125), 128);
        assert_eq!(nearest_audio_bitrate(190), 192);
        assert_eq!(nearest_audio_bitrate(300), 320);
        assert_eq!(nearest_audio_bitrate(i32::MIN), 96);
        assert_eq!(nearest_audio_bitrate(i32::MAX), 320);
    }

    fn image_job(directory: PathBuf, end_frame: i32) -> ExportJob {
        ExportJob::ImageSequence {
            plan: ImageSequenceExportPlan {
                start_frame: 0,
                end_frame,
                total_frames: end_frame,
                pad_digits: 4,
                format: ExportImageFormat::Png,
            },
            output_directory: directory,
            quality: 95,
            progress_interval: 1,
        }
    }

    fn solid_frame(timeline_frame: i32) -> ExportFrame {
        ExportFrame {
            timeline_frame,
            frame: VideoFrame {
                revision: freya_nle_media::next_frame_revision(),
                width: 2,
                height: 2,
                rgba: [timeline_frame as u8, 40, 80, 255].repeat(4),
                timestamp_seconds: 0.0,
            },
            audio_sources: Vec::new(),
        }
    }

    fn export_request(mode: ExportMode, output_path: PathBuf) -> ExportRequest {
        ExportRequest {
            mode,
            output_path,
            image_format: ExportImageFormat::Png,
            video_codec: "libx264".to_owned(),
            crf: Some(20),
            bitrate_mbps: 15,
            preset: "medium".to_owned(),
            profile: "high".to_owned(),
            audio_codec: "aac".to_owned(),
            audio_bitrate_kbps: 192,
            full_range: true,
            start_frame: 0,
            end_frame: 300,
        }
    }

    #[test]
    #[ignore = "requires a GPU-backed wgpu adapter and the FFmpeg libx264/AAC encoders"]
    fn animation_filters_reach_preview_readback_and_encoded_video() {
        use freya_nle_core::api::TimelineState;
        use freya_nle_preview::PreviewPlanner;

        let document = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width":64,"height":64,"fps":24,"sampleRate":48000},
                "scenes": [{"id":1,"width":64,"height":64,"fps":24,"duration":4}],
                "clips": [{"id":1,"sceneId":1,"type":"aviutl_script","start":0,"duration":4,"layer":0,
                    "effects":[
                        {"id":"aviutl_script","params":{"scriptBody":"assert(getinfo('saving')); local n,r,p=getaudio(nil,'audiobuffer','pcm'); assert(n==2000 and r==48000 and p[2]==(obj.frame==1 and 0 or 16384)); obj.load('figure','\u5186',0xffffff,48)"}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"assert(getinfo('saving') and getpixel(32,32)==0xffffff); for y=24,39 do for x=8,23 do putpixel(x,y,0,0) end end"}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"assert(obj.getinfo('saving')); local c=obj.frame<2 and 0xff0000 or 0x00ff00; obj.effect('Monochrome','color',c,'preserveLuma',false); effect('Diagonal clipping','centerY',8,'blur',4); effect('Invert','flipY',obj.frame>=2)"}},
                        {"id":"aviutl_anm_script","params":{"scriptBody":"if obj.frame==1 then effect('Mirror','boundary',-64) end"}}
                    ]},
                    {"id":2,"sceneId":1,"type":"aviutl_script","start":0,"duration":4,"layer":1,
                     "effects":[{"id":"aviutl_script","params":{"scriptBody":"assert(getinfo('saving')); load('framebuffer',24,24,16,16); if obj.frame~=1 then effect('Invert','luma',1,'chroma',1) end; draw(20,20)"}}]},
                    {"id":3,"sceneId":1,"type":"aviutl_script","start":0,"duration":4,"layer":2,
                     "effects":[{"id":"aviutl_script","params":{"scriptBody":"load('figure','square',0x0000ff,8); obj.ox=4000; local _,_,b=obj.getaudio(nil,'audiobuffer','spectrum',32); if b[30]>5000 then pixeloption('put','frm'); for y=0,11 do for x=0,11 do copypixel(x,y,4,4) end end end"}}]},
                    {"id":4,"sceneId":1,"type":"audio","start":0,"duration":4,"layer":3,
                     "effects":[{"id":"audio","params":{"source":"tone.wav"}}]}]
            }"#,
        ).unwrap().snapshot();
        let mut planner = PreviewPlanner::new(&document, None);
        planner.set_exporting(true);
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let mut manager = ExportManager::new(device, queue, Arc::new(|| {}));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("animation.mp4");
        // Relative media resolves at export submission, not in the planner.
        // Only frame 1 is silent, so its blue spectrum indicator must vanish.
        let mut wav = b"RIFF".to_vec();
        wav.extend(32036_u32.to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        wav.extend(48000_u32.to_le_bytes());
        wav.extend(192000_u32.to_le_bytes());
        wav.extend(b"\x04\0\x10\0data");
        wav.extend(32000_u32.to_le_bytes());
        for frame in 0..4 {
            let tone = if frame == 1 { 0_i16 } else { 16384 };
            for sample in [0, tone, 0, -tone].repeat(500) {
                wav.extend(sample.to_le_bytes().repeat(2));
            }
        }
        fs::write(temp.path().join("tone.wav"), wav).unwrap();
        let project = ExportProject {
            width: 64,
            height: 64,
            fps: 24.0,
            duration: 4,
            sample_rate: 48000,
        };
        assert_eq!(
            manager
                .start(
                    1,
                    project,
                    export_request(ExportMode::Video, path.clone()),
                    Default::default()
                )
                .unwrap(),
            4
        );
        let center = (32 * 64 + 32) * 4;
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "export timed out");
            if let Some(request) = manager.next_frame_request() {
                let plan = planner.build(&document, 1, request.frame).unwrap();
                assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
                manager.submit_scene(plan.scene, plan.audio, Some(&path));
            }
            if let Some(result) = manager.poll().into_iter().find_map(|event| match event {
                ExportEvent::Finished(result) => Some(result),
                ExportEvent::Progress(_) => None,
            }) {
                assert!(result.success, "{result:?}");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let preview = manager.preview.read_rgba().unwrap();
        assert_eq!(&preview[center..center + 4], &[0, 255, 0, 255]);
        let captured = (52 * 64 + 52) * 4;
        assert_eq!(&preview[captured..captured + 4], &[255, 0, 255, 255]);
        let direct = (5 * 64 + 5) * 4;
        assert_eq!(&preview[direct..direct + 4], &[0, 0, 255, 255]);
        let hole = (32 * 64 + 16) * 4;
        assert!(preview[hole..hole + 3].iter().all(|&v| v < 20));
        // The final frame flips the already feathered layer vertically.
        let green = |y: usize| preview[((63 - y) * 64 + 32) * 4 + 1];
        // Blur 4 spans five rows centred on y=40. The half-cosine table
        // yields alpha bytes 249,202,127,52,6 over the opaque green=0.017.
        for (row, expected) in (37..=43).zip([255, 249, 203, 129, 55, 10, 4]) {
            assert!(
                green(row).abs_diff(expected) <= 1,
                "row {row}: {}",
                green(row)
            );
        }
        let mut decoder = freya_nle_media::VideoDecoder::open_local(&path).unwrap();
        let mut audio = freya_nle_media::AudioDecoder::open(&path, 48_000).unwrap();
        let encoded = audio.decode_range(0.0, 8000).unwrap();
        for frame in 0..4 {
            let start = (frame * 2000 + 750) * 2;
            let peak = encoded.samples[start..start + 1000]
                .iter()
                .fold(0.0_f32, |p, x| p.max(x.abs()));
            assert_eq!(
                peak > 0.1,
                frame != 1,
                "frame {frame}: encoded audio peak {peak}"
            );
        }
        // The empty middle frame must neither restore the source nor retain
        // the preceding red frame in the export compositor.
        let empty = decoder.decode_at(1.0 / 24.0).unwrap();
        assert!(empty.rgba[center..center + 3].iter().all(|&v| v < 20));
        assert!(empty.rgba[captured..captured + 3].iter().all(|&v| v < 20));
        assert!(empty.rgba[direct..direct + 3].iter().all(|&v| v < 20));
        for (frame, expected) in [(0, [255u8, 0, 0]), (3, [0, 255, 0])] {
            let decoded = decoder.decode_at(f64::from(frame) / 24.0).unwrap();
            let rgb = &decoded.rgba[direct..direct + 3];
            assert!(
                rgb[0] < 20 && rgb[1] < 20 && rgb[2] > 235,
                "frame {frame}: direct screen write {rgb:?}"
            );
            let sample = &decoded.rgba[captured..captured + 3];
            assert!(
                sample
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| a.abs_diff(255 - b) < 20),
                "frame {frame}: frame capture {sample:?}"
            );
            assert!(
                decoded.rgba[hole..hole + 3].iter().all(|&v| v < 20),
                "frame {frame}: pixel write"
            );
            let clipped_row = if frame == 0 { 48 } else { 15 };
            let offset = (clipped_row * 64 + 32) * 4;
            assert!(
                decoded.rgba[offset..offset + 3].iter().all(|&v| v < 20),
                "frame {frame}: clipped region"
            );
            let retained = ((63 - clipped_row) * 64 + 32) * 4;
            assert!(
                decoded.rgba[retained..retained + 3]
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| a.abs_diff(b) < 20),
                "frame {frame}: retained region"
            );
            let rgb = &decoded.rgba[center..center + 3];
            assert!(
                rgb.iter().zip(expected).all(|(a, b)| a.abs_diff(b) < 20),
                "frame {frame}: {rgb:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires a GPU-backed wgpu adapter and the FFmpeg libx264/AAC encoders"]
    fn visual_decode_failure_preserves_existing_video_and_cleans_partial_sequence() {
        use freya_nle_core::api::TimelineState;
        use freya_nle_preview::{PreviewContent, PreviewPlanner, PreviewSource};

        let temp = tempfile::tempdir().unwrap();
        let media_dir = temp.path().join("media");
        let export_dir = temp.path().join("export");
        fs::create_dir(&media_dir).unwrap();
        fs::create_dir(&export_dir).unwrap();
        fs::write(media_dir.join("broken.mp4"), b"invalid video data").unwrap();
        let document = TimelineState::from_json(
            br#"{
                "version": 3,
                "settings": {"width": 64, "height": 64, "fps": 24, "sampleRate": 48000},
                "scenes": [{"id": 1, "name": "Root", "width": 64, "height": 64,
                           "fps": 24, "duration": 2}],
                "clips": [{"id": 71, "sceneId": 1, "type": "video", "start": 1,
                           "duration": 1, "layer": 1, "effects": [{"id": "video",
                           "params": {"path": "broken.mp4"}}]}]
            }"#,
        )
        .unwrap()
        .snapshot();
        let mut planner = PreviewPlanner::with_media_directory(&document, Some(media_dir));
        let empty = planner.build(&document, 1, 0).unwrap().scene;
        assert!(empty.layers.is_empty());
        let mut nested = planner.build(&document, 1, 1).unwrap().scene;
        assert_eq!(nested.layers.len(), 1);
        assert_eq!(nested.layers[0].clip_id, 71);
        nested.instance_key = 2;
        // Nest the unreadable clip to exercise diagnostic propagation out of a child scene.
        let mut broken = empty.clone();
        broken.layers.push(PreviewSource {
            clip_id: 82,
            animation: None,
            content: PreviewContent::Scene {
                scene: std::sync::Arc::new(nested),
            },
            timeline_layer: 1,
            transform: Default::default(),
            blend_mode: Default::default(),
            crop: Default::default(),
            mask: None,
            effects: Vec::new(),
        });

        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
            .expect("a GPU-backed adapter is required");
        assert_ne!(adapter.get_info().device_type, wgpu::DeviceType::Cpu);
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))
            .expect("the adapter can create an export device");
        let mut manager = ExportManager::new(device, queue, Arc::new(|| {}));
        let project = ExportProject {
            width: 64,
            height: 64,
            fps: 24.0,
            duration: 2,
            sample_rate: 48_000,
        };
        let old_video = export_dir.join("existing.mp4");
        let sequence = export_dir.join("sequence");
        fs::write(&old_video, b"previous export").unwrap();
        for (mode, path) in [
            (ExportMode::Video, &old_video),
            (ExportMode::ImageSequence, &sequence),
        ] {
            assert_eq!(
                manager
                    .start(
                        1,
                        project,
                        export_request(mode, path.clone()),
                        Default::default()
                    )
                    .unwrap(),
                2
            );
            let deadline = Instant::now() + std::time::Duration::from_secs(15);
            let result = loop {
                assert!(Instant::now() < deadline, "{mode:?} timed out");
                if let Some(request) = manager.next_frame_request() {
                    let scene = match request.frame {
                        0 => empty.clone(),
                        1 => {
                            if mode == ExportMode::ImageSequence {
                                assert!(sequence.join("frame_000000.png").is_file());
                            }
                            broken.clone()
                        }
                        frame => panic!("unexpected export frame {frame}"),
                    };
                    manager.submit_scene(scene, Vec::new(), None);
                }
                if let Some(result) = manager.poll().into_iter().find_map(|event| match event {
                    ExportEvent::Finished(result) => Some(result),
                    ExportEvent::Progress(_) => None,
                }) {
                    break result;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            };
            assert!(!result.success, "{mode:?} reported success: {result:?}");
            assert!(result.message.contains("frame 1"), "{result:?}");
            assert!(result.message.contains("clip #71"), "{result:?}");
            assert!(result.message.contains("broken.mp4"), "{result:?}");
            assert_eq!(result.notice, None);
            assert!(!manager.is_exporting());
        }
        assert_eq!(fs::read(&old_video).unwrap(), b"previous export");
        assert!(!sequence.exists());
        assert_eq!(fs::read_dir(&export_dir).unwrap().count(), 1);
    }

    #[test]
    fn exported_audio_blocks_join_exactly_from_a_nonzero_start() {
        // The worker asks for the samples of the frame it just rendered, and the
        // mixer places that block at the same absolute frame. Both have to agree,
        // or a fractional-fps export starting at frame 1 leaves a gap on most
        // frames and a stateful plugin sees a seek each time.
        let config = VideoEncoderConfig {
            width: 64,
            height: 64,
            fps_num: 60_000,
            fps_den: 1_001,
            bitrate: 500_000,
            crf: Some(28),
            gop_size: None,
            codec_name: "libx264".to_owned(),
            audio_codec_name: "aac".to_owned(),
            audio_bitrate: 96_000,
            sample_rate: 48_000,
            output_path: PathBuf::from("unused.mp4"),
            preset: "ultrafast".to_owned(),
            profile: String::new(),
        };
        let fps = 60_000.0 / 1_001.0;
        let mut previous_end: Option<i64> = None;
        for frame in 1..12 {
            let samples = export_frame_samples(frame, &config).expect("the frame plans");
            let start = (f64::from(frame) * 48_000.0 / fps).floor() as i64;
            if let Some(end) = previous_end {
                assert_eq!(start, end, "frame {frame} must continue the stream");
            }
            previous_end = Some(start + i64::from(samples));
        }
        // A fresh export still starts on its own frame.
        assert_eq!(
            export_frame_samples(0, &config).expect("frame zero plans"),
            800
        );
    }

    #[test]
    fn the_audio_clock_uses_the_encoder_rational() {
        // `build_job` keeps 29.97 in the job and hands 30000/1001 to the encoder.
        // Mixing at the job's rounded rate moved block starts off the planner's
        // lengths: at frame 128 the block ran to 206607 while frame 129 began at
        // 206606, which the plugin chain reads as a seek.
        let config = VideoEncoderConfig {
            width: 64,
            height: 64,
            fps_num: 30_000,
            fps_den: 1_001,
            bitrate: 500_000,
            crf: Some(28),
            gop_size: None,
            codec_name: "libx264".to_owned(),
            audio_codec_name: "aac".to_owned(),
            audio_bitrate: 96_000,
            sample_rate: 48_000,
            output_path: PathBuf::from("unused.mp4"),
            preset: "ultrafast".to_owned(),
            profile: String::new(),
        };
        let fps = audio_frame_rate(29.97, &config);
        assert_eq!(
            fps,
            30_000.0 / 1_001.0,
            "the encoder's rational is the clock both sides must share"
        );
        assert!(
            (fps - 29.97).abs() > 0.0,
            "the rounded job rate is a different number, which is the trap"
        );

        let mut mixer = freya_nle_audio::TimelineAudioMixer::default();
        let mut previous_end: Option<i64> = None;
        for frame in 128..131 {
            let samples = export_frame_samples(frame, &config).expect("the frame plans");
            let block = mixer
                .mix_frame_with_timeline_rate(
                    frame,
                    fps,
                    config.sample_rate,
                    samples as usize,
                    1_024,
                    1.0,
                    &[],
                )
                .expect("the frame mixes");
            if let Some(end) = previous_end {
                assert_eq!(
                    block.start_sample, end,
                    "frame {frame} must continue the stream at 29.97 fps"
                );
            }
            previous_end = Some(block.start_sample + i64::from(samples));
        }
    }

    #[test]
    fn qt_fps_rational_is_preserved() {
        assert_eq!(fps_rational(60.0), (60_000, 1_000));
        assert_eq!(fps_rational(60_000.0 / 1_001.0), (60_000, 1_001));
    }

    #[test]
    fn sequence_names_use_qt_padding_and_extensions() {
        let plan = ImageSequenceExportPlan {
            start_frame: 0,
            end_frame: 10,
            total_frames: 10,
            pad_digits: 6,
            format: ExportImageFormat::Png,
        };
        assert_eq!(
            image_sequence_path(Path::new("frames"), 12, plan),
            PathBuf::from("frames/frame_000012.png")
        );
        assert!(!valid_export_path(""));
        assert!(valid_export_path("out/video.mp4"));
    }

    #[test]
    fn video_request_preserves_qt_units_ranges_and_hardware_options() {
        let mut request =
            export_request(ExportMode::Video, PathBuf::from("out/hardware-export.mp4"));
        request.video_codec = "h264_videotoolbox".to_owned();
        request.crf = None;
        request.bitrate_mbps = 23;
        request.audio_bitrate_kbps = 256;
        request.full_range = false;
        request.start_frame = 12;
        request.end_frame = 72;
        let project = ExportProject {
            width: 1_280,
            height: 720,
            fps: 60_000.0 / 1_001.0,
            duration: 300,
            sample_rate: 48_000,
        };

        let job = build_job(project, request, ExportRuntimeSettings::default())
            .expect("video request is valid");
        let ExportJob::Video { plan, config, .. } = job else {
            panic!("video request builds a video job");
        };
        assert_eq!(
            (plan.start_frame, plan.end_frame, plan.total_frames),
            (12, 72, 60)
        );
        assert_eq!((config.fps_num, config.fps_den), (60_000, 1_001));
        assert_eq!(config.bitrate, 23_000_000);
        assert_eq!(config.audio_bitrate, 256_000);
        assert_eq!(config.crf, None);
        assert!(config.preset.is_empty());
        assert!(config.profile.is_empty());
    }

    #[test]
    fn worker_reports_progress_then_completion_and_wakes_the_ui() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let directory = temp.path().join("state-flow");
        let job = image_job(directory.clone(), 1);
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::channel();
        command_sender
            .send(WorkerCommand::Frame(solid_frame(0)))
            .expect("frame queues");
        let woke = Arc::new(AtomicBool::new(false));
        let wake_state = woke.clone();

        run_export_worker(
            job,
            command_receiver,
            event_sender,
            Arc::new(move || wake_state.store(true, Ordering::SeqCst)),
        );

        assert!(matches!(
            event_receiver.try_recv(),
            Ok(WorkerEvent::FrameProcessed { done: 1, .. })
        ));
        assert!(matches!(
            event_receiver.try_recv(),
            Ok(WorkerEvent::Finished { success: true, .. })
        ));
        assert!(woke.load(Ordering::SeqCst));
        fs::remove_dir_all(directory).expect("generated sequence removes");
    }

    #[test]
    fn image_worker_writes_the_full_sequence_and_reports_each_frame() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let directory = temp.path().join("complete");
        let job = image_job(directory.clone(), 2);
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::channel();
        command_sender
            .send(WorkerCommand::Frame(solid_frame(0)))
            .expect("first frame queues");
        command_sender
            .send(WorkerCommand::Frame(solid_frame(1)))
            .expect("second frame queues");
        run_image_sequence_export(&job, &command_receiver, &event_sender)
            .expect("sequence export completes");
        assert!(directory.join("frame_0000.png").exists());
        assert!(directory.join("frame_0001.png").exists());
        assert!(matches!(
            event_receiver.try_recv(),
            Ok(WorkerEvent::FrameProcessed { done: 1, .. })
        ));
        assert!(matches!(
            event_receiver.try_recv(),
            Ok(WorkerEvent::FrameProcessed { done: 2, .. })
        ));
        fs::remove_dir_all(directory).expect("generated sequence removes");
    }

    #[test]
    fn image_worker_rejects_missing_or_repeated_frames() {
        for frames in [&[1][..], &[0, 0][..]] {
            let temp = tempfile::tempdir().expect("temporary directory");
            let directory = temp.path().join("out-of-order");
            let job = image_job(directory.clone(), 2);
            let (commands, receiver) = mpsc::channel();
            let (events, _) = mpsc::channel();
            for &frame in frames {
                commands
                    .send(WorkerCommand::Frame(solid_frame(frame)))
                    .unwrap();
            }
            assert_eq!(
                run_image_sequence_export(&job, &receiver, &events),
                Err("Frame render error: unexpected export frame".to_owned())
            );
            assert!(!directory.exists());
        }
    }

    #[test]
    fn image_worker_removes_partial_output_after_confirmed_cancellation() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let directory = temp.path().join("cancelled");
        let job = image_job(directory.clone(), 3);
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, _event_receiver) = mpsc::channel();
        command_sender
            .send(WorkerCommand::Frame(solid_frame(0)))
            .expect("first frame queues");
        command_sender
            .send(WorkerCommand::Cancel)
            .expect("cancellation queues");
        assert_eq!(
            run_image_sequence_export(&job, &command_receiver, &event_sender),
            Err("Export cancelled".to_owned())
        );
        assert!(!directory.exists());
    }

    #[test]
    #[ignore = "requires ffmpeg software codecs (libx264, aac)"]
    fn video_worker_reports_clip_audio_it_could_not_decode() {
        if !media_video_encoders().contains(&"libx264") || !media_audio_encoders().contains(&"aac")
        {
            panic!(
                "libx264 and aac encoders are required; run with --ignored on a host that has them"
            );
        }
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("silent-clip.mp4");
        let config = VideoEncoderConfig {
            width: 64,
            height: 64,
            fps_num: 60_000,
            fps_den: 1_000,
            bitrate: 500_000,
            crf: Some(28),
            gop_size: None,
            codec_name: "libx264".to_owned(),
            audio_codec_name: "aac".to_owned(),
            audio_bitrate: 96_000,
            sample_rate: 48_000,
            output_path: path.clone(),
            preset: "ultrafast".to_owned(),
            profile: String::new(),
        };
        let job = ExportJob::Video {
            plan: VideoExportPlan {
                start_frame: 0,
                end_frame: 1,
                total_frames: 1,
            },
            config: config.clone(),
            fps: 60.0,
            max_plugin_block_size: 1_024,
            progress_interval: 1,
        };
        // An audio clip whose file cannot be opened: the timeline still claims a
        // source, so the mixer reports the clip instead of dropping it silently.
        let missing = TimelineAudioSource {
            path: temp.path().join("this-track-does-not-exist.wav"),
            plan: AudioLayerPlan {
                clip_id: 7,
                nested_timing: None,
                source_path: Some("this-track-does-not-exist.wav".to_owned()),
                start_frame: 0,
                duration_frames: 60,
                source_start_time: 0.0,
                playback_speed: 1.0,
                direct_time: 0.0,
                volume: 1.0,
                master_volume: 1.0,
                pan: 0.0,
                fade_in_seconds: 0.0,
                fade_out_seconds: 0.0,
                mute: false,
                solo: false,
                limiter: true,
                direct_mode: false,
                plugins: Vec::new(),
            },
        };
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, _event_receiver) = mpsc::channel();
        command_sender
            .send(WorkerCommand::Frame(ExportFrame {
                timeline_frame: 0,
                frame: VideoFrame {
                    revision: freya_nle_media::next_frame_revision(),
                    width: 64,
                    height: 64,
                    rgba: [40, 80, 120, 255].repeat(64 * 64),
                    timestamp_seconds: 0.0,
                },
                audio_sources: vec![missing],
            }))
            .expect("frame queues");

        let notice = run_video_export(&job, &config, &command_receiver, &event_sender)
            .expect("the video still publishes");
        // The encode succeeds, but the result must not read as an unqualified
        // success when part of the mix was silently dropped.
        assert!(
            notice.contains("audio problem") && notice.contains("clip #7"),
            "the lost audio must be named: {notice}"
        );
        assert!(path.exists());
    }

    #[test]
    fn a_clean_export_has_no_audio_notice() {
        assert_eq!(export_audio_notice(&[]), "");
        let repeated = vec!["clip #1: missing".to_owned()];
        let notice = export_audio_notice(&repeated);
        assert!(notice.contains("clip #1: missing"));
        assert!(!notice.trim().is_empty());
    }

    #[test]
    fn a_clean_run_reports_no_notice_and_a_warned_one_does() {
        // The consumer decides whether an export needs review from this field, so
        // it has to be absent for a clean run and present for a warned one.
        let temp = tempfile::tempdir().expect("temporary directory");
        let directory = temp.path().join("notice-flow");
        let job = image_job(directory.clone(), 1);
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::channel();
        command_sender
            .send(WorkerCommand::Frame(solid_frame(0)))
            .expect("frame queues");

        run_export_worker(job, command_receiver, event_sender, Arc::new(|| {}));

        let mut clean = None;
        while let Ok(event) = event_receiver.try_recv() {
            if let WorkerEvent::Finished {
                success,
                message,
                notice,
            } = event
            {
                clean = Some((success, message, notice));
            }
        }
        let (success, message, notice) = clean.expect("the worker reports completion");
        assert!(success);
        assert_eq!(message, "Export complete");
        assert_eq!(notice, None, "a clean export has nothing to report");

        // The same worker keeps the audio warning it collected, so the field is
        // what distinguishes the two outcomes.
        assert_eq!(export_audio_notice(&[]), "");
        assert!(!export_audio_notice(&["clip #7 (a.wav): missing".to_owned()]).is_empty());
        fs::remove_dir_all(directory).expect("generated sequence removes");
    }

    #[test]
    #[ignore = "requires ffmpeg software codecs (libx264, aac)"]
    fn video_worker_preserves_previous_output_on_cancellation_and_publishes_success() {
        if !media_video_encoders().contains(&"libx264") || !media_audio_encoders().contains(&"aac")
        {
            panic!(
                "libx264 and aac encoders are required; run with --ignored on a host that has them"
            );
        }
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("cancelled-video.mp4");
        fs::write(&path, b"previous export").expect("previous export writes");
        let config = VideoEncoderConfig {
            width: 64,
            height: 64,
            fps_num: 60_000,
            fps_den: 1_000,
            bitrate: 500_000,
            crf: Some(28),
            gop_size: None,
            codec_name: "libx264".to_owned(),
            audio_codec_name: "aac".to_owned(),
            audio_bitrate: 96_000,
            sample_rate: 48_000,
            output_path: path.clone(),
            preset: "ultrafast".to_owned(),
            profile: String::new(),
        };
        let job = ExportJob::Video {
            plan: VideoExportPlan {
                start_frame: 0,
                end_frame: 2,
                total_frames: 2,
            },
            config: config.clone(),
            fps: 60.0,
            max_plugin_block_size: 1_024,
            progress_interval: 1,
        };
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, _event_receiver) = mpsc::channel();
        command_sender
            .send(WorkerCommand::Frame(ExportFrame {
                timeline_frame: 0,
                frame: VideoFrame {
                    revision: freya_nle_media::next_frame_revision(),
                    width: 64,
                    height: 64,
                    rgba: [40, 80, 120, 255].repeat(64 * 64),
                    timestamp_seconds: 0.0,
                },
                audio_sources: Vec::new(),
            }))
            .expect("first frame queues");
        command_sender
            .send(WorkerCommand::Cancel)
            .expect("cancellation queues");

        assert_eq!(
            run_video_export(&job, &config, &command_receiver, &event_sender),
            Err("Export cancelled".to_owned())
        );
        assert_eq!(fs::read(&path).unwrap(), b"previous export");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);

        let (commands, receiver) = mpsc::channel();
        commands
            .send(WorkerCommand::Frame(ExportFrame {
                timeline_frame: 1,
                frame: VideoFrame {
                    revision: freya_nle_media::next_frame_revision(),
                    width: 64,
                    height: 64,
                    rgba: [40, 80, 120, 255].repeat(64 * 64),
                    timestamp_seconds: 0.0,
                },
                audio_sources: Vec::new(),
            }))
            .unwrap();
        assert_eq!(
            run_video_export(&job, &config, &receiver, &event_sender),
            Err("Frame render error: unexpected export frame".to_owned())
        );
        assert_eq!(fs::read(&path).unwrap(), b"previous export");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);

        let (command_sender, command_receiver) = mpsc::channel();
        for timeline_frame in 0..2 {
            command_sender
                .send(WorkerCommand::Frame(ExportFrame {
                    timeline_frame,
                    frame: VideoFrame {
                        revision: freya_nle_media::next_frame_revision(),
                        width: 64,
                        height: 64,
                        rgba: [40, 80, 120, 255].repeat(64 * 64),
                        timestamp_seconds: 0.0,
                    },
                    audio_sources: Vec::new(),
                }))
                .expect("frame queues");
        }
        run_video_export(&job, &config, &command_receiver, &event_sender)
            .expect("video export succeeds");
        let mut decoder =
            freya_nle_media::VideoDecoder::open(&path).expect("published video opens");
        let frame = decoder.decode_at(0.0).expect("published video decodes");
        assert_eq!((frame.width, frame.height), (64, 64));
        assert!((frame.rgba[0] as i32 - 40).abs() < 15);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}
