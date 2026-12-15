// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah

//! Single-target 2D motion tracking via coarse-to-fine pyramid Normalized
//! Cross-Correlation (NCC) on luma patches.

use crate::stabilize::track::Gray;

/// Tracks a rectangular target region across sequential luma frames using a
/// 2-level pyramid and Normalized Cross-Correlation (NCC) with sub-pixel
/// parabolic refinement.
pub struct TargetTracker {
    anchor_x: f64,
    anchor_y: f64,
    anchor_patch: Vec<f32>,
    template: Vec<f32>,
    patch_w: usize,
    patch_h: usize,
    tmpl_mean: f32,
    tmpl_norm: f32,
    half_template: Vec<f32>,
    half_w: usize,
    half_h: usize,
    half_mean: f32,
    half_norm: f32,
    cur_x: f64,
    cur_y: f64,
    vel_x: f64,
    vel_y: f64,
}

impl TargetTracker {
    /// Initializes a tracker from the anchor frame and normalized target box
    /// (`target_x`, `target_y` in `0..=1`, `target_w`, `target_h` in `0.02..=0.5`).
    pub fn new(
        frame: &Gray,
        target_x: f64,
        target_y: f64,
        target_w: f64,
        target_h: f64,
    ) -> TargetTracker {
        let ax = target_x.clamp(0.0, 1.0);
        let ay = target_y.clamp(0.0, 1.0);
        let tw = target_w.clamp(0.02, 0.5);
        let th = target_h.clamp(0.02, 0.5);

        let fw = frame.width.max(1) as f64;
        let fh = frame.height.max(1) as f64;
        let patch_w = ((tw * fw).round() as usize).clamp(11, 51) | 1;
        let patch_h = ((th * fh).round() as usize).clamp(11, 51) | 1;

        let anchor_patch = sample_patch(frame, (ax * fw) as f32, (ay * fh) as f32, patch_w, patch_h);
        let (tmpl_mean, tmpl_norm) = patch_stats(&anchor_patch);

        let half_frame = frame.half();
        let half_w = (patch_w / 2).max(7) | 1;
        let half_h = (patch_h / 2).max(7) | 1;
        let half_template = sample_patch(
            &half_frame,
            (ax * half_frame.width.max(1) as f64) as f32,
            (ay * half_frame.height.max(1) as f64) as f32,
            half_w,
            half_h,
        );
        let (half_mean, half_norm) = patch_stats(&half_template);

        TargetTracker {
            anchor_x: ax,
            anchor_y: ay,
            template: anchor_patch.clone(),
            anchor_patch,
            patch_w,
            patch_h,
            tmpl_mean,
            tmpl_norm,
            half_template,
            half_w,
            half_h,
            half_mean,
            half_norm,
            cur_x: ax,
            cur_y: ay,
            vel_x: 0.0,
            vel_y: 0.0,
        }
    }

    /// Resets tracking state back to the anchor position (used before tracking
    /// in the opposite direction from the same anchor).
    pub fn reset_to_anchor(&mut self) {
        self.cur_x = self.anchor_x;
        self.cur_y = self.anchor_y;
        self.vel_x = 0.0;
        self.vel_y = 0.0;
        self.template.copy_from_slice(&self.anchor_patch);
        let (mean, norm) = patch_stats(&self.template);
        self.tmpl_mean = mean;
        self.tmpl_norm = norm;
    }

