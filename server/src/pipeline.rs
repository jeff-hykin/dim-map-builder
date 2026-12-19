//! The generation steps (README "Generate"): AprilTags from images, a corrected tf tree, the global map, a GSC premap. Each runs on
//! its own as a background job with progress, ETA and cancel, and writes into the recording in place (a `.db`'s
//! streams replaced, an `.mcap` appended to). A step that needs an earlier one which the file doesn't have yet (read
//! from the file: its streams, its tf and the map's `pipeline` stream) runs that one first, inside the same job.
//! Everything a step writes for the map goes under the map's name (mapping::names), so two maps of the same space
//! never overwrite each other's generation.
use crate::app::{App, Job};
use crate::session::{BuildSummary, MapData};
use crate::workspace::now_seconds;
use anyhow::{bail, Context, Result};
use dimos_recording::Recording;
use mapping::build::{Cancelled, Progress};
use mapping::correct::{self, CorrectOptions, Quality};
use mapping::global::GlobalOptions;
use mapping::colors::{ColorOptions, Rgba};
use mapping::pipeline::{self, ColorsRecord, GlobalRecord, OdometryRecord, PipelineState, PremapRecord, TagsRecord, TfRecord};
use mapping::premap::PremapOptions;
use mapping::dimslam;
use mapping::tags::{self, TagOptions};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// A share [lo, hi] of a job's progress bar, for a step inside it.
#[derive(Clone, Copy)]
pub struct Share<'a> {
    report: &'a dyn Fn(Progress),
    lo: f64,
    hi: f64,
    /// how a step's own progress becomes 0..1 within it
    weights: &'a [f64],
}

impl<'a> Share<'a> {
    pub fn whole(report: &'a dyn Fn(Progress)) -> Share<'a> {
        Share { report, lo: 0.0, hi: 1.0, weights: &[] }
    }

    pub fn part(&self, lo: f64, hi: f64, weights: &'a [f64]) -> Share<'a> {
        let span = self.hi - self.lo;
        Share { report: self.report, lo: self.lo + span * lo, hi: self.lo + span * hi, weights }
    }

    fn send(&self, progress: Progress) {
        let within = if progress.total > 0 { (progress.done as f64 / progress.total as f64).clamp(0.0, 1.0) } else { 0.0 };
        let fraction = match progress.overall {
            Some(overall) => overall,
            None if self.weights.is_empty() => (progress.stage_index as f64 + within) / progress.stage_count.max(1) as f64,
            None => {
                let index = progress.stage_index.min(self.weights.len() - 1);
                self.weights[..index].iter().sum::<f64>() + self.weights[index] * within
            }
        };
        (self.report)(Progress { overall: Some(self.lo + (self.hi - self.lo) * fraction.clamp(0.0, 1.0)), ..progress });
    }
}

const TAGS_WEIGHTS: [f64; 2] = [0.02, 0.98];
const FAST_WEIGHTS: [f64; 2] = [0.85, 0.15];
const HIGH_WEIGHTS: [f64; 4] = [0.3, 0.05, 0.55, 0.1];
// the pipeline's stages: the start (GSC reads every scan), the ICP refinement, the solve
const PIPELINE_WEIGHTS: [f64; 3] = [0.6, 0.35, 0.05];
const BUILD_WEIGHTS: [f64; 4] = [0.02, 0.43, 0.5, 0.05];
const BUILD_WEIGHTS_NO_LOOPS: [f64; 3] = [0.03, 0.9, 0.07];

fn generation() -> f64 {
    pipeline::now()
}

/// Removes a directory when dropped (the high-quality correction's temporary db, however the job ends).
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// AprilTags from images: detect, write raw_april_tags / april_tags, record it.
pub fn run_tags(path: &Path, map: &str, options: &TagOptions, share: Share, cancel: &AtomicBool) -> Result<TagsRecord> {
    let share = share.part(0.0, 1.0, &TAGS_WEIGHTS);
    let recording = Recording::open(path)?;
    // a recording whose images are gone regroups the raw glimpses it already has (and leaves them as they are)
    let regroup = tags::pick_camera(&recording, &options.camera_stream).is_err();
    let result = if regroup { tags::regroup(&recording, options)? } else { tags::detect(&recording, options, &mut |p| share.send(p), cancel)? };
    drop(recording);
    share.send(Progress { overall: Some(1.0), stage: "Writing the tags into the recording".into(), stage_index: 1, stage_count: 2, done: 1, total: 1, note: String::new() });
    let written = TagOptions { raw: options.raw && !regroup, ..options.clone() };
    tags::write(path, &result, &written, generation())?;
    let record = TagsRecord {
        at: now_seconds(),
        options: options.clone(),
        camera_stream: result.camera_stream.clone(),
        camera_frame: result.camera_frame.clone(),
        images: result.images,
        raw: result.raw.len(),
        grouped: result.grouped.len(),
        markers: result.markers.keys().copied().collect(),
    };
    pipeline::update(path, map, |state| state.tags = Some(record.clone()))?;
    Ok(record)
}

/// dimSLAM: odometry from the recording's lidar + IMU (mapping::dimslam), written into it in place, recorded.
/// Its deskewed scans are spooled through the data dir's `work` folder while it reads.
pub fn run_odometry(data_dir: &Path, path: &Path, map: &str, share: Share, cancel: &AtomicBool) -> Result<OdometryRecord> {
    run_dimslam(data_dir, path, map, false, share, cancel)
}

/// dimSLAM over the recording's lidar and IMU, written back in place (mapping::dimslam::write). `deskew`: whatever
/// odometry the recording has (to deskew the scans and pose them by dimSLAM's own trajectory), else only when it has none.
pub fn run_dimslam(data_dir: &Path, path: &Path, map: &str, deskew: bool, share: Share, cancel: &AtomicBool) -> Result<OdometryRecord> {
    let recording = Recording::open(path)?;
    let streams = recording.streams()?;
    let inputs = if deskew { dimslam::deskew_inputs(&streams, |s| s.count > 0).context("dimSLAM needs a lidar and an IMU")? } else { dimslam::inputs(&streams, |s| s.count > 0).context("dimSLAM needs a lidar and an IMU, in a recording with no odometry yet")? };
    let tree = mapping::frames::tf_tree(&recording)?;
    let spool = (recording.format() == dimos_recording::Format::Mcap).then(|| TempDir(data_dir.join("work").join(format!("dimslam-{}", (now_seconds() * 1000.0) as u64))));
    if let Some(dir) = &spool {
        std::fs::create_dir_all(&dir.0)?;
    }
    let spool_file = spool.as_ref().map(|dir| dir.0.join("deskewed.spool"));
    let estimating = share.part(0.0, 0.9, &[]);
    let estimate = dimslam::estimate(&recording, &tree, &inputs, &dimslam::config(), spool_file.as_deref(), &mut |p| estimating.send(p), cancel)?;
    drop(recording);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(anyhow::anyhow!(Cancelled));
    }
    share.send(Progress { overall: Some(0.92), stage: "dimSLAM: writing the odometry into the recording".into(), stage_index: 0, stage_count: 1, done: 0, total: 1, note: format!("{} poses", estimate.poses.len()) });
    let written = dimslam::write(path, &tree, &estimate, spool_file.as_deref(), generation())?;
    let mut notes = estimate.notes();
    let tf = if written.on_tf { format!("{} → {} on the tf", written.parent, written.child) } else { format!("{} → {} not on the tf (the recording's own odometry moves the lidar)", written.parent, written.child) };
    notes.push(format!("dimSLAM: {tf}, {} on {}{}", written.poses, dimslam::ODOMETRY_TOPIC, if written.clouds > 0 { format!(", {} deskewed scans on {}", written.clouds, dimslam::CLOUD_TOPIC) } else { String::new() }));
    let record = OdometryRecord {
        at: now_seconds(),
        lidar: inputs.lidar,
        imu: inputs.imu,
        parent: written.parent,
        child: written.child,
        poses: written.poses,
        clouds: written.clouds,
        path_length: estimate.path_length,
        start_to_end: estimate.start_to_end(),
        notes,
    };
    pipeline::update(path, map, |state| state.odometry = Some(record.clone()))?;
    Ok(record)
}

/// Why dimSLAM should estimate the recording's odometry before its map can be built (mapping::dimslam::inputs: a
/// lidar and an IMU, no odometry), or None. From the streams alone: opening reads no tf.
pub fn odometry_pending(streams: &[dimos_recording::StreamInfo], has_messages: impl Fn(&dimos_recording::StreamInfo) -> bool) -> Option<String> {
    let inputs = dimslam::inputs(streams, has_messages)?;
    Some(format!("{} has an IMU ({}) and nothing places its scans yet: dimSLAM estimates the odometry first", inputs.lidar, inputs.imu))
}

/// dimSLAM first when asked for (`estimate_odometry`) and the recording still has a lidar + IMU and no odometry: the rest
/// of the job gets the remaining `share`. The raw lidar a later step was told to follow becomes the deskewed copy.
fn odometry_first<'a>(data_dir: &Path, path: &Path, map: &str, estimate_odometry: bool, share: Share<'a>, cancel: &AtomicBool, cloud_streams: &mut [&mut String], notes: &mut Vec<String>) -> Result<Share<'a>> {
    if !estimate_odometry || dimslam::inputs(&Recording::open(path)?.streams()?, |s| s.count > 0).is_none() {
        return Ok(share);
    }
    let record = run_odometry(data_dir, path, map, share.part(0.0, 0.4, &[]), cancel)?;
    for stream in cloud_streams.iter_mut() {
        if record.clouds > 0 && **stream == record.lidar {
            **stream = dimslam::CLOUD_TOPIC.to_string();
        }
    }
    notes.extend(record.notes);
    Ok(share.part(0.4, 1.0, &[]))
}

