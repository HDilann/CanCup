// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah

//! Frame-by-frame single-target motion tracking service.

use std::sync::Arc;

use concup_core::{Halt, Rational};
use concup_media::{DecodeOptions, Decoder, FrameSource};
use concup_vision::stabilize::track::Gray;
use concup_vision::track::TargetTracker;

use crate::jobs::SingleFlight;

const TRACK_ANALYSIS_SIDE: u32 = 480;
const REVERSE_CHUNK_SECONDS: f64 = 2.0;

/// Tracking direction from the anchor timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackDirection {
    /// Track from `anchor_at` forward to `clip_end`.
    Forward,
    /// Track from `anchor_at` backward to `clip_start`.
    Backward,
    /// Track both backward and forward from `anchor_at`.
    Full,
}

/// Parameters for a motion-tracking run on a video clip.
#[derive(Debug, Clone)]
pub struct TrackRequest {
    /// Path to the source video file.
    pub media_path: String,
    /// Known pixel dimensions if available from the media bin.
    pub media_size: Option<(u32, u32)>,
    /// Source start time in seconds.
    pub clip_start: f64,
    /// Source end time in seconds.
    pub clip_end: f64,
    /// Source timestamp (seconds) where the target was selected.
    pub anchor_at: f64,
    /// Normalized target center X (`0..=1`).
    pub target_x: f64,
    /// Normalized target center Y (`0..=1`).
    pub target_y: f64,
    /// Normalized target box width (`0.02..=0.5`).
    pub target_w: f64,
    /// Normalized target box height (`0.02..=0.5`).
    pub target_h: f64,
    /// Direction to track.
    pub direction: TrackDirection,
}

/// One tracked trajectory sample in source seconds and normalized coordinates.
#[derive(Debug, Clone, Copy)]
pub struct TrackSample {
    /// Source timestamp in seconds.
    pub at: f64,
    /// Tracked target center X (`0..=1`).
    pub target_x: f64,
    /// Tracked target center Y (`0..=1`).
    pub target_y: f64,
    /// Displacement from anchor X.
    pub delta_x: f64,
    /// Displacement from anchor Y.
    pub delta_y: f64,
}

/// Single-flight background motion tracker.
pub struct MotionTracker {
    gate: Arc<SingleFlight>,
}

impl Default for MotionTracker {
    fn default() -> Self {
        MotionTracker::new()
    }
}

impl MotionTracker {
    /// Creates an idle tracker.
    pub fn new() -> MotionTracker {
        MotionTracker {
            gate: Arc::new(SingleFlight::new()),
        }
    }

    /// Whether a tracking run is currently active.
    pub fn is_busy(&self) -> bool {
        self.gate.is_busy()
    }

    /// Cancels any active tracking run after the current frame.
    pub fn cancel(&self) {
        self.gate.cancel();
    }

    /// Runs frame-by-frame NCC pyramid tracking for `request`.
    pub fn track(
        &self,
        request: &TrackRequest,
        progress: &mut dyn FnMut(f32),
    ) -> Result<Vec<TrackSample>, Halt> {
        let job = self.gate.begin("motion tracking")?;
        let size = analysis_size(request)?;
        let anchor_at = request
            .anchor_at
            .clamp(request.clip_start, request.clip_end.max(request.clip_start));

        let forward_span = (request.clip_end - anchor_at).max(0.0);
        let backward_span = (anchor_at - request.clip_start).max(0.0);
        let total_span = match request.direction {
            TrackDirection::Forward => forward_span,
            TrackDirection::Backward => backward_span,
            TrackDirection::Full => forward_span + backward_span,
        }
        .max(1e-3);

        // Decode anchor frame first and drop its RGBA buffer immediately after luma conversion.
        let anchor_opts = DecodeOptions::default()
            .starting_at(Rational::approximate(anchor_at).unwrap_or(Rational::ZERO))
            .scaled_to(size.0, size.1)
            .limited_to(1);
        let mut anchor_dec = Decoder::open(&request.media_path, &anchor_opts)
            .map_err(|error| format!("{}: {error}", request.media_path))?;
        let anchor_frame = anchor_dec
            .next_frame()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "could not decode anchor frame".to_owned())?;
        let anchor_gray = Gray::of_frame(&anchor_frame);
        drop(anchor_frame);
        drop(anchor_dec);

        let mut tracker = TargetTracker::new(
            &anchor_gray,
            request.target_x,
            request.target_y,
            request.target_w,
            request.target_h,
        );
        drop(anchor_gray);

        let mut samples = vec![TrackSample {
            at: anchor_at,
            target_x: request.target_x.clamp(0.0, 1.0),
            target_y: request.target_y.clamp(0.0, 1.0),
            delta_x: 0.0,
            delta_y: 0.0,
        }];
        let mut done_span = 0.0;
        progress(0.0);