    /// Tracks the target into `frame` and returns `(target_x, target_y, delta_x, delta_y)`
    /// in normalized `0..=1` coordinates.
    pub fn step(&mut self, frame: &Gray) -> (f64, f64, f64, f64) {
        let fw = frame.width.max(1) as f32;
        let fh = frame.height.max(1) as f32;

        // Predict next center using damped velocity.
        let pred_x = (self.cur_x + self.vel_x).clamp(0.0, 1.0);
        let pred_y = (self.cur_y + self.vel_y).clamp(0.0, 1.0);

        // Level 1: coarse search on 2x downsampled frame.
        let half_frame = frame.half();
        let hfw = half_frame.width.max(1) as f32;
        let hfh = half_frame.height.max(1) as f32;
        let coarse_cx = (pred_x as f32) * hfw;
        let coarse_cy = (pred_y as f32) * hfh;
        let coarse_radius = ((hfw.max(hfh) * 0.22).round() as isize).clamp(16, 64);

        let (mut best_cx, mut best_cy, _) = search_ncc(
            &half_frame,
            &self.half_template,
            self.half_w,
            self.half_h,
            self.half_mean,
            self.half_norm,
            coarse_cx.round() as isize,
            coarse_cy.round() as isize,
            coarse_radius,
            2,
        );
        // Refine coarse match at stride 1 in a 2px neighborhood.
        (best_cx, best_cy, _) = search_ncc(
            &half_frame,
            &self.half_template,
            self.half_w,
            self.half_h,
            self.half_mean,
            self.half_norm,
            best_cx,
            best_cy,
            2,
            1,
        );

        // Level 0: fine search on full-resolution analysis frame.
        let fine_guess_x = ((best_cx as f32 / hfw) * fw).round() as isize;
        let fine_guess_y = ((best_cy as f32 / hfh) * fh).round() as isize;
        let (fine_x, fine_y, score) = search_ncc(
            frame,
            &self.template,
            self.patch_w,
            self.patch_h,
            self.tmpl_mean,
            self.tmpl_norm,
            fine_guess_x,
            fine_guess_y,
            6,
            1,
        );

        let (new_x, new_y) = if score < 0.40 {
            // Brief occlusion or severe motion blur: hold steady with damped velocity.
            self.vel_x *= 0.35;
            self.vel_y *= 0.35;
            (self.cur_x, self.cur_y)
        } else {
            // Parabolic sub-pixel refinement on the 3x3 NCC neighborhood.
            let c_l = ncc_at(
                frame,
                &self.template,
                self.patch_w,
                self.patch_h,
                self.tmpl_mean,
                self.tmpl_norm,
                fine_x - 1,
                fine_y,
            );
            let c_r = ncc_at(
                frame,
                &self.template,
                self.patch_w,
                self.patch_h,
                self.tmpl_mean,
                self.tmpl_norm,
                fine_x + 1,
                fine_y,
            );
            let c_u = ncc_at(
                frame,
                &self.template,
                self.patch_w,
                self.patch_h,
                self.tmpl_mean,
                self.tmpl_norm,
                fine_x,
                fine_y - 1,
            );
            let c_d = ncc_at(
                frame,
                &self.template,
                self.patch_w,
                self.patch_h,
                self.tmpl_mean,
                self.tmpl_norm,
                fine_x,
                fine_y + 1,
            );
            let sub_x = subpixel_offset(c_l, score, c_r);
            let sub_y = subpixel_offset(c_u, score, c_d);

            let nx = ((fine_x as f32 + sub_x) / fw).clamp(0.0, 1.0) as f64;
            let ny = ((fine_y as f32 + sub_y) / fh).clamp(0.0, 1.0) as f64;

            // Gentle anchor-weighted template update when match confidence is high.
            if score >= 0.78 {
                let current = sample_patch(
                    frame,
                    fine_x as f32 + sub_x,
                    fine_y as f32 + sub_y,
                    self.patch_w,
                    self.patch_h,
                );
                for (t, (&a, &c)) in self
                    .template
                    .iter_mut()
                    .zip(self.anchor_patch.iter().zip(current.iter()))
                {
                    *t = 0.85 * a + 0.15 * c;
                }
                let (mean, norm) = patch_stats(&self.template);
                self.tmpl_mean = mean;
                self.tmpl_norm = norm;
            }

            self.vel_x = 0.5 * self.vel_x + 0.5 * (nx - self.cur_x);
            self.vel_y = 0.5 * self.vel_y + 0.5 * (ny - self.cur_y);
            (nx, ny)
        };

        self.cur_x = new_x;
        self.cur_y = new_y;
        (
            self.cur_x,
            self.cur_y,
            self.cur_x - self.anchor_x,
            self.cur_y - self.anchor_y,
        )
    }
}