/// A copy of a recording beside it, for a tool that writes into it in place: `replace` swaps it in (an atomic rename on
/// the same volume); dropped unreplaced, it's deleted and the recording is as it was.
struct WritingCopy {
    path: PathBuf,
    target: PathBuf,
    replaced: bool,
}

impl WritingCopy {
    fn of(target: &Path) -> Result<WritingCopy> {
        let name = target.file_name().and_then(|n| n.to_str()).context("a recording path with a file name")?;
        let path = target.with_file_name(format!(".{name}.writing"));
        std::fs::copy(target, &path).with_context(|| format!("could not copy {} for icp_stitch to write into", target.display()))?;
        Ok(WritingCopy { path, target: target.to_path_buf(), replaced: false })
    }

    fn replace(mut self) -> Result<()> {
        std::fs::rename(&self.path, &self.target).with_context(|| format!("could not put icp_stitch's version of {} in place", self.target.display()))?;
        self.replaced = true;
        Ok(())
    }
}

impl Drop for WritingCopy {
    fn drop(&mut self) {
        if !self.replaced {
            std::fs::remove_file(&self.path).ok();
        }
    }
}

/// Whether the recording has the raw tags a tf correction with tags needs.
fn has_raw_tags(recording: &Recording) -> Result<bool> {
    Ok(recording.streams()?.iter().any(|s| s.name == tags::RAW_STREAM && s.count > 0))
}

