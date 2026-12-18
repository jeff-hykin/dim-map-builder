//! Camera colors: every Nth frame of a color camera projected onto the map's voxels, placed by tf at the frame's time
//! (through the loop-closure corrected edge when the recording has one, so the colors land where the corrected map
//! is). A voxel takes a frame's color only where it is the nearest surface on that pixel (a depth buffer per frame, each
//! voxel splatted at its size on screen), and its color is the average of the frames that saw it. Voxels no frame saw
//! stay uncolored (alpha 0).
use crate::apriltag::CameraModel;
use crate::build::{Cancelled, Progress};
use crate::tf::{Iso, TfTree};
use ahash::AHashMap;
use anyhow::{bail, Result};
use dimos_recording::lcm::Image;
use dimos_recording::{Message, Recording};
use nalgebra::{Point3, Vector3};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ColorOptions {
    /// the color camera's image stream ("" = the one named like a color camera, else the biggest)
    pub camera_stream: String,
    /// its CameraInfo stream ("" = found from the camera's name)
    pub camera_info_stream: String,
    /// use every Nth frame
    pub every: usize,
    /// voxels farther than this from the camera are not colored by it (m)
    pub max_range: f32,
    /// nor nearer than this (m)
    pub min_range: f32,
}

impl Default for ColorOptions {
    fn default() -> Self {
        ColorOptions { camera_stream: String::new(), camera_info_stream: String::new(), every: 3, max_range: 6.0, min_range: 0.3 }
    }
}

/// RGBA per voxel: alpha 255 where some frame saw it, 0 where none did.
pub type Rgba = [u8; 4];

/// The per-voxel color sums the frames add to.
#[derive(Debug, Clone)]
pub struct Accumulator {
    sums: Vec<[u32; 3]>,
    counts: Vec<u32>,
}

impl Accumulator {
    pub fn new(n: usize) -> Accumulator {
        Accumulator { sums: vec![[0; 3]; n], counts: vec![0; n] }
    }

    /// one frame's colors: (voxel, its pixel's RGB)
    pub fn add(&mut self, hits: &[(u32, [u8; 3])]) {
        for (index, rgb) in hits {
            let sum = &mut self.sums[*index as usize];
            for c in 0..3 {
                sum[c] += rgb[c] as u32;
            }
            self.counts[*index as usize] += 1;
        }
    }

    /// how many voxels some frame saw
    pub fn seen(&self) -> usize {
        self.counts.iter().filter(|c| **c > 0).count()
    }

    pub fn colors(&self) -> Vec<Rgba> {
        self.sums
            .iter()
            .zip(&self.counts)
            .map(|(sum, count)| match *count {
                0 => [0; 4],
                n => [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, 255],
            })
            .collect()
    }
}

/// The voxels bucketed in 1 m cells, so a frame looks only at those within its range.
pub struct Grid {
    cells: AHashMap<(i32, i32, i32), Vec<u32>>,
}

const CELL: f32 = 1.0;

impl Grid {
    pub fn new(points: &[[f32; 3]]) -> Grid {
        let mut cells: AHashMap<(i32, i32, i32), Vec<u32>> = AHashMap::new();
        for (index, p) in points.iter().enumerate() {
            cells.entry(key(p)).or_default().push(index as u32);
        }
        Grid { cells }
    }

    /// the voxels in cells within `range` of `center`
    fn near(&self, center: [f32; 3], range: f32) -> Vec<u32> {
        let reach = (range / CELL).ceil() as i32 + 1;
        let (cx, cy, cz) = key(&center);
        let mut found = Vec::new();
        for x in cx - reach..=cx + reach {
            for y in cy - reach..=cy + reach {
                for z in cz - reach..=cz + reach {
                    if let Some(list) = self.cells.get(&(x, y, z)) {
                        found.extend_from_slice(list);
                    }
                }
            }
        }
        found
    }
}

fn key(p: &[f32; 3]) -> (i32, i32, i32) {
    ((p[0] / CELL).floor() as i32, (p[1] / CELL).floor() as i32, (p[2] / CELL).floor() as i32)
}

/// One RGB frame (3 bytes per pixel, row-major).
pub struct Frame<'a> {
    pub rgb: &'a [u8],
    pub width: usize,
    pub height: usize,
}

