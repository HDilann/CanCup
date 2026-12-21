// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah
//! Cutouts, stabilization and Enhance.

use concup_core::Halt;

use super::*;

impl Studio {
    // ── cutouts ──
    //
    // A cutout is a mask per source instant, found by the host's model and
    // cached in the project folder. The window's part is to notice which
    // media need masks they do not have, run one analysis at a time, and
    // turn a brush on the stage into strokes on the document.

    /// Starts the analysis for the first media whose cutout wants masks
    /// that are not there, unless one is running. Called after every
    /// change; the finished job calls it again for whatever is next.
    pub fn ensure_cutouts(&mut self) {
        if !self.cutout_jobs.is_empty() || self.host.cutouts.is_busy() {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let project = std::path::PathBuf::from(session.path());
        // One analysis per media and subject, keyed the way the job map is.
        let wanted: Vec<(String, AnalyseRequest)> = Cutouts::requests(self.project(), &project)
            .into_iter()
            .map(|(media_id, request)| (Self::analysis_key(&media_id, request.subject), request))
            .collect();
        // One the app died analysing last time is skipped, and said once:
        // starting it again by itself closed the app on every open.
        let mut next = None;
        for (id, request) in wanted {
            if Cutouts::outstanding(&request) == 0 {
                continue;
            }
            if Cutouts::tripped(&request) {
                let dir =
                    concup_vision::mask_dir(&request.project, &request.media_path, request.subject);
                if self.tripped_strokes.insert(dir) {
                    log::warn!(
                        "cutout: skipped Remove background on a file: Concat closed while analysing it last time, and would again"
                    );
                    self.notify(&t("studio.removeBackgroundSkipped"), true);
                }
                continue;
            }
            next = Some((id, request));
            break;
        }
        let Some((id, request)) = next else {
            return;
        };
        self.cutout_jobs.insert(id.clone(), (false, 0.0));
        let cutouts = Arc::clone(&self.host.cutouts);
        let epoch = crate::host::project_epoch();
        spawn_long_in_project(
            move || {
                let mut last = (false, -1.0f32);
                let reporting = id.clone();
                let result = cutouts.analyse(&request, &mut |progress| {
                    // Every percent, not every frame: the readout cannot
                    // use more and the event loop has other work.
                    let now = match progress {
                        concup_host::cutout::Progress::Fetching { received, total } => {
                            (true, received as f32 / total.max(1) as f32)
                        }
                        concup_host::cutout::Progress::Analysing(fraction) => (false, fraction),
                    };
                    if now.0 != last.0 || now.1 - last.1 >= 0.01 {
                        last = now;
                        let id = reporting.clone();
                        on_ui_in_project(epoch, move |studio, _, _| {
                            if let Some(held) = studio.cutout_jobs.get_mut(&id) {
                                *held = now;
                            }
                        });
                    }
                });
                (id, result)
            },
            |studio, _, _, (id, result)| {
                studio.cutout_jobs.remove(&id);
                match result {
                    Ok(_) => {
                        // The monitor shows the cut, and whatever else is
                        // waiting gets its turn.
                        studio.request_preview();
                        studio.ensure_cutouts();
                    }
                    Err(Halt::Cancelled) => {}
                    Err(Halt::Failed(error)) => {
                        studio.notify(&tf("studio.removeBackground", &[&error]), true);
                    }
                }
            },
        );
    }

    // ── stabilization ──
    //
    // A stabilized clip's camera movement is measured once per stretch of
    // its media, by the host, and cached in the project folder; the
    // correction is worked out from it whenever the timeline is built. The
    // window's part is to notice which media have stretches not measured,
    // run one analysis at a time, and show the clip steadied when it lands.

    /// Starts the analysis for the first media a stabilized clip needs
    /// measured, unless one is running. Called after every change; the
    /// finished job calls it again for whatever is next.
    pub fn ensure_stabilizers(&mut self) {
        if !self.stabilize_jobs.is_empty() || self.host.stabilizers.is_busy() {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let project = std::path::PathBuf::from(session.path());
        let mut next = None;
        for (media_id, request) in concup_host::Stabilizers::requests(self.project(), &project) {
            if concup_host::Stabilizers::outstanding(&request).is_empty() {
                continue;
            }
            let dir = concup_host::Stabilizers::dir(&request);
            if concup_host::Stabilizers::tripped(&request) {
                if self.stabilize_retry.remove(&media_id) {
                    concup_host::jobs::Tripwire::clear(&dir);
                } else {
                    // Skipped, and said once: starting it again by itself
                    // would close the app on every open.
                    if self.tripped_strokes.insert(dir) {
                        log::warn!(
                            "stabilize: skipped a file: Concat closed while measuring it last time, and would again"
                        );
                        self.notify(&t("studio.stabilizeSkipped"), true);
                    }
                    continue;
                }
            }
            next = Some((media_id, request));
            break;
        }
        let Some((media_id, request)) = next else {
            return;
        };
        self.stabilize_jobs.insert(media_id.clone(), 0.0);
        let stabilizers = Arc::clone(&self.host.stabilizers);
        let epoch = crate::host::project_epoch();
        spawn_long_in_project(
            move || {
                let mut last = -1.0f32;
                let reporting = media_id.clone();
                let result = stabilizers.analyse(&request, &mut |fraction| {
                    // Every percent, not every frame.
                    if fraction - last >= 0.01 {
                        last = fraction;
                        let id = reporting.clone();
                        on_ui_in_project(epoch, move |studio, _, _| {
                            if let Some(held) = studio.stabilize_jobs.get_mut(&id) {
                                *held = fraction;
                            }
                        });
                    }
                });
                (media_id, result)
            },
            |studio, _, _, (media_id, result)| {
                studio.stabilize_jobs.remove(&media_id);
                match result {
                    Ok(_) => {
                        // The kept plan was built before the measurement
                        // and would go on showing the clip as shot.
                        studio.host.monitor.forget_plan();
                        studio.request_preview();
                        studio.ensure_stabilizers();
                    }
                    Err(Halt::Cancelled) => {}
                    Err(Halt::Failed(error)) => {
                        studio.notify(&tf("studio.stabilize", &[&error]), true);
                    }
                }
            },
        );
    }

    /// The zoom a stabilized clip is drawn at and the zoom it would need
    /// to steady every frame, once its media's movement is measured.
    pub(super) fn stabilize_readout(&self, clip: &Clip) -> Option<(f64, f64)> {
        let (correction, _) = self.stabilize_correction(clip)?;
        Some((correction.zoom, correction.needed))
    }

    /// A stabilized clip's correction, worked out as the renderer works it
    /// out, with the picture's aspect it is measured in; `None` for a clip
    /// not stabilized or not measured yet.
    fn stabilize_correction(
        &self,
        clip: &Clip,
    ) -> Option<(concup_vision::stabilize::Correction, f64)> {
        let settings = clip.stabilize?;
        let session = self.session.as_ref()?;
        let media = self.project().media_by_id(&clip.media_id)?;
        let dir =
            concup_vision::stabilize::motion_dir(std::path::Path::new(session.path()), &media.path);
        let motion = concup_vision::stabilize::Motion::read(&dir)?;
        let speed = clip.speed.max(0.0625);
        let correction = concup_vision::stabilize::path::correct(
            &motion,
            (clip.source_start, clip.source_start + clip.duration * speed),
            speed,
            &concup_vision::stabilize::Settings {
                smoothness: settings.smoothness,
                max_zoom: settings.max_zoom,
                tripod: settings.tripod,
                keep_rotation: settings.keep_rotation,
            },
        );
        (!correction.is_empty()).then_some((correction, motion.aspect))
    }

    // ── enhance ──
    //
    // The restoration model reads a clip's file frame by frame and writes
    // an enhanced copy into the project's cache; the clip is then pointed
    // at the copy, as one undo step, and shows it wherever it showed the
    // original. The window's part is to start the job, keep the readout
    // moving, and re-point the clip when the copy is whole. Before that,
    // it holds the section's Size and Strength and runs a preview of the
    // frame under the playhead, so the person can judge both - and see
    // what the whole run will cost - before committing minutes to it.

    /// Writes one clip's sound as it plays - trimmed, at its speed, with its
    /// level, fades and effects baked in - to a WAV in the project's audio
    /// folder, and puts the file in the bin under Generated › Processed. A
    /// copy, not a replacement: the clip keeps its media and its settings,
    /// and the file is independent of both, so it can be cut, moved and
    /// exported like any import.
    ///
    /// The export's own audio path does the work, on the clip alone: the
    /// project is flattened with just this clip on its timeline, the one
    /// export clip that comes out is moved to the origin, and the mixer
    /// writes it the way it writes an export's soundtrack.
    /// The clip's menu: its sound as it plays - trimmed, at its speed, with
    /// its level, fades and effects baked in - written to a WAV the user
    /// names, and brought into the bin as a file of its own, selected,
    /// with the bin showing all its media so the new file is in view.
    ///
    /// A plain import, not a Generated › Processed one: the user picked
    /// where the file goes and what it is called, which makes it theirs
    /// the way a file dragged in is. On a phone, which has no save dialog,
    /// it goes in the project's audio folder under the clip's name.
    pub fn export_clip_audio(&mut self, id: &str) {
        let Some(clip) = self.clip(id).cloned() else {
            return;
        };
        if !self.clip_has_sound(&clip) {
            self.notify(&t("studio.clipHasNoSound"), true);
            return;
        }
        let Some(project_dir) = self
            .session
            .as_ref()
            .map(|session| std::path::PathBuf::from(session.path()))
        else {
            return;
        };
        let mut alone = self.project().clone();
        alone.active_mut().clips.retain(|held| held.id == clip.id);
        let Some(mut piece) =
            concup_export::flatten::flatten_timeline_in(&alone, None, Some(&project_dir))
                .into_iter()
                .next()
        else {
            self.notify(&t("studio.clipHasNoSound"), true);
            return;
        };
        piece.start = 0.0;
        piece.muted = false;
        let duration = piece.duration;
        let pieces = concup_export::audio_pieces(&piece);

        // Where it goes: the user's choice, offered under the clip's name
        // in the project's audio folder; a phone takes the offer.
        let out_dir = project_dir.join("audio");
        let slug: String = clip
            .name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == ' ' {
                    c
                } else {
                    '-'
                }
            })
            .take(60)
            .collect();
        let suggested = format!("{}.wav", slug.trim());
        // The dialog on the next turn of the event loop, never from here:
        // this is reached from a right-click menu's row, which reports
        // through a timer, and a blocking dialog opened inside a timer's
        // callback spins the loop back into Slint's timers - "Recursion in
        // timer code", and the app aborts (on macOS; Windows and Linux
        // were spared only by their dialogs not pumping the loop). And
        // with the studio unborrowed, for the timers that borrow it; see
        // `host::after_dialog`.
        let name = clip.name.clone();
        let title = t("lib.exportAudio");
        let family = t("lib.wavAudio");
        let ask_in = out_dir.clone();
        crate::host::after_dialog(
            move || {
                if cfg!(any(target_os = "android", target_os = "ios")) {
                    return Some(ask_in.join(&suggested));
                }
                let chosen = crate::platform::save_file(
                    &title,
                    &ask_in,
                    &suggested,
                    (family.as_str(), &["wav"]),
                )?;
                Some(
                    if chosen
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
                    {
                        chosen
                    } else {
                        chosen.with_extension("wav")
                    },
                )
            },
            move |studio, _, _, file| {
                studio.write_clip_audio(&name, pieces, duration, file, out_dir);
            },
        );
    }