/// A corrected tf tree: (tags first when asked for and missing), solve, write the grandparent → parent edge.
pub fn run_tf(data_dir: &Path, path: &Path, map: &str, options: &CorrectOptions, tag_options: Option<&TagOptions>, estimate_odometry: bool, share: Share, cancel: &AtomicBool) -> Result<TfRecord> {
    let mut options = options.clone();
    let mut odometry_notes = Vec::new();
    let mut share = odometry_first(data_dir, path, map, estimate_odometry, share, cancel, &mut [&mut options.cloud_stream], &mut odometry_notes)?;
    let options = &options;
    let mut recording = Recording::open(path)?;
    let mut state = pipeline::read(&recording, map)?;
    if options.use_tags && !has_raw_tags(&recording)? {
        drop(recording);
        let tag_options = tag_options.cloned().or_else(|| state.tags.as_ref().map(|t| t.options.clone())).unwrap_or_default();
        let tag_options = TagOptions { raw: true, ..tag_options };
        let record = run_tags(path, map, &tag_options, share.part(0.0, 0.4, &[]), cancel)?;
        state.tags = Some(record);
        share = share.part(0.4, 1.0, &[]);
        recording = Recording::open(path)?;
    }
    let tree = mapping::frames::tf_tree(&recording)?;
    let analysis = mapping::frames::analyze(&recording, &tree)?;
    let plan = correct::plan(&analysis, options)?;
    let tag_data = if options.use_tags { tags::read(&recording, tags::RAW_STREAM)? } else { None };
    let tags_view = tag_data.as_ref().map(|(list, frame)| (list.as_slice(), frame.as_str()));
    let (keyframes, mut report) = match options.quality {
        Quality::Pipeline => {
            let share = share.part(0.0, 0.97, &PIPELINE_WEIGHTS);
            let outcome = mapping::loop_closure::correct_recording(&recording, &tree, &plan, options, tags_view, &mut |p| share.send(p), cancel)?;
            (outcome.keyframes, outcome.report)
        }
        Quality::Fast => {
            let share = share.part(0.0, 0.97, &FAST_WEIGHTS);
            let (keyframes, _, report) = correct::solve_fast(&recording, &tree, &plan, options, tags_view, &mut |p| share.send(p), cancel)?;
            (keyframes, report)
        }
        Quality::High => {
            let share = share.part(0.0, 0.97, &HIGH_WEIGHTS);
            let binary = crate::icp_stitch::binary(data_dir).context("getting icp_stitch")?;
            let log = data_dir.join("logs").join(format!("icp_stitch-{}.log", (now_seconds() * 1000.0) as u64));
            let in_place = correct::stitch_odometry(&recording, &plan, options)?.filter(|_| crate::icp_stitch::runs_in_place(&binary));
            let (keyframes, sightings, mut report, output) = match in_place {
                // on the .mcap itself, no copy: its outputs stay in it as derived topics (/<odometry>_corrected is the
                // corrected Odometry stream benchmarks read), next to the edge written below
                Some(odometry) => {
                    let tags = match tags_view.filter(|(list, _)| !list.is_empty()) {
                        Some((_, frame)) => {
                            let camera = tags::pick_camera(&recording, "").ok();
                            let (camera_info, _) = tags::camera_info(&recording, camera.as_deref().unwrap_or(""), "")?;
                            Some(correct::StitchTags { stream: tags::RAW_STREAM, camera_info, frame })
                        }
                        None => None,
                    };
                    let suffix = correct::stitch_suffix(&recording, &odometry)?;
                    drop(recording);
                    // icp_stitch writes into an .mcap in place: it gets a copy, which replaces the recording only once
                    // it has finished, so a failed or cancelled run leaves the recording as it was
                    let copy = WritingCopy::of(path)?;
                    let args = correct::stitch_args_in_place(&plan, options, &copy.path, &odometry, &suffix, tags.as_ref());
                    let output = crate::icp_stitch::run(&binary, &args, &log, &|p| share.send(p), cancel)?;
                    copy.replace()?;
                    recording = Recording::open(path)?;
                    let keyframes = correct::read_stitch_output_in_place(&recording, &tree, &plan, &odometry, &suffix)?;
                    let mut report = correct::SolveReport::default();
                    let count = recording.streams()?.iter().find(|s| s.name == plan.cloud_stream).map_or(0, |s| s.count as usize);
                    report.scans_skipped = crate::icp_stitch::scans_skipped(&output);
                    report.scans = count.div_ceil(options.every.max(1)).saturating_sub(report.scans_skipped);
                    let from = match &odometry {
                        correct::StitchOdometry::Topic(topic) => topic.clone(),
                        correct::StitchOdometry::Tf => format!("tf's {} → {}", plan.parent, plan.odometry_child),
                    };
                    report.notes.push(format!("icp_stitch ran on the recording itself from {from}; its corrected copy is {}", odometry.corrected_topic(&suffix)));
                    // the tag spread before / after, from the raw trajectory at the corrected poses' times
                    let sightings = match tags_view {
                        Some((detections, frame)) => {
                            let trajectory: Vec<(f64, mapping::tf::Iso)> = keyframes.iter().filter_map(|k| tree.lookup(&plan.parent, &plan.sensor_frame, k.ts, options.tf_tolerance).map(|pose| (k.ts, pose))).collect();
                            correct::tag_sightings(&tree, &plan, detections, frame, &trajectory, options, &mut report.notes)
                        }
                        None => Vec::new(),
                    };
                    (keyframes, sightings, report, output)
                }
                None => {
                    let work = TempDir(data_dir.join("work").join(format!("icp_stitch-{}", (now_seconds() * 1000.0) as u64)));
                    std::fs::create_dir_all(&work.0)?;
                    let db = work.0.join("work.db");
                    let (trajectory, sightings, report) = correct::write_stitch_inputs(&recording, &tree, &plan, options, tags_view, &db, &mut |p| share.send(p), cancel)?;
                    let args = correct::stitch_args(&plan, options, &db, tags_view.map(|(_, frame)| frame));
                    let output = crate::icp_stitch::run(&binary, &args, &log, &|p| share.send(p), cancel)?;
                    (correct::read_stitch_output(&db, &trajectory)?, sightings, report, output)
                }
            };
            report.loops = crate::icp_stitch::accepted(&output);
            report.notes.extend(crate::icp_stitch::summary_lines(&output));
            report.keyframes = output.lines().find_map(|l| l.trim().strip_prefix("PGO: ")).and_then(|r| r.split_whitespace().next()).and_then(|n| n.parse().ok()).unwrap_or(0);
            report.tag_factors = output.lines().find_map(|l| l.trim().strip_prefix("PGO: ")).and_then(|r| r.split(", ").nth(1)).and_then(|r| r.split_whitespace().next()).and_then(|n| n.parse().ok()).unwrap_or(0);
            report.markers = tags_view.map(|(list, _)| {
                let mut ids: Vec<i64> = list.iter().map(|d| d.marker_id).filter(|id| !options.exclude_tags.contains(id)).collect();
                ids.sort();
                ids.dedup();
                ids
            }).unwrap_or_default();
            correct::finish_report(&mut report, &keyframes, &sightings);
            (keyframes, report)
        }
    };
    // the edge covers the odometry it corrects (and every keyframe), not the whole file: a CameraInfo stamped at the
    // start of a longer recording would otherwise stretch it back over time nothing moved in
    let odometry = tree.samples(&plan.parent, &plan.odometry_child);
    let first = odometry.first().map(|s| s.0).into_iter().chain(keyframes.first().map(|k| k.ts)).fold(f64::INFINITY, f64::min);
    let last = odometry.last().map(|s| s.0).into_iter().chain(keyframes.last().map(|k| k.ts)).fold(f64::NEG_INFINITY, f64::max);
    let (start, end) = if first.is_finite() && last >= first { (first, last) } else { recording.time_range()?.context("the recording is empty")? };
    drop(recording);
    let samples = correct::edge_samples(&keyframes, start, end, options.rate_hz);
    share.send(Progress { overall: Some(0.98), stage: format!("Writing {} → {} into the recording", plan.grandparent, plan.parent), stage_index: 0, stage_count: 1, done: 0, total: 1, note: String::new() });
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(anyhow::anyhow!(Cancelled));
    }
    let written = dimos_recording::tf_edit::replace_edge(path, &plan.grandparent, &plan.parent, &samples, generation())?;
    report.notes.push(format!("{} samples of {} → {} on {} ({} earlier transforms of it replaced)", written.written, plan.grandparent, plan.parent, written.stream, written.replaced));
    report.notes.splice(0..0, odometry_notes);
    let record = TfRecord { at: now_seconds(), options: options.clone(), plan, report, samples: written.written, tags_at: if options.use_tags { state.tags.as_ref().map(|t| t.at) } else { None } };
    pipeline::update(path, map, |state| state.tf = Some(record.clone()))?;
    Ok(record)
}