fn subpixel_offset(left: f32, center: f32, right: f32) -> f32 {
    let denom = 2.0 * (left - 2.0 * center + right);
    if denom.abs() < 1e-6 {
        0.0
    } else {
        ((left - right) / denom).clamp(-0.5, 0.5)
    }
}

fn sample_patch(frame: &Gray, cx: f32, cy: f32, w: usize, h: usize) -> Vec<f32> {
    let half_w = (w / 2) as f32;
    let half_h = (h / 2) as f32;
    let mut out = Vec::with_capacity(w * h);
    for dy in 0..h {
        let sy = cy - half_h + dy as f32;
        for dx in 0..w {
            let sx = cx - half_w + dx as f32;
            out.push(frame.sample(sx, sy));
        }
    }
    out
}

fn patch_stats(patch: &[f32]) -> (f32, f32) {
    let n = patch.len().max(1) as f32;
    let mean = patch.iter().sum::<f32>() / n;
    let sq: f32 = patch.iter().map(|&v| (v - mean) * (v - mean)).sum();
    (mean, sq.sqrt())
}

#[allow(clippy::too_many_arguments)]
fn search_ncc(
    frame: &Gray,
    tmpl: &[f32],
    pw: usize,
    ph: usize,
    t_mean: f32,
    t_norm: f32,
    cx: isize,
    cy: isize,
    radius: isize,
    stride: isize,
) -> (isize, isize, f32) {
    let min_x = (pw / 2) as isize;
    let max_x = (frame.width as isize - 1 - min_x).max(min_x);
    let min_y = (ph / 2) as isize;
    let max_y = (frame.height as isize - 1 - min_y).max(min_y);

    let mut best_x = cx.clamp(min_x, max_x);
    let mut best_y = cy.clamp(min_y, max_y);
    let mut best_score = -1.0_f32;

    let start_y = (cy - radius).max(min_y);
    let end_y = (cy + radius).min(max_y);
    let start_x = (cx - radius).max(min_x);
    let end_x = (cx + radius).min(max_x);

    let step = stride.max(1);
    let mut y = start_y;
    while y <= end_y {
        let mut x = start_x;
        while x <= end_x {
            let s = ncc_at(frame, tmpl, pw, ph, t_mean, t_norm, x, y);
            if s > best_score {
                best_score = s;
                best_x = x;
                best_y = y;
            }
            x += step;
        }
        y += step;
    }
    (best_x, best_y, best_score)
}

#[allow(clippy::too_many_arguments)]
fn ncc_at(
    frame: &Gray,
    tmpl: &[f32],
    pw: usize,
    ph: usize,
    t_mean: f32,
    t_norm: f32,
    cx: isize,
    cy: isize,
) -> f32 {
    if t_norm < 1e-4 {
        return 0.0;
    }
    let hw = (pw / 2) as isize;
    let hh = (ph / 2) as isize;
    let fw = frame.width as isize;
    let fh = frame.height as isize;
    if cx - hw < 0 || cx + hw >= fw || cy - hh < 0 || cy + hh >= fh {
        return -1.0;
    }

    let n = (pw * ph) as f64;
    let tm = f64::from(t_mean);
    let tn = f64::from(t_norm);
    let mut sum = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut dot = 0.0_f64;

    let mut ti = 0usize;
    for dy in 0..ph {
        let row = ((cy - hh + dy as isize) as usize) * frame.width;
        let x0 = (cx - hw) as usize;
        let slice = &frame.data[row + x0..row + x0 + pw];
        for &px in slice {
            let p = f64::from(px);
            let tv = f64::from(tmpl[ti]) - tm;
            sum += p;
            sum_sq += p * p;
            dot += p * tv;
            ti += 1;
        }
    }

    let mean = sum / n;
    let var = (sum_sq - sum * mean).max(0.0);
    let denom = tn * var.sqrt();
    if denom < 1e-4 {
        0.0
    } else {
        // sum(p * (t - t_mean)) == sum((p - mean) * (t - t_mean)) because sum(t - t_mean) == 0.
        ((dot / denom) as f32).clamp(-1.0, 1.0)
    }
}