    /// Mixes `pieces` - one clip's sound, `duration` seconds of it - into
    /// `file`, and puts the file in the bin, selected. The second half of
    /// [`Studio::export_clip_audio`], after the person has said where.
    fn write_clip_audio(
        &mut self,
        // The clip's name, which the log leaves out: it can be the
        // person's own words.
        _name: &str,
        pieces: Vec<concup_media::audio::AudioClip>,
        duration: f64,
        file: std::path::PathBuf,
        out_dir: std::path::PathBuf,
    ) {
        let out_dir = file
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or(out_dir);
        let written = file.to_string_lossy().into_owned();
        let file_name = crate::studio::file_name_of(&written);
        log::info!(
            "export: a clip's sound to {file_name} · {}",
            concup_log::span(std::time::Duration::from_secs_f64(duration.max(0.0)))
        );
        self.notify(&t("studio.exportingAudio"), false);
        spawn_long_in_project(
            move || -> Result<concup_host::media::MediaSummary, String> {
                std::fs::create_dir_all(&out_dir)
                    .map_err(|error| format!("could not create {}: {error}", out_dir.display()))?;
                concup_media::audio::mix_to_file(&pieces, duration, &file)
                    .map_err(|error| error.to_string())?;
                concup_host::media::probe(&file.to_string_lossy())
            },
            move |studio, _, _, result| match result {
                Ok(summary) => {
                    let item = summary.to_new_media();
                    let path = item.path.clone();
                    let minted = studio.apply(Command::AddMedia { item }).or_else(|| {
                        studio
                            .project()
                            .media
                            .iter()
                            .find(|item| item.path == path)
                            .map(|item| item.id.clone())
                    });
                    // In view and in hand: the bin on all its media, with
                    // the new file the one thing selected.
                    studio.media.filter = MediaFilter::All;
                    studio.media.selected.clear();
                    if let Some(id) = minted {
                        studio.media.selected.insert(id);
                    }
                    studio.media_jump += 1;
                    studio.notify(&tf("studio.audioExported", &[&written]), false);
                }
                Err(error) => {
                    log::warn!(
                        "export: writing a clip's sound to {file_name} failed: {error}; nothing was added"
                    );
                    studio.notify(&tf("studio.couldNotExportAudio", &[&error]), true);
                }
            },
        );
    }