/// Whether the recording's tf has the corrected edge its state says was written.
pub fn has_correction(state: &PipelineState, tree: &mapping::tf::TfTree) -> bool {
    state.tf.as_ref().is_some_and(|tf| tree.edges().iter().any(|e| e.parent == tf.plan.grandparent && e.child == tf.plan.parent))
}

/// The global map: (the tf step first when the corrected tf is wanted and missing), build, decimate, maybe camera
/// colors, write the stream, the .pc2.lcm and maybe the .rrd. Returns the build (for the session's map), its voxels'
/// camera colors when asked for, and the record.
pub fn run_global(data_dir: &Path, path: &Path, map: &str, options: &GlobalOptions, estimate_odometry: bool, share: Share, cancel: &AtomicBool) -> Result<(mapping::build::BuildResult, Option<Vec<Rgba>>, GlobalRecord, Vec<String>)> {
    let mut options = options.clone();
    let mut notes = Vec::new();
    let GlobalOptions { build, tf, .. } = &mut options;
    let mut streams: Vec<&mut String> = vec![&mut build.cloud_stream];
    if let Some(tf) = tf.as_mut() {
        streams.push(&mut tf.cloud_stream);
    }
    let mut share = odometry_first(data_dir, path, map, estimate_odometry, share, cancel, &mut streams, &mut notes)?;
    drop(streams);
    let options = &options;
    let mut recording = Recording::open(path)?;
    let mut state = pipeline::read(&recording, map)?;
    if options.use_corrected_tf && !has_correction(&state, &mapping::frames::tf_tree(&recording)?) {
        drop(recording);
        let tf_options = options.tf.clone().or_else(|| state.tf.as_ref().map(|t| t.options.clone())).unwrap_or_else(|| default_correction(path, map));
        notes.push("no corrected tf in the recording yet: corrected it first".to_string());
        state.tf = Some(run_tf(data_dir, path, map, &tf_options, options.tags.as_ref(), false, share.part(0.0, 0.5, &[]), cancel)?);
        share = share.part(0.5, 1.0, &[]);
        recording = Recording::open(path)?;
    }
    let mut build = options.build.clone();
    if options.use_corrected_tf {
        let tf = state.tf.as_ref().context("no tf correction")?;
        build.world_frame = tf.plan.grandparent.clone();
        build.cloud_stream = tf.plan.cloud_stream.clone();
        build.sensor_frame = if tf.plan.compensate { tf.plan.sensor_frame.clone() } else { String::new() };
        build.loop_closure = false;
    } else if build.world_frame.is_empty() {
        // without the correction: placed in the frame it hangs off (odom), not through the corrected edge above it
        if let Some(tf) = state.tf.as_ref().filter(|_| has_correction(&state, &mapping::frames::tf_tree(&recording).unwrap_or_default())) {
            build.world_frame = tf.plan.parent.clone();
        }
    }
    let rrd = options.rrd.enabled;
    let build_share = share.part(0.0, if rrd { 0.75 } else { 0.95 }, if build.loop_closure { &BUILD_WEIGHTS } else { &BUILD_WEIGHTS_NO_LOOPS });
    let result = mapping::build::build(&recording, &build, &mut |p| build_share.send(Progress { overall: None, ..p }), cancel)?;
    let decimated = mapping::global::decimate(&result.points, result.voxel_size, &options.decimation);
    let mut rrd_path = None;
    if rrd {
        let rrd_share = share.part(0.75, 0.97, &[]);
        let tree = mapping::frames::tf_tree(&recording)?;
        let tag_data = tags::read(&recording, tags::RAW_STREAM)?;
        let input = mapping::rrd::RrdInput { recording: &recording, tree: &tree, world: &result.world_frame, map: &decimated, raw_path: &result.raw_path, corrected_path: &result.corrected_path, tags: tag_data };
        rrd_path = Some(mapping::rrd::write(path, &input, &options.rrd, &mut |p| rrd_share.send(p), cancel)?.display().to_string());
    }
    // camera colors, only through the corrected tf: placed by raw odometry they'd smear wherever it drifted
    let mut colored = None;
    if let Some(color_options) = &options.colors {
        if !options.use_corrected_tf {
            bail!("camera colors need the corrected tf (useCorrectedTf): they are projected after loop closure");
        }
        let color_share = share.part(0.95, 0.98, &[]);
        let tree = mapping::frames::tf_tree(&recording)?;
        let (colors, report) = mapping::colors::colorize(&recording, &tree, &result.world_frame, &result.points, result.voxel_size, color_options, &mut |p| color_share.send(p), cancel)?;
        notes.push(color_note(&report));
        let record = ColorsRecord { at: now_seconds(), options: color_options.clone(), report, tf_at: state.tf.as_ref().map(|t| t.at) };
        colored = Some((colors, record));
    }
    let start = recording.time_range()?.map_or(0.0, |r| r.0);
    drop(recording);
    share.send(Progress { overall: Some(0.98), stage: "Writing the global map".into(), stage_index: 0, stage_count: 1, done: 0, total: 1, note: format!("{} points", decimated.len()) });
    let decimated_colors = colored.as_ref().map(|(colors, _)| mapping::colors::transfer(&result.points, colors, result.voxel_size, &decimated));
    let lcm = mapping::global::write_named(path, map, &decimated, decimated_colors.as_deref(), &result.world_frame, start, generation())?;
    let record = GlobalRecord {
        at: now_seconds(),
        points: decimated.len(),
        voxel_size: if options.decimation.voxel > 0.0 { options.decimation.voxel } else { result.voxel_size },
        world_frame: result.world_frame.clone(),
        cloud_stream: result.cloud_stream.clone(),
        tf_at: if options.use_corrected_tf { state.tf.as_ref().map(|t| t.at) } else { None },
        lcm_path: lcm.display().to_string(),
        rrd_path,
    };
    let colors_record = colored.as_ref().map(|(_, r)| r.clone());
    pipeline::update(path, map, |state| {
        state.global_map = Some(record.clone());
        if colors_record.is_some() {
            state.colors = colors_record;
        }
    })?;
    notes.push(format!("{}: {} points (from {} voxels), {}", pipeline::cloud_stream(dimos_recording::format_of(path)?, map), decimated.len(), result.points.len(), lcm.display()));
    if let Some(premap) = &options.premap {
        let r = run_premap(data_dir, path, map, premap, options.tf.as_ref(), share.part(0.98, 1.0, &[]), cancel)?;
        notes.push(format!("GSC premap: {} keyframes, {} odometry and {} loop edges, {} landmarks", r.keyframes, r.odometry_edges, r.loop_edges, r.landmarks));
    }
    Ok((result, colored.map(|(colors, _)| colors), record, notes))
}