/// One frame's colors: each candidate voxel it sees (the nearest surface on its pixel) with that pixel's RGB.
/// `camera_from_world` maps world points into the camera's optical frame (+z forward).
pub fn project_frame(points: &[[f32; 3]], candidates: &[u32], camera_from_world: &Iso, camera: &CameraModel, frame: &Frame, voxel: f32, options: &ColorOptions) -> Vec<(u32, [u8; 3])> {
    let (width, height) = (frame.width, frame.height);
    let mut projected: Vec<(u32, f32, usize, usize)> = Vec::with_capacity(candidates.len());
    for &index in candidates {
        let p = points[index as usize];
        let local = camera_from_world * Point3::new(p[0] as f64, p[1] as f64, p[2] as f64);
        let z = local.z as f32;
        if z < options.min_range || z > options.max_range {
            continue;
        }
        let [u, v] = camera.project(&Vector3::new(local.x, local.y, local.z));
        if !(u >= 0.0 && v >= 0.0 && u < width as f64 && v < height as f64) {
            continue;
        }
        projected.push((index, z, u as usize, v as usize));
    }
    // the depth buffer: each voxel covers the square it spans on screen
    let mut depth = vec![f32::INFINITY; width * height];
    for &(_, z, u, v) in &projected {
        let half = ((camera.fx as f32 * voxel / z) / 2.0).ceil().clamp(0.0, 8.0) as usize;
        for row in v.saturating_sub(half)..(v + half + 1).min(height) {
            let line = &mut depth[row * width..(row + 1) * width];
            for cell in &mut line[u.saturating_sub(half)..(u + half + 1).min(width)] {
                if z < *cell {
                    *cell = z;
                }
            }
        }
    }
    let tolerance = 1.5 * voxel;
    projected
        .iter()
        .filter(|(_, z, u, v)| *z <= depth[v * width + u] + tolerance)
        .map(|&(index, _, u, v)| {
            let at = (v * width + u) * 3;
            (index, [frame.rgb[at], frame.rgb[at + 1], frame.rgb[at + 2]])
        })
        .collect()
}

/// What a colorizing run did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColorReport {
    pub camera_stream: String,
    pub camera_frame: String,
    pub world_frame: String,
    pub frames: usize,
    /// frames tf couldn't place or that didn't decode
    pub skipped: usize,
    pub colored: usize,
    pub voxels: usize,
}

/// Colors `points` (in `world`) from the recording's color camera, placed by `tree`.
pub fn colorize(recording: &Recording, tree: &TfTree, world: &str, points: &[[f32; 3]], voxel: f32, options: &ColorOptions, progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<(Vec<Rgba>, ColorReport)> {
    let camera_stream = crate::tags::pick_camera(recording, &options.camera_stream)?;
    let (_, info) = crate::tags::camera_info(recording, &camera_stream, &options.camera_info_stream)?;
    let camera = CameraModel::from_info(&info);
    let total = recording.streams()?.iter().find(|s| s.name == camera_stream).map_or(0, |s| s.count);
    let grid = Grid::new(points);
    let mut report = ColorReport { camera_stream: camera_stream.clone(), camera_frame: info.header.frame_id.trim_start_matches('/').to_string(), world_frame: world.to_string(), voxels: points.len(), ..Default::default() };
    let mut accumulator = Accumulator::new(points.len());
    let every = options.every.max(1) as u64;
    let mut batch: Vec<(f64, Image)> = Vec::new();
    let mut index = 0u64;
    let process = |batch: &mut Vec<(f64, Image)>, accumulator: &mut Accumulator, report: &mut ColorReport| {
        if report.camera_frame.is_empty() {
            if let Some((_, image)) = batch.first() {
                report.camera_frame = image.header.frame_id.trim_start_matches('/').to_string();
            }
        }
        let frame_id = report.camera_frame.clone();
        let done: Vec<Option<Vec<(u32, [u8; 3])>>> = batch
            .par_iter()
            .map(|(ts, image)| {
                let world_from_camera = tree.lookup(world, &frame_id, *ts, 0.1)?;
                let (rgb, width, height) = decode_rgb(image).ok()?;
                let center = world_from_camera.translation.vector;
                let candidates = grid.near([center.x as f32, center.y as f32, center.z as f32], options.max_range);
                Some(project_frame(points, &candidates, &world_from_camera.inverse(), &camera, &Frame { rgb: &rgb, width, height }, voxel, options))
            })
            .collect();
        for result in done {
            match result {
                Some(hits) => {
                    report.frames += 1;
                    accumulator.add(&hits);
                }
                None => report.skipped += 1,
            }
        }
        batch.clear();
    };
    recording.for_each(&camera_stream, |ts, message, _| {
        index += 1;
        let Message::Image(image) = message else { return Ok(true) };
        if (index - 1) % every != 0 {
            return Ok(true);
        }
        batch.push((ts, image));
        if batch.len() >= 32 {
            process(&mut batch, &mut accumulator, &mut report);
            progress(Progress { overall: None, stage: format!("Coloring from {camera_stream}"), stage_index: 0, stage_count: 1, done: index, total, note: format!("{} frames, {} voxels colored", report.frames, accumulator.seen()) });
            if cancel.load(Ordering::Relaxed) {
                return Err(anyhow::anyhow!(Cancelled));
            }
        }
        Ok(true)
    })?;
    process(&mut batch, &mut accumulator, &mut report);
    if report.frames == 0 {
        bail!("no frame of {camera_stream} could be placed in {world} by tf ({} skipped)", report.skipped);
    }
    report.colored = accumulator.seen();
    Ok((accumulator.colors(), report))
}

/// Each of `targets` takes the color of the nearest colored voxel within a voxel of it (the global map's decimated
/// points from the voxels they came from); none near: uncolored.
pub fn transfer(points: &[[f32; 3]], colors: &[Rgba], voxel: f32, targets: &[[f32; 3]]) -> Vec<Rgba> {
    let cell = |p: &[f32; 3]| ((p[0] / voxel).floor() as i32, (p[1] / voxel).floor() as i32, (p[2] / voxel).floor() as i32);
    let mut by_cell: AHashMap<(i32, i32, i32), Vec<u32>> = AHashMap::new();
    for (index, (p, c)) in points.iter().zip(colors).enumerate() {
        if c[3] > 0 {
            by_cell.entry(cell(p)).or_default().push(index as u32);
        }
    }
    targets
        .par_iter()
        .map(|t| {
            let (x, y, z) = cell(t);
            let mut best: Option<(f32, u32)> = None;
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        for &index in by_cell.get(&(x + dx, y + dy, z + dz)).map_or(&[][..], |v| &v[..]) {
                            let p = points[index as usize];
                            let d = (p[0] - t[0]).powi(2) + (p[1] - t[1]).powi(2) + (p[2] - t[2]).powi(2);
                            if best.is_none_or(|(b, _)| d < b) {
                                best = Some((d, index));
                            }
                        }
                    }
                }
            }
            best.filter(|(d, _)| *d <= voxel * voxel * 1.01).map_or([0; 4], |(_, index)| colors[index as usize])
        })
        .collect()
}