    /// The Enhance tick in the inspector, for the one selected clip. It
    /// never starts a run - that is minutes of the machine, and the
    /// button's to ask for. Ticked, the section's settings and button come
    /// alive. On a clip with a copy it also switches the clip between the
    /// copy and its original, one undo step, the copy kept in the bin and
    /// the cache so ticking again shows it at once.
    ///
    /// Unticked means the clip shows its original, so a run still going
    /// for it is stopped: left alone, it would put the copy on screen when
    /// it finished, under a tick that says it is off.
    pub fn clip_enhance_set(&mut self, on: bool) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id) else {
            return;
        };
        if self.locked(&clip.track_id) {
            return;
        }
        let linked = clip.enhanced.is_some();
        if !on && self.enhance_jobs.contains_key(&id) {
            self.host.enhancers.cancel();
        }
        if on {
            self.enhance_ticked.insert(id.clone());
        } else {
            self.enhance_ticked.remove(&id);
        }
        if linked {
            self.apply(Command::SetClipEnhanced { clip_id: id, on });
            self.request_preview();
        }
    }

    /// Whether clip `clip`'s Enhance section is ticked: its copy shown, or,
    /// without a copy, the tick put on in this window.
    pub(super) fn enhance_ticked(&self, clip: &Clip) -> bool {
        match clip.enhanced.as_ref() {
            Some(link) => link.on,
            None => self.enhance_ticked.contains(&clip.id),
        }
    }

    /// The Scale row: zero or less is Auto, otherwise times larger. One
    /// carried here from a smaller clip is held to what this one may take;
    /// see `concup_vision::enhance::scale_of`.
    pub fn clip_enhance_scale(&mut self, scale: f32) {
        self.enhance_scale = if scale > 0.0 {
            scale.clamp(1.0, 4.0)
        } else {
            0.0
        };
    }

    /// The Strength row, 0 to 1: how much of the model's answer the copy
    /// keeps. A preview on screen is re-blended at once, which is the
    /// point of keeping both its halves.
    pub fn clip_enhance_strength(&mut self, strength: f32) {
        self.enhance_strength = strength.clamp(0.0, 1.0);
        let strength = self.enhance_strength;
        if let Some(preview) = self.enhance_preview.as_mut() {
            preview.blend_at(strength);
        }
    }

    /// The section's one button: Enhance, or Enhance again on a clip that
    /// has a copy - a run from the original with the settings as they are
    /// now, a copy those settings already made picked up at once rather
    /// than redone - and Terminate while this clip's run is going. Only on
    /// a ticked section, as the button is.
    pub fn clip_enhance_run(&mut self) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        // Terminate: the run under way for this clip stops after the frame
        // in hand, and its partial files go; the clip is re-pointed only on
        // a copy that is whole, so it stays as it was.
        if self.enhance_jobs.contains_key(&id) {
            self.host.enhancers.cancel();
            return;
        }
        if self
            .clip(&id)
            .is_some_and(|clip| !self.locked(&clip.track_id) && self.enhance_ticked(clip))
        {
            self.enhance_clip(&id);
        }
    }

    /// The file Enhance reads for `clip`: its original when it is showing,
    /// or holding, a copy already - a second run restores the source, not
    /// the first run's answer.
    pub(super) fn enhance_source(&self, clip: &Clip) -> Option<model::MediaItem> {
        let id = clip
            .enhanced
            .as_ref()
            .map_or(&clip.media_id, |link| &link.original);
        self.project()
            .media
            .iter()
            .find(|item| &item.id == id)
            .cloned()
    }

    /// How many times larger `media` comes out at the section's Scale.
    pub(super) fn enhance_scale_of(&self, media: &model::MediaItem) -> f32 {
        concup_vision::enhance::scale_of(
            self.enhance_scale,
            media.width.unwrap_or(0),
            media.height.unwrap_or(0),
        )
    }

    /// "Preview this frame": the middle of the frame of the selected clip
    /// under the playhead, through the model at the section's Size, shown
    /// before and after in the inspector. Seconds rather than minutes - a
    /// few tiles, not a file - and nothing is written or re-pointed, so the
    /// clip is as it was whatever comes of it.
    pub fn clip_enhance_preview(&mut self) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        if self.enhance_previewing.is_some()
            || !self.enhance_jobs.is_empty()
            || self.host.enhancers.is_busy()
        {
            self.notify(&t("studio.enhanceAlreadyWorkOne"), true);
            return;
        }
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video && clip.kind != model::ClipKind::Image {
            return;
        }
        let Some(media) = self.enhance_source(&clip) else {
            return;
        };
        if media.width.unwrap_or(0) == 0 || media.height.unwrap_or(0) == 0 {
            self.notify(&t("studio.fileHasNoPicture"), true);
            return;
        }
        let scale = self.enhance_scale_of(&media);
        // The moment under the playhead in the original's seconds, which is
        // the file the preview reads, the clip may be showing a copy of a
        // span that starts partway into it.
        let seconds = if clip.kind == model::ClipKind::Image {
            0.0
        } else {
            self.source_at_playhead(&clip) + Self::original_start(&clip) - clip.source_start
        };
        let request = concup_host::enhance::PreviewRequest {
            media_path: media.path.clone(),
            seconds,
            scale,
        };
        self.enhance_previewing = Some((id.clone(), false, 0.0));
        let enhancers = Arc::clone(&self.host.enhancers);
        let epoch = crate::host::project_epoch();
        let media_id = media.id.clone();
        spawn_long_in_project(
            move || {
                let mut last = -1.0f32;
                let result = enhancers.preview(&request, &mut |progress| {
                    // The model's download is the one slow part a preview
                    // can have; the tiles themselves take seconds.
                    if let concup_host::enhance::Progress::Fetching { received, total } = progress {
                        let fraction = received as f32 / total.max(1) as f32;
                        if fraction - last >= 0.01 {
                            last = fraction;
                            on_ui_in_project(epoch, move |studio, _, _| {
                                if let Some(held) = studio.enhance_previewing.as_mut() {
                                    held.1 = true;
                                    held.2 = fraction;
                                }
                            });
                        }
                    }
                });
                (id, media_id, scale, result)
            },
            |studio, _, _, (clip_id, media_id, scale, result)| {
                studio.enhance_previewing = None;
                match result {
                    Ok(preview) => {
                        let mut made = EnhancePreview {
                            clip_id,
                            media_id,
                            scale,
                            before: image_of(&preview.plain),
                            after: image_of(&preview.enhanced),
                            after_percent: 100,
                            plain: preview.plain,
                            enhanced: preview.enhanced,
                            tile_seconds: preview.tile_seconds,
                            tiles_per_frame: preview.tiles_per_frame,
                        };
                        made.blend_at(studio.enhance_strength);
                        studio.enhance_preview = Some(made);
                    }
                    Err(Halt::Cancelled) => {}
                    Err(Halt::Failed(error)) => {
                        studio.notify(&tf("studio.enhance", &[&error]), true);
                    }
                }
            },
        );
    }

    /// The preview on screen for `clip` read from `media` at `scale`, if
    /// the last one made is that.
    pub(super) fn enhance_preview_for(
        &self,
        clip: &Clip,
        media: &model::MediaItem,
        scale: f32,
    ) -> Option<&EnhancePreview> {
        self.enhance_preview.as_ref().filter(|preview| {
            preview.clip_id == clip.id
                && preview.media_id == media.id
                && (preview.scale - scale).abs() < 1e-4
        })
    }

    pub fn enhance_clip(&mut self, id: &str) {
        if !self.enhance_jobs.is_empty()
            || self.enhance_previewing.is_some()
            || self.host.enhancers.is_busy()
        {
            self.notify(&t("studio.enhanceAlreadyWorkOne"), true);
            return;
        }
        let Some(clip) = self.clip(id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video && clip.kind != model::ClipKind::Image {
            return;
        }
        let Some(media) = self.enhance_source(&clip) else {
            return;
        };
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let project = std::path::PathBuf::from(session.path());
        let (width, height) = (media.width.unwrap_or(0), media.height.unwrap_or(0));
        if width == 0 || height == 0 {
            self.notify(&t("studio.fileHasNoPicture"), true);
            return;
        }
        let scale = self.enhance_scale_of(&media);
        let strength = self.enhance_strength;
        let still = clip.kind == model::ClipKind::Image;
        // The span the clip shows of the original, and a second either side
        // so a small trim after is still inside the copy: the work is the
        // clip's, not the whole file's.
        let span = (!still).then(|| {
            let start = Self::original_start(&clip);
            let covered = clip.duration * clip.speed;
            let from = (start - ENHANCE_MARGIN).max(0.0);
            let to = (start + covered + ENHANCE_MARGIN).min(media.duration.unwrap_or(f64::MAX));
            (from, (to - from).max(covered))
        });
        let Some(target) =
            concup_host::enhance::target_for(&project, &media.path, scale, strength, still, span)
        else {
            self.notify(&tf("studio.couldNotRead", &[&media.path]), true);
            return;
        };
        let request = EnhanceRequest {
            media_path: media.path.clone(),
            still,
            scale,
            strength,
            target,
            span,
        };
        let percent = concup_host::enhance::strength_percent(strength);
        let clip_id = clip.id.clone();
        self.enhance_jobs.insert(clip_id.clone(), (false, 0.0));
        self.notify(
            &tf(
                "studio.enhancingWayFrameFrame",
                &[&media.name, &times(scale)],
            ),
            false,
        );
        let enhancers = Arc::clone(&self.host.enhancers);
        let epoch = crate::host::project_epoch();
        spawn_long_in_project(
            move || {
                let mut last = (false, -1.0f32);
                let reporting = clip_id.clone();
                let result = enhancers.enhance(&request, &mut |progress| {
                    let now = match progress {
                        concup_host::enhance::Progress::Fetching { received, total } => {
                            (true, received as f32 / total.max(1) as f32)
                        }
                        concup_host::enhance::Progress::Analysing(fraction) => (false, fraction),
                    };
                    if now.0 != last.0 || now.1 - last.1 >= 0.01 {
                        last = now;
                        let id = reporting.clone();
                        on_ui_in_project(epoch, move |studio, _, _| {
                            if let Some(held) = studio.enhance_jobs.get_mut(&id) {
                                *held = now;
                            }
                        });
                    }
                });
                (clip_id, result)
            },
            move |studio, _, _, (clip_id, result)| {
                studio.enhance_jobs.remove(&clip_id);
                // A cancelled or failed run leaves the clip as it was: the
                // job writes under partial names and the clip is only
                // re-pointed here, on a copy that is whole. Nor is a clip
                // whose tick went off as the run finished: the copy stays
                // in the cache, and ticking and Enhance again find it.
                let ticked = studio
                    .clip(&clip_id)
                    .is_some_and(|clip| studio.enhance_ticked(clip));
                match result {
                    Ok(path) if ticked => {
                        studio.enhance_ticked.remove(&clip_id);
                        let offset = span.map_or(0.0, |(start, _)| start);
                        studio.adopt_enhanced(&clip_id, &path, scale, percent, offset);
                    }
                    Ok(_) => {}
                    Err(Halt::Cancelled) => {}
                    Err(Halt::Failed(error)) => {
                        studio.notify(&tf("studio.enhance", &[&error]), true);
                    }
                }
            },
        );
    }

    /// Writes the span clip `id` covers of its file backwards into the
    /// project's cache, and points the clip at the copy when it is there;
    /// see `concup_host::reverse`. The import is never touched.
    pub fn reverse_clip(&mut self, id: &str) {
        if !self.reverse_jobs.is_empty() || self.host.reversers.is_busy() {
            self.notify(&t("studio.reverseAlreadyWorkOne"), true);
            return;
        }
        let Some(clip) = self.clip(id).cloned() else {
            return;
        };
        let audio_only = match clip.kind {
            model::ClipKind::Video => false,
            model::ClipKind::Audio => true,
            _ => return,
        };
        if self.locked(&clip.track_id) {
            return;
        }
        let Some(media) = self
            .project()
            .media
            .iter()
            .find(|item| item.id == clip.media_id)
            .cloned()
        else {
            return;
        };
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let project = std::path::PathBuf::from(session.path());
        // The span the clip covers of the file: its in-point, and its
        // length at its rate - the curve's mean when it has one, which is
        // what `speed` holds then.
        let start = clip.source_start;
        let covered = clip.duration * clip.speed;
        let Some(target) =
            concup_host::reverse::target_for(&project, &media.path, start, covered, audio_only)
        else {
            self.notify(&tf("studio.couldNotRead", &[&media.path]), true);
            return;
        };
        let request = concup_host::ReverseRequest {
            media_path: media.path.clone(),
            audio_only,
            start,
            duration: covered,
            target,
        };
        let clip_id = clip.id.clone();
        self.reverse_jobs.insert(clip_id.clone(), 0.0);
        self.notify(&tf("studio.reversing", &[&media.name]), false);
        let reversers = Arc::clone(&self.host.reversers);
        let epoch = crate::host::project_epoch();
        spawn_long_in_project(
            move || {
                let mut last = -1.0f32;
                let reporting = clip_id.clone();
                let result = reversers.reverse(&request, &mut |fraction| {
                    if fraction - last >= 0.01 {
                        last = fraction;
                        let id = reporting.clone();
                        on_ui_in_project(epoch, move |studio, _, _| {
                            if let Some(held) = studio.reverse_jobs.get_mut(&id) {
                                *held = fraction;
                            }
                        });
                    }
                });
                (clip_id, start, covered, result)
            },
            |studio, _, _, (clip_id, start, covered, result)| {
                studio.reverse_jobs.remove(&clip_id);
                match result {
                    Ok(path) => studio.adopt_reversed(&clip_id, &path, start, covered),
                    Err(Halt::Cancelled) => {}
                    Err(Halt::Failed(error)) => {
                        studio.notify(&tf("studio.reverse", &[&error]), true);
                    }
                }
            },
        );
    }

    /// Points clip `id` at the reversed copy at `path`, its in-point at
    /// the copy's own zero, and shows it - unless the clip has moved on
    /// its file meanwhile, in which case the copy covers a span the clip
    /// no longer shows, and the ask has to be made again.
    fn adopt_reversed(&mut self, id: &str, path: &std::path::Path, start: f64, covered: f64) {
        let Some(clip) = self.clip(id).cloned() else {
            return;
        };
        if (clip.source_start - start).abs() > 1e-6
            || (clip.duration * clip.speed - covered).abs() > 1e-6
        {
            self.notify(&t("studio.clipChangedWhileBeing"), true);
            return;
        }
        let summary = match media::probe(&path.to_string_lossy()) {
            Ok(summary) => summary,
            Err(error) => {
                self.notify(&tf("studio.reverse", &[&error]), true);
                return;
            }
        };
        let mut item = summary.to_new_media();
        if let Some(original) = self.project().media.iter().find(|m| m.id == clip.media_id) {
            item.name = format!("{} (reversed)", original.name);
        }
        item.origin = Some(model::MediaOrigin::Processed);
        self.apply(Command::ReplaceClipMedia {
            clip_id: id.to_owned(),
            item,
            source_start: Some(0.0),
            enhanced: false,
            offset: 0.0,
        });
        self.request_preview();
        self.notify(&t("studio.reversedClipNowShows"), false);
    }

    /// Clip `clip`'s in-point in its original's seconds: its own, or, while
    /// it shows an enhanced copy of a span, its own moved by where that
    /// copy starts.
    fn original_start(clip: &Clip) -> f64 {
        match &clip.enhanced {
            Some(link) if link.on => clip.source_start + link.offset,
            _ => clip.source_start,
        }
    }

    /// Points clip `id` at the enhanced copy at `path`, probed the way an
    /// import is, and shows it.
    fn adopt_enhanced(
        &mut self,
        id: &str,
        path: &std::path::Path,
        scale: f32,
        percent: u32,
        offset: f64,
    ) {
        let Some(clip) = self.clip(id).cloned() else {
            return;
        };
        // The clip's in-point in the copy, which starts `offset` into the
        // original; a clip moved off the copy's span while it was made is
        // left as it is rather than pointed past the copy's ends.
        let start = Self::original_start(&clip) - offset;
        if start < -1e-6 {
            self.notify(&t("studio.clipChangedWhileBeing"), true);
            return;
        }
        let summary = match media::probe(&path.to_string_lossy()) {
            Ok(summary) => summary,
            Err(error) => {
                self.notify(&tf("studio.enhance", &[&error]), true);
                return;
            }
        };
        let mut item = summary.to_new_media();
        // The bin names the copy after the original, marked with what it
        // was made with - one file can have a copy for each setting -
        // rather than after its cache file.
        if let Some(original) = self.clip(id).and_then(|clip| self.enhance_source(clip)) {
            item.name = format!("{} (enhanced {}x, {percent}%)", original.name, times(scale));
        }
        if let Some(length) = item.duration
            && start + clip.duration * clip.speed > length + 1e-3
        {
            self.notify(&t("studio.clipChangedWhileBeing"), true);
            return;
        }
        self.apply(Command::ReplaceClipMedia {
            clip_id: id.to_owned(),
            item,
            source_start: Some(start.max(0.0)),
            enhanced: true,
            offset,
        });
        self.request_preview();
        self.notify(&t("studio.enhancedClipNowShows"), false);
    }

    /// The first Video/Image item currently selected in the Media Library, if any.
    pub fn selected_replacement_media(&self) -> Option<model::MediaItem> {
        let project = self.project();
        self.media
            .picked_in_order(project)
            .into_iter()
            .filter_map(|id| project.media_by_id(&id))
            .find(|media| matches!(media.kind, model::MediaKind::Video | model::MediaKind::Image))
            .cloned()
    }

    fn replace_clip_with_item(
        &mut self,
        id: &str,
        item: concup_project::commands::NewMedia,
        label: &str,
    ) {
        let Some((track_id, kind)) = self.clip(id).map(|clip| (clip.track_id.clone(), clip.kind))
        else {
            return;
        };
        if self.locked(&track_id)
            || !matches!(kind, model::ClipKind::Video | model::ClipKind::Image)
        {
            return;
        }
        if !matches!(item.kind, model::MediaKind::Video | model::MediaKind::Image) {
            self.notify("Replacement must be a video or image file", true);
            return;
        }
        if self
            .apply(Command::ReplaceClipMedia {
                clip_id: id.to_owned(),
                item,
                source_start: Some(0.0),
                enhanced: false,
                offset: 0.0,
            })
            .is_some()
        {
            self.host.monitor.clear_cache();
            self.host.monitor.invalidate_plan();
            self.request_media_art();
            self.request_preview();
            self.notify(&format!("Replaced clip with {label}"), false);
        }
    }

    /// Opens a native file picker to replace a Video/Image clip's media source
    /// while preserving timeline position, duration, transform, keyframes, and effects.
    pub fn replace_clip_with_picker(&mut self, clip_id: String) {
        let Some((track_id, kind)) = self
            .clip(&clip_id)
            .map(|clip| (clip.track_id.clone(), clip.kind))
        else {
            return;
        };
        if self.locked(&track_id)
            || !matches!(kind, model::ClipKind::Video | model::ClipKind::Image)
        {
            return;
        }
        crate::host::pick_files_then(
            "Replace Clip".to_owned(),
            Some((
                "Video & Image".to_owned(),
                &[
                    "mp4", "mov", "mkv", "avi", "webm", "m4v", "png", "jpg", "jpeg", "webp",
                ],
            )),
            move |studio, _, _, paths| {
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                match media::probe(&path.to_string_lossy()) {
                    Ok(summary) => {
                        let item = summary.to_new_media();
                        let label = item.name.clone();
                        studio.replace_clip_with_item(&clip_id, item, &label);
                    }
                    Err(error) => {
                        studio.notify(&format!("Could not read media: {error}"), true);
                    }
                }
            },
        );
    }

    /// Replaces a Video/Image clip's media source with the currently selected
    /// compatible item in the Media Library.
    pub fn replace_clip_with_selected_media(&mut self, clip_id: String) {
        let Some(media) = self.selected_replacement_media() else {
            return;
        };
        let label = media.name.clone();
        let item = concup_project::commands::NewMedia {
            path: media.path,
            name: media.name,
            duration: media.duration,
            kind: media.kind,
            width: media.width,
            height: media.height,
            frame_rate: media.frame_rate,
            frame_rate_fraction: media.frame_rate_fraction,
            video_codec: media.video_codec,
            audio_codec: media.audio_codec,
            has_audio: media.has_audio,
            audio_tracks: media.audio_tracks,
            origin: media.origin,
            color_space: media.color_space,
        };
        self.replace_clip_with_item(&clip_id, item, &label);
    }

    // ── motion tracking (single-target NCC, Gimbal Lock, Follow Track) ──

    /// Toggles the interactive target reticle on the Preview canvas for the
    /// currently selected Video clip.
    pub fn track_toggle_pointer(&mut self) {
        let Some(id) = self.sole_selection() else {
            self.track_pointer_on = false;
            self.track_draft = None;
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            self.track_pointer_on = false;
            self.track_draft = None;
            return;
        };
        if clip.kind != model::ClipKind::Video {
            self.track_pointer_on = false;
            self.track_draft = None;
            return;
        }
        self.track_pointer_on = !self.track_pointer_on;
        self.track_draft = None;
        if self.track_pointer_on && clip.motion_track.is_none() {
            let source_at = (clip.source_start
                + (f64::from(self.playhead) - clip.start).max(0.0) * clip.speed.max(0.0625))
            .max(0.0);
            let mt = model::MotionTrack {
                anchor_at: source_at,
                ..Default::default()
            };
            self.apply(Command::UpdateClip {
                clip_id: id,
                patch: concup_project::commands::ClipPatch {
                    motion_track: Some(Some(mt)),
                    ..Default::default()
                },
            });
        }
    }

    fn clip_layer_geometry(
        &self,
        clip: &Clip,
    ) -> (f64, f64, f64, f64, f64, f64) {
        let (out_w_u, out_h_u) = self.output_size();
        let out_w = f64::from(out_w_u.max(1));
        let out_h = f64::from(out_h_u.max(1));
        let media = self.project().media_by_id(&clip.media_id);
        let mw = f64::from(media.and_then(|m| m.width).unwrap_or(out_w_u).max(1));
        let mh = f64::from(media.and_then(|m| m.height).unwrap_or(out_h_u).max(1));
        let fit = (out_w / mw).min(out_h / mh);
        let layer_w = (mw * fit * clip.scale * clip.stretch_x).max(1.0);
        let layer_h = (mh * fit * clip.scale * clip.stretch_y).max(1.0);
        let cx = (0.5 + clip.offset_x) * out_w;
        let cy = (0.5 + clip.offset_y) * out_h;
        (out_w, out_h, layer_w, layer_h, cx, cy)
    }

    fn stage_to_video_box(
        &self,
        clip: &Clip,
        sx: f64,
        sy: f64,
        sw: f64,
        sh: f64,
    ) -> (f64, f64, f64, f64) {
        let (out_w, out_h, layer_w, layer_h, cx, cy) = self.clip_layer_geometry(clip);
        let vx = ((sx * out_w - cx) / layer_w + 0.5).clamp(0.0, 1.0);
        let vy = ((sy * out_h - cy) / layer_h + 0.5).clamp(0.0, 1.0);
        let vw = (sw * out_w / layer_w).clamp(0.02, 0.8);
        let vh = (sh * out_h / layer_h).clamp(0.02, 0.8);
        (vx, vy, vw, vh)
    }

    fn video_to_stage_box(
        &self,
        clip: &Clip,
        vx: f64,
        vy: f64,
        vw: f64,
        vh: f64,
    ) -> (f64, f64, f64, f64) {
        let (out_w, out_h, layer_w, layer_h, cx, cy) = self.clip_layer_geometry(clip);
        let sx = ((cx + (vx - 0.5) * layer_w) / out_w).clamp(0.0, 1.0);
        let sy = ((cy + (vy - 0.5) * layer_h) / out_h).clamp(0.0, 1.0);
        let sw = (vw * layer_w / out_w).clamp(0.02, 0.8);
        let sh = (vh * layer_h / out_h).clamp(0.02, 0.8);
        (sx, sy, sw, sh)
    }

    /// Moves the selected Video clip's motion-tracking target center in
    /// normalized stage coordinates (`0..=1`), updating only the lightweight UI draft.
    pub fn track_move_target(&mut self, x: f32, y: f32) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let (_, _, cur_vw, cur_vh) = self
            .track_draft
            .as_ref()
            .filter(|(did, ..)| did == &id)
            .map(|&(_, vx, vy, vw, vh)| (vx, vy, vw, vh))
            .or_else(|| {
                clip.motion_track
                    .as_ref()
                    .map(|m| (m.target_x, m.target_y, m.target_w, m.target_h))
            })
            .unwrap_or((0.5, 0.5, 0.12, 0.12));
        let (vx, vy, _, _) =
            self.stage_to_video_box(&clip, f64::from(x), f64::from(y), 0.12, 0.12);
        self.track_draft = Some((id, vx, vy, cur_vw, cur_vh));
    }

    /// Resizes the selected Video clip's motion-tracking target box in
    /// normalized stage coordinates (`0.02..=0.5`), updating only the lightweight UI draft.
    pub fn track_resize_target(&mut self, w: f32, h: f32) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let (cur_vx, cur_vy, _, _) = self
            .track_draft
            .as_ref()
            .filter(|(did, ..)| did == &id)
            .map(|&(_, vx, vy, vw, vh)| (vx, vy, vw, vh))
            .or_else(|| {
                clip.motion_track
                    .as_ref()
                    .map(|m| (m.target_x, m.target_y, m.target_w, m.target_h))
            })
            .unwrap_or((0.5, 0.5, 0.12, 0.12));
        let (_, _, vw, vh) =
            self.stage_to_video_box(&clip, 0.5, 0.5, f64::from(w), f64::from(h));
        self.track_draft = Some((id, cur_vx, cur_vy, vw, vh));
    }

    /// Commits any in-flight target reticle draft into the Undo/Redo stack.
    pub fn track_commit_target(&mut self) {
        let Some((id, vx, vy, vw, vh)) = self.track_draft.take() else {
            self.flush_commit();
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let source_at = (clip.source_start
            + (f64::from(self.playhead) - clip.start).max(0.0) * clip.speed.max(0.0625))
        .max(0.0);
        let mut mt = clip.motion_track.unwrap_or_default();
        let moved = (mt.target_x - vx).abs() > 1e-4 || (mt.target_y - vy).abs() > 1e-4;
        mt.target_x = vx;
        mt.target_y = vy;
        mt.target_w = vw;
        mt.target_h = vh;
        if moved {
            mt.anchor_at = source_at;
            mt.points.clear();
        }
        let _ = self.apply(Command::UpdateClip {
            clip_id: id,
            patch: concup_project::commands::ClipPatch {
                motion_track: Some(Some(mt)),
                ..Default::default()
            },
        });
    }

    #[allow(dead_code)]
    fn edit_clip_direct(&mut self, id: &str, f: impl FnOnce(&mut Clip)) -> bool {
        let Some(clip) = self.clip(id).cloned() else {
            return false;
        };
        let mut after = clip.clone();
        f(&mut after);
        if after == clip {
            return false;
        }
        let commands = crate::studio::clip_edit_commands(id, &clip, &after, self.prefs.magnetic);
        if commands.is_empty() {
            return false;
        }
        for cmd in commands {
            let _ = self.apply(cmd);
        }
        true
    }

    /// Runs frame-by-frame motion tracking in the requested direction:
    /// `0` = Forward, `1` = Backward, `2` = Full Clip.
    pub fn track_run(&mut self, mode: i32) {
        if self.track_job.is_some() || self.host.trackers.is_busy() {
            return;
        }
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let Some(media) = self.project().media_by_id(&clip.media_id).cloned() else {
            return;
        };
        let speed = clip.speed.max(0.0625);
        let clip_start = clip.source_start.max(0.0);
        let clip_end = clip_start + clip.duration * speed;
        let playhead_src =
            (clip_start + (f64::from(self.playhead) - clip.start).max(0.0) * speed)
                .clamp(clip_start, clip_end);
        let mt = clip.motion_track.clone().unwrap_or(model::MotionTrack {
            anchor_at: playhead_src,
            ..Default::default()
        });
        let direction = match mode {
            0 => concup_host::TrackDirection::Forward,
            1 => concup_host::TrackDirection::Backward,
            _ => concup_host::TrackDirection::Full,
        };
        let anchor_at = if mt.anchor_at >= clip_start && mt.anchor_at <= clip_end {
            mt.anchor_at
        } else {
            playhead_src
        };

        let request = concup_host::TrackRequest {
            media_path: media.path,
            media_size: media.width.zip(media.height),
            clip_start,
            clip_end,
            anchor_at,
            target_x: mt.target_x,
            target_y: mt.target_y,
            target_w: mt.target_w,
            target_h: mt.target_h,
            direction,
        };

        self.track_job = Some((id.clone(), 0.0));
        let trackers = Arc::clone(&self.host.trackers);
        let epoch = crate::host::project_epoch();
        std::thread::Builder::new()
            .name("motion-track".into())
            .spawn(move || {
                let mut last = -1.0_f32;
                let result = trackers.track(&request, &mut |fraction| {
                    if fraction - last >= 0.02 || fraction >= 1.0 {
                        last = fraction;
                        on_ui_in_project(epoch, move |studio, _, _| {
                            if let Some((_, progress)) = studio.track_job.as_mut() {
                                *progress = fraction;
                            }
                        });
                    }
                });
                on_ui_in_project(epoch, move |studio, _, _| {
                    studio.track_job = None;
                    match result {
                        Ok(samples) => {
                            let Some(current) = studio.clip(&id).cloned() else {
                                return;
                            };
                            let mut next_mt = current.motion_track.unwrap_or(mt);
                            next_mt.anchor_at = anchor_at;
                            next_mt.points = samples
                                .into_iter()
                                .map(|s| model::TrackPoint {
                                    at: s.at,
                                    target_x: s.target_x,
                                    target_y: s.target_y,
                                    delta_x: s.delta_x,
                                    delta_y: s.delta_y,
                                })
                                .collect();
                            let _ = studio.apply(Command::UpdateClip {
                                clip_id: id,
                                patch: concup_project::commands::ClipPatch {
                                    motion_track: Some(Some(next_mt)),
                                    ..Default::default()
                                },
                            });
                            studio.host.monitor.invalidate_plan();
                            studio.request_preview();
                            studio.notify("Motion tracking complete", false);
                        }
                        Err(Halt::Cancelled) => {}
                        Err(Halt::Failed(error)) => {
                            studio.notify(&format!("Motion tracking failed: {error}"), true);
                        }
                    }
                });
            })
            .ok();
    }

    /// Clears motion tracking data from the selected Video clip.
    pub fn track_clear(&mut self) {
        if self.track_job.is_some() {
            self.host.trackers.cancel();
            self.track_job = None;
        }
        let Some(id) = self.sole_selection() else {
            return;
        };
        self.track_pointer_on = false;
        let _ = self.apply(Command::UpdateClip {
            clip_id: id,
            patch: concup_project::commands::ClipPatch {
                motion_track: Some(None),
                ..Default::default()
            },
        });
        self.host.monitor.invalidate_plan();
        self.request_preview();
    }

    /// Toggles Mode A: Gimbal Lock (target stabilization) on the selected Video clip.
    pub fn track_set_gimbal(&mut self, on: bool) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let mut mt = clip.motion_track.unwrap_or_default();
        mt.gimbal_lock = on;
        let _ = self.apply(Command::UpdateClip {
            clip_id: id,
            patch: concup_project::commands::ClipPatch {
                motion_track: Some(Some(mt)),
                ..Default::default()
            },
        });
        self.host.monitor.invalidate_plan();
        self.request_preview();
    }

    /// Toggles Auto-Zoom to hide borders during Gimbal Lock.
    pub fn track_set_auto_zoom(&mut self, on: bool) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let mut mt = clip.motion_track.unwrap_or_default();
        mt.auto_zoom = on;
        let _ = self.apply(Command::UpdateClip {
            clip_id: id,
            patch: concup_project::commands::ClipPatch {
                motion_track: Some(Some(mt)),
                ..Default::default()
            },
        });
        self.host.monitor.invalidate_plan();
        self.request_preview();
    }

    /// Sets temporal smoothing (`0..=1`) for the selected clip's motion track.
    pub fn track_set_smoothing(&mut self, value: f32) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if clip.kind != model::ClipKind::Video || self.locked(&clip.track_id) {
            return;
        }
        let mut mt = clip.motion_track.unwrap_or_default();
        mt.smoothing = f64::from(value).clamp(0.0, 1.0);
        let _ = self.apply(Command::UpdateClip {
            clip_id: id,
            patch: concup_project::commands::ClipPatch {
                motion_track: Some(Some(mt)),
                ..Default::default()
            },
        });
        self.host.monitor.invalidate_plan();
        self.request_preview();
    }

    /// Lists `("clip_id", "Display Name")` pairs for the "Follow Track" dropdown,
    /// starting with `("", "None")` followed by every tracked clip other than `selected_id`.
    pub fn follow_track_options(&self, selected_id: &str) -> Vec<(String, String)> {
        let mut out = vec![(String::new(), "None".to_owned())];
        for clip in &self.project().active().clips {
            if clip.id != selected_id
                && let Some(mt) = &clip.motion_track
                && !mt.points.is_empty()
            {
                let label = if clip.name.is_empty() {
                    format!("Tracked Clip ({})", &clip.id)
                } else {
                    clip.name.clone()
                };
                out.push((clip.id.clone(), label));
            }
        }
        out
    }

    /// Links/unlinks the selected clip (Text, Sticker, Image, or Overlay Video)
    /// to follow a tracked clip by dropdown index (`0` = None).
    pub fn track_set_follow(&mut self, index: i32) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        if self.locked(&clip.track_id) {
            return;
        }
        let options = self.follow_track_options(&id);
        let target_id = options
            .get(index.max(0) as usize)
            .map(|(cid, _)| cid.clone())
            .filter(|cid| !cid.is_empty());
        let _ = self.apply(Command::UpdateClip {
            clip_id: id,
            patch: concup_project::commands::ClipPatch {
                follow_track: Some(target_id),
                ..Default::default()
            },
        });
        self.host.monitor.invalidate_plan();
        self.request_preview();
    }

    /// Returns `(active, x, y, w, h)` for the Preview canvas target reticle.
    pub fn track_target_overlay(&self) -> (bool, f32, f32, f32, f32) {
        if !self.track_pointer_on {
            return (false, 0.5, 0.5, 0.12, 0.12);
        }
        let Some(id) = self.sole_selection() else {
            return (false, 0.5, 0.5, 0.12, 0.12);
        };
        let Some(clip) = self.clip(&id) else {
            return (false, 0.5, 0.5, 0.12, 0.12);
        };
        if clip.kind != model::ClipKind::Video {
            return (false, 0.5, 0.5, 0.12, 0.12);
        }
        let (vx, vy, vw, vh) = if let Some(&(_, dx, dy, dw, dh)) = self
            .track_draft
            .as_ref()
            .filter(|(did, ..)| did == &id)
        {
            (dx, dy, dw, dh)
        } else {
            let mt = clip.motion_track.as_ref();
            let (x, y) = match mt {
                Some(m) if !m.points.is_empty() => {
                    let src = (clip.source_start
                        + (f64::from(self.playhead) - clip.start).max(0.0)
                            * clip.speed.max(0.0625))
                    .max(0.0);
                    m.eval_target_at(src)
                }
                Some(m) => (m.target_x, m.target_y),
                None => (0.5, 0.5),
            };
            let (w, h) = mt.map_or((0.12, 0.12), |m| (m.target_w, m.target_h));
            (x, y, w, h)
        };
        let (sx, sy, sw, sh) = self.video_to_stage_box(clip, vx, vy, vw, vh);
        (true, sx as f32, sy as f32, sw as f32, sh as f32)
    }

    /// The Mode row: 0 off, 1 automatic, 2 custom. The chroma rows are the
    /// inspector's own business, on the chain.
    pub fn cutout_mode(&mut self, mode: i32) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(clip) = self.clip(&id).cloned() else {
            return;
        };
        let held = clip.cutout.clone().unwrap_or_else(model::Cutout::auto);
        let cutout = match mode {
            1 => Some(model::Cutout {
                mode: model::CutoutMode::Auto,
                ..held
            }),
            2 => Some(model::Cutout {
                mode: model::CutoutMode::Custom,
                ..held
            }),
            _ => None,
        };
        if mode == 2 {
            self.painting = true;
        }
        if cutout != clip.cutout {
            self.apply(Command::SetClipCutout {
                clip_id: id,
                cutout,
            });
        }
    }

    /// The name an analysis runs under: the media and what it keeps.
    pub(super) fn analysis_key(media_id: &str, subject: model::Subject) -> String {
        format!("{media_id}:{}", subject.key())
    }

    /// The Subject row: 0 automatic, 1 person, 2 object. A change means
    /// other masks, which the analysis notices on its own.
    pub fn cutout_subject(&mut self, index: i32) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(cutout) = self.clip(&id).and_then(|clip| clip.cutout.clone()) else {
            return;
        };
        let subject = match index {
            1 => model::Subject::Person,
            2 => model::Subject::Object,
            _ => model::Subject::Auto,
        };
        if cutout.subject == subject {
            return;
        }
        self.apply(Command::SetClipCutout {
            clip_id: id,
            cutout: Some(model::Cutout { subject, ..cutout }),
        });
    }

    /// Takes every stroke off the selected clip's cutout, keeping it custom.
    pub fn cutout_clear(&mut self) {
        let Some(id) = self.sole_selection() else {
            return;
        };
        let Some(cutout) = self.clip(&id).and_then(|clip| clip.cutout.clone()) else {
            return;
        };
        if cutout.strokes.is_empty() {
            return;
        }
        self.apply(Command::SetClipCutout {
            clip_id: id,
            cutout: Some(model::Cutout {
                strokes: Vec::new(),
                ..cutout
            }),
        });
    }

    pub fn cutout_tool(&mut self, index: i32) {
        self.brush = index.clamp(0, BRUSHES.len() as i32 - 1) as usize;
    }

    pub fn cutout_size(&mut self, size: f32) {
        self.brush_size = f64::from(size).clamp(model::MIN_BRUSH, model::MAX_BRUSH);
    }

    pub fn cutout_painting(&mut self, on: bool) {
        self.painting = on;
        if !on {
            self.pending_stroke = None;
        }
        // The monitor's view changes with the brushes: tinted while they
        // are out, cut when they are put away.
        self.request_preview();
    }

    /// The picture a press on the stage would paint: the one selected clip,
    /// under the playhead, with a custom cutout, while painting is on.
    pub(super) fn paint_target(&self) -> Option<Clip> {
        if !self.painting {
            return None;
        }
        let id = self.sole_selection()?;
        let clip = self.clip(&id)?;
        let custom = clip
            .cutout
            .as_ref()
            .is_some_and(|cutout| cutout.mode == model::CutoutMode::Custom);
        if !custom || !clip.kind.is_visual() || self.locked(&clip.track_id) {
            return None;
        }
        self.stage_clips()
            .into_iter()
            .any(|shown| shown.id == clip.id)
            .then(|| clip.clone())
    }

    /// Where a stage point lands in the source picture, in the fractions a
    /// stroke is stored in: the footprint's turn undone, then the crop and
    /// the flips, the same way a decoded pixel finds its mask, then a
    /// stabilized clip's correction at the playhead.
    pub(super) fn stage_to_source(&self, clip: &Clip, x: f64, y: f64) -> [f64; 2] {
        let footprint = self.footprint(clip);
        let (width, height) = self.output_size();
        let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
        let dx = (x - footprint.cx) * width;
        let dy = (y - footprint.cy) * height;
        let (sin, cos) = footprint.rotation.to_radians().sin_cos();
        let along = dx * cos + dy * sin;
        let down = -dx * sin + dy * cos;
        let px = along / (footprint.w * width).max(1e-6) + 0.5;
        let py = down / (footprint.h * height).max(1e-6) + 0.5;
        let mapping = concup_vision::Mapping {
            crop: clip
                .crop
                .map(|crop| {
                    [
                        crop.left as f32,
                        crop.top as f32,
                        crop.right as f32,
                        crop.bottom as f32,
                    ]
                })
                .unwrap_or([0.0; 4]),
            flip_h: clip.flip_h,
            flip_v: clip.flip_v,
        };
        let (u, v) = mapping.source_of(px as f32, py as f32);
        let (u, v) = (f64::from(u), f64::from(v));
        // A stabilized picture is drawn through its correction: the point
        // under the brush is where the correction reads the frame from.
        match self.stabilize_correction(clip) {
            Some((correction, aspect)) => {
                let map = correction.at(self.source_at_playhead(clip));
                let (x, y) = map.apply(((u - 0.5) * aspect, v - 0.5));
                [x / aspect + 0.5, y + 0.5]
            }
            None => [u, v],
        }
    }

    /// The stroke in flight as the stage draws it: path commands over a
    /// 1000 × 1000 viewbox, the line's width as a fraction of the stage,
    /// and whether it is taking away. Empty between strokes.
    pub(super) fn stroke_overlay(&self) -> (String, f32, bool) {
        let Gesture::Paint {
            clip,
            tool,
            size,
            screen,
            ..
        } = &self.gesture
        else {
            return self
                .pending_stroke
                .clone()
                .unwrap_or((String::new(), 0.0, false));
        };
        let Some((first, rest)) = screen.split_first() else {
            return (String::new(), 0.0, false);
        };
        let mut path = format!("M {:.1} {:.1}", first.0 * 1000.0, first.1 * 1000.0);
        // A single press still draws a dot: a line to where it already is,
        // with round caps.
        for (x, y) in rest.iter().chain(rest.is_empty().then_some(first)) {
            path.push_str(&format!(" L {:.1} {:.1}", x * 1000.0, y * 1000.0));
        }
        // The brush is `size` of the picture's width; on the stage that is
        // `size` of the picture's footprint.
        let width = self
            .clip(clip)
            .map(|clip| self.footprint(clip).w)
            .unwrap_or(1.0) as f32
            * *size as f32;
        let erase = matches!(
            tool,
            model::BrushTool::Eraser | model::BrushTool::SmartEraser
        );
        (path, width, erase)
    }
}

/// A scale as a person reads it: "2", "1.5", "1.33" - the hundredths the
/// slider moves in, without the zeros after them.
pub(crate) fn times(scale: f32) -> String {
    let text = format!("{scale:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}