fn color_note(report: &mapping::colors::ColorReport) -> String {
    format!("camera colors from {}: {} of {} voxels colored by {} frames ({} tf couldn't place)", report.camera_stream, report.colored, report.voxels, report.frames, report.skipped)
}

/// The map the editor holds, for the camera colors step: its voxels as built (the recording's world frame), their
/// size and the frame they're in.
pub struct HeldMap {
    pub points: Vec<[f32; 3]>,
    pub voxel_size: f32,
    pub world_frame: String,
}

/// Camera colors (mapping::colors) on the map, after loop closure. When the editor's map is the global map built
/// through the recording's current corrected tf, its voxels are colored in place and the written cloud recolored;
/// otherwise the global map step runs first (and the tf step before it when the recording has no corrected tf), with
/// the colors. Returns the new build when one ran, the colors and the record.
pub fn run_colors(data_dir: &Path, path: &Path, map: &str, options: &ColorOptions, global: &GlobalOptions, held: Option<HeldMap>, share: Share, cancel: &AtomicBool) -> Result<(Option<mapping::build::BuildResult>, Vec<Rgba>, ColorsRecord, Vec<String>)> {
    let recording = Recording::open(path)?;
    let state = pipeline::read(&recording, map)?;
    let tree = mapping::frames::tf_tree(&recording)?;
    let current = state.tf.as_ref().filter(|_| has_correction(&state, &tree)).and_then(|tf| {
        let global = state.global_map.as_ref()?;
        (global.tf_at == Some(tf.at)).then_some(global)
    });
    let held = held.filter(|h| current.is_some_and(|g| g.world_frame == h.world_frame) && !h.points.is_empty());
    let Some(held) = held else {
        drop(recording);
        let global = GlobalOptions { use_corrected_tf: true, colors: Some(options.clone()), ..global.clone() };
        let (result, colors, _, mut notes) = run_global(data_dir, path, map, &global, false, share, cancel)?;
        notes.insert(0, "the map wasn't the global map through the corrected tf: built it first".into());
        let record = pipeline::read(&Recording::open(path)?, map)?.colors.context("the global map step wrote no colors")?;
        return Ok((Some(result), colors.context("no colors")?, record, notes));
    };
    let color_share = share.part(0.0, 0.95, &[]);
    let (colors, report) = mapping::colors::colorize(&recording, &tree, &held.world_frame, &held.points, held.voxel_size, options, &mut |p| color_share.send(p), cancel)?;
    let mut notes = vec![color_note(&report)];
    let record = ColorsRecord { at: now_seconds(), options: options.clone(), report, tf_at: state.tf.as_ref().map(|t| t.at) };
    // the written global map takes its voxels' colors
    let stream = pipeline::cloud_stream(recording.format(), map);
    if let Some((ts, payload)) = recording.latest(&stream)? {
        let cloud = dimos_recording::lcm::decode_point_cloud2(&payload)?;
        let frame = cloud.header.frame_id.clone();
        let points = dimos_recording::points::extract(&cloud)?.points;
        let cloud_colors = mapping::colors::transfer(&held.points, &colors, held.voxel_size, &points);
        drop(recording);
        share.send(Progress { overall: Some(0.97), stage: "Writing the colored global map".into(), stage_index: 0, stage_count: 1, done: 0, total: 1, note: format!("{} points", points.len()) });
        let lcm = mapping::global::write_named(path, map, &points, Some(&cloud_colors), &frame, ts, generation())?;
        notes.push(format!("{stream}: {} points recolored, {}", points.len(), lcm.display()));
    } else {
        drop(recording);
    }
    pipeline::update(path, map, |state| state.colors = Some(record.clone()))?;
    Ok((None, colors, record, notes))
}