/// An image as RGB bytes: (pixels, width, height).
pub fn decode_rgb(image: &Image) -> Result<(Vec<u8>, usize, usize)> {
    let encoding = image.encoding.to_lowercase();
    let to_rgb = |pixels: &[u8], channels: usize, bgr: bool| -> Vec<u8> {
        pixels
            .chunks_exact(channels)
            .flat_map(|px| match channels {
                1 | 2 => [px[0], px[0], px[0]],
                _ if bgr => [px[2], px[1], px[0]],
                _ => [px[0], px[1], px[2]],
            })
            .collect()
    };
    if encoding == "jpeg" || encoding == "jpg" {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        let mut decoder = zune_jpeg::JpegDecoder::new(ZCursor::new(&image.data[..]));
        let pixels = decoder.decode().map_err(|e| anyhow::anyhow!("jpeg: {e}"))?;
        let info = decoder.info().ok_or_else(|| anyhow::anyhow!("jpeg without a header"))?;
        let channels = decoder.output_colorspace().map_or(3, |c| c.num_components());
        return Ok((to_rgb(&pixels, channels, false), info.width as usize, info.height as usize));
    }
    if encoding == "png" {
        let decoder = png::Decoder::new(std::io::Cursor::new(&image.data));
        let mut reader = decoder.read_info()?;
        let mut pixels = vec![0; reader.output_buffer_size()];
        let frame = reader.next_frame(&mut pixels)?;
        pixels.truncate(frame.buffer_size());
        return Ok((to_rgb(&pixels, frame.color_type.samples(), false), frame.width as usize, frame.height as usize));
    }
    let (width, height, step) = (image.width as usize, image.height as usize, image.step as usize);
    let per_pixel = match encoding.as_str() {
        "mono8" | "8uc1" => 1,
        "rgb8" | "bgr8" => 3,
        "rgba8" | "bgra8" => 4,
        other => bail!("unsupported image encoding {other:?}"),
    };
    let step = if step == 0 { width * per_pixel } else { step };
    if image.data.len() < step * height || step < width * per_pixel {
        bail!("image buffer too small: {} bytes for {width}x{height} {encoding}", image.data.len());
    }
    let mut rgb = Vec::with_capacity(width * height * 3);
    for row in 0..height {
        rgb.extend(to_rgb(&image.data[row * step..row * step + width * per_pixel], per_pixel, encoding.starts_with("bgr")));
    }
    Ok((rgb, width, height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nalgebra::{Translation3, UnitQuaternion};

    /// a 64 x 48 pinhole camera at the origin looking down +x (optical +z = world +x, +x = world -y, +y = world -z)
    fn camera_pose() -> Iso {
        let rotation = nalgebra::Rotation3::from_matrix_unchecked(nalgebra::Matrix3::new(0.0, 0.0, 1.0, -1.0, 0.0, 0.0, 0.0, -1.0, 0.0));
        Iso::from_parts(Translation3::identity(), UnitQuaternion::from_rotation_matrix(&rotation))
    }

    #[test]
    fn a_wall_in_front_hides_the_wall_behind_it() {
        let camera = CameraModel { fx: 40.0, fy: 40.0, cx: 32.0, cy: 24.0, skew: 0.0, dist: [0.0; 8], model: crate::apriltag::DistortionModel::Radtan };
        let voxel = 0.05;
        // a red wall 2 m ahead (x = 2) covering y, z in -0.5..0.5, and a blue wall 4 m ahead twice as wide
        let mut points = Vec::new();
        let mut front = Vec::new();
        for i in -10..10 {
            for j in -10..10 {
                front.push(points.len());
                points.push([2.0, (i as f32 + 0.5) * voxel, (j as f32 + 0.5) * voxel]);
            }
        }
        let back_start = points.len();
        for i in -40..40 {
            for j in -40..40 {
                points.push([4.0, (i as f32 + 0.5) * voxel, (j as f32 + 0.5) * voxel]);
            }
        }
        // what the camera sees: red where the front wall projects (1 m wide at 2 m: 10 px either side of center), blue around it
        let (width, height) = (64, 48);
        let mut rgb = vec![0u8; width * height * 3];
        for v in 0..height {
            for u in 0..width {
                let red = (u as f64 - 32.0).abs() < 10.0 && (v as f64 - 24.0).abs() < 10.0;
                rgb[(v * width + u) * 3..(v * width + u) * 3 + 3].copy_from_slice(if red { &[255, 0, 0] } else { &[0, 0, 255] });
            }
        }
        let options = ColorOptions { max_range: 10.0, ..Default::default() };
        let mut accumulator = Accumulator::new(points.len());
        let all: Vec<u32> = (0..points.len() as u32).collect();
        accumulator.add(&project_frame(&points, &all, &camera_pose().inverse(), &camera, &Frame { rgb: &rgb, width, height }, voxel, &options));
        let colors = accumulator.colors();
        // the front wall, away from its edge, is red
        let inner: Vec<usize> = front.iter().copied().filter(|&k| points[k][1].abs() < 0.4 && points[k][2].abs() < 0.4).collect();
        assert!(inner.iter().all(|&k| colors[k] == [255, 0, 0, 255]), "{:?}", inner.iter().map(|&k| colors[k]).find(|c| *c != [255, 0, 0, 255]));
        // the back wall behind it gets nothing from this frame: no blue, no red
        let hidden: Vec<usize> = (back_start..points.len()).filter(|&k| points[k][1].abs() < 0.9 && points[k][2].abs() < 0.9).collect();
        assert!(!hidden.is_empty());
        assert!(hidden.iter().all(|&k| colors[k][3] == 0), "{} hidden voxels colored", hidden.iter().filter(|&&k| colors[k][3] != 0).count());
        // the back wall around it is blue
        let around: Vec<usize> = (back_start..points.len()).filter(|&k| points[k][1].abs() > 1.2 && points[k][1].abs() < 1.8 && points[k][2].abs() < 0.8).collect();
        assert!(!around.is_empty() && around.iter().all(|&k| colors[k] == [0, 0, 255, 255]));
    }

    #[test]
    fn decimated_points_take_their_voxels_colors() {
        let points = [[0.025, 0.025, 0.025], [0.075, 0.025, 0.025], [1.0, 1.0, 1.0]];
        let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 0, 0]];
        let found = transfer(&points, &colors, 0.05, &[[0.03, 0.02, 0.02], [0.07, 0.03, 0.03], [1.0, 1.0, 1.0], [5.0, 5.0, 5.0]]);
        assert_eq!(found, vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 0, 0], [0, 0, 0, 0]]);
    }

    #[test]
    fn colors_average_over_frames_and_unseen_stay_uncolored() {
        let mut accumulator = Accumulator::new(3);
        accumulator.add(&[(0, [200, 100, 0]), (1, [10, 20, 30])]);
        accumulator.add(&[(0, [100, 0, 0])]);
        assert_eq!(accumulator.colors(), vec![[150, 50, 0, 255], [10, 20, 30, 255], [0, 0, 0, 0]]);
        assert_eq!(accumulator.seen(), 2);
    }
}