        if matches!(request.direction, TrackDirection::Forward | TrackDirection::Full)
            && forward_span > 0.0
        {
            let opts = DecodeOptions::default()
                .starting_at(Rational::approximate(anchor_at).unwrap_or(Rational::ZERO))
                .scaled_to(size.0, size.1);
            let mut decoder = Decoder::open(&request.media_path, &opts)
                .map_err(|error| format!("{}: {error}", request.media_path))?;
            let mut skipped_anchor = false;
            loop {
                if job.cancelled() {
                    return Err(Halt::Cancelled);
                }
                let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? else {
                    break;
                };
                let at = decoder
                    .position()
                    .map(|p| p.as_f64())
                    .unwrap_or_else(|| samples.last().map_or(anchor_at, |s| s.at + 1.0 / 30.0));
                let gray = Gray::of_frame(&frame);
                drop(frame);

                if !skipped_anchor && (at - anchor_at).abs() < 1e-3 {
                    skipped_anchor = true;
                    continue;
                }
                skipped_anchor = true;

                let (tx, ty, dx, dy) = tracker.step(&gray);
                samples.push(TrackSample {
                    at,
                    target_x: tx,
                    target_y: ty,
                    delta_x: dx,
                    delta_y: dy,
                });
                let reached = (at - anchor_at).clamp(0.0, forward_span);
                progress(((done_span + reached) / total_span).min(1.0) as f32);
                if at >= request.clip_end {
                    break;
                }
            }
            done_span += forward_span;
        }

        if matches!(request.direction, TrackDirection::Backward | TrackDirection::Full)
            && backward_span > 0.0
        {
            tracker.reset_to_anchor();
            let mut chunk_end = anchor_at;
            while chunk_end > request.clip_start + 1e-3 {
                if job.cancelled() {
                    return Err(Halt::Cancelled);
                }
                let chunk_start = (chunk_end - REVERSE_CHUNK_SECONDS).max(request.clip_start);
                let opts = DecodeOptions::default()
                    .starting_at(Rational::approximate(chunk_start).unwrap_or(Rational::ZERO))
                    .scaled_to(size.0, size.1);
                let mut decoder = Decoder::open(&request.media_path, &opts)
                    .map_err(|error| format!("{}: {error}", request.media_path))?;

                // Decode small 2s chunk of downscaled luma frames (~7 MB max), then walk backwards.
                let mut chunk: Vec<(f64, Gray)> = Vec::new();
                loop {
                    if job.cancelled() {
                        return Err(Halt::Cancelled);
                    }
                    let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? else {
                        break;
                    };
                    let at = decoder
                        .position()
                        .map(|p| p.as_f64())
                        .unwrap_or_else(|| chunk.last().map_or(chunk_start, |(t, _)| t + 1.0 / 30.0));
                    if at >= chunk_end - 1e-3 {
                        drop(frame);
                        break;
                    }
                    let gray = Gray::of_frame(&frame);
                    drop(frame);
                    chunk.push((at, gray));
                }

                for (at, gray) in chunk.into_iter().rev() {
                    if job.cancelled() {
                        return Err(Halt::Cancelled);
                    }
                    let (tx, ty, dx, dy) = tracker.step(&gray);
                    samples.push(TrackSample {
                        at,
                        target_x: tx,
                        target_y: ty,
                        delta_x: dx,
                        delta_y: dy,
                    });
                    let reached = (anchor_at - at).clamp(0.0, backward_span);
                    progress(((done_span + reached) / total_span).min(1.0) as f32);
                }
                chunk_end = chunk_start;
            }
        }

        samples.sort_by(|a, b| a.at.total_cmp(&b.at));
        samples.dedup_by(|a, b| (a.at - b.at).abs() < 1e-4);
        progress(1.0);
        Ok(samples)
    }
}

fn analysis_size(request: &TrackRequest) -> Result<(u32, u32), String> {
    let (width, height) = match request.media_size.filter(|(w, h)| *w > 0 && *h > 0) {
        Some(size) => size,
        None => {
            let decoder =
                Decoder::open(&request.media_path, &DecodeOptions::default().limited_to(1))
                    .map_err(|error| format!("{}: {error}", request.media_path))?;
            (decoder.width(), decoder.height())
        }
    };
    if width == 0 || height == 0 {
        return Err(format!("{}: no picture to track", request.media_path));
    }
    let long = width.max(height);
    if long <= TRACK_ANALYSIS_SIDE {
        return Ok((width & !1, height & !1));
    }
    let scale = f64::from(TRACK_ANALYSIS_SIDE) / f64::from(long);
    let w = ((f64::from(width) * scale).round() as u32).max(2) & !1;
    let h = ((f64::from(height) * scale).round() as u32).max(2) & !1;
    Ok((w, h))
}