/// The GSC premap (mapping::premap): (the tf step first when the recording has no corrected tf), GSC's keyframes over
/// a lidar + odometry placed by it, their pose graph, scan context and the placed AprilTags, written under the map's name.
pub fn run_premap(data_dir: &Path, path: &Path, map: &str, options: &PremapOptions, tf_options: Option<&CorrectOptions>, share: Share, cancel: &AtomicBool) -> Result<PremapRecord> {
    let mut share = share;
    let mut recording = Recording::open(path)?;
    let mut state = pipeline::read(&recording, map)?;
    if !has_correction(&state, &mapping::frames::tf_tree(&recording)?) {
        drop(recording);
        let tf_options = tf_options.cloned().or_else(|| state.tf.as_ref().map(|t| t.options.clone())).unwrap_or_else(|| default_correction(path, map));
        state.tf = Some(run_tf(data_dir, path, map, &tf_options, None, false, share.part(0.0, 0.6, &[]), cancel)?);
        share = share.part(0.6, 1.0, &[]);
        recording = Recording::open(path)?;
    }
    let tf = state.tf.clone().context("no tf correction")?;
    // the scans: dimSLAM's deskewed ones (the stack's, or the Map Editor's, run now when the raw scans can be deskewed)
    let can_deskew = |recording: &Recording| -> Result<bool> { Ok(dimslam::deskew_inputs(&recording.streams()?, |s| s.count > 0).is_some()) };
    let source = match mapping::premap::pick_source(&recording, options, &tf.plan.cloud_stream, can_deskew(&recording)?)? {
        Ok(source) => source,
        Err(raw) => {
            drop(recording);
            run_dimslam(data_dir, path, map, true, share.part(0.0, 0.5, &[]), cancel)?;
            share = share.part(0.5, 1.0, &[]);
            recording = Recording::open(path)?;
            mapping::premap::pick_source(&recording, options, &raw, false)?.map_err(|raw| anyhow::anyhow!("dimSLAM ran and {raw} still has no deskewed copy"))?
        }
    };
    eprintln!("map builder: GSC premap of {} from {}", path.display(), source.note);
    let asked = options.clone();
    let mut options = options.clone();
    options.cloud_stream = source.cloud_stream.clone();
    options.odometry_stream = source.odometry_stream.clone();
    let tf = &tf;
    let tree = mapping::frames::tf_tree(&recording)?;
    let computing = share.part(0.0, 0.95, &[0.7, 0.3]);
    let premap = mapping::premap::compute(&recording, &tree, &tf.plan.grandparent, map, &options, &tf.options.pgo, tf.options.tf_tolerance, &mut |p| computing.send(p), cancel)?;
    drop(recording);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(anyhow::anyhow!(Cancelled));
    }
    share.send(Progress { overall: Some(0.97), stage: "Writing the GSC premap into the recording".into(), stage_index: 0, stage_count: 1, done: 0, total: 1, note: format!("{} keyframes", premap.keyframes.len()) });
    mapping::premap::write(path, map, &premap, &options, generation())?;
    let record = PremapRecord {
        at: now_seconds(),
        options: asked,
        cloud_stream: premap.cloud_stream.clone(),
        odometry_stream: premap.odometry_stream.clone(),
        frame: premap.frame.clone(),
        world_frame: premap.world_frame.clone(),
        scans: premap.scans,
        keyframes: premap.keyframes.len(),
        unplaced: premap.unplaced,
        odometry_edges: premap.edges.iter().filter(|e| !e.is_loop).count(),
        loop_edges: premap.edges.iter().filter(|e| e.is_loop).count(),
        landmarks: premap.landmarks.len(),
        max_range_m: premap.max_range_m,
        scans_from: source.note.clone(),
        tf_at: Some(tf.at),
        scan_context_source: mapping::premap::SCAN_CONTEXT_SOURCE.to_string(),
        calibration: premap.calibration.as_ref().map_or_else(|| "none: the keyframes have no clouds".to_string(), |c| c.describe(mapping::premap::accept_bar(&options))),
        calibration_ok: premap.calibration.as_ref().is_some_and(|c| c.max_confidence() >= mapping::premap::accept_bar(&options)),
    };
    pipeline::update(path, map, |state| state.premap = Some(record.clone()))?;
    Ok(record)
}

/// The tf correction's defaults for this recording: tags when it has them or a camera to find them in, gated the way
/// the tags step last gated them.
pub fn default_correction(path: &Path, map: &str) -> CorrectOptions {
    match Recording::open(path) {
        Ok(recording) => default_correction_for(&recording, map),
        Err(_) => CorrectOptions::default(),
    }
}

/// `default_correction` for a recording already open (a .db counts its streams once per opening).
pub fn default_correction_for(recording: &Recording, map: &str) -> CorrectOptions {
    let can_tag = has_raw_tags(recording).unwrap_or(false) || tags::pick_camera(recording, "").and_then(|camera| tags::camera_info(recording, &camera, "")).is_ok();
    let gates = pipeline::read(recording, map).ok().and_then(|state| state.tags).map(|tags| tags.options.gates).unwrap_or_default();
    CorrectOptions { use_tags: can_tag, gates, ..Default::default() }
}

/// What the Generate dialog shows: what the recording has, what each step would do by default, what ran before.
pub fn status(data_dir: &Path, path: &Path, map: &str) -> Result<Value> {
    let recording = Recording::open(path)?;
    let state = pipeline::read(&recording, map)?;
    let streams = recording.streams()?;
    let tree = mapping::frames::tf_tree(&recording)?;
    let analysis = mapping::frames::analyze(&recording, &tree)?;
    let images: Vec<Value> = streams.iter().filter(|s| s.kind.is_camera() && s.count > 0).map(|s| json!({ "name": s.name, "count": s.count })).collect();
    let camera = tags::pick_camera(&recording, "").ok();
    let intrinsics = camera.as_ref().map(|camera| tags::camera_info(&recording, camera, "").map(|(stream, info)| json!({ "stream": stream, "frame": info.header.frame_id, "width": info.width, "height": info.height })).map_err(|e| format!("{e:#}")));
    let count = |name: &str| streams.iter().find(|s| s.name == name).map_or(0, |s| s.count);
    let raw = tags::read(&recording, tags::RAW_STREAM)?;
    let mut markers: Vec<(i64, usize)> = Vec::new();
    if let Some((list, _)) = &raw {
        let mut by: std::collections::BTreeMap<i64, usize> = Default::default();
        for d in list {
            *by.entry(d.marker_id).or_default() += 1;
        }
        markers = by.into_iter().collect();
    }
    let tf_defaults = default_correction_for(&recording, map);
    let plan = correct::plan(&analysis, &tf_defaults);
    let corrected = has_correction(&state, &tree);
    let tags_at = state.tags.as_ref().map(|t| t.at);
    let tf_stale = state.tf.as_ref().is_some_and(|tf| tf.tags_at.is_some() && tags_at.is_some_and(|at| Some(at) != tf.tags_at));
    let global_stale = state.global_map.as_ref().is_some_and(|g| g.tf_at.is_some() && state.tf.as_ref().map(|t| t.at) != g.tf_at);
    let lcm = mapping::global::lcm_path(path);
    let rrd = mapping::rrd::path_for(path);
    let can_stitch = crate::icp_stitch::available(data_dir);
    // dimSLAM is offered for a lidar + IMU with no odometry whose lidar nothing in tf moves
    let odometry_inputs = dimslam::inputs(&streams, |s| s.count > 0);
    let lidar_frame = odometry_inputs.as_ref().and_then(|i| analysis.clouds.iter().find(|c| c.stream == i.lidar)).map(|c| c.frame.clone());
    let odometry_needed = odometry_inputs.is_some() && lidar_frame.as_ref().is_none_or(|frame| !dimslam::moved_by_tf(&tree, frame));
    Ok(json!({
        "format": format!("{:?}", recording.format()).to_lowercase(),
        "streams": streams,
        "odometry": {
            "inputs": odometry_inputs,
            "lidarFrame": lidar_frame,
            "needed": odometry_needed,
            "record": state.odometry,
        },
        "tags": {
            "images": images,
            "camera": camera,
            "cameraInfo": intrinsics.as_ref().map(|r| r.as_ref().ok()),
            "problem": match &intrinsics {
                None => Some("no image stream to find markers in".to_string()),
                Some(Err(error)) => Some(error.clone()),
                _ => None,
            },
            "raw": count(tags::RAW_STREAM),
            "grouped": count(tags::GROUPED_STREAM),
            "markers": markers.iter().map(|(id, n)| json!({ "id": id, "sightings": n })).collect::<Vec<_>>(),
            "record": state.tags,
            "defaults": TagOptions::default(),
            "dictionaries": mapping::apriltag::dictionaries(),
        },
        "tf": {
            "analysis": analysis,
            "plan": plan.as_ref().ok(),
            "planProblem": plan.as_ref().err().map(|e| format!("{e:#}")),
            "corrected": corrected,
            "stale": tf_stale,
            "record": state.tf,
            "defaults": tf_defaults,
            "highQuality": can_stitch,
        },
        "map": map,
        "maps": mapping::names::taken(&recording),
        "globalMap": {
            "present": count(&pipeline::cloud_stream(recording.format(), map)) > 0 || count(pipeline::GLOBAL_MAP_STREAM) > 0,
            "lcmPath": lcm.display().to_string(),
            "lcmExists": lcm.is_file(),
            "rrdPath": rrd.display().to_string(),
            "rrdExists": rrd.is_file(),
            "stale": global_stale,
            "record": state.global_map,
            "defaults": GlobalOptions::default(),
            "rrdStreams": mapping::rrd::default_streams(&recording)?,
        },
        "colors": {
            // a color camera and its intrinsics: what the step projects
            "camera": tags::pick_camera(&recording, "").ok().filter(|camera| tags::camera_info(&recording, camera, "").is_ok()),
            "stale": state.colors.as_ref().is_some_and(|c| c.tf_at.is_some() && state.tf.as_ref().map(|t| t.at) != c.tf_at),
            "record": state.colors,
            "defaults": ColorOptions::default(),
        },
        "premap": {
            "present": count(&mapping::names::stream(recording.format(), map, mapping::premap::KEYFRAMES)) > 0,
            "stale": state.premap.as_ref().is_some_and(|p| p.tf_at.is_some() && state.tf.as_ref().map(|t| t.at) != p.tf_at),
            "record": state.premap,
            "defaults": PremapOptions::default(),
            "odometryStreams": streams.iter().filter(|s| s.type_name == dimos_recording::lcm::ODOMETRY_TYPE && s.count > 0).map(|s| s.name.clone()).collect::<Vec<_>>(),
        },
    }))
}

impl App {
    fn pipeline_job(self: &Arc<Self>, id: &str, kind: &str, work: impl FnOnce(&Arc<App>, &Path, &str, Share, &AtomicBool) -> Result<String> + Send + 'static) -> Result<Job> {
        let shared = self.require(id)?;
        {
            let ws = shared.lock().unwrap();
            if !ws.session.writable {
                bail!("{} is in a read-only folder: the Map Editor writes into recordings in place and never copies them; move it into the recordings folder (Recordings can) and open it from there", ws.session.recording_path);
            }
        }
        let session_id = id.to_string();
        self.start_job(id, kind, move |app, report, cancel| {
            let shared = app.require(&session_id)?;
            let (path, map) = {
                let ws = shared.lock().unwrap();
                (PathBuf::from(ws.session.recording_path.clone()), ws.session.map().to_string())
            };
            let note = work(app, &path, &map, Share::whole(report), cancel)?;
            app.invalidate_preview(&session_id);
            // odometry written (dimSLAM): not pending any more
            let pending = Recording::open(&path).and_then(|r| r.streams()).ok().and_then(|streams| odometry_pending(&streams, |s| s.count > 0));
            let mut ws = shared.lock().unwrap();
            ws.odometry_pending = pending;
            ws.session.history.push(note);
            app.store.save(&ws.session)?;
            app.emit(json!({ "type": "session", "id": ws.session.id, "revision": ws.session.revision }));
            app.emit(json!({ "type": "recording-changed", "path": path }));
            Ok(())
        })
    }

    /// The step list's slow part in the background: the recording's tf, read once for every later reader.
    pub fn read_steps(self: &Arc<Self>, id: &str, path: PathBuf) -> Result<Job> {
        self.start_job(id, "read", move |_, report, _| {
            App::read_tf(&Recording::open(&path)?, report, 1.0)?;
            Ok(())
        })
    }

    /// dimSLAM on its own (Generate's step 0).
    pub fn generate_odometry(self: &Arc<Self>, id: &str) -> Result<Job> {
        self.pipeline_job(id, "odometry", move |app, path, map, share, cancel| {
            let record = run_odometry(&app.store.dir, path, map, share, cancel)?;
            Ok(record.notes.join("; "))
        })
    }

    pub fn generate_tags(self: &Arc<Self>, id: &str, options: TagOptions, estimate_odometry: bool) -> Result<Job> {
        self.pipeline_job(id, "tags", move |app, path, map, share, cancel| {
            let mut notes = Vec::new();
            let share = odometry_first(&app.store.dir, path, map, estimate_odometry, share, cancel, &mut [], &mut notes)?;
            let record = run_tags(path, map, &options, share, cancel)?;
            notes.push(format!("{}: {} raw, {} grouped over {} images (markers {:?})", options.dictionary, record.raw, record.grouped, record.images, record.markers));
            Ok(notes.join("; "))
        })
    }

    pub fn generate_tf(self: &Arc<Self>, id: &str, options: CorrectOptions, tag_options: Option<TagOptions>, estimate_odometry: bool) -> Result<Job> {
        self.pipeline_job(id, "tf", move |app, path, map, share, cancel| {
            let record = run_tf(&app.store.dir, path, map, &options, tag_options.as_ref(), estimate_odometry, share, cancel)?;
            let r = &record.report;
            Ok(format!(
                "Corrected tf: {} → {} ({} keyframes, {} loops, {} tag factors, max shift {:.2} m{})",
                record.plan.grandparent,
                record.plan.parent,
                r.keyframes,
                r.loops,
                r.tag_factors,
                r.max_shift_m,
                match (r.tag_spread_raw, r.tag_spread_corrected) {
                    (Some(a), Some(b)) => format!(", tag spread {a:.3} → {b:.3} m"),
                    _ => String::new(),
                }
            ))
        })
    }

    pub fn generate_global(self: &Arc<Self>, id: &str, options: GlobalOptions, estimate_odometry: bool) -> Result<Job> {
        let session_id = id.to_string();
        self.pipeline_job(id, "globalMap", move |app, path, map, share, cancel| {
            let started = now_seconds();
            let (result, colors, record, notes) = run_global(&app.store.dir, path, map, &options, estimate_odometry, share, cancel)?;
            let chained = notes.iter().any(|n| n.starts_with("no corrected tf"));
            app.install_map(&session_id, result, colors, options.build.clone(), notes, started)?;
            Ok(format!(
                "Global map{}: {} points in {}, written as {} and {}",
                if chained { " (the tf was corrected first)" } else { "" },
                record.points,
                record.world_frame,
                pipeline::cloud_stream(dimos_recording::format_of(path)?, map),
                record.lcm_path
            ))
        })
    }

    /// Camera colors on the map (Generate's colors step), after loop closure.
    pub fn generate_colors(self: &Arc<Self>, id: &str, options: ColorOptions, global: GlobalOptions) -> Result<Job> {
        let session_id = id.to_string();
        self.pipeline_job(id, "colors", move |app, path, map, share, cancel| {
            let started = now_seconds();
            let held = {
                let shared = app.require(&session_id)?;
                let ws = shared.lock().unwrap();
                ws.map.as_ref().zip(ws.session.build.as_ref()).map(|(m, b)| HeldMap { points: m.points.clone(), voxel_size: m.voxel_size, world_frame: b.world_frame.clone() })
            };
            let (built, colors, record, notes) = run_colors(&app.store.dir, path, map, &options, &global, held, share, cancel)?;
            let summary = format!("Camera colors: {} of {} voxels colored by {} frames of {}", record.report.colored, record.report.voxels, record.report.frames, record.report.camera_stream);
            match built {
                Some(result) => app.install_map(&session_id, result, Some(colors), global.build.clone(), notes, started)?,
                None => app.set_colors(&session_id, colors)?,
            }
            Ok(summary)
        })
    }

    /// The map's voxels take camera colors (one per voxel, in the map's own order).
    pub fn set_colors(&self, id: &str, colors: Vec<Rgba>) -> Result<()> {
        let shared = self.require(id)?;
        let mut workspace = shared.lock().unwrap();
        let Some(map) = workspace.map.as_mut() else { bail!("no map") };
        if colors.len() != map.points.len() {
            bail!("{} colors for {} voxels: the map changed while it was being colored", colors.len(), map.points.len());
        }
        map.colors = colors;
        workspace.colors_changed();
        if let Some(map) = &workspace.map {
            self.store.save_map(&workspace.session.id, map)?;
        }
        workspace.session.revision += 1;
        Ok(())
    }

    pub fn generate_premap(self: &Arc<Self>, id: &str, options: PremapOptions, tf_options: Option<CorrectOptions>) -> Result<Job> {
        self.pipeline_job(id, "premap", move |app, path, map, share, cancel| {
            let r = run_premap(&app.store.dir, path, map, &options, tf_options.as_ref(), share, cancel)?;
            Ok(format!(
                "GSC premap: {} keyframes of {} ({} + {}, {} the tf couldn't place left out), {} odometry and {} loop edges, {} landmarks, in {}",
                r.keyframes, r.frame, r.cloud_stream, r.odometry_stream, r.unplaced, r.odometry_edges, r.loop_edges, r.landmarks, r.world_frame
            ))
        })
    }

    /// A build's result becomes the session's map (what Generate does when it finishes).
    pub fn install_map(&self, id: &str, result: mapping::build::BuildResult, colors: Option<Vec<Rgba>>, options: mapping::build::BuildOptions, notes: Vec<String>, started: f64) -> Result<()> {
        let shared = self.require(id)?;
        let n = result.points.len();
        let map = MapData { voxel_size: result.voxel_size, points: result.points, normals: result.normals, removed: vec![false; n], raw_path: result.raw_path, corrected_path: result.corrected_path, loops: result.loops, colors: colors.unwrap_or_default() };
        let summary = BuildSummary {
            voxel_size: result.voxel_size,
            world_frame: result.world_frame,
            cloud_stream: result.cloud_stream,
            scans_used: result.scans_used,
            scans_skipped: result.scans_skipped,
            loops: map.loops.len(),
            notes: notes.into_iter().chain(result.notes).collect(),
            seconds: now_seconds() - started,
        };
        let mut workspace = shared.lock().unwrap();
        if workspace.discarded {
            return Ok(());
        }
        workspace.set_map(map);
        let carried = workspace.carry_erased();
        if let Some(map) = &workspace.map {
            self.store.save_map(&workspace.session.id, map)?;
        }
        let session = &mut workspace.session;
        session.build = Some(summary.clone());
        session.build_options = Some(options);
        session.undo.clear();
        session.redo.clear();
        session.plans.clear();
        session.revision += 1;
        session.history.push(format!("Built the global map: {n} voxels, {} loop closures, {} scans in {:.0} s", summary.loops, summary.scans_used, summary.seconds));
        if carried > 0 {
            session.history.push(format!("Kept {carried} erased voxels erased"));
        }
        self.store.save(session)?;
        self.emit(json!({ "type": "session", "id": session.id, "revision": session.revision }));
        Ok(())
    }
}
